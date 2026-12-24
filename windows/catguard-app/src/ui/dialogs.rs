//! Message boxes and links.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_SETFOREGROUND, MB_YESNO,
    MESSAGEBOX_RESULT, MESSAGEBOX_STYLE, MessageBoxW, SW_SHOWNORMAL,
};
use windows::core::{HSTRING, w};

pub fn inform(owner: Option<HWND>, text: &str) {
    show(owner, text, MB_OK | MB_ICONINFORMATION);
}

pub fn report_error(owner: Option<HWND>, text: &str) {
    show(owner, text, MB_OK | MB_ICONERROR);
}

pub fn confirm(owner: Option<HWND>, text: &str) -> bool {
    show(owner, text, MB_YESNO | MB_ICONQUESTION) == IDYES
}

fn show(owner: Option<HWND>, text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    // SAFETY: both strings are valid for the duration of the call.
    unsafe {
        MessageBoxW(
            owner,
            &HSTRING::from(text),
            w!("CatGuard"),
            style | MB_SETFOREGROUND,
        )
    }
}

/// Opens one of CatGuard's own fixed `https` addresses in the default browser.
pub fn open_link(owner: HWND, url: &str) {
    // SAFETY: all strings are valid for the duration of the call.
    let result = unsafe {
        ShellExecuteW(
            Some(owner),
            w!("open"),
            &HSTRING::from(url),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    // Documented to be greater than 32 on success.
    if result.0 as usize <= 32 {
        report_error(Some(owner), &format!("Windows could not open {url}"));
    }
}
