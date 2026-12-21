// SPDX-License-Identifier: GPL-2.0-or-later
use super::{Disc, Drive, Track, sector};
use retroflux_state::{State, decode, encode};
use std::io;

fn checkpoint(d: &Drive) -> Vec<u8> {
    let mut bytes = vec![0xa5; Drive::SIZE];
    encode(d, &mut bytes).unwrap();
    bytes
}

fn restored(d: &Drive) -> Drive {
    let bytes = checkpoint(d);
    let branch = decode(&bytes).unwrap();
    assert_eq!(checkpoint(&branch), bytes);
    branch
}

#[derive(Default)]
struct Image {
    reads: Vec<u32>,
    io_failure: bool,
    invalid_headers: bool,
    xa: bool,
}

impl Disc for Image {
    fn track_count(&self) -> u8 {
        2
    }
    fn track(&self, n: u8) -> Track {
        assert!((1..=2).contains(&n));
        Track {
            start_lba: if n == 1 { 0 } else { 4500 },
            pregap: if n == 1 { 0 } else { 150 },
            stored_pregap: false,
            audio: n == 2,
        }
    }
    fn lead_out_lba(&self) -> u32 {
        9000
    }
    fn disc_id(&self) -> Option<[u8; 4]> {
        Some(*b"SCEA")
    }
    fn read_sector(&mut self, lba: u32) -> io::Result<[u8; 2352]> {
        assert!(lba < 9000 && !(4350..4500).contains(&lba));
        self.reads.push(lba);
        if self.io_failure {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut bytes = [0; 2352];
        if lba >= 4500 {
            for (i, pair) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                pair[..2].copy_from_slice(&(1000 + i as i16).to_le_bytes());
                pair[2..].copy_from_slice(&(-100i16).to_le_bytes());
            }
        } else {
            if !self.invalid_headers {
                bytes[12..15].copy_from_slice(&sector::msf(lba + 150));
            }
            bytes[15] = 2;
            if self.xa {
                bytes[16..20].copy_from_slice(&[3, 7, 0x64, 1]);
                for group in bytes[24..2328].as_chunks_mut::<128>().0 {
                    group[16..].fill(0xf1);
                }
            } else {
                for (i, v) in bytes[24..].iter_mut().enumerate() {
                    *v = (lba + i as u32) as u8;
                }
            }
        }
        Ok(bytes)
    }
}

fn issue(d: &mut Drive, op: u8, args: &[u8]) {
    d.write(0, 0);
    for &arg in args {
        d.write(2, arg);
    }
    d.write(1, op);
    assert_ne!(d.read(0) & 128, 0);
}
fn receive(d: &mut Drive, image: &mut Image, irq: u8) -> Vec<u8> {
    d.write(0, 1);
    for _ in 0..256 {
        if d.read(3) & 15 != 0 {
            break;
        }
        d.advance(d.next_event().unwrap(), image).unwrap();
    }
    assert_eq!(d.read(3), 0xe0 | irq);
    let mut bytes = Vec::new();
    while d.peek(0) & 32 != 0 {
        bytes.push(d.read(1));
    }
    d.write(3, 0x1f);
    d.write(0, 0);
    bytes
}

#[test]
fn boot_reset_waits_for_motor_and_identifies_disc() {
    let mut d = Drive::default();
    let mut image = Image::default();
    assert_eq!(d.peek(0x1f801800), 0x18);
    issue(&mut d, 10, &[]);
    // Power-on PRNG: command jitter 1137, seek jitter 4996 clocks.
    d.advance(21951, &mut image).unwrap();
    assert_eq!(d.read(0), 0x98);
    d.advance(1, &mut image).unwrap();
    assert_eq!(d.read(0), 0x38);
    assert!(!d.irq());
    d.write(0, 1);
    d.write(2, 0x1f);
    assert!(d.irq());
    assert_eq!(receive(&mut d, &mut image, 3), [0x10]);
    assert!(!d.irq());
    d.advance(33_893_795, &mut image).unwrap();
    assert!(!d.irq());
    d.advance(1, &mut image).unwrap();
    assert!(d.irq());
    assert_eq!(receive(&mut d, &mut image, 2), [2]);
    assert!(image.reads.is_empty()); // hover is in the lead-in
    issue(&mut d, 0x1a, &[]);
    assert_eq!(receive(&mut d, &mut image, 3), [2]);
    d.advance(33867, &mut image).unwrap();
    assert!(!d.irq());
    assert_eq!(
        receive(&mut d, &mut image, 2),
        [2, 0, 0x20, 0, b'S', b'C', b'E', b'A']
    );
    issue(&mut d, 0x13, &[]);
    assert_eq!(receive(&mut d, &mut image, 3), [2, 1, 2]);
    issue(&mut d, 0x14, &[0]);
    assert_eq!(receive(&mut d, &mut image, 3), [2, 2, 2]);
}

