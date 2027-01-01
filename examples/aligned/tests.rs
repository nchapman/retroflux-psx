//! Runs a made-up game, which loads, waits for a press, then counts frames.
use std::convert::Infallible;

use super::align::{Presses, Row};
use super::*;
use retroflux_sdk::PixelFormat;

const LOAD: usize = 40;
const LENGTH: usize = 160;

/// A picture of one color, with one corner in another.
fn picture(shade: usize, corner: usize) -> Picture {
    let (width, height) = (64, 48);
    let mut data = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let n = if x < 8 && y < 8 { corner } else { shade };
            data.extend([n as u8, (n * 3) as u8, (n * 7) as u8, 0]);
        }
    }
    Picture::new(&VideoFrame {
        data: &data,
        width,
        height,
        pitch: width as usize * 4,
        format: PixelFormat::Xrgb8888,
    })
}

struct Game {
    load: usize,
    deaf: bool,
    frame: usize,
    started: Option<usize>,
}

impl Game {
    fn new(load: usize) -> Self {
        Self {
            load,
            deaf: false,
            frame: 0,
            started: None,
        }
    }

    fn step(&mut self, pad: Frame) -> Result<Picture, Infallible> {
        let now = self.frame;
        self.frame += 1;
        if now < self.load {
            return Ok(picture(0, 0));
        }
        if pad.0[0] != 0 && !self.deaf {
            self.started.get_or_insert(now);
        }
        let shade = self.started.map_or(200, |at| 20 + (now - at) % 150);
        Ok(picture(shade, shade))
    }
}

/// One press of ten frames, soon after loading.
fn pads() -> Vec<Frame> {
    let mut pads = vec![Frame::default(); LENGTH];
    for pad in &mut pads[LOAD + 20..LOAD + 30] {
        pad.0[0] = 1;
    }
    pads
}

fn play(mut game: Game, input: Input) -> (Score, Vec<Row>) {
    let script = pads();
    let mut exact = Game::new(LOAD);
    let reference: Vec<_> = script.iter().map(|pad| exact.step(*pad).unwrap()).collect();
    let mut rows = Vec::new();
    let score = replay(
        &script,
        &reference,
        input,
        |pad| game.step(pad),
        |row| {
            rows.push(row);
            Ok(())
        },
    )
    .unwrap();
    (score, rows)
}

#[test]
fn an_equal_machine_is_perfect() {
    let (score, _) = play(Game::new(LOAD), Input::Follow);
    assert!(score.perfect(), "{score:?}");
    assert_eq!((score.frames, score.exact), (LENGTH, LENGTH));
}

#[test]
fn presses_wait_for_a_machine_that_loads_longer() {
    let (score, rows) = play(Game::new(LOAD + 16), Input::Follow);
    let first = rows.iter().find(|row| row.buttons != 0).unwrap();
    assert_eq!(first.frame, LOAD + 20 + 16 + 1);
    assert_eq!(rows.iter().filter(|row| row.buttons != 0).count(), 10);
    assert_eq!((score.slip, score.end_slip), (16, -16));
    assert_eq!(score.mean_off, 0);
    assert!(score.reached && !score.perfect());
}

#[test]
fn presses_come_earlier_for_a_machine_that_loads_faster() {
    let (score, _) = play(Game::new(LOAD - 16), Input::Follow);
    assert_eq!(score.end_slip, 16);
    // One odd picture is cheaper than a jump of 16 frames, two are not.
    assert_eq!(score.mean_off, 1);
    assert!(score.reached);
}

#[test]
fn a_run_may_take_over_after_a_frame() {
    assert_eq!(start("recompiler").unwrap(), 0);
    assert_eq!(start("recompiler@1140").unwrap(), 1140);
    assert!(start("recompiler@soon").is_err());
}

#[test]
fn a_game_that_misses_the_press_is_not_like_the_reference() {
    let game = Game {
        deaf: true,
        ..Game::new(LOAD)
    };
    for (game, input) in [(game, Input::Follow), (Game::new(LOAD), Input::Mute)] {
        let (score, _) = play(game, input);
        assert!(!score.reached || score.mean_off * 100 > score.frames);
    }
}

