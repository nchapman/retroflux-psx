//! Checks that enhancements change the picture and nothing else.
use crate::{Screen, screen, step};
use native_retroflux_psx::Core;
use retroflux_recording::Frame;
use retroflux_sdk::host::{AudioSink, VideoFrame, VideoSink};
use retroflux_sdk::{CoreError, NativeSession, StereoSample};
use retroflux_test_host::LatestAv;
use serde_json::{Value, json};

// RAM and saves are compared every frame. Whole save states would dominate
// the replay.
const STATE_INTERVAL: usize = 600;

/// The last picture as XRGB8888.
#[derive(Default)]
struct Image {
    pixels: Vec<u8>,
    size: [usize; 2],
}

impl VideoSink for Image {
    fn submit_frame(&mut self, frame: VideoFrame<'_>) {
        let row = frame.width as usize * 4;
        self.pixels.clear();
        for line in frame.data.chunks(frame.pitch) {
            self.pixels.extend_from_slice(&line[..row]);
        }
        // X can be anything.
        for pixel in self.pixels.as_chunks_mut::<4>().0 {
            pixel[3] = 0;
        }
        self.size = [frame.width as usize, frame.height as usize];
    }
}

#[derive(Default, PartialEq)]
struct Audio(Vec<StereoSample>);

impl AudioSink for Audio {
    fn write_samples(&mut self, samples: &[StereoSample]) -> usize {
        self.0.extend_from_slice(samples);
        samples.len()
    }
}

struct Machine {
    session: NativeSession<Core>,
    video: Screen<Image>,
    audio: Audio,
    av: LatestAv,
}

impl Machine {
    fn new(session: NativeSession<Core>) -> Self {
        Self {
            session,
            video: screen(Image::default()),
            audio: Audio::default(),
            av: LatestAv::default(),
        }
    }

    fn step(&mut self, input: Frame) -> Result<(), CoreError> {
        self.audio.0.clear();
        let Self {
            session,
            video,
            audio,
            av,
        } = self;
        step(session, video, audio, av, input)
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
    let mut machine = Machine::new(session);
    for pad in script {
        machine.step(*pad)?;
    }
    let Image { pixels, size } = machine.video.into_inner();
    let [width, height] = size;
    let mut image = format!("P6 {width} {height} 255\n").into_bytes();
    for [b, g, r, _] in pixels.as_chunks().0 {
        image.extend([r, g, b]);
    }
    Ok(image)
}

/// Pixels of the stock picture that are not the first subpixel of the
/// enhanced one, or every pixel if the shapes are unrelated. Then, how many of
/// them are off by more than the console's smallest step in a color.
fn differing(stock: &Image, enhanced: &Image) -> [usize; 2] {
    let [w, h] = stock.size;
    let [width, height] = enhanced.size;
    let scale = width / w.max(1);
    if [w * scale, h * scale] != [width, height] {
        return [w * h; 2];
    }
    let (stock, enhanced) = (
        stock.pixels.as_chunks::<4>().0,
        enhanced.pixels.as_chunks::<4>().0,
    );
    let mut counts = [0; 2];
    for y in 0..h {
        let row = &enhanced[y * scale * width..][..width];
        let native = &stock[y * w..][..w];
        for (a, b) in native.iter().zip(row.iter().step_by(scale)) {
            let off = a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max();
            counts[0] += usize::from(off > Some(0));
            // Five bits of color become eight, so a step is 8 or 9.
            counts[1] += usize::from(off > Some(9));
        }
    }
    counts
}

/// The baseline must be independent of the GPU renderer, which is the default.
pub(super) fn require_software(baseline_wants_gpu: bool) -> Result<(), CoreError> {
    if baseline_wants_gpu {
        return Err("the baseline would use the GPU: add retroflux_psx_renderer=software".into());
    }
    Ok(())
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
    require_software(stock.wants_hardware())?;
    let [mut a, mut b] = [stock, enhanced].map(Machine::new);
    let (mut frames, mut pixels, mut far, mut first, mut worst) = (0, 0, 0, None, (0, 0));
    for (i, pad) in script.iter().enumerate() {
        a.step(*pad)?;
        b.step(*pad)?;
        if a.audio != b.audio {
            return Err(format!("audio differs at frame {}", i + 1).into());
        }
        if !a.remembers(&b) {
            return Err(format!("RAM or saves differ at frame {}", i + 1).into());
        }
        if ((i + 1) % STATE_INTERVAL == 0 || i + 1 == script.len()) && a.state()? != b.state()? {
            return Err(format!("console state differs at frame {}", i + 1).into());
        }
        let [count, more] = differing(a.video.inner(), b.video.inner());
        if count != 0 {
            frames += 1;
            pixels += count;
            far += more;
            first.get_or_insert(i + 1);
            worst = worst.max((more, i + 1));
        }
    }
    Ok(json!({
        "frames": script.len(),
        "picture": {"frames": frames, "pixels": pixels, "far": far, "first": first, "worst": worst},
    }))
}
