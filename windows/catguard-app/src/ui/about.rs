//! The About window.

use super::form::{Control, FontKind, Form, GRAY, command, rect};
use super::menu::Action;
use super::window::{self, WindowHandler};
use super::{app, dialogs};
use crate::build_info;
use crate::platform::poster::Poster;
use std::rc::Rc;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::SystemServices::{SS_ICON, SS_REALSIZECONTROL};
use windows::Win32::UI::Controls::WC_STATICW;
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, HICON, IDCANCEL, IMAGE_ICON, LR_SHARED, LoadImageW, STM_SETICON, WM_COMMAND,
};
use windows::core::{PCWSTR, Result};

const GITHUB: u16 = 100;
const REPORT: u16 = 101;

pub struct AboutWindow {
    form: Form,
    main: Poster,
}

impl AboutWindow {
    /// Creates the hidden window. Requests go to `main`.
    pub fn create(main: Poster) -> Result<Rc<Self>> {
        let this = Rc::new(Self {
            form: Form::new(440, 356),
            main,
        });
        let form = &this.form;
        form.create_window("About CatGuard", this.clone())?;

        let icon = form.add(
            WC_STATICW,
            "",
            0,
            rect(188, 20, 64, 64),
            FontKind::Body,
            SS_ICON.0 | SS_REALSIZECONTROL.0,
            0,
        )?;
        icon.send(STM_SETICON, load_app_icon(form.scale(64))?.0 as usize, 0);

        this.centered("CatGuard", 92, 34, FontKind::Title)?;
        let version = format!("Version {}", build_info::VERSION);
        let version = this.centered(&version, 128, 18, FontKind::Body)?;
        form.set_color(version, Some(GRAY));
        this.centered(
            "A tiny Windows tray utility that blocks accidental physical input while you \
             or your other devices ask it to—because cats have impeccable timing.",
            154,
            50,
            FontKind::Body,
        )?;
        this.centered(
            "Feline threat model only. CatGuard is not security against humans and is \
             not a replacement for locking Windows.",
            210,
            36,
            FontKind::Heading,
        )?;
        form.button(GITHUB, "CatGuard on GitHub", rect(60, 262, 154, 28))?;
        form.button(REPORT, "Report Issue…", rect(226, 262, 154, 28))?;
        let copyright = this.centered(build_info::COPYRIGHT, 312, 18, FontKind::Body)?;
        form.set_color(copyright, Some(GRAY));
        Ok(this)
    }

    pub fn form(&self) -> &Form {
        &self.form
    }

    fn centered(&self, text: &str, y: i32, height: i32, font: FontKind) -> Result<Control> {
        self.form
            .centered_label(text, rect(24, y, 392, height), font)
    }
}

impl WindowHandler for AboutWindow {
    fn on_message(
        &self,
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        if message != WM_COMMAND {
            return self.form.on_message(message, wparam, lparam);
        }
        match command(wparam).0 {
            GITHUB => dialogs::open_link(window, build_info::REPOSITORY_URL),
            REPORT => self.main.post(app::WM_ACTION, Action::ReportIssue.id()),
            id if i32::from(id) == IDCANCEL.0 => {
                // SAFETY: this is the thread's own live window.
                let _ = unsafe { DestroyWindow(window) };
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }
}

fn load_app_icon(size: i32) -> Result<HICON> {
    // SAFETY: loads this program's own embedded icon. Shared icons are never freed.
    let icon = unsafe {
        LoadImageW(
            Some(window::instance()?),
            PCWSTR(window::APP_ICON_ID as usize as *const u16),
            IMAGE_ICON,
            size,
            size,
            LR_SHARED,
        )
    }?;
    Ok(HICON(icon.0))
}