#[test]
fn a_long_press_is_tried_again_and_then_given_up() {
    let mut script = vec![Frame::default(); LENGTH];
    for pad in &mut script[10..60] {
        pad.0[0] = 1;
    }
    let mut presses = Presses::new(&script);
    // The game never gets past frame 20 of the reference.
    let held: Vec<bool> = (0..300)
        .map(|now| presses.hold(now, now.min(20)).0[0] != 0)
        .collect();
    assert_eq!((presses.retried, presses.forced), (3, 1));
    assert!(held[10..50].iter().all(|held| *held));
    assert!(held[50..54].iter().all(|held| !*held));
    assert!(!held[299]);
}

#[test]
fn a_small_difference_shows_in_the_worst_area_only() {
    let script = [Frame::default(); 5];
    let reference = vec![picture(100, 100); 5];
    let step = |_| Ok::<_, Infallible>(picture(100, 0));
    let score = replay(&script, &reference, Input::Follow, step, |_| Ok(())).unwrap();
    assert_eq!((score.mean_off, score.worst_off), (0, 5));
    assert_eq!((score.first_off, score.exact), (Some(1), 0));
}

#[test]
fn arguments_are_checked() {
    let parse = |args: &str| Arguments::parse(args.split_whitespace().map(String::from));
    let args = parse("--disc a --run jit:x=1,y=2 --run nudge:x=2").unwrap();
    assert_eq!(args.runs.len(), 2);
    assert_eq!(options(&args.runs[0].1).unwrap(), [("x", "1"), ("y", "2")]);
    assert!(args.get("--bios").is_err());
    for bad in ["--disc", "--disc a --disc b", "--dsic a", "--run jit"] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}

/// Counts presses, and keeps something that its states may forget.
#[derive(Clone, Default)]
struct Counter {
    presses: u32,
    hidden: u32,
    saves_hidden: bool,
    writes_all: bool,
}

impl rollback::Console for Counter {
    type Output = u32;

    fn step(&mut self, pad: Frame) -> Result<u32, CoreError> {
        self.presses += u32::from(pad.0[0]);
        self.hidden += u32::from(pad.0[0] == 0xff);
        // Only shows after many loads.
        if self.hidden > 100 {
            self.presses += self.hidden;
        }
        Ok(self.presses)
    }

    fn save(&mut self, fill: u8) -> Result<Vec<u8>, CoreError> {
        let hidden = if self.saves_hidden { self.hidden } else { 0 };
        let padding = if self.writes_all { 0 } else { fill };
        let mut bytes = [self.presses, hidden].map(u32::to_le_bytes).concat();
        bytes.push(padding);
        Ok(bytes)
    }

    fn load(&mut self, state: &[u8]) -> Result<(), CoreError> {
        let word = |at: usize| u32::from_le_bytes(state[at..at + 4].try_into().expect("a word"));
        self.presses = word(0);
        if self.saves_hidden {
            self.hidden = word(4);
        }
        Ok(())
    }
}

fn load_often(game: &Counter, frames: usize) -> Result<rollback::Loads, CoreError> {
    let mut script = vec![Frame::default(); frames];
    for pad in script.iter_mut().step_by(7) {
        pad.0[0] = 1;
    }
    rollback::check(&mut game.clone(), &mut game.clone(), &script)
}

#[test]
fn a_complete_state_goes_on_exactly() {
    let game = Counter {
        saves_hidden: true,
        writes_all: true,
        ..Counter::default()
    };
    let result = load_often(&game, 600).unwrap();
    assert_eq!((result.loads, result.bad), (9, 0));
    assert_eq!(result.first, None);
}

#[test]
fn a_state_that_forgets_something_is_noticed() {
    let game = Counter {
        writes_all: true,
        ..Counter::default()
    };
    let result = load_often(&game, 6000).unwrap();
    assert!(result.bad > 0);
    assert!(result.first.unwrap().what.contains("picture or sound"));
}

#[test]
fn bytes_that_a_state_leaves_alone_are_noticed() {
    let game = Counter {
        saves_hidden: true,
        ..Counter::default()
    };
    let first = load_often(&game, 600).unwrap().first.unwrap();
    assert_eq!((first.loaded, first.noticed), (60, 61));
    assert_eq!(first.what, "state: 1 bytes from 8");
}

#[test]
fn a_recording_without_time_for_a_load_proves_nothing() {
    assert!(load_often(&Counter::default(), 67).is_err());
}
