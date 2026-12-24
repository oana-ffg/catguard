//! Waking a window's thread from any other thread.

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

#[derive(Clone, Copy)]
pub struct Poster(HWND);

// SAFETY: the handle is only used for posting messages, which any thread may do.
unsafe impl Send for Poster {}
// SAFETY: as above.
unsafe impl Sync for Poster {}

impl Poster {
    pub fn new(window: HWND) -> Self {
        Self(window)
    }

    /// Returns immediately. Once the window is gone there is nobody left to tell,
    /// so that is not an error.
    pub fn post(self, message: u32, wparam: usize) {
        // SAFETY: the message carries no pointers.
        let _ = unsafe { PostMessageW(Some(self.0), message, WPARAM(wparam), LPARAM(0)) };
    }
}
