//! Replays a recording with the exact CPU, then with others, each press on the
//! frame where the game is ready for it. Prints a line of JSON for each run.
//! `tools/drift.py` runs this; see docs/quality.md.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use native_retroflux_psx::Core;
use retroflux_recording::{Frame, Replay};
use retroflux_sdk::host::{AvSink, VideoFrame, VideoSink};
use retroflux_sdk::{AvInfo, CoreError, Load, NativeSession, PathContent, Step};
use retroflux_test_host::{AudioCount, TestHost};
use serde_json::json;

#[path = "aligned/align.rs"]
mod align;
use align::{Input, Picture, Score, replay};

const BIOS: &str = "scph5501.bin";

struct Arguments {
    flags: BTreeMap<String, String>,
    /// Name and options of each run.
    runs: Vec<(String, String)>,
}

impl Arguments {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, CoreError> {
        const FLAGS: [&str; 7] = [
            "--disc",
            "--bios",
            "--recording",
            "--content-id",
            "--checksum",
            "--reference",
            "--log",
        ];
        let (mut flags, mut runs) = (BTreeMap::new(), Vec::new());
        while let Some(flag) = args.next() {
            let value = args.next().ok_or("missing argument")?;
            if flag == "--run" {
                let (name, options) = value.split_once(':').ok_or("expected NAME:OPTIONS")?;
                runs.push((name.to_owned(), options.to_owned()));
            } else if !FLAGS.contains(&flag.as_str()) || flags.insert(flag, value).is_some() {
                return Err("unknown or repeated flag".into());
            }
        }
        Ok(Self { flags, runs })
    }

    fn get(&self, flag: &str) -> Result<&str, CoreError> {
        let value = self.flags.get(flag).map(String::as_str);
        value.ok_or_else(|| format!("missing {flag}").into())
    }
}

fn options(list: &str) -> Result<Vec<(&str, &str)>, CoreError> {
    list.split(',')
        .map(|pair| {
            pair.split_once('=')
                .ok_or_else(|| "expected key=value".into())
        })
        .collect()
}

/// The last picture. A frame without a new one shows it again.
#[derive(Default)]
struct Screen(Picture);

impl VideoSink for Screen {
    fn submit_frame(&mut self, frame: VideoFrame<'_>) {
        self.0 = Picture::new(&frame);
    }
}

/// The core tells the player if it cannot run as they chose. Then stop: never
/// report on anything else as if it were that.
#[derive(Default)]
struct Notices(Option<String>);

impl AvSink for Notices {
    fn configure(&mut self, _: AvInfo) -> bool {
        true
    }
    fn message(&mut self, text: &str, _: u32) -> bool {
        self.0 = Some(text.to_owned());
        true
    }
}

struct Machine(TestHost<Core, Screen, AudioCount, Notices>);

impl Machine {
    fn boot(load: Load<'_>, choices: &str) -> Result<Self, CoreError> {
        let session = NativeSession::load(load.options(&options(choices)?))?;
        Ok(Self(TestHost::from_session(
            session,
            Screen::default(),
            AudioCount::default(),
            Notices::default(),
        )))
    }

    fn step(&mut self, mut pad: Frame) -> Result<Picture, CoreError> {
        let (session, mut host) = self.0.parts_with_input(&mut pad);
        if session.step(&mut host)? != Step::Continue {
            return Err("unexpected shutdown".into());
        }
        if let Some(notice) = self.0.av.0.take() {
            return Err(notice.into());
        }
        Ok(self.0.video.0.clone())
    }
}

/// The pads of a recording that is the pinned one, made with the pinned disc.
fn script(args: &Arguments, disc: &Path) -> Result<Vec<Frame>, CoreError> {
    let mut replay = Replay::open(Path::new(args.get("--recording")?))?;
    let file = File::open(disc)?;
    let mut image = PathContent {
        size: file.metadata()?.len(),
        file,
        source: disc.to_owned(),
    };
    let id = image.content_id()?;
    replay.check_content(id)?;
    let hex = |digest| blake3::Hash::from_bytes(digest).to_string();
    if hex(id) != args.get("--content-id")? || hex(replay.checksum()) != args.get("--checksum")? {
        return Err("the disc or recording is not the pinned one".into());
    }
    (0..replay.frames())
        .map(|_| Ok(Frame(replay.read_frame()?)))
        .collect()
}

fn main() -> Result<(), CoreError> {
    let args = Arguments::parse(std::env::args().skip(1))?;
    let disc = PathBuf::from(args.get("--disc")?).canonicalize()?;
    let bios = std::fs::read(args.get("--bios")?)?;
    let firmware = [(BIOS, bios.as_slice())];
    let load = Load::path(&disc).firmware(&firmware);
    let script = script(&args, &disc)?;

    let exact = args.get("--reference")?;
    let mut machine = Machine::boot(load, exact)?;
    let reference = script
        .iter()
        .map(|pad| machine.step(*pad))
        .collect::<Result<Vec<_>, _>>()?;
    drop(machine);

    let run = |name: &str, choices: &str, input| -> Result<Score, CoreError> {
        let mut machine = Machine::boot(load, choices)?;
        let mut log = match args.flags.get("--log") {
            Some(directory) => {
                let path = Path::new(directory).join(format!("{name}.jsonl"));
                Some(BufWriter::new(File::create(path)?))
            }
            None => None,
        };
        let score = replay(
            &script,
            &reference,
            input,
            |pad| machine.step(pad),
            |row| {
                if let Some(log) = &mut log {
                    writeln!(log, "{}", json!(row))?;
                }
                Ok(())
            },
        )?;
        if let Some(mut log) = log {
            log.flush()?;
        }
        println!("{}", json!({"run": name, "score": score}));
        Ok(score)
    };
    if !run("self", exact, Input::Follow)?.perfect() {
        return Err("the reference does not match itself".into());
    }
    for (name, choices) in &args.runs {
        run(name, choices, Input::Follow)?;
    }
    run("mute", exact, Input::Mute)?;
    Ok(())
}

#[cfg(test)]
#[path = "aligned/tests.rs"]
mod tests;
