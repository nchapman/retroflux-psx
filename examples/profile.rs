//! Firmware-backed native capture. Implements the Retroflux Lab profile
//! protocol used by retroflux-snes 4a19639, including the sampler handshake.
use native_retroflux_psx::Core;
use retroflux_libretro::{HardwareApi, OffscreenVideo};
use retroflux_recording::Frame;
use retroflux_sdk::host::{AudioSink, AvSink, Host, VideoSink};
use retroflux_sdk::{AvInfo, CoreError, Emulator, Load, NativeSession, Step};
use retroflux_test_host::profile as worker;
use retroflux_test_host::{AudioCount, LatestAv, VideoCount};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{self, BufRead, Write},
    ops::Range,
    time::Instant,
};

#[path = "profile/digest.rs"]
mod digest;
#[path = "profile/parity.rs"]
mod parity;
#[path = "profile/workload.rs"]
mod workload;
use workload::selection;

struct Options {
    mode: String,
    first: usize,
    frames: Option<usize>,
    repeat: usize,
    core: Vec<(String, String)>,
    // Baseline of a parity run; stock unless given.
    against: Vec<(String, String)>,
}

impl Options {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, CoreError> {
        let mut flags = BTreeMap::new();
        while let Some(key) = args.next() {
            let value = args.next().ok_or("missing argument")?;
            if flags.insert(key, value).is_some() {
                return Err("duplicate flag".into());
            }
        }
        let mode = flags
            .remove("--mode")
            .ok_or("use mise run profile to select a capture mode")?;
        match mode.as_str() {
            "sample" | "time" | "parity" | "picture" => (),
            "instrument" | "summary" if cfg!(feature = "profile") => (),
            _ => return Err("unsupported capture mode for this build".into()),
        }
        let mut core_options = |flag: &str| {
            let list = flags.remove(flag).unwrap_or_default();
            list.split(',')
                .filter(|pair| !pair.is_empty())
                .map(|pair| {
                    let (key, value) = pair.split_once('=').ok_or("expected key=value")?;
                    Ok((key.to_owned(), value.to_owned()))
                })
                .collect::<Result<Vec<_>, CoreError>>()
        };
        let core = core_options("--options")?;
        let against = core_options("--against")?;
        let mut number = |key: &str| -> Result<Option<usize>, CoreError> {
            let n = flags.remove(key).map(|s| s.parse::<usize>()).transpose()?;
            if n == Some(0) {
                return Err("counts start at one".into());
            }
            Ok(n)
        };
        let first = number("--first")?.unwrap_or(1);
        let frames = number("--frames")?;
        let repeat = worker::repeats(number("--repeat")?.unwrap_or(1))?;
        if !flags.is_empty() || (repeat > 1 && mode != "sample") {
            return Err("invalid profile options".into());
        }
        Ok(Self {
            mode,
            first,
            frames,
            repeat,
            core,
            against,
        })
    }

    fn window(&self, total: usize) -> Result<Range<usize>, CoreError> {
        worker::window(self.first, self.frames, total)
    }
}

/// Lends sessions that ask for one a GPU, like a frontend: a Vulkan device, or
/// an OpenGL ES context if PSX_GPU is `gles`. It copies
/// their pictures back to memory for the sink.
type Screen<S> = OffscreenVideo<S>;

fn screen<S>(sink: S) -> Screen<S> {
    let api = match std::env::var("PSX_GPU").as_deref() {
        #[cfg(target_os = "linux")]
        Ok("gles") => HardwareApi::OffscreenGles,
        Err(_) | Ok("vulkan") => HardwareApi::Vulkan,
        // Measuring another one instead would mislead.
        Ok(other) => panic!("cannot use {other} here"),
    };
    OffscreenVideo::with_api(sink, api)
}

/// Passes on what a session tells its host, and remembers the last message.
struct Listener<'a> {
    av: &'a mut dyn AvSink,
    heard: Option<String>,
}

impl AvSink for Listener<'_> {
    fn configure(&mut self, info: AvInfo) -> bool {
        self.av.configure(info)
    }
    fn message(&mut self, text: &str, _: u32) -> bool {
        self.heard = Some(text.to_owned());
        true
    }
}

/// Run one frame. A session must get the renderer and scale that it asks for:
/// never report on anything else as if it were that.
fn step(
    session: &mut NativeSession<Core>,
    video: &mut Screen<impl VideoSink>,
    audio: &mut dyn AudioSink,
    av: &mut dyn AvSink,
    mut input: Frame,
) -> Result<(), CoreError> {
    // It no longer asks once a step has gone without.
    let asked = session.wants_hardware();
    let mut av = Listener { av, heard: None };
    let step = session.step(&mut Host {
        input: &mut input,
        video,
        audio,
        av: &mut av,
    })?;
    require_choices(asked, video.backend().is_some(), av.heard.as_deref())?;
    match step {
        Step::Continue => Ok(()),
        _ => Err("unexpected shutdown".into()),
    }
}

/// The core tells the player if it cannot draw as they chose.
fn require_choices(asked: bool, opened: bool, heard: Option<&str>) -> Result<(), CoreError> {
    match heard {
        Some(message) => Err(message.into()),
        None if asked && !opened => Err("the hardware renderer needs a GPU".into()),
        None => Ok(()),
    }
}

