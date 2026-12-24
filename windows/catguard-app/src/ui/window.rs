//! Connects a window procedure to a Rust value.

use std::ffi::c_void;
use std::rc::Rc;
use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, GWLP_USERDATA, GetWindowLongPtrW, IDC_ARROW,
    LoadCursorW, LoadIconW, RegisterClassExW, SetWindowLongPtrW, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_NCCREATE, WM_NCDESTROY, WNDCLASSEXW,
};
use windows::core::{Error, HSTRING, PCWSTR, Result};

/// The icon that `build.rs` embeds.
pub const APP_ICON_ID: u16 = 1;

/// Handles a window's messages. Windows calls back into a window while it is still
/// handling an earlier message, so handlers share themselves and keep no borrow
/// across calls that can do that.
pub trait WindowHandler {
    /// `None` leaves the message to Windows.
    fn on_message(
        &self,
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT>;
}

/// Creates a hidden window that keeps `handler` alive until it is destroyed.
pub fn create(
    class: PCWSTR,
    title: &str,
    style: WINDOW_STYLE,
    extended_style: WINDOW_EX_STYLE,
    handler: Rc<dyn WindowHandler>,
) -> Result<HWND> {
    register(class)?;
    // Owned by the window from `WM_NCCREATE` until `WM_NCDESTROY`.
    let handler = Box::into_raw(Box::new(handler));
    // If creation fails, Windows may or may not have sent `WM_NCDESTROY`, so the
    // handler is leaked rather than possibly freed twice.
    // SAFETY: the class was registered with `dispatch`, which expects this pointer.
    unsafe {
        CreateWindowExW(
            extended_style,
            class,
            &HSTRING::from(title),
            style,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance()?),
            Some(handler.cast_const().cast()),
        )
    }
}

pub fn instance() -> Result<HINSTANCE> {
    // SAFETY: asks for this program's own module, which is always loaded.
    unsafe { GetModuleHandleW(None) }.map(HINSTANCE::from)
}

fn register(class: PCWSTR) -> Result<()> {
    let instance = instance()?;
    // SAFETY: the structure is complete, and the class name outlives the program.
    unsafe {
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(dispatch),
            hInstance: instance,
            hIcon: LoadIconW(Some(instance), PCWSTR(APP_ICON_ID as usize as *const u16))?,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as usize as *mut c_void),
            lpszClassName: class,
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(Error::from_thread());
        }
    }
    Ok(())
}

unsafe extern "system" fn dispatch(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: the pointer comes from `create` through `WM_NCCREATE`, and is cleared
    // before it is freed. The handler is cloned, so it survives its own window.
    unsafe {
        if message == WM_NCCREATE {
            let parameters = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(window, GWLP_USERDATA, parameters.lpCreateParams as isize);
        }
        let stored = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Rc<dyn WindowHandler>;
        if stored.is_null() {
            return DefWindowProcW(window, message, wparam, lparam);
        }
        let handler = Rc::clone(&*stored);
        let result = handler
            .on_message(window, message, wparam, lparam)
            .unwrap_or_else(|| DefWindowProcW(window, message, wparam, lparam));
        if message == WM_NCDESTROY {
            SetWindowLongPtrW(window, GWLP_USERDATA, 0);
            drop(Box::from_raw(stored));
        }
        result
    }
}
