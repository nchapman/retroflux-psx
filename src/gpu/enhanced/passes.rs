//! What gles.rs and vulkan.rs have to do alike to draw what scene.rs records.
use super::scene::{Draw, Merge, Texels};

const SCENE_KINDS: [Kind; 5] = [
    Kind::Opaque,
    Kind::OpaquePart,
    Kind::Mixed,
    Kind::Blended,
    Kind::Careful,
];

/// Variants of the fragment shader in scene.glsl.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Opaque,
    OpaquePart,
    Mixed,
    Blended,
    Careful,
    Kept,
    Surface,
    Video,
}

/// How the GPU merges a draw with what is below.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Blend {
    Off,
    /// Keep pixels whose mask is set.
    Checked,
    /// Alpha is the weight of what is below.
    Weighted,
    Add,
    Subtract,
    /// Only replace masks.
    Mask,
}

/// The draws of a batch in order, with each pass over their vertices.
///
/// GPUs may round pixels to the surface's few bits only once a batch is done.
/// Until then the weight that averages leave in alpha is no mask, so if later
/// draws check that, write it anew.
pub(super) fn steps(draws: &[Draw]) -> impl Iterator<Item = (&Draw, Variant, Blend)> {
    let checks = |draw: &Draw| matches!(draw.merge, Merge::Checked | Merge::KeptChecked);
    let checked = draws.iter().rposition(checks).unwrap_or(0);
    draws.iter().enumerate().flat_map(move |(i, draw)| {
        let passes = passes(draw.merge);
        let weighted = passes.iter().any(|&(_, blend)| blend == Blend::Weighted);
        let mask = (weighted && i < checked).then(|| {
            let variant = Variant::of(draw, Kind::Opaque);
            let dither = false;
            (draw, Variant { dither, ..variant }, Blend::Mask)
        });
        let passes = passes.iter();
        let passes = passes.map(move |&(kind, blend)| (draw, Variant::of(draw, kind), blend));
        passes.chain(mask)
    })
}

/// Passes over a draw's vertices.
fn passes(merge: Merge) -> &'static [(Kind, Blend)] {
    match merge {
        Merge::Opaque => &[(Kind::Opaque, Blend::Off)],
        Merge::Checked => &[(Kind::Opaque, Blend::Checked)],
        Merge::Mixed => &[(Kind::Mixed, Blend::Weighted)],
        Merge::Careful => &[(Kind::Careful, Blend::Off)],
        Merge::Kept => &[(Kind::Kept, Blend::Off)],
        Merge::KeptChecked => &[(Kind::Kept, Blend::Checked)],
        Merge::Blended(0) => &[(Kind::Blended, Blend::Weighted)],
        Merge::Blended(2) => &[(Kind::Blended, Blend::Subtract)],
        Merge::Blended(_) => &[(Kind::Blended, Blend::Add)],
        Merge::Split(0) => &[
            (Kind::OpaquePart, Blend::Off),
            (Kind::Blended, Blend::Weighted),
        ],
        Merge::Split(2) => &[
            (Kind::OpaquePart, Blend::Off),
            (Kind::Blended, Blend::Subtract),
        ],
        Merge::Split(_) => &[(Kind::OpaquePart, Blend::Off), (Kind::Blended, Blend::Add)],
    }
}

/// What to build a program for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Variant {
    pub kind: Kind,
    pub dither: bool,
    /// Whether all texels are to be drawn.
    pub solid: bool,
    /// Whether it leaves out some rows.
    pub skip: bool,
}

impl Variant {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            dither: false,
            solid: false,
            skip: false,
        }
    }

    fn of(draw: &Draw, kind: Kind) -> Self {
        Self {
            kind,
            dither: draw.dither,
            // Copies have no such texels.
            solid: draw.texels != Texels::Visible && kind != Kind::Kept,
            skip: draw.skip.is_some(),
        }
    }

    /// All that games are likely to need, to build before they start: that
    /// takes long enough to notice in the middle of one. Few games leave out
    /// rows, so those variants wait for the first.
    pub fn common() -> impl Iterator<Item = Self> {
        let scene = SCENE_KINDS.into_iter().flat_map(|kind| {
            let switches = [(false, false), (true, false), (false, true), (true, true)];
            switches.map(|(dither, solid)| Self {
                dither,
                solid,
                ..Self::new(kind)
            })
        });
        // The two passes of a split leave texels to each other.
        let scene = scene.filter(|v| !(v.solid && v.kind == Kind::OpaquePart));
        let images = [Kind::Kept, Kind::Surface, Kind::Video];
        scene.chain(images.map(Self::new))
    }

    /// What scene.glsl needs to have defined, in the order of build.rs.
    pub fn definitions(self) -> impl Iterator<Item = &'static str> {
        let kind: &[_] = match self.kind {
            Kind::Opaque => &[],
            Kind::OpaquePart => &["OPAQUE_PART"],
            Kind::Mixed => &["MIXED"],
            Kind::Blended => &["BLENDED"],
            Kind::Careful => &["CAREFUL"],
            Kind::Kept => &["IMAGE"],
            Kind::Surface => &["IMAGE", "SURFACE"],
            Kind::Video => &["IMAGE", "VIDEO"],
        };
        let switches = [
            (self.dither, "DITHER"),
            (self.solid, "SOLID"),
            (self.skip, "SKIP"),
        ];
        let switches = switches
            .into_iter()
            .filter_map(|(on, name)| on.then_some(name));
        kind.iter().copied().chain(switches)
    }
}

/// Dither offsets of the console, from 0, as scene.glsl samples them.
pub(super) fn dither() -> [u8; 16] {
    let offsets = crate::gpu::draw::DITHER.as_flattened();
    std::array::from_fn(|i| (offsets[i] + 4) as u8)
}

/// Texture coordinates of the dither pattern for each scaled pixel.
pub(super) fn dither_scale(shift: u32) -> f32 {
    0.25 / (1 << shift) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn averages_leave_masks_only_for_draws_that_check_them() {
        let blends = |merges: &[Merge]| -> Vec<_> {
            let draws: Vec<_> = merges.iter().copied().map(Draw::merging).collect();
            steps(&draws).map(|(_, _, blend)| blend).collect()
        };
        use Blend::{Add, Checked, Mask, Off, Weighted};
        let average = Merge::Blended(0);
        assert_eq!(blends(&[average, Merge::Opaque]), [Weighted, Off]);
        assert_eq!(blends(&[Merge::Checked, average]), [Checked, Weighted]);
        assert_eq!(
            blends(&[
                Merge::Split(0),
                Merge::Blended(1),
                Merge::Mixed,
                Merge::KeptChecked
            ]),
            [Off, Weighted, Mask, Add, Weighted, Mask, Checked]
        );
    }
}
