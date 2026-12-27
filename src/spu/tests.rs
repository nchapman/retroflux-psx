use super::{CYCLES_PER_SAMPLE as TICK, Spu};

const BASE: u32 = 0x1f80_1c00;
const PORT: u32 = BASE + 0x1a8;
const ADDRESS: u32 = BASE + 0x1a6;
const CONTROL: u32 = BASE + 0x1aa;
const STATUS: u32 = BASE + 0x1ae;

#[test]
fn dma_and_cpu_share_a_wrapping_cursor_and_irq_checks_the_next_address() {
    let mut s = Spu::default();
    s.write(ADDRESS, 0xffff);
    s.write(CONTROL, 0x40);
    s.write(PORT, 0x1234);
    s.dma_write(0xabcd_5678);
    assert!(!s.irq_asserted());
    s.write(PORT, 0x9876);
    assert!(s.irq_asserted());
    assert_eq!(s.read(STATUS), 0);
    s.advance(TICK);
    assert_eq!(s.read(STATUS), 0x40);
    s.write(CONTROL, 0);
    assert!(!s.irq_asserted());
    assert_eq!(s.read(STATUS), 0x40);
    s.dma_write(0xbeef_feed);
    assert_eq!(s.read(ADDRESS), 0xffff);
    s.write(ADDRESS, 0xffff);
    assert_eq!(s.dma_read(), 0x5678_1234);
    assert_eq!(s.read(PORT), 0xabcd);
    assert_eq!(s.dma_read(), 0xfeed_9876);
    assert_eq!(s.read(PORT), 0xbeef);
}

#[test]
fn capture_runs_while_muted_and_status_samples_the_old_write_pointer() {
    let mut s = Spu::default();
    s.write(BASE + 0x1ac, 4);
    s.advance_with_cd(TICK - 1, || panic!("premature CD pull"));
    assert_eq!(s.cycles_until_sample(), 1);
    let mut n = 0;
    s.advance_with_cd(255 * TICK + 1, || {
        n += 1;
        [n, -n]
    });
    assert_eq!(n, 256);
    assert_eq!(s.read(STATUS), 0);
    s.advance(TICK);
    assert_eq!(s.read(STATUS), 0x800);
    assert_eq!(s.drain_samples().collect::<Vec<_>>(), vec![[0, 0]; 257]);
    s.write(ADDRESS, 0);
    assert_eq!(s.dma_read(), 0x0002_0001);
    s.write(ADDRESS, 0x80);
    assert_eq!(s.dma_read(), 0xfffe_ffff);
}

#[test]
fn sweep_and_auxiliary_registers_are_distinct_from_controls() {
    let mut s = Spu::default();
    s.write(BASE + 0x17e, 0x1234);
    s.write(BASE + 0x172, 0x8000);
    s.write(BASE + 0x25e, 0x7000);
    s.write(BASE + 0x260, 0x4321);
    s.write(BASE + 0x1bc, 0x5555);
    assert_eq!(s.read(BASE + 0x25e), 0x7000);
    s.advance(TICK);
    assert_eq!(s.read(BASE + 0x25e), 0x7fff);
    assert_eq!(s.read(BASE + 0x172), 0x8000);
    assert_eq!(s.read(BASE + 0x17e), 0x1234);
    assert_eq!(s.read(BASE + 0x260), 0x4321);
    assert_eq!(s.read(BASE + 0x1bc), 0);
    assert_eq!(s.read(BASE + 0x280), 0xffff);
}

fn looping_voice() -> Spu {
    let mut s = Spu::default();
    s.write(ADDRESS, 0x400);
    for data in [0x7310_0723, 0xbcda_0051, 0x8612_3746, 0x793c_fdde] {
        s.dma_write(data);
    }
    for (i, value) in [0x3fff, 0x2000, 0x1234, 0x400, 0xf, 0x1fc0]
        .into_iter()
        .enumerate()
    {
        s.write(BASE + i as u32 * 2, value);
    }
    s.write(BASE + 0x180, 0x3fff);
    s.write(BASE + 0x182, 0x3fff);
    s.write(BASE + 0x188, 1);
    s.write(CONTROL, 0xc000);
    s
}

