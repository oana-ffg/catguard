//! Relative mouse motion from Raw Input, which keeps reporting after the cursor
//! has hit the edge of the screen.

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RID_INPUT, RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::core::Result;

const GENERIC_DESKTOP_PAGE: u16 = 1;
const MOUSE_USAGE: u16 = 2;

/// Sends `WM_INPUT` for every mouse to `window`, even while it is in the background.
pub fn subscribe(window: HWND) -> Result<()> {
    register(RAWINPUTDEVICE {
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: window,
        ..Default::default()
    })
}

pub fn unsubscribe() -> Result<()> {
    register(RAWINPUTDEVICE {
        dwFlags: RIDEV_REMOVE,
        ..Default::default()
    })
}

fn register(device: RAWINPUTDEVICE) -> Result<()> {
    let device = RAWINPUTDEVICE {
        usUsagePage: GENERIC_DESKTOP_PAGE,
        usUsage: MOUSE_USAGE,
        ..device
    };
    // SAFETY: the structure is complete and its size is stated correctly.
    unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) }
}

/// The relative motion in a `WM_INPUT` message.
///
/// `None` for anything else, including events without a device: those come from
/// `SendInput` and from some touchpads, and Windows does not say which. The mouse
/// hook can tell them apart and supplies the motion instead.
pub fn motion(message: LPARAM) -> Option<(i32, i32)> {
    let mut input = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    // SAFETY: `message` belongs to the `WM_INPUT` being handled, and the buffer has
    // the stated size. Mouse input always fits, larger input is reported as an error.
    let copied = unsafe {
        GetRawInputData(
            HRAWINPUT(message.0 as *mut _),
            RID_INPUT,
            Some((&raw mut input).cast()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if copied == u32::MAX || input.header.dwType != RIM_TYPEMOUSE.0 {
        return None;
    }
    // SAFETY: the header says that the union holds mouse data.
    let mouse = unsafe { input.data.mouse };
    let is_relative = mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 == 0;
    let moved = (mouse.lLastX, mouse.lLastY) != (0, 0);
    (!input.header.hDevice.is_invalid() && is_relative && moved)
        .then_some((mouse.lLastX, mouse.lLastY))
}
