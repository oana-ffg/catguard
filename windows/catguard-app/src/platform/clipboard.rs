//! Copying text on an explicit click.

use std::thread;
use std::time::Duration;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::core::{Error, PCWSTR, Result, w};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sensitivity {
    Ordinary,
    /// Kept out of clipboard history, cloud sync and clipboard managers.
    Secret,
}

pub fn copy_text(owner: HWND, text: &str, sensitivity: Sensitivity) -> Result<()> {
    let _open = open(owner)?;
    // SAFETY: this thread has the clipboard open.
    unsafe { EmptyClipboard() }?;
    if sensitivity == Sensitivity::Secret {
        // Set before the text, so the text is never there without its protection.
        const NO: [u8; 4] = 0_u32.to_le_bytes();
        for format in [
            w!("ExcludeClipboardContentFromMonitorProcessing"),
            w!("CanIncludeInClipboardHistory"),
            w!("CanUploadToCloudClipboard"),
        ] {
            set(registered(format)?, &NO)?;
        }
    }
    let bytes: Vec<u8> = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    set(u32::from(CF_UNICODETEXT.0), &bytes)
}

struct OpenedClipboard;

impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        // SAFETY: only constructed after this thread opened the clipboard. Closing
        // an open clipboard has no failure anyone could act on.
        let _ = unsafe { CloseClipboard() };
    }
}

/// Other programs hold the clipboard for moments at a time, so try more than once.
fn open(owner: HWND) -> Result<OpenedClipboard> {
    const ATTEMPTS: u32 = 10;
    let mut attempt = 1;
    loop {
        // SAFETY: `owner` is one of this thread's windows.
        match unsafe { OpenClipboard(Some(owner)) } {
            Ok(()) => return Ok(OpenedClipboard),
            Err(error) if attempt == ATTEMPTS => return Err(error),
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
        attempt += 1;
    }
}

fn registered(name: PCWSTR) -> Result<u32> {
    // SAFETY: `name` is a valid string literal.
    match unsafe { RegisterClipboardFormatW(name) } {
        0 => Err(Error::from_thread()),
        format => Ok(format),
    }
}

fn set(format: u32, bytes: &[u8]) -> Result<()> {
    // SAFETY: the allocation is exactly as large as the copy. The clipboard takes
    // ownership only when `SetClipboardData` succeeds, so it is freed otherwise.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let pointer = GlobalLock(memory);
        if pointer.is_null() {
            let error = Error::from_thread();
            let _ = GlobalFree(Some(memory));
            return Err(error);
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast(), bytes.len());
        // Reports an "error" of success once the lock count reaches zero.
        let _ = GlobalUnlock(memory);
        if let Err(error) = SetClipboardData(format, Some(HANDLE(memory.0))) {
            let _ = GlobalFree(Some(memory));
            return Err(error);
        }
    }
    Ok(())
}