#[test]
fn fifo_latches_arguments_and_reports_command_errors() {
    let mut image = Image::default();
    let mut d = Drive::default();
    issue(&mut d, 0x19, &[0x20]);
    assert_eq!(d.peek(0), 0x90);
    d.advance(13452, &mut image).unwrap();
    assert_eq!(d.peek(0), 0x98);
    assert_eq!(d.next_event(), Some(1815));
    assert_eq!(receive(&mut d, &mut image, 3), [0x97, 1, 0x10, 0xc2]);
    for (op, args, error) in [
        (2, &[0, 0x60, 0][..], 0x10),
        (2, &[1][..], 0x20),
        (0x18, &[][..], 0x40),
        (0x10, &[][..], 0x80),
    ] {
        issue(&mut d, op, args);
        let result = receive(&mut d, &mut image, 5);
        assert_eq!(result[0] & 1, 1);
        assert_eq!(result[1], error);
    }
    d.write(0, 1);
    d.write(3, 0x80);
    assert_eq!(d.read(0), 0x18);
    issue(&mut d, 15, &[]);
    assert_eq!(receive(&mut d, &mut image, 3), [16, 0x20, 0, 0, 0]);
}

#[test]
fn sector_delivery_waits_for_ack_and_cpu_dma_share_cursor() {
    let mut image = Image::default();
    let mut d = Drive::default();
    issue(&mut d, 14, &[0x80]);
    receive(&mut d, &mut image, 3);
    issue(&mut d, 2, &[0, 2, 0x16]);
    receive(&mut d, &mut image, 3);
    issue(&mut d, 6, &[]);
    d.advance(34_700_000, &mut image).unwrap();
    assert_eq!(image.reads, [16, 17, 18]);
    d.write(0, 1);
    assert_eq!(d.peek(3), 0xe3);
    d = restored(&d); // pending sector IRQ and both queued raw sectors
    d.write(3, 7); // acknowledge before draining status
    d.advance(1999, &mut image).unwrap();
    assert_eq!(d.peek(3), 0xe0);
    assert_eq!(d.read(1), 0);
    d.advance(1, &mut image).unwrap();
    assert_eq!(receive(&mut d, &mut image, 1), [0x22]);
    assert!(!d.data_ready());
    d.write(3, 128);
    assert_eq!(d.peek(2), 16);
    assert_eq!(d.read(2), 16);
    d.write(3, 128); // cannot overwrite unread bytes
    assert_eq!(d.dma_read(), 0x14131211);
    d.write(3, 64); // discard one word
    assert_eq!(d.read(2), 25);
    for _ in 0..509 {
        d.dma_read();
    }
    assert_eq!(d.dma_read(), 0x0f0e);
    assert!(!d.data_ready());
    assert_eq!(d.dma_read(), 0);
    d.write(3, 128);
    assert_eq!(d.read(2), 16); // stale buffer request
    d.write(3, 0);
    assert_eq!(d.read(2), 0);
    assert_eq!(receive(&mut d, &mut image, 1), [0x22]);
    assert_eq!(d.next_event(), Some(2000));
    d.advance(2000, &mut image).unwrap();
    assert_eq!(d.next_event(), Some(225792 - 2000));
}

#[test]
fn seek_header_and_position_have_different_pipeline_age() {
    let mut d = Drive::default();
    let mut image = Image::default();
    issue(&mut d, 2, &[0, 2, 0x16]);
    receive(&mut d, &mut image, 3);
    issue(&mut d, 0x15, &[]);
    receive(&mut d, &mut image, 3);
    assert_eq!(receive(&mut d, &mut image, 2), [2]);
    assert_eq!(image.reads, [16, 17, 18]);
    issue(&mut d, 0x10, &[]);
    assert_eq!(receive(&mut d, &mut image, 3), [0, 2, 0x16, 2, 0, 0, 0, 0]);
    issue(&mut d, 0x11, &[]);
    assert_eq!(
        receive(&mut d, &mut image, 3),
        [1, 1, 0, 0, 0x18, 0, 2, 0x18]
    );
}

