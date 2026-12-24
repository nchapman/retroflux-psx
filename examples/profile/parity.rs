//! Checks that enhancements change the picture and nothing else.
use std::cell::{Cell, RefCell};

use native_retroflux_psx::Core;
use retroflux_core::{
    AudioSink, AvInfo, AvSink, Host, Session, StereoSample, VideoFrame, VideoSink,
};
use retroflux_recording::Frame;
use retroflux_sdk::{CoreError, NativeSession, Step};
use serde_json::{Value, json};

// RAM and saves are compared every frame. Whole save states would dominate
// the replay.
const STATE_INTERVAL: usize = 600;

#[derive(Default)]
struct Output {
    pixels: RefCell<Vec<u8>>,
    size: Cell<[usize; 2]>,
    audio: RefCell<Vec<StereoSample>>,
}

impl VideoSink for &Output {
    fn submit_frame(&mut self, frame: VideoFrame<'_>) {
        let row = frame.width as usize * 4;
        let mut pixels = self.pixels.borrow_mut();
        pixels.clear();
        for line in frame.data.chunks(frame.pitch) {
            pixels.extend_from_slice(&line[..row]);
        }
        self.size.set([frame.width as usize, frame.height as usize]);
    }
}

impl AudioSink for &Output {
    fn write_samples(&mut self, samples: &[StereoSample]) -> usize {
        self.audio.borrow_mut().extend_from_slice(samples);
        samples.len()
    }
}

impl AvSink for &Output {
    fn configure(&mut self, info: AvInfo) -> bool {
        info.is_valid()
    }
}

struct Machine {
    session: NativeSession<Core>,
    output: Output,
}

impl Machine {
    fn step(&mut self, mut input: Frame) -> Result<(), CoreError> {
        self.output.audio.get_mut().clear();
        let output = &self.output;
        let step = self.session.step(&mut Host {
            input: &mut input,
            video: &mut &*output,
            audio: &mut &*output,
            av: &mut &*output,
        })?;
        match step {
            Step::Continue => Ok(()),
            _ => Err("unexpected shutdown".into()),
        }
    }

    /// Whether both have the same RAM and host-owned saves.
    fn remembers(&self, other: &Self) -> bool {
        let (a, b) = (&self.session, &other.session);
        a.system_ram() == b.system_ram() && a.battery() == b.battery() && a.rtc() == b.rtc()
    }

    fn state(&self) -> Result<Vec<u8>, CoreError> {
        let mut bytes = vec![0; self.session.state_bytes()];
        self.session.serialize(&mut bytes)?;
        Ok(bytes)
    }
}

/// Binary PPM of the last frame presented by the end of a replay.
pub(super) fn picture(
    session: NativeSession<Core>,
    script: &[Frame],
) -> Result<Vec<u8>, CoreError> {
    let mut machine = Machine {
        session,
        output: Output::default(),
    };
    for pad in script {
        machine.step(*pad)?;
    }
    let [width, height] = machine.output.size.get();
    let mut image = format!("P6 {width} {height} 255\n").into_bytes();
    for [b, g, r, _] in machine.output.pixels.get_mut().as_chunks().0 {
        image.extend([r, g, b]);
    }
    Ok(image)
}

/// Pixels of the stock picture that are not the first subpixel of the
/// enhanced one, or every pixel if the shapes are unrelated.
fn differing(stock: &Output, enhanced: &Output) -> usize {
    let [w, h] = stock.size.get();
    let [width, height] = enhanced.size.get();
    let scale = width / w.max(1);
    if [w * scale, h * scale] != [width, height] {
        return w * h;
    }
    let stock = stock.pixels.borrow();
    let enhanced = enhanced.pixels.borrow();
    let (stock, enhanced) = (stock.as_chunks::<4>().0, enhanced.as_chunks::<4>().0);
    (0..h)
        .map(|y| {
            let row = &enhanced[y * scale * width..][..width];
            let native = &stock[y * w..][..w];
            native
                .iter()
                .zip(row.iter().step_by(scale))
                .filter(|(a, b)| a != b)
                .count()
        })
        .sum()
}

/// Replay a stock (or otherwise simpler) and an enhanced machine side by side.
/// Pictures of equal size are compared in full. Any difference in audio, RAM,
/// saves or save states is an error. Picture differences are counted, since
/// geometry correction is meant to move pixels.
pub(super) fn compare(
    stock: NativeSession<Core>,
    enhanced: NativeSession<Core>,
    script: &[Frame],
) -> Result<Value, CoreError> {
    let [mut a, mut b] = [stock, enhanced].map(|session| Machine {
        session,
        output: Output::default(),
    });
    let (mut frames, mut pixels, mut first, mut worst) = (0, 0, None, (0, 0));
    for (i, pad) in script.iter().enumerate() {
        a.step(*pad)?;
        b.step(*pad)?;
        if a.output.audio != b.output.audio {
            return Err(format!("audio differs at frame {}", i + 1).into());
        }
        if !a.remembers(&b) {
            return Err(format!("RAM or saves differ at frame {}", i + 1).into());
        }
        if ((i + 1) % STATE_INTERVAL == 0 || i + 1 == script.len()) && a.state()? != b.state()? {
            return Err(format!("console state differs at frame {}", i + 1).into());
        }
        let count = differing(&a.output, &b.output);
        if count != 0 {
            frames += 1;
            pixels += count;
            first.get_or_insert(i + 1);
            worst = worst.max((count, i + 1));
        }
    }
    Ok(json!({
        "frames": script.len(),
        "picture": {"frames": frames, "pixels": pixels, "first": first, "worst": worst},
    }))
}