// Sample vectors from running these same bus transactions through the pinned
// SPU_Power / SPU_UpdateFromCDC with the default one-sample divider.
#[test]
fn key_delay_filter_history_interpolation_and_loop_end() {
    let mut s = looping_voice();
    s.advance(6 * TICK);
    assert_eq!(s.read(BASE + 12), 0x3800);
    assert_eq!(s.read(BASE + 14), 0x400);
    assert_eq!(s.drain_samples().collect::<Vec<_>>(), [[0, 0]; 6]);
    s.advance(15 * TICK);
    assert_eq!(s.read(BASE + 0x19c), 0);
    s.advance(TICK);
    assert_eq!(s.read(BASE + 0x19c), 1);
    let frames = s.drain_samples().collect::<Vec<_>>();
    assert_eq!(
        frames[..5],
        [
            [1125, 563],
            [5758, 2879],
            [10954, 5477],
            [7746, 3873],
            [9353, 4676]
        ]
    );
    assert_eq!(frames[15], [11139, 5570]);
    s.write(BASE + 0x18c, 1);
    s.advance(2 * TICK);
    assert_eq!(s.read(BASE + 12), 0);
    s.write(BASE + 0x19c, 0);
    s.advance(30 * TICK);
    assert_eq!(s.read(BASE + 0x19c), 1, "released loops still decode");
}

#[test]
fn released_loop_preserves_pitch_volume_and_divider_state() {
    use retroflux_state::State;
    let mut s = looping_voice();
    s.advance(22 * TICK);
    s.write(BASE + 0x18c, 1);
    s.advance(2 * TICK);
    s.settle();
    let mut expected = vec![0; super::Voice::SIZE];
    let mut actual = expected.clone();
    for high in 0..64 {
        let mut voice = s.voices[0].clone();
        voice.write(0, 0x4321);
        voice.write(1, 0x1234);
        voice.write(5, high);
        let mut scalar = voice.clone();
        for modulation in [-17000, 19000, 0] {
            voice.decode(&mut s.ram, false);
            scalar.decode(&mut s.ram, false);
            let sample = scalar.sample(None);
            assert_eq!(sample, 0);
            for ch in 0..2 {
                scalar.volume[ch].apply(sample, scalar.read(ch));
            }
            scalar.advance(modulation, false, true, true);
            assert!(voice.advance_released(modulation));
            retroflux_state::encode(&scalar, &mut expected).unwrap();
            retroflux_state::encode(&voice, &mut actual).unwrap();
            assert_eq!(actual, expected, "release control {high}");
        }
    }
}

#[test]
fn released_loop_still_sweeps_and_restarts_after_key_on() {
    let mut s = looping_voice();
    s.advance(22 * TICK);
    s.write(BASE + 0x18c, 1);
    s.advance(2 * TICK);
    for offset in [0, 2] {
        s.write(BASE + offset, 0x8000);
        s.write(BASE + 0x200 + offset, 0);
        s.advance(TICK);
        assert_eq!(s.read(BASE + 0x200 + offset), 0x3800);
        s.write(BASE + offset, 0x2000);
    }
    s.write(BASE + 0x188, 1);
    s.advance(5 * TICK);
    assert_eq!(s.read(BASE + 12), 0);
    s.advance(TICK);
    assert_eq!(s.read(BASE + 12), 0x3800);

    // Disabling the SPU during another restart forces release while
    // the decoder is still in its four-sample start delay.
    s.write(CONTROL, 0x4040);
    s.write(BASE + 0x188, 1);
    s.advance(TICK);
    for _ in 0..4 {
        assert!(!s.voices[0].advance_released(0));
        s.advance(TICK);
    }
    assert!(s.voices[0].advance_released(0));
}

#[test]
fn decoder_irq_waits_until_after_key_on_and_key_writes_replace() {
    let mut s = looping_voice();
    s.write(BASE + 0x1a4, 0x400);
    s.write(CONTROL, 0xc040);
    s.write(BASE + 0x188, 2);
    s.advance(2 * TICK);
    assert!(!s.irq_asserted());
    s.write(BASE + 0x188, 1);
    s.advance(TICK);
    assert!(!s.irq_asserted());
    s.advance(TICK);
    assert!(s.irq_asserted());
}

