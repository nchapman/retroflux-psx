//! Load a state over and over while a game plays, as netplay and rewinding do.
//!
//! One machine plays the recording and never loads anything. The other keeps
//! going wrong, loads the state of the first and catches up. From there on both
//! have to do exactly the same. Nothing here depends on the console.
use retroflux_recording::Frame;
use retroflux_sdk::CoreError;
use serde::Serialize;

/// Frames from one load to the next.
pub const EVERY: usize = 60;
/// How many of them the second machine plays with other buttons first.
pub const WRONG: usize = 8;

pub trait Console {
    /// What the player sees and hears in a frame.
    type Output: PartialEq;

    fn step(&mut self, pad: Frame) -> Result<Self::Output, CoreError>;
    /// Everything that a load needs. Bytes that are not written stay `fill`.
    fn save(&mut self, fill: u8) -> Result<Vec<u8>, CoreError>;
    fn load(&mut self, state: &[u8]) -> Result<(), CoreError>;
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Loads {
    pub loads: usize,
    /// After how many of them something differed.
    pub bad: usize,
    pub first: Option<Difference>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Difference {
    /// Frames played when the state was saved, and when this was noticed.
    pub loaded: usize,
    pub noticed: usize,
    pub what: String,
}

/// Where two states differ, if they do.
fn compare(steady: &[u8], loaded: &[u8]) -> Option<String> {
    if steady.len() != loaded.len() {
        return Some(format!("size: {} and {}", steady.len(), loaded.len()));
    }
    let mut bytes = steady.iter().zip(loaded);
    let first = bytes.position(|(a, b)| a != b)?;
    let more = bytes.filter(|(a, b)| a != b).count();
    Some(format!("state: {} bytes from {first}", more + 1))
}

pub fn check<C: Console>(
    steady: &mut C,
    loaded: &mut C,
    script: &[Frame],
) -> Result<Loads, CoreError> {
    let mut result = Loads::default();
    for pad in script.iter().take(EVERY) {
        steady.step(*pad)?;
        loaded.step(*pad)?;
    }
    let mut at = EVERY;
    while at + WRONG <= script.len() {
        let state = steady.save(0)?;
        for pad in &script[at..at + WRONG] {
            let mut wrong = *pad;
            wrong.0[0] ^= 0xff;
            loaded.step(wrong)?;
        }
        loaded.load(&state)?;
        result.loads += 1;

        let end = script.len().min(at + EVERY);
        let mut difference = None;
        for (played, pad) in (at + 1..).zip(&script[at..end]) {
            let same = steady.step(*pad)? == loaded.step(*pad)?;
            // States take long to compare. Do so while it catches up, as a
            // difference can go away again, and at the end for what shows later.
            let what = if !same {
                Some("picture or sound".to_owned())
            } else if played <= at + WRONG || played == end {
                compare(&steady.save(0)?, &loaded.save(0xff)?)
            } else {
                None
            };
            if difference.is_none() {
                difference = what.map(|what| Difference {
                    loaded: at,
                    noticed: played,
                    what,
                });
            }
        }
        if let Some(difference) = difference {
            result.bad += 1;
            result.first.get_or_insert(difference);
        }
        at = end;
    }
    if result.loads == 0 {
        return Err("the recording is too short to load a state".into());
    }
    Ok(result)
}