/// A session and its screen, which keeps the GPU.
struct Player {
    session: NativeSession<Core>,
    video: Screen<VideoCount>,
}

struct ReplayWindow<'a> {
    load: Load<'a>,
    script: &'a [Frame],
    range: Range<usize>,
}

impl ReplayWindow<'_> {
    fn open(&self) -> Result<Player, CoreError> {
        let mut player = Player {
            session: NativeSession::load(self.load)?,
            video: screen(VideoCount::default()),
        };
        for pad in &self.script[..self.range.start] {
            issue(&mut player, *pad, false)?;
        }
        Ok(player)
    }

    fn measure(&self, mode: &str) -> Result<Value, CoreError> {
        let mut player = self.open()?;
        let pads = &self.script[self.range.clone()];
        if mode == "time" {
            let ns: Vec<u64> = pads
                .iter()
                .map(|pad| issue(&mut player, *pad, true))
                .collect::<Result<_, _>>()?;
            return Ok(json!({"ns":ns}));
        }
        #[cfg(feature = "profile")]
        {
            use native_retroflux_psx::profile;
            let mut series = BTreeMap::<String, Vec<u64>>::new();
            profile::take(); // discard power-on and pre-roll
            for pad in pads {
                issue(&mut player, *pad, false)?;
                let counts = if mode == "summary" {
                    profile::take().map(|(key, n)| (key.to_owned(), n)).into()
                } else {
                    profile::take_detailed()
                };
                if counts.len() * pads.len() > 8 * 1024 * 1024 {
                    return Err("reduce the profile window".into());
                }
                for (key, n) in counts {
                    series.entry(key).or_default().push(n);
                }
            }
            // Keep idle work counters but omit opcode buckets absent from the entire window.
            series
                .retain(|key, counts| !key.contains(".opcode.") || counts.iter().any(|&n| n != 0));
            Ok(json!({"counters":series}))
        }
        #[cfg(not(feature = "profile"))]
        Err("counters require the profile feature".into())
    }

    fn sample(&self, repeat: usize, input: impl BufRead) -> Result<(), CoreError> {
        let mut player = self.open()?;
        worker::sample(input, io::stdout().lock(), repeat, self.range.end, |pass| {
            if pass != 0 {
                player = self.open()?;
            }
            profile_window(&mut player, &self.script[self.range.clone()])
        })
    }
}

/// With a GPU, the time includes waiting for it and copying the picture back.
/// A frontend does neither, but this way no work goes missing.
fn issue(player: &mut Player, pad: Frame, timed: bool) -> Result<u64, CoreError> {
    let mut sinks = (AudioCount::default(), LatestAv::default());
    let (audio, av) = std::hint::black_box((&mut sinks.0, &mut sinks.1));
    let start = timed.then(Instant::now);
    step(&mut player.session, &mut player.video, audio, av, pad)?;
    let elapsed = start.map_or(0, |t| t.elapsed().as_nanos());
    Ok(elapsed.try_into()?)
}

// The sampler discards all stacks outside this symbol, including fresh pre-roll.
#[inline(never)]
fn profile_window(player: &mut Player, pads: &[Frame]) -> Result<(), CoreError> {
    for pad in pads {
        issue(player, *pad, false)?;
    }
    Ok(())
}

/// Results only agree between revisions and enhancements with exact timing, so
/// interpret unless told otherwise. Older revisions have no such option.
fn with_cpu(chosen: &[(String, String)]) -> Vec<(&str, &str)> {
    const CPU: &str = "retroflux_psx_cpu";
    let mut options: Vec<_> = chosen
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let known = Core::OPTIONS.iter().any(|option| option.key == CPU);
    if known && options.iter().all(|(key, _)| *key != CPU) {
        options.push((CPU, "interpreter"));
    }
    options
}

fn main() -> Result<(), CoreError> {
    let options = Options::parse(std::env::args().skip(1))?;
    let mut input = io::stdin().lock();
    let cases = selection(&mut input, &options)?;
    let [core, against] = [&options.core, &options.against].map(|list| with_cpu(list));
    for case in cases {
        let workload::Boot { disc, bios, script } = workload::load(&case)?;
        let firmware = [(workload::BIOS, bios.as_slice())];
        let load = Load::path(&disc).firmware(&firmware).options(&core);
        let window = ReplayWindow {
            load,
            script: &script,
            range: options.window(script.len())?,
        };
        if options.mode == "sample" {
            return window.sample(options.repeat, input);
        }
        if options.mode == "picture" {
            let image = parity::picture(NativeSession::load(load)?, &script[..window.range.end])?;
            io::stdout().write_all(&image)?;
            return Ok(());
        }
        if options.mode == "parity" {
            let script = &script[..window.range.end];
            let row = parity::compare(
                NativeSession::load(load.options(&against))?,
                NativeSession::load(load)?,
                script,
            )?;
            println!("{row}");
            continue;
        }
        let mut row = window.measure(&options.mode)?;
        row["name"] = format!("{}/{}", case.suite, case.id).into();
        row["first"] = options.first.into();
        row["digest"] = digest::replay_digest(NativeSession::load(load)?, &script)?.into();
        row["content_id"] = case.content_id.into();
        row["recording_checksum"] = case.recording_checksum.into();
        println!("{row}");
    }
    Ok(())
}

#[cfg(test)]
#[path = "profile/tests.rs"]
mod tests;
