//! Untimed full-route verification for path-backed content.
use std::cell::{Cell, RefCell};
use std::path::Path;

use native_retroflux_psx::Core;
use retroflux_core::{
    AudioSink, AvInfo, AvSink, Host, PixelFormat, Session, StereoSample, VideoFrame, VideoSink,
};
use retroflux_recording::Frame;
use retroflux_sdk::{CoreError, NativeSession, Step};

pub(super) fn replay_digest(
    disc: &Path,
    bios: &[u8],
    script: &[Frame],
) -> Result<String, CoreError> {
    if script.is_empty() {
        return Err("verification requires at least one frame".into());
    }
    let mut session = NativeSession::<Core>::load_path(disc, &[], &[("scph5501.bin", bios)])?;
    let mut transcript = RefCell::new(blake3::Hasher::new());
    transcript.get_mut().update(b"retroflux.psx.profile.v1");
    for (index, mut input) in script.iter().copied().enumerate() {
        transcript.get_mut().update(b"S");
        let step = session.step(&mut Host {
            input: &mut input,
            video: &mut Output(&transcript),
            audio: &mut Output(&transcript),
            av: &mut Output(&transcript),
        })?;
        if step != Step::Continue {
            return Err(format!("shutdown at verification frame {}", index + 1).into());
        }
    }

    let mut hash = transcript.into_inner();
    hash.update(b"F");
    let mut buffer = vec![0; session.state_bytes()];
    session.serialize(&mut buffer)?;
    region(&mut hash, &buffer);
    region(&mut hash, session.system_ram());
    for save in [session.battery(), session.rtc()] {
        buffer.clear();
        buffer.extend(save.iter().map(Cell::get));
        region(&mut hash, &buffer);
    }
    Ok(hash.finalize().to_hex().to_string())
}

fn region(hash: &mut blake3::Hasher, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_le_bytes())
        .update(bytes);
}

// Share one streaming hash across callbacks to preserve their ordering within a step.
struct Output<'a>(&'a RefCell<blake3::Hasher>);

impl VideoSink for Output<'_> {
    fn submit_frame(&mut self, frame: VideoFrame<'_>) {
        let (format, pixel_bytes) = match frame.format {
            PixelFormat::Xrgb1555 => (0, 2),
            PixelFormat::Rgb565 => (1, 2),
            PixelFormat::Xrgb8888 => (2, 4),
        };
        let mut hash = self.0.borrow_mut();
        hash.update(&[b'V', format])
            .update(&frame.width.to_le_bytes())
            .update(&frame.height.to_le_bytes())
            .update(&(frame.pitch as u64).to_le_bytes());
        let visible = frame.width as usize * pixel_bytes;
        if frame.pitch == visible {
            hash.update(frame.data);
        } else {
            for row in frame.data.chunks(frame.pitch) {
                hash.update(&row[..visible]);
            }
        }
    }

    fn supports_repeat(&self) -> bool {
        true
    }

    fn repeat_frame(&mut self) -> bool {
        self.0.borrow_mut().update(b"R");
        true
    }
}

impl AudioSink for Output<'_> {
    fn write_samples(&mut self, samples: &[StereoSample]) -> usize {
        let mut hash = self.0.borrow_mut();
        hash.update(b"A")
            .update(&(samples.len() as u64).to_le_bytes());
        for sample in samples {
            hash.update(&sample.left.to_le_bytes())
                .update(&sample.right.to_le_bytes());
        }
        samples.len()
    }
}

impl AvSink for Output<'_> {
    fn configure(&mut self, info: AvInfo) -> bool {
        if !info.is_valid() {
            return false;
        }
        let geometry = info.geometry;
        self.0
            .borrow_mut()
            .update(b"M")
            .update(&geometry.width.to_le_bytes())
            .update(&geometry.height.to_le_bytes())
            .update(&geometry.aspect_ratio.unwrap_or_default().to_le_bytes())
            .update(&info.frames_per_second.to_le_bytes())
            .update(&info.sample_rate_hz.to_le_bytes());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_visible_rows_and_stereo_samples_not_padding() {
        let digest = |padding, pixel, left, right| {
            let hash = RefCell::new(blake3::Hasher::new());
            let mut output = Output(&hash);
            output.submit_frame(VideoFrame {
                data: &[0, 0, padding, 0, pixel, 0],
                width: 1,
                height: 2,
                pitch: 4,
                format: PixelFormat::Rgb565,
            });
            assert_eq!(output.write_samples(&[StereoSample { left, right }]), 1);
            hash.into_inner().finalize()
        };
        let base = digest(0, 1, -2, 3);
        assert_eq!(base, digest(1, 1, -2, 3));
        assert_ne!(base, digest(0, 0, -2, 3));
        assert_ne!(base, digest(0, 1, 2, 3));
        assert_ne!(base, digest(0, 1, -2, 4));
    }

    #[test]
    fn final_memory_regions_have_distinct_boundaries() {
        let digest = |split| {
            let mut hash = blake3::Hasher::new();
            let (ram, save) = b"abc".split_at(split);
            region(&mut hash, ram);
            region(&mut hash, save);
            hash.finalize()
        };
        assert_ne!(digest(1), digest(2));
    }
}