#[test]
fn disabled_reverb_still_checks_reflection_reads_and_retains_input() {
    for (register, right) in [(17, true), (24, true), (10, false), (18, false)] {
        let address = 40;
        let mut s = Spu::default();
        s.reverb.regs[register] = 10;
        s.ram.irq_enabled = true;
        s.ram.irq_address = address;
        s.ram.words[address] = 123;
        // A left-channel destination reads word 40 but would write word 41.
        s.ram.words[address + 1] = 456;
        // Right runs at cursor 0; left at cursor 1 reads destination - 1.
        s.reverb.run(&mut s.ram, [0; 2], false, true);
        assert_eq!(s.irq_asserted(), right);
        s.reverb.run(&mut s.ram, [0; 2], false, true);
        assert!(s.irq_asserted());
        assert_eq!(s.ram.words[address], 123);
        assert_eq!(s.ram.words[address + 1], 456);
    }

    let mut s = Spu::default();
    s.reverb.regs[2] = 0x4000;
    s.reverb.regs[30] = 0x4000;
    s.reverb.regs[10] = 10;
    s.reverb.run(&mut s.ram, [0x4000, 0], false, true);
    for _ in 1..19 {
        s.reverb.run(&mut s.ram, [0; 2], false, true);
    }
    s.reverb.run(&mut s.ram, [0; 2], true, true);
    assert_eq!(s.ram.words[50], 2048);
}

fn reverb_with_cd_input() -> Spu {
    let mut s = Spu::default();
    for (offset, value) in [
        (0x180, 0x3fff),
        (0x182, 0x3fff),
        (0x184, 0x7fff),
        (0x186, 0x7fff),
        (0x1a2, 0xfff0),
        (0x1b0, 0x7000),
        (0x1b2, 0x6000),
        (0x1c4, 0x7fff),
        (0x1c6, 0x7000),
        (0x1d0, 0x7000),
        (0x1d2, 0x5000),
        (0x1d4, 1),
        (0x1d6, 2),
        (0x1d8, 1),
        (0x1da, 2),
        (0x1f4, 3),
        (0x1f6, 4),
        (0x1f8, 5),
        (0x1fa, 6),
        (0x1fc, 0x7000),
        (0x1fe, 0x6000),
        (0x1aa, 0x85),
    ] {
        s.write(BASE + offset, value);
    }
    s
}

#[test]
fn muted_reverb_keeps_history_for_the_first_unmuted_sample() {
    let mut audible = reverb_with_cd_input();
    let mut muted = audible.clone();
    for offset in [0x184, 0x186] {
        muted.write(BASE + offset, 0);
    }
    for s in [&mut audible, &mut muted] {
        s.advance_with_cd(71 * TICK, || [12000, -8000]);
        s.settle();
    }
    assert_ne!(audible.output, muted.output);
    audible.output.clear();
    muted.output.clear();
    for offset in [0x184, 0x186] {
        muted.write(BASE + offset, 0x7fff);
    }
    audible.advance(TICK);
    muted.advance(TICK);
    assert!(snapshot(&audible) == snapshot(&muted));
}

#[test]
fn alternating_reverb_preserves_pending_audio_and_subsample_phase_across_restore() {
    let mut s = reverb_with_cd_input();
    let input = |n: i32| [(n * 731) as i16, (n * -9127) as i16];
    for i in 0..35 {
        s.advance_with_cd(TICK, || input(i));
    }
    s.advance(301);
    let mut branch: Spu = retroflux_state::decode(&snapshot(&s)).unwrap();
    let mut n = 35;
    s.advance_with_cd(65 * TICK - 301, || {
        n += 1;
        input(n - 1)
    });
    branch.advance_with_cd(TICK - 301, || input(35));
    for i in 36..100 {
        branch.advance_with_cd(TICK, || input(i));
    }
    let frames = s.drain_samples().collect::<Vec<_>>();
    assert_eq!(frames, branch.drain_samples().collect::<Vec<_>>());
    assert_eq!(
        frames[40..44],
        [[19717, 12061], [19987, 8150], [20645, 7235], [21988, -1793]]
    );
    assert_eq!(frames[99], [4000, 1955]);
}

#[test]
fn power_on_sustain_threshold_is_zero_until_either_adsr_half_is_written() {
    let mut s = Spu::default();
    s.write(CONTROL, 0xc000);
    s.write(BASE + 0x1a, 0);
    s.write(BASE + 0x188, 3);
    s.advance(13 * TICK);
    assert_eq!(s.read(BASE + 12), 0x03ff);
    assert_eq!(s.read(BASE + 0x1c), 0x3fff);
}

