//! Tray icons, drawn at the exact size Windows wants so that they stay crisp.

use catguard_core::protection::ProtectionKind;
use std::ffi::c_void;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HGDIOBJ,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, DestroyIcon, HICON, ICONINFO};
use windows::core::{Error, Result};

const GREEN: [u8; 3] = [0x2E, 0xB3, 0x4A];
const RED: [u8; 3] = [0xE5, 0x3B, 0x30];
const ORANGE: [u8; 3] = [0xF2, 0x8C, 0x00];

/// Points per pixel and axis.
const SAMPLES: u32 = 8;

pub struct Icon(HICON);

impl Icon {
    pub fn for_state(state: ProtectionKind, size: u32) -> Result<Self> {
        from_pixels(&render(state, size), size).map(Self)
    }

    pub fn handle(&self) -> HICON {
        self.0
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: this value owns the icon. Destroying a valid icon cannot fail.
        let _ = unsafe { DestroyIcon(self.0) };
    }
}

/// Rows from top to bottom, premultiplied BGRA.
pub fn render(state: ProtectionKind, size: u32) -> Vec<u8> {
    let (is_inside, [red, green, blue]): (fn(f32, f32) -> bool, _) = match state {
        ProtectionKind::InputActive => (paw, GREEN),
        ProtectionKind::Guarded => (closed_lock, RED),
        ProtectionKind::Bypassed => (open_lock, GREEN),
        ProtectionKind::Unavailable => (warning, ORANGE),
    };
    let scale = 1.0 / (size * SAMPLES) as f32;
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let covered = (0..SAMPLES * SAMPLES)
                .filter(|sample| {
                    let (dx, dy) = (sample % SAMPLES, sample / SAMPLES);
                    is_inside(
                        ((x * SAMPLES + dx) as f32 + 0.5) * scale,
                        ((y * SAMPLES + dy) as f32 + 0.5) * scale,
                    )
                })
                .count() as u32;
            let alpha = covered * 255 / (SAMPLES * SAMPLES);
            let premultiplied = |channel: u8| (u32::from(channel) * alpha / 255) as u8;
            pixels.extend([
                premultiplied(blue),
                premultiplied(green),
                premultiplied(red),
                alpha as u8,
            ]);
        }
    }
    pixels
}

// The shapes, in a unit square with y pointing down.

fn paw(x: f32, y: f32) -> bool {
    [
        (0.50, 0.70, 0.27, 0.22),
        (0.15, 0.48, 0.10, 0.14),
        (0.36, 0.23, 0.11, 0.16),
        (0.64, 0.23, 0.11, 0.16),
        (0.85, 0.48, 0.10, 0.14),
    ]
    .into_iter()
    .any(|(center_x, center_y, radius_x, radius_y)| {
        ((x - center_x) / radius_x).hypot((y - center_y) / radius_y) <= 1.0
    })
}

fn closed_lock(x: f32, y: f32) -> bool {
    lock_body(x - 0.16, y) || shackle(x, y, 0.5, 0.35, 0.5)
}

/// The shackle is swung out to the right, which stays visible even at 16 pixels.
fn open_lock(x: f32, y: f32) -> bool {
    lock_body(x, y) || shackle(x, y, 0.75, 0.31, if x < 0.75 { 0.5 } else { 0.42 })
}

fn lock_body(x: f32, y: f32) -> bool {
    const RADIUS: f32 = 0.08;
    let (left, right, top, bottom) = (0.0, 0.68, 0.45, 0.96);
    let dx = (left + RADIUS - x).max(x - (right - RADIUS)).max(0.0);
    let dy = (top + RADIUS - y).max(y - (bottom - RADIUS)).max(0.0);
    dx.hypot(dy) <= RADIUS
}

/// An upside-down U whose straight legs start at `center_y`.
fn shackle(x: f32, y: f32, center_x: f32, center_y: f32, legs_end: f32) -> bool {
    const OUTER: f32 = 0.245;
    const INNER: f32 = 0.125;
    let dx = (x - center_x).abs();
    let distance = if y < center_y {
        dx.hypot(y - center_y)
    } else {
        dx
    };
    (INNER..=OUTER).contains(&distance) && y <= legs_end
}

fn warning(x: f32, y: f32) -> bool {
    let (top, bottom) = (0.05, 0.94);
    let half_width = 0.5 * (y - top) / (bottom - top);
    let in_triangle = (top..=bottom).contains(&y) && (x - 0.5).abs() <= half_width;
    let in_bar = (x - 0.5).abs() <= 0.06 && (0.36..=0.66).contains(&y);
    let in_dot = (x - 0.5).hypot(y - 0.79) <= 0.07;
    in_triangle && !in_bar && !in_dot
}

fn from_pixels(pixels: &[u8], size: u32) -> Result<HICON> {
    let side = size as i32;
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: side,
            // Negative means that the first row is the top one.
            biHeight: -side,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    // SAFETY: `info` describes exactly `pixels.len()` bytes, which are copied into
    // the new bitmap. The icon copies both bitmaps, so they are deleted here.
    unsafe {
        let color = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast(), pixels.len());
        let mask = CreateBitmap(side, side, 1, 1, None);
        let icon = if mask.is_invalid() {
            Err(Error::from_thread())
        } else {
            CreateIconIndirect(&ICONINFO {
                fIcon: true.into(),
                hbmMask: mask,
                hbmColor: color,
                ..Default::default()
            })
        };
        let _ = DeleteObject(HGDIOBJ::from(color));
        let _ = DeleteObject(HGDIOBJ::from(mask));
        icon
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATES: [ProtectionKind; 4] = [
        ProtectionKind::InputActive,
        ProtectionKind::Guarded,
        ProtectionKind::Bypassed,
        ProtectionKind::Unavailable,
    ];

    #[test]
    fn every_state_is_visible_and_distinct_at_the_smallest_size() {
        let shapes = STATES.map(|state| {
            let alpha: Vec<u8> = render(state, 16).chunks(4).map(|p| p[3]).collect();
            let covered = alpha.iter().filter(|alpha| **alpha > 128).count();
            assert!((60..220).contains(&covered), "{state:?} covers {covered}");
            alpha
        });
        for (index, shape) in shapes.iter().enumerate() {
            for other in &shapes[..index] {
                let different = shape
                    .iter()
                    .zip(other)
                    .filter(|(a, b)| a.abs_diff(**b) > 128);
                assert!(different.count() > 40);
            }
        }
    }

    #[test]
    fn creates_icons_at_common_sizes() {
        for state in STATES {
            for size in [16, 20, 24, 32, 48] {
                assert!(!Icon::for_state(state, size).unwrap().handle().is_invalid());
            }
        }
    }
}
