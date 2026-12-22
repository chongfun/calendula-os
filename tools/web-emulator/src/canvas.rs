//! The page's canvas and the panel's framebuffer: colors, mounting and
//! pointer positions. `tools/web-reader` includes this file too, so both
//! modules draw and take touches the same way.

use app_core::{touch::TouchPoint, DisplayOrientation};
use display::fb::{FbFrame, Framebuffer};
use display::{HEIGHT, WIDTH};

const PAPER: [u8; 3] = [238, 236, 226];
pub const INK: [u8; 3] = [22, 22, 20];

/// Convert the panel-mounted framebuffer (rows mirrored for the X4's
/// upside-down panel) to viewer-oriented RGBA.
pub fn blit(fb: &Framebuffer, rgba: &mut [u8]) {
    let flip_y = !display::DEVICE_IS_X3;
    for y in 0..HEIGHT {
        let src_y = if flip_y { HEIGHT - 1 - y } else { y };
        for x in 0..WIDTH {
            let color = if fb.native_pixel(x, src_y) {
                PAPER
            } else {
                INK
            };
            let offset = (y * WIDTH + x) * 4;
            rgba[offset..offset + 3].copy_from_slice(&color);
            rgba[offset + 3] = 255;
        }
    }
}

/// Maps normalized visual canvas coordinates `(u, v)` (`0.0..1.0` inside the
/// CSS-transformed canvas rect) onto logical drawing-frame coordinates, matching
/// `web/index.html`'s pointer mapper across `.device.portrait`, `.device.buttons-up`,
/// and the X4 Y-flip in [`blit`]. With `clamp`, a point outside the canvas is
/// moved to its edge, for a drag or release that has left it.
pub fn web_client_to_logical_with_clamp(
    u: f32,
    v: f32,
    orientation: DisplayOrientation,
    clamp: bool,
) -> Option<TouchPoint> {
    if !u.is_finite() || !v.is_finite() {
        return None;
    }
    if !clamp && (!(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v)) {
        return None;
    }
    let u = u.clamp(0.0, 0.999_999);
    let v = v.clamp(0.0, 0.999_999);
    let (cx, cy) = match orientation {
        DisplayOrientation::LandscapeButtonsBottom => (u, v),
        DisplayOrientation::LandscapeButtonsTop => (1.0 - u, 1.0 - v),
        DisplayOrientation::PortraitButtonsLeft | DisplayOrientation::PortraitButtonsRight => {
            (1.0 - v, u)
        }
    };
    let nx = ((cx.clamp(0.0, 0.999_999) * WIDTH as f32).floor() as usize).min(WIDTH - 1);
    let src_y = ((cy.clamp(0.0, 0.999_999) * HEIGHT as f32).floor() as usize).min(HEIGHT - 1);
    let ny = if display::DEVICE_IS_X3 {
        src_y
    } else {
        HEIGHT - 1 - src_y
    };
    let frame = match orientation {
        DisplayOrientation::LandscapeButtonsBottom => FbFrame::Landscape,
        DisplayOrientation::LandscapeButtonsTop => FbFrame::LandscapeFlipped,
        DisplayOrientation::PortraitButtonsLeft | DisplayOrientation::PortraitButtonsRight => {
            FbFrame::Portrait
        }
    };
    let (lx, ly) = frame.native_to_frame(nx, ny)?;
    Some(TouchPoint::new(lx as u16, ly as u16))
}

/// [`web_client_to_logical_with_clamp`] for the raw ABI: `orientation` by its
/// number, and the point packed as `x << 16 | y`, or `u32::MAX` for none.
pub fn packed_point(u: f32, v: f32, orientation: u32, clamp: bool) -> u32 {
    let orientation = match orientation {
        0 => DisplayOrientation::LandscapeButtonsBottom,
        1 => DisplayOrientation::LandscapeButtonsTop,
        2 => DisplayOrientation::PortraitButtonsLeft,
        3 => DisplayOrientation::PortraitButtonsRight,
        _ => return u32::MAX,
    };
    match web_client_to_logical_with_clamp(u, v, orientation, clamp) {
        Some(pt) => (u32::from(pt.x) << 16) | u32::from(pt.y),
        None => u32::MAX,
    }
}