#[test]
fn noise_modulates_the_next_voice_before_left_right_volume() {
    let mut s = looping_voice();
    for offset in (0..12).step_by(2) {
        let value = s.read(BASE + offset);
        s.write(BASE + 0x10 + offset, value);
    }
    // Voice 0 has no audible gain, but its enveloped LFSR still drives PMON.
    s.write(BASE, 0);
    s.write(BASE + 2, 0);
    s.write(BASE + 4, 0);
    s.write(BASE + 6, 0);
    s.write(BASE + 0x188, 3);
    s.write(BASE + 0x190, 2);
    s.write(BASE + 0x194, 1);
    s.write(CONTROL, 0xfc00);
    s.advance(24 * TICK);
    let frames = s.drain_samples().collect::<Vec<_>>();
    assert_eq!(frames[8], [10970, 5485]);
    assert_eq!(frames[15], [3794, 1897]);
    assert_eq!(frames[23], [6805, 3402]);
    assert_eq!(s.read(BASE + 0x19c), 2);
}

fn snapshot(s: &Spu) -> Vec<u8> {
    use retroflux_state::State;
    let mut bytes = vec![0xff; Spu::SIZE];
    retroflux_state::encode(s, &mut bytes).unwrap();
    bytes
}

#[test]
fn state_resumes_voice_ram_irq_pending_keys_and_fractional_clock() {
    let mut s = looping_voice();
    s.write(BASE + 0x1a4, 0x400);
    s.write(CONTROL, 0xffc0);
    s.advance(19 * TICK + 123);
    s.write(BASE + 0x188, 2);
    s.write(BASE + 0x18c, 1);
    s.write(ADDRESS, 0x400);
    s.read(PORT);
    let bytes = snapshot(&s);
    let mut branch: Spu = retroflux_state::decode(&bytes).unwrap();
    assert_eq!(snapshot(&branch), bytes);
    assert!(branch.irq_asserted());
    assert_eq!(s.dma_read(), branch.dma_read());
    s.advance(600 * TICK - 123);
    branch.advance(600 * TICK - 123);
    assert_eq!(
        s.drain_samples().collect::<Vec<_>>(),
        branch.drain_samples().collect::<Vec<_>>()
    );
    assert_eq!(snapshot(&s), snapshot(&branch));
}

#[test]
fn pending_pcm_uses_little_endian_pairs_and_zero_padding() {
    let mut s = looping_voice();
    s.advance(6 * TICK);
    drop(s.drain_samples());
    s.advance(2 * TICK);
    let bytes = snapshot(&s);
    let tail = &bytes[bytes.len() - 4096 * 4 - 2..];
    assert_eq!(
        &tail[..10],
        &[2, 0, 0x65, 4, 0x33, 2, 0x7e, 0x16, 0x3f, 0x0b]
    );
    assert!(tail[10..].iter().all(|&byte| byte == 0));
    let mut restored: Spu = retroflux_state::decode(&bytes).unwrap();
    assert_eq!(restored.drain_samples().next(), Some([1125, 563]));
    assert_eq!(restored.drain_samples().next(), None);
}

#[test]
fn state_bounds_pending_samples_without_stopping_capture() {
    let mut s = looping_voice();
    s.advance(4096 * TICK);
    let expected = s.output.clone();
    s.write(ADDRESS, 0);
    s.advance_with_cd(TICK, || [123, 456]);
    let mut branch: Spu = retroflux_state::decode(&snapshot(&s)).unwrap();
    assert_eq!(branch.output, expected);
    assert_eq!(branch.drain_samples().count(), 4096);
    assert_eq!(branch.read(PORT), 123);
    branch.advance(TICK);
    assert_eq!(branch.drain_samples().count(), 1);
}

#[test]
fn state_rejects_invalid_voice_strobes_ram_clock_length_and_padding() {
    use retroflux_state::State;
    let bytes = snapshot(&Spu::default());
    let count = Spu::SIZE - 4096 * 4 - 2;
    let voice_end = super::Voice::SIZE;
    let keys = 24 * voice_end + 2 * super::Sweep::SIZE + (32 + 16) * 2;
    for (offset, value) in [
        (20, 4),
        (voice_end - 5, 32),
        (voice_end - 1, 16),
        (keys, 1),      // pending key without a corresponding register write
        (keys + 10, 4), // transfer past sound RAM
        (keys + 13, 2), // capture ring overflow
        (keys + 14, 1), // IRQ asserted while disabled
        (count - 3, 3),
        (count + 1, 17),
        (count + 2, 1),
    ] {
        let mut bad = bytes.clone();
        bad[offset] = value;
        assert!(
            retroflux_state::decode::<Spu>(&bad).is_err(),
            "offset {offset}"
        );
    }
}

