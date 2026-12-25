//! The gray pixels of a frame, on boards with the memory for a second plane.

use super::Framebuffer;

/// A second frame whose black pixels are the first one's gray pixels.
///
/// Empty on the ESP32-C3 boards, which have no room for one, and in a `one-bit`
/// build. [`crate::gray`] is then never linked.
pub(super) struct GrayLayer {
    #[cfg(not(any(target_arch = "riscv32", feature = "one-bit")))]
    plane: Option<&'static mut Framebuffer>,
    /// Something gray was drawn since the last clear. While false the plane
    /// may hold anything.
    #[cfg(not(any(target_arch = "riscv32", feature = "one-bit")))]
    used: bool,
}

#[cfg(not(any(target_arch = "riscv32", feature = "one-bit")))]
impl GrayLayer {
    pub(super) const NONE: Self = Self {
        plane: None,
        used: false,
    };

    fn attach(&mut self, plane: &'static mut Framebuffer) {
        *self = Self {
            plane: Some(plane),
            used: false,
        };
    }

    fn attached(&self) -> bool {
        self.plane.is_some()
    }

    fn used(&self) -> Option<&Framebuffer> {
        self.plane.as_deref().filter(|_| self.used)
    }

    fn used_mut(&mut self) -> Option<&mut Framebuffer> {
        self.plane.as_deref_mut().filter(|_| self.used)
    }

    fn start(&mut self) -> Option<&mut Framebuffer> {
        let plane = self.plane.as_deref_mut()?;
        if !self.used {
            plane.clear(true);
            self.used = true;
        }
        Some(plane)
    }

    pub(super) fn clear(&mut self) {
        self.used = false;
    }

    pub(super) fn copy_from(&mut self, other: &Self) {
        self.used = false;
        if let (Some(plane), Some(from)) = (self.plane.as_deref_mut(), other.used()) {
            plane.copy_from(from);
            self.used = true;
        }
    }
}

#[cfg(any(target_arch = "riscv32", feature = "one-bit"))]
impl GrayLayer {
    pub(super) const NONE: Self = Self {};

    fn attach(&mut self, _plane: &'static mut Framebuffer) {}

    fn attached(&self) -> bool {
        false
    }

    fn used(&self) -> Option<&Framebuffer> {
        None
    }

    fn used_mut(&mut self) -> Option<&mut Framebuffer> {
        None
    }

    fn start(&mut self) -> Option<&mut Framebuffer> {
        None
    }

    pub(super) fn clear(&mut self) {}

    pub(super) fn copy_from(&mut self, _other: &Self) {}
}

impl Framebuffer {
    /// Let this frame hold gray, in `plane`. Frames copied into each other
    /// should both have a layer or both have none. Does nothing on a build
    /// whose layer is empty.
    pub fn attach_gray(&mut self, plane: &'static mut Framebuffer) {
        self.gray.attach(plane);
    }

    /// Whether [`Self::blit_gray`] draws anything here.
    #[inline]
    pub fn can_hold_gray(&self) -> bool {
        self.gray.attached()
    }

    /// The gray pixels, as the black pixels of another frame. `None` when no
    /// gray was drawn. A pixel black in both frames is black.
    pub fn gray_plane(&self) -> Option<&Framebuffer> {
        self.gray.used()
    }

    /// [`Self::blit_bitmap`] in gray.
    pub fn blit_gray(&mut self, x: i32, y: i32, bits: &[u8], width: usize, height: usize) {
        let frame = self.frame;
        if let Some(plane) = self.gray.start() {
            plane.frame = frame;
            plane.blit_bitmap(x, y, bits, width, height, false);
        }
    }

    /// Whether both frames show the same pixels.
    pub fn same_as(&self, other: &Self) -> bool {
        self.data == other.data
            && match (self.gray_plane(), other.gray_plane()) {
                (None, None) => true,
                (mine, theirs) => (0..self.data.len()).all(|at| {
                    // Black hides the gray under it.
                    let gray = |plane: Option<&Framebuffer>| {
                        plane.map_or(0, |plane| self.data[at] & !plane.data[at])
                    };
                    gray(mine) == gray(theirs)
                }),
            }
    }

    /// Draw the same white over the gray layer, so white covers gray.
    #[inline]
    pub(super) fn erase_gray(&mut self, draw: impl FnOnce(&mut Framebuffer)) {
        let frame = self.frame;
        if let Some(plane) = self.gray.used_mut() {
            plane.frame = frame;
            draw(plane);
        }
    }
}

#[cfg(all(test, feature = "one-bit"))]
mod one_bit_tests {
    use super::super::FB_BYTES;
    use super::*;
    use std::boxed::Box;

    /// The Sticky's linker script places a frame by this size.
    #[test]
    fn a_one_bit_frame_is_small_and_takes_no_gray_plane() {
        assert_eq!(size_of::<Framebuffer>(), FB_BYTES + 1);
        let mut fb = Framebuffer::new();
        fb.attach_gray(Box::leak(Box::new(Framebuffer::new())));
        assert!(!fb.can_hold_gray() && fb.gray_plane().is_none());
    }
}
