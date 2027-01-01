// SPDX-License-Identifier: GPL-2.0-or-later
//! Wider pictures, as in Beetle PSX 0e58788 (`gte.c`, `rhi_intf.c` and
//! `libretro.c`, `widescreen_resolve`).
//!
//! The console draws as many pixels as ever. Vertices are projected closer to
//! the middle, and the frontend shows the picture wider by as much, so there is
//! more to see at the sides. Whatever a game draws without projecting it gets
//! stretched, unless the game has a patch that sees to it.

use crate::gte::UNSQUEEZED;
use retroflux_sdk::CoreOption;

const SHAPE: &str = "retroflux_psx_widescreen";
const ANY_GAME: &str = "retroflux_psx_widescreen_any_game";

pub(crate) const OPTIONS: [CoreOption; 2] = [
    CoreOption::new(
        SHAPE,
        "Widescreen in supported games (reload required)",
        "disabled",
        &["disabled", "16:9", "16:10", "21:9", "32:9"],
    )
    .labels(&["Disabled", "16:9", "16:10", "21:9", "32:9"])
    .startup_only(),
    CoreOption::new(
        ANY_GAME,
        "Widescreen in all other games too (stretches 2D, can have glitches, reload required)",
        "disabled",
        &["disabled", "enabled"],
    )
    .labels(&["Disabled", "Enabled"])
    .startup_only(),
];

/// What a player chose.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Widescreen {
    /// Width over height of the whole picture.
    pub aspect: f32,
    /// 4:3 over that, in 65536ths.
    pub squeeze: u32,
    /// Also where no patch looks after what is not projected.
    pub any_game: bool,
}

impl Widescreen {
    pub fn chosen(options: &[(&str, &str)]) -> Option<Self> {
        let (_, shape) = options.iter().find(|(key, _)| *key == SHAPE)?;
        let (aspect, squeeze) = match *shape {
            "16:10" => (16. / 10., 54613),
            "16:9" => (16. / 9., 49152),
            // As such screens really are.
            "21:9" => (64. / 27., 36864),
            "32:9" => (32. / 9., 24576),
            _ => return None,
        };
        Some(Self {
            aspect,
            squeeze,
            any_game: options.contains(&(ANY_GAME, "enabled")),
        })
    }
}

/// When to project vertices closer to the middle, and how close.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum Squeeze {
    #[default]
    Never,
    Always(u32),
    /// While this word is not zero. A patch has it in its memory.
    While(u32, u32),
}

impl Squeeze {
    #[inline(always)]
    pub fn now(self, read: impl FnOnce(u32) -> u32) -> u32 {
        match self {
            Self::Always(squeeze) => squeeze,
            Self::While(word, squeeze) if read(word) != 0 => squeeze,
            _ => UNSQUEEZED,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_shape_is_squeezed_by_as_much_as_it_is_wider() {
        assert_eq!(Widescreen::chosen(&[]), None);
        assert_eq!(Widescreen::chosen(&[(SHAPE, OPTIONS[0].default)]), None);
        for shape in &OPTIONS[0].values[1..] {
            let wide = Widescreen::chosen(&[(SHAPE, shape)]).unwrap();
            let shown = wide.aspect * wide.squeeze as f32 / UNSQUEEZED as f32;
            assert!((shown - 4. / 3.).abs() < 1e-4, "{shape}");
            assert!(!wide.any_game);
        }
    }
}