#[cfg(feature = "profile")]
#[test]
fn profile_distinguishes_frozen_voices_and_full_decoders() {
    use crate::profile::{Counter, take};

    let _ = take();
    let mut s = Spu::default();
    s.advance(TICK); // Disabled voices enter release.
    s.advance(TICK); // All frozen.
    s.write(CONTROL, 0x40); // IRQ checks force even silent voices to run.
    s.advance(3 * TICK); // Zero pitch: the last step has 12 samples buffered.
    let counts = take();
    assert_eq!(counts[Counter::SpuMixes as usize].1, 5);
    assert_eq!(counts[Counter::SpuVoiceSteps as usize].1, 4 * 24);
    assert_eq!(counts[Counter::SpuReleasedSteps as usize].1, 3 * 24);
    assert_eq!(counts[Counter::SpuInterpolations as usize].1, 24);
    assert_eq!(counts[Counter::SpuAdpcmWords as usize].1, 3 * 24);
}

#[test]
fn dry_mix_saturates_before_master_gain_and_headroom() {
    let mut s = Spu::default();
    s.write(CONTROL, 0xc001);
    for offset in [0x1b0, 0x1b2, 0x1b8, 0x1ba] {
        s.write(BASE + offset, 0x8000); // -1.0 CD and current master gains
    }
    // Negating MIN clips to MAX before the second negation.
    s.advance_with_cd(TICK, || [i16::MIN, i16::MAX]);
    assert_eq!(s.drain_samples().next(), Some([-24575, 24575]));
}

// A machine in the middle of something: every register, key and voice random,
// but mostly in ranges that games use.
fn busy(seed: &mut u64) -> Spu {
    let mut next = |n: u32| {
        *seed = seed
            .wrapping_mul(0x5851_f42d_4c95_7f2d)
            .wrapping_add(0x1405_7b7e_f767_814f);
        (*seed >> 33) as u32 % n
    };
    let mut s = Spu::default();
    for word in s.ram.words.iter_mut() {
        // Few flags, so that some voices run into an end and others do not.
        *word = next(0x1_0000) as u16;
        if next(3) != 0 {
            *word &= 0xf0ff;
        }
    }
    let wild = next(4) == 0;
    let mut value = |address: u32| {
        let any = next(0x1_0000) as u16;
        match address {
            0..0x180 => match address & 15 {
                0 | 2 if next(4) != 0 => any & 0x7fff,
                4 => any & 0x1fff,
                14 if next(4) == 0 => 1,
                6 | 14 if !wild => 0x200 + next(0x4000) as u16,
                8 if next(2) == 0 => any & 0x00ff,
                10 if next(2) == 0 => any & 0x1fc0,
                _ => any,
            },
            0x1a2 if !wild => 0xe000,
            0x1a8 | 0x1a6 | 0x1a4 => 0,
            0x190 | 0x192 | 0x194 | 0x196 if next(2) == 0 => 0,
            0x1aa => any & 0x3fbf | 0xc000,
            0x1c0..0x200 if !wild => any & 0x1fff,
            _ => any,
        }
    };
    for address in (0..0x200).step_by(2) {
        s.write(BASE + address, value(address));
    }
    s
}

#[test]
fn a_block_sounds_like_its_samples() {
    let mut seed = 7;
    let mut blocks = 0;
    for round in 0..150 {
        let mut together = busy(&mut seed);
        let mut apart = together.clone();
        for step in 0..60 {
            let count = 1 + (round * 7 + step * 13) % 47;
            let input = |i: u32| [(i * 977 + step) as i16, (i * 3331) as i16];
            let mut i = 0;
            together.advance_with_cd(count * TICK, || {
                i += 1;
                input(i)
            });
            for i in 1..=count {
                apart.mix(input(i));
            }
            blocks += u32::from(!together.is_settled());
            // Release, restart or change a voice now and then.
            let voice = (step * 5 + round) % 24;
            let (address, value) = match step % 7 {
                1 => (0x18c, 1 << (voice & 15)),
                3 => (0x188, 1 << (voice & 15)),
                5 => (voice * 16 + 2 * (step % 3), 0x1abc),
                _ => continue,
            };
            together.write(BASE + address, value as u16);
            apart.write(BASE + address, value as u16);
        }
        together.settle();
        for (i, (a, b)) in together.voices.iter().zip(&apart.voices).enumerate() {
            assert_eq!(
                format!("{a:?}"),
                format!("{b:?}"),
                "voice {i} in round {round}"
            );
        }
        assert!(snapshot(&together) == snapshot(&apart), "round {round}");
    }
    assert!(blocks > 1000);
}