#[test]
fn host_failure_does_not_become_a_guest_seek_failure() {
    let mut image = Image {
        io_failure: true,
        ..Image::default()
    };
    let mut d = Drive::default();
    issue(&mut d, 0x15, &[]);
    receive(&mut d, &mut image, 3);
    let mut branch = d.clone();
    assert_eq!(
        d.advance(35_000_000, &mut image).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    let mut bad = Image {
        invalid_headers: true,
        ..Image::default()
    };
    assert_eq!(receive(&mut branch, &mut bad, 5), [6, 4]);
    assert_eq!(bad.reads.len(), 131);
}

#[test]
fn cdda_volume_commit_mute_and_virtual_gap() {
    let mut image = Image::default();
    let mut d = Drive::default();
    issue(&mut d, 2, &[1, 1, 0x74]);
    receive(&mut d, &mut image, 3);
    issue(&mut d, 3, &[]);
    receive(&mut d, &mut image, 3);
    while image.reads.len() < 2 {
        d.advance(d.next_event().unwrap(), &mut image).unwrap();
    }
    assert_eq!(image.reads, [4500, 4501]);
    for _ in 0..588 {
        assert_eq!(d.audio_sample(), [0, 0]);
    }
    d.advance(451584, &mut image).unwrap();
    d.write(0, 2);
    d.write(2, 64);
    d.write(3, 128);
    assert_eq!(d.audio_sample(), [1000, -100]);
    d = restored(&d); // partly consumed CD-DA and uncommitted volume
    d.write(0, 3);
    d.write(3, 32);
    assert_eq!(d.audio_sample(), [500, 901]);
    issue(&mut d, 11, &[]);
    receive(&mut d, &mut image, 3);
    assert_eq!(d.audio_sample(), [0, 0]);
    issue(&mut d, 12, &[]);
    receive(&mut d, &mut image, 3);
    assert_eq!(d.audio_sample(), [501, 903]);
}

#[test]
fn xa_filter_and_checkpoint_preserve_resampler_phase() {
    let mut image = Image {
        xa: true,
        ..Image::default()
    };
    let mut d = Drive::default();
    issue(&mut d, 14, &[0x48]);
    receive(&mut d, &mut image, 3);
    issue(&mut d, 0x1b, &[]);
    receive(&mut d, &mut image, 3);
    d.advance(35_400_000, &mut image).unwrap();
    assert_eq!(image.reads, [0, 1, 2]);
    assert_eq!(d.peek(0) & 32, 0);
    for _ in 0..20 {
        assert_eq!(d.audio_sample(), [0; 2]);
    }
    issue(&mut d, 13, &[3, 7]);
    receive(&mut d, &mut image, 3);
    d.advance(451584, &mut image).unwrap();
    for _ in 0..17 {
        d.audio_sample();
    }
    let mut branch = restored(&d);
    for _ in 17..2352 {
        let pair = d.audio_sample();
        assert!(pair[0] > 0 && pair[1] < 0);
        assert_eq!(branch.audio_sample(), pair);
    }
    assert_eq!(d.audio_sample(), [0; 2]);
}

#[test]
fn batched_pause_resume_matches_deadline_steps_with_partial_dma() {
    let mut image = Image::default();
    let mut d = Drive::default();
    issue(&mut d, 6, &[]);
    receive(&mut d, &mut image, 3);
    receive(&mut d, &mut image, 1);
    d.write(3, 128);
    assert_eq!(d.dma_read().to_le_bytes(), [0, 2, 0, 2]);
    issue(&mut d, 9, &[]);
    assert_eq!(receive(&mut d, &mut image, 3), [0x22]);
    let mut branch = restored(&d);
    let mut reopened = Image::default();
    let mut elapsed = 0;
    while d.peek(0) & 32 == 0 {
        let step = d.next_event().unwrap();
        elapsed += step;
        d.advance(step, &mut image).unwrap();
    }
    branch.advance(elapsed, &mut reopened).unwrap();
    assert_eq!(d.next_event(), branch.next_event());
    assert_eq!(image.reads[3..], reopened.reads);
    for drive in [&mut d, &mut branch] {
        assert_eq!(receive(drive, &mut image, 2), [2]);
        // The pending raw transfer survives Pause, including its cursor.
        assert_eq!(drive.dma_read(), 0);
        assert_eq!(drive.dma_read(), 0);
        assert_eq!(drive.dma_read().to_le_bytes(), [0, 1, 2, 3]);
        for _ in 4..585 {
            drive.dma_read();
        }
        assert!(!drive.data_ready());
        issue(drive, 6, &[]);
        assert_eq!(receive(drive, &mut image, 3), [2]);
        assert_eq!(receive(drive, &mut image, 1), [0x22]);
        drive.write(3, 128);
        assert_eq!(drive.dma_read().to_le_bytes(), [0, 2, 0, 2]);
    }
    assert_eq!(d.next_event(), branch.next_event());
}

#[test]
fn checkpoint_mid_argument_retains_latch_fifo_and_future_deadlines() {
    let mut d = Drive::default();
    let mut image = Image::default();
    issue(&mut d, 2, &[0x01, 0x02, 0x16]);
    // One argument received, one in the latch, one queued.
    d.advance(13452 + 1815 + 123, &mut image).unwrap();
    let mut branch = restored(&d);
    for drive in [&mut d, &mut branch] {
        assert_eq!(drive.next_event(), Some(1815 - 123));
        assert_eq!(receive(drive, &mut image, 3), [0x10]);
        assert_eq!(drive.location, 4516);
        issue(drive, 3, &[]);
        receive(drive, &mut image, 3);
        drive.advance(40_000_000, &mut image).unwrap();
    }
    assert_eq!(checkpoint(&d), checkpoint(&branch));
}

#[test]
fn checkpoint_rejects_bad_tags_cursors_and_padding() {
    use super::{Audio, Command, Jitter, Response};
    let original = checkpoint(&Drive::default());
    let result = 1 + Command::SIZE + Jitter::SIZE;
    let motion = result + Response::SIZE + 6 + 1 + Response::SIZE + 4;
    let pipe = motion + 5 + 1 + 5 * 4;
    let audio = Drive::SIZE - 10 - Audio::SIZE;
    for (offset, value) in [
        (0, 4),   // register bank
        (6, 4),   // command phase
        (26, 33), // received argument count
        (result + 17, 16),
        (motion, 8),
        (motion, 3), // seek with no deadline
        (pipe, 3),
        (pipe + 1, 1),                // absent raw sector
        (audio - 4, 1),               // DMA pos > end
        (audio + 10, 0xff),           // oversized audio queue
        (audio + 14, 7),              // XA phase
        (audio + Audio::SIZE - 1, 1), // unused sample
    ] {
        let mut bytes = original.clone();
        bytes[offset] = value;
        assert!(decode::<Drive>(&bytes).is_err(), "accepted byte {offset}");
    }
    assert!(decode::<Drive>(&original[1..]).is_err());
}

#[test]
fn checkpoint_audio_queue_limits_and_double_speed_alignment() {
    let mut d = Drive::default();
    let mut raw = [0; 2352];
    raw[19] = 4; // mono 4-bit XA, 18.9 kHz
    d.audio.xa(&raw);
    let mut branch = restored(&d);
    for _ in 0..9408 {
        assert_eq!(branch.audio_sample(), d.audio_sample());
    }
    d.audio.cdda(&raw, true);
    d.audio_sample();
    let mut bytes = checkpoint(&d);
    let audio = Drive::SIZE - 10 - super::Audio::SIZE;
    assert_eq!(bytes[audio + 11], 2);
    bytes[audio + 11] = 3; // final two-sample step would overrun the buffer
    assert!(decode::<Drive>(&bytes).is_err());
}

#[cfg(feature = "profile")]
#[test]
fn profile_excludes_empty_audio_and_rejected_sectors() {
    use crate::profile::{Counter, take};

    let _ = take();
    let mut drive = Drive::default();
    drive.audio_sample();
    drive.audio.cdda(&[0; 2352], false);
    drive.audio.xa(&[0; 2352]); // Existing audio still queued.
    drive.audio_sample();
    drive.audio.clear();
    drive.audio.xa(&[0; 2352]);
    drive.audio_sample();
    let counts = take();
    assert_eq!(counts[Counter::CdCddaSectors as usize].1, 1);
    assert_eq!(counts[Counter::CdXaSectors as usize].1, 1);
    assert_eq!(counts[Counter::CdAudioSamples as usize].1, 2);
}
