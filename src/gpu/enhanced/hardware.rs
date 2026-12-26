//! What the frontend's GPUs have in common, whichever API they speak.
use super::pages::{LAYERS, PAGE};
use super::scene::Scene;
use super::{MAX_ROWS, MAX_SOFTWARE_SHIFT, STRIDE};
use retroflux_sdk::{Generation, GraphicsError};

/// A renderer and its device, for as long as the frontend lends them.
pub(crate) trait Drawer {
    /// Changes whenever recording has to start over. Compare with
    /// [`super::Enhanced::renderer`].
    fn id(&self) -> Generation;

    /// Prepare to draw at this scale, or at the largest that the GPU can do.
    /// If that is less than software would draw, leave it to software. Either
    /// way the renderer gets a new identity.
    fn open(&mut self, wanted: u32) -> Result<Option<u32>, GraphicsError>;

    /// Hand the GPU what the current picture needs. Returns false if it has
    /// no memory for that at this scale: [`Self::open`] it again.
    fn submit(&mut self, scene: &mut Scene) -> Result<bool, GraphicsError>;

    /// What the device can do.
    fn limits(&self) -> &Limits;

    /// The driver and what matters here of what it can do.
    #[cfg(test)]
    fn describe(&self) -> String;

    /// Wait for the GPU.
    #[cfg(test)]
    fn finish(&self);

    /// Every scaled pixel, once the GPU is done.
    #[cfg(test)]
    fn surface(&self) -> Vec<u16>;

    /// Let buffers no longer grow.
    #[cfg(test)]
    fn use_up_memory(&mut self);

    /// Pretend that the device can do no more than this.
    #[cfg(test)]
    fn limits_mut(&mut self) -> &mut Limits;
}

/// Open the largest scale that works, or say why none does. An outer error
/// means that the GPU has failed altogether.
pub(super) fn open_largest<T>(
    wanted: u32,
    mut open: impl FnMut(u32) -> Result<Result<T, String>, GraphicsError>,
) -> Result<Option<(u32, T)>, GraphicsError> {
    let mut reason = String::new();
    for shift in (wanted.min(MAX_SOFTWARE_SHIFT)..=wanted).rev() {
        match open(shift)? {
            Ok(scene) => return Ok(Some((shift, scene))),
            Err(e) => reason = e,
        }
    }
    eprintln!("PSX: drawing in software, without the GPU: {reason}");
    Ok(None)
}

/// Largest scale at which a device can show what software draws, if its images
/// have at most this size.
pub(crate) fn largest_software_shift(image_size: u32) -> u32 {
    let fits = |&shift: &u32| STRIDE.max(MAX_ROWS) << shift <= image_size as usize;
    (0..=MAX_SOFTWARE_SHIFT).rev().find(fits).unwrap_or(0)
}

/// What a device can do, as far as that matters here.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// The longest side that an image can have, in pixels.
    pub image_size: u32,
    /// Largest image in bytes. Only tests limit it.
    pub image_bytes: u64,
    pub memory: u64,
}

impl Limits {
    /// Why the device cannot draw at this scale.
    pub(super) fn obstacle(&self, shift: u32) -> Option<&'static str> {
        // The display's surface takes the most.
        let largest = 4 * (STRIDE * MAX_ROWS) as u64;
        if (self.image_size as usize) < 1024.max(STRIDE) << shift
            || self.image_bytes < largest << (2 * shift)
        {
            Some("its images are too small for this resolution")
        } else if self.memory < enough_memory(shift) {
            Some("it has too little memory for this resolution")
        } else {
            None
        }
    }
}

/// Memory that a device should have for a scale, so that the largest pictures
/// leave most of it to others. Where the GPU shares the system's, a driver may
/// promise more than there is, and the system would end the frontend instead
/// of failing an allocation.
fn enough_memory(shift: u32) -> u64 {
    // The surface, as much for what draws read, what is on display and three
    // images, then the textures.
    let scaled = 2 * 2 * 1024 * 512 + 4 * (STRIDE * MAX_ROWS + 3 * 640 * 480);
    let textures = 2 * PAGE * PAGE * LAYERS;
    4 * (((scaled as u64) << (2 * shift)) + textures as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_working_gpu_is_tried_at_a_lower_scale() {
        let mut tried = vec![];
        let opened = open_largest(3, |shift| {
            tried.push(shift);
            Ok(if shift == 2 {
                Ok(())
            } else {
                Err(String::new())
            })
        });
        assert_eq!(opened.unwrap(), Some((2, ())));
        assert_eq!(tried, [3, 2]);
        let mut tries = 0;
        let lost = open_largest::<()>(3, |_| {
            tries += 1;
            Err("lost".into())
        });
        assert!(lost.is_err());
        assert_eq!(tries, 1);
    }

    #[test]
    fn a_device_must_hold_the_surface_at_its_scale() {
        // The least that OpenGL ES 3.0 guarantees, on a handheld with a
        // gigabyte.
        let least = Limits {
            image_size: 2048,
            image_bytes: u64::MAX,
            memory: 1000 << 20,
        };
        assert_eq!(least.obstacle(1), None);
        let obstacle = |limits: Limits, shift, reason| {
            let obstacle = limits.obstacle(shift).unwrap();
            assert!(obstacle.contains(reason), "{obstacle}");
        };
        obstacle(least, 2, "images");
        let large = Limits {
            image_size: 8192,
            ..least
        };
        assert_eq!(large.obstacle(2), None);
        obstacle(large, 3, "memory");
        let plenty = Limits {
            memory: 4 << 30,
            ..large
        };
        assert_eq!(plenty.obstacle(3), None);
        let small = Limits {
            image_bytes: 1 << 26,
            ..plenty
        };
        obstacle(small, 3, "images");
        assert_eq!(small.obstacle(2), None);
    }
}
