//! The notification area icon and its menu.

use super::icons::Icon;
use super::menu::{self, Action, MenuEntry};
use catguard_core::coordinator::Snapshot;
use catguard_core::protection::ProtectionState;
use std::cell::RefCell;
use std::rc::Rc;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, NOTIFYICONDATAW_0, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, FindWindowW, GetSystemMetrics, HMENU, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, SM_CXSMICON, SM_MENUDROPALIGNMENT, SetForegroundWindow,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTALIGN, TPM_RIGHTBUTTON,
    TrackPopupMenuEx,
};
use windows::core::{HSTRING, PCWSTR, Result, w};

pub struct Tray {
    window: HWND,
    callback_message: u32,
    /// Shared, because Windows can call back into this window during the calls below.
    shown: RefCell<Option<Rc<Shown>>>,
}

struct Shown {
    protection: ProtectionState,
    icon: Icon,
}

impl Tray {
    /// Mouse and keyboard events arrive at `window` as `callback_message`.
    pub fn new(window: HWND, callback_message: u32) -> Self {
        Self {
            window,
            callback_message,
            shown: RefCell::default(),
        }
    }

    pub fn update(&self, protection: &ProtectionState) -> Result<()> {
        let is_current = self
            .shown
            .borrow()
            .as_ref()
            .is_some_and(|shown| shown.protection == *protection);
        if is_current {
            return Ok(());
        }
        let shown = Shown {
            protection: protection.clone(),
            icon: Icon::for_state(protection.kind(), icon_size())?,
        };
        let is_new = self.shown.replace(Some(Rc::new(shown))).is_none();
        if is_new {
            self.add();
        } else {
            self.notify(NIM_MODIFY);
        }
        Ok(())
    }

    /// Adds the icon again after Explorer restarted. Right after login Explorer may
    /// not be ready for the first attempt either, and then asks for it the same way.
    pub fn add(&self) {
        self.notify(NIM_ADD);
        self.notify(NIM_SETVERSION);
    }

    pub fn remove(&self) {
        self.notify(NIM_DELETE);
        self.shown.take();
    }

    fn notify(&self, message: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE) {
        let shown = self.shown.borrow().clone();
        let Some(shown) = shown else {
            return;
        };
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: self.callback_message,
            hIcon: shown.icon.handle(),
            Anonymous: NOTIFYICONDATAW_0 {
                uVersion: NOTIFYICON_VERSION_4,
            },
            ..Default::default()
        };
        let tip = format!("CatGuard: {}", shown.protection);
        // The last element stays zero, which ends the text.
        let capacity = data.szTip.len() - 1;
        for (target, unit) in data.szTip[..capacity].iter_mut().zip(tip.encode_utf16()) {
            *target = unit;
        }
        // Fails while Explorer is not running. `TaskbarCreated` follows once it is.
        // SAFETY: the structure is complete and the icon is alive.
        let _ = unsafe { Shell_NotifyIconW(message, &data) };
    }

    /// Shows the menu at a screen position until something is chosen.
    pub fn choose(&self, snapshot: &Snapshot, at: POINT) -> Result<Option<Action>> {
        let menu = PopupMenu::new(&menu::entries(snapshot))?;
        // SAFETY: only takes handles. The menu closes when the user clicks elsewhere
        // only if its owner is in the foreground first.
        let chosen = unsafe {
            let _ = SetForegroundWindow(self.window);
            let alignment = if GetSystemMetrics(SM_MENUDROPALIGNMENT) == 0 {
                TPM_LEFTALIGN
            } else {
                TPM_RIGHTALIGN
            };
            let flags =
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | alignment;
            TrackPopupMenuEx(menu.0, flags.0, at.x, at.y, self.window, None)
        };
        Ok(Action::from_id(chosen.0 as usize))
    }
}

struct PopupMenu(HMENU);

impl PopupMenu {
    fn new(entries: &[MenuEntry]) -> Result<Self> {
        // SAFETY: the strings are valid for the duration of each call.
        unsafe {
            let menu = Self(CreatePopupMenu()?);
            for entry in entries {
                match entry {
                    MenuEntry::Label(text) => {
                        // A single `&` would underline the next letter.
                        let text = HSTRING::from(text.replace('&', "&&"));
                        AppendMenuW(menu.0, MF_STRING | MF_GRAYED, 0, &text)?;
                    }
                    MenuEntry::Action(action, text) => {
                        AppendMenuW(menu.0, MF_STRING, action.id(), &HSTRING::from(*text))?;
                    }
                    MenuEntry::Separator => {
                        AppendMenuW(menu.0, MF_SEPARATOR, 0, PCWSTR::null())?;
                    }
                }
            }
            Ok(menu)
        }
    }
}

impl Drop for PopupMenu {
    fn drop(&mut self) {
        // SAFETY: this value owns the menu. Destroying a valid menu cannot fail.
        let _ = unsafe { DestroyMenu(self.0) };
    }
}

/// The small icon size on the taskbar's monitor.
fn icon_size() -> u32 {
    // SAFETY: only reads system state.
    unsafe {
        let dpi = match FindWindowW(w!("Shell_TrayWnd"), None) {
            Ok(taskbar) => GetDpiForWindow(taskbar),
            // Explorer is not running, so the size does not matter yet.
            Err(_) => 96,
        };
        GetSystemMetricsForDpi(SM_CXSMICON, dpi).max(16) as u32
    }
}
