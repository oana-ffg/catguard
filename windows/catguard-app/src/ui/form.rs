//! A fixed-layout window full of native controls that follows the monitor's DPI.
//!
//! All coordinates are in units of 1/96 inch and are scaled when applied.

use super::window::{self, WindowHandler};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    COLOR_WINDOW, CreateFontIndirectW, DeleteObject, GetMonitorInfoW, GetSysColor,
    GetSysColorBrush, HDC, HFONT, HGDIOBJ, LOGFONTW, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, SYS_COLOR_INDEX, SetBkColor, SetTextColor,
};
use windows::Win32::System::SystemServices::{SS_CENTER, SS_EDITCONTROL, SS_NOPREFIX};
use windows::Win32::UI::Controls::{
    BST_CHECKED, EM_SETCUEBANNER, EM_SETLIMITTEXT, WC_BUTTONW, WC_EDITW, WC_STATICW,
};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, SystemParametersInfoForDpi,
};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, Result, w};

const DESIGN_DPI: i32 = 96;
pub const ORANGE: COLORREF = rgb(0xB3, 0x5C, 0x00);
pub const RED: COLORREF = rgb(0xC4, 0x2B, 0x1C);
pub const GRAY: COLORREF = rgb(0x5F, 0x5F, 0x5F);

const fn rgb(red: u8, green: u8, blue: u8) -> COLORREF {
    COLORREF(red as u32 | (green as u32) << 8 | (blue as u32) << 16)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

pub const fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

impl Rect {
    fn scaled(self, dpi: i32) -> Self {
        let scale = |value: i32| (value * dpi + DESIGN_DPI / 2) / DESIGN_DPI;
        // Scaling the edges keeps neighbours aligned.
        let (left, top) = (scale(self.x), scale(self.y));
        Self {
            x: left,
            y: top,
            width: scale(self.x + self.width) - left,
            height: scale(self.y + self.height) - top,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontKind {
    Body,
    Heading,
    Title,
    Monospaced,
}

struct Fonts([HFONT; 4]);

impl Fonts {
    fn new(dpi: i32) -> Self {
        let mut metrics = NONCLIENTMETRICSW {
            cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        // SAFETY: the structure is writable and states its own size. If the call
        // fails, the empty font description still selects a usable default font.
        let _ = unsafe {
            SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS.0,
                metrics.cbSize,
                Some((&raw mut metrics).cast()),
                0,
                dpi as u32,
            )
        };
        let body = metrics.lfMessageFont;
        let heading = LOGFONTW {
            lfWeight: 600,
            ..body
        };
        let title = LOGFONTW {
            lfHeight: body.lfHeight * 2,
            ..heading
        };
        let mut monospaced = body;
        monospaced.lfFaceName = [0; 32];
        for (target, letter) in monospaced
            .lfFaceName
            .iter_mut()
            .zip("Consolas".encode_utf16())
        {
            *target = letter;
        }
        // SAFETY: each description is a complete, live structure.
        Self([body, heading, title, monospaced].map(|font| unsafe { CreateFontIndirectW(&font) }))
    }

    fn get(&self, kind: FontKind) -> HFONT {
        self.0[kind as usize]
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for font in self.0 {
            // SAFETY: owned by this value, and no control uses it any more.
            let _ = unsafe { DeleteObject(HGDIOBJ::from(font)) };
        }
    }
}

/// A native child window. Copying it copies only the handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Control(HWND);

impl Control {
    pub fn handle(self) -> HWND {
        self.0
    }

    pub fn send(self, message: u32, wparam: usize, lparam: isize) -> isize {
        // SAFETY: callers only pass pointers that live for the duration of the call.
        unsafe { SendMessageW(self.0, message, Some(WPARAM(wparam)), Some(LPARAM(lparam))) }.0
    }

    pub fn text(self) -> String {
        // SAFETY: the buffer is writable and its length is passed along with it.
        unsafe {
            let mut buffer = vec![0_u16; GetWindowTextLengthW(self.0) as usize + 1];
            let length = GetWindowTextW(self.0, &mut buffer);
            String::from_utf16_lossy(&buffer[..length as usize])
        }
    }

    /// Leaves an unchanged control alone, which avoids flicker and keeps the caret.
    pub fn set_text(self, text: &str) {
        if self.text() != text {
            // SAFETY: the string is valid for the duration of the call. Setting the
            // text of a live control in this process cannot fail.
            let _ = unsafe { SetWindowTextW(self.0, &HSTRING::from(text)) };
        }
    }

    pub fn is_checked(self) -> bool {
        self.send(BM_GETCHECK, 0, 0) == BST_CHECKED.0 as isize
    }

    pub fn set_checked(self, checked: bool) {
        self.send(BM_SETCHECK, usize::from(checked), 0);
    }

    pub fn show(self, visible: bool) {
        // SAFETY: only takes handles. The result is the previous visibility.
        let _ = unsafe { ShowWindow(self.0, if visible { SW_SHOW } else { SW_HIDE }) };
    }

    pub fn enable(self, enabled: bool) {
        // SAFETY: only takes handles. The result is the previous state.
        let _ = unsafe { EnableWindow(self.0, enabled) };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditKind {
    SingleLine,
    Password,
    MultiLine,
    /// Scrollable and selectable, in the monospaced font.
    ReadOnlyMultiLine,
    /// Looks like a label but can be selected and copied.
    SelectableLabel,
}

#[derive(Clone)]
struct Placed {
    control: Control,
    rect: Rect,
    font: FontKind,
    color: Cell<Option<COLORREF>>,
}

pub struct Form {
    window: Cell<HWND>,
    client: (i32, i32),
    dpi: Cell<i32>,
    fonts: RefCell<Fonts>,
    controls: RefCell<Vec<Placed>>,
}

const STYLE: WINDOW_STYLE =
    WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0 | WS_CLIPCHILDREN.0);

/// The class of every CatGuard window with controls.
pub const FORM_CLASS: PCWSTR = w!("CatGuardForm");

impl Form {
    pub fn new(width: i32, height: i32) -> Self {
        Self {
            window: Cell::default(),
            client: (width, height),
            dpi: Cell::new(DESIGN_DPI),
            fonts: RefCell::new(Fonts::new(DESIGN_DPI)),
            controls: RefCell::default(),
        }
    }

    /// Creates the hidden window. `handler` must own this form.
    pub fn create_window(&self, title: &str, handler: Rc<dyn WindowHandler>) -> Result<HWND> {
        let window = window::create(FORM_CLASS, title, STYLE, WINDOW_EX_STYLE(0), handler)?;
        self.window.set(window);
        self.center();
        Ok(window)
    }

    pub fn window(&self) -> HWND {
        self.window.get()
    }

    /// Brings the window to the front, wherever it is.
    pub fn present(&self) {
        // SAFETY: only takes handles. Windows may refuse to steal the foreground
        // from another program and flashes the taskbar button instead.
        unsafe {
            let window = self.window();
            let _ = ShowWindow(window, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(window);
        }
    }

    /// Centers the window on the monitor with the cursor.
    fn center(&self) {
        let window = self.window();
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: all pointers are to live locals. The first move only selects the
        // monitor, because the DPI is known only once the window is on it.
        unsafe {
            let mut cursor = Default::default();
            // Without a cursor position, the primary monitor is as good as any.
            let _ = GetCursorPos(&mut cursor);
            let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
            if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                return;
            }
            let area = info.rcWork;
            let flags = SWP_NOZORDER | SWP_NOACTIVATE;
            let _ = SetWindowPos(window, None, area.left, area.top, 0, 0, flags | SWP_NOSIZE);
            self.apply_dpi(GetDpiForWindow(window) as i32);
            let (width, height) = self.outer_size();
            let x = area.left + (area.right - area.left - width) / 2;
            let y = (area.top + (area.bottom - area.top - height) / 2).max(area.top);
            let _ = SetWindowPos(window, None, x, y, width, height, flags);
        }
    }

    fn outer_size(&self) -> (i32, i32) {
        let client = rect(0, 0, self.client.0, self.client.1).scaled(self.dpi.get());
        let mut outer = RECT {
            right: client.width,
            bottom: client.height,
            ..Default::default()
        };
        // SAFETY: `outer` is a live local. On failure the client size is close enough.
        let _ = unsafe {
            AdjustWindowRectExForDpi(
                &mut outer,
                STYLE,
                false,
                WINDOW_EX_STYLE(0),
                self.dpi.get() as u32,
            )
        };
        (outer.right - outer.left, outer.bottom - outer.top)
    }

    fn apply_dpi(&self, dpi: i32) {
        self.dpi.set(dpi);
        let old = self.fonts.replace(Fonts::new(dpi));
        // A copy, because moving a control can call back into this window.
        let controls = self.controls.borrow().clone();
        for placed in &controls {
            self.place(placed);
        }
        drop(old);
    }

    fn place(&self, placed: &Placed) {
        let area = placed.rect.scaled(self.dpi.get());
        let font = self.fonts.borrow().get(placed.font);
        placed.control.send(WM_SETFONT, font.0 as usize, 1);
        // SAFETY: only takes handles, and a live control can always be moved.
        let _ = unsafe {
            SetWindowPos(
                placed.control.0,
                None,
                area.x,
                area.y,
                area.width,
                area.height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
    }

    pub fn scale(&self, value: i32) -> i32 {
        rect(0, 0, value, 0).scaled(self.dpi.get()).width
    }

    /// Handles what every form has in common.
    pub fn on_message(&self, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match message {
            WM_DPICHANGED => {
                self.apply_dpi((wparam.0 & 0xFFFF) as i32);
                // SAFETY: Windows passes the suggested window rectangle.
                unsafe {
                    let area = *(lparam.0 as *const RECT);
                    let _ = SetWindowPos(
                        self.window(),
                        None,
                        area.left,
                        area.top,
                        area.right - area.left,
                        area.bottom - area.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                Some(LRESULT(0))
            }
            WM_CTLCOLORSTATIC => {
                let control = Control(HWND(lparam.0 as *mut _));
                let color = self
                    .controls
                    .borrow()
                    .iter()
                    .find(|placed| placed.control == control)
                    .and_then(|placed| placed.color.get());
                // SAFETY: Windows passes the control's device context, and system
                // brushes are never freed.
                unsafe {
                    let context = HDC(wparam.0 as *mut _);
                    SetBkColor(context, COLORREF(GetSysColor(COLOR_WINDOW)));
                    if let Some(color) = color.filter(|_| !is_high_contrast()) {
                        SetTextColor(context, color);
                    }
                    Some(LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize))
                }
            }
            _ => None,
        }
    }

    pub fn set_color(&self, control: Control, color: Option<COLORREF>) {
        let controls = self.controls.borrow();
        if let Some(placed) = controls.iter().find(|placed| placed.control == control) {
            placed.color.set(color);
        }
    }

    pub fn label(&self, text: &str, area: Rect) -> Result<Control> {
        self.styled_label(text, area, FontKind::Body, None)
    }

    pub fn heading(&self, text: &str, area: Rect) -> Result<Control> {
        self.styled_label(text, area, FontKind::Heading, None)
    }

    pub fn styled_label(
        &self,
        text: &str,
        area: Rect,
        font: FontKind,
        color: Option<COLORREF>,
    ) -> Result<Control> {
        // Without `SS_NOPREFIX`, an `&` in a message would vanish.
        let style = SS_NOPREFIX.0 | SS_EDITCONTROL.0;
        let control = self.add(WC_STATICW, text, 0, area, font, style, 0)?;
        self.set_color(control, color);
        Ok(control)
    }

    pub fn centered_label(&self, text: &str, area: Rect, font: FontKind) -> Result<Control> {
        let style = SS_NOPREFIX.0 | SS_CENTER.0;
        self.add(WC_STATICW, text, 0, area, font, style, 0)
    }

    pub fn button(&self, id: u16, text: &str, area: Rect) -> Result<Control> {
        let style = BS_PUSHBUTTON as u32 | WS_TABSTOP.0;
        self.add(WC_BUTTONW, text, id, area, FontKind::Body, style, 0)
    }

    pub fn checkbox(&self, id: u16, text: &str, area: Rect) -> Result<Control> {
        let style = BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0;
        self.add(WC_BUTTONW, text, id, area, FontKind::Body, style, 0)
    }

    /// `hint` is shown while the field is empty.
    pub fn edit(&self, id: u16, kind: EditKind, hint: &str, area: Rect) -> Result<Control> {
        const MULTI_LINE: u32 = ES_MULTILINE as u32 | WS_VSCROLL.0;
        let border = WS_EX_CLIENTEDGE.0;
        let (style, extended_style, font) = match kind {
            EditKind::SingleLine => (ES_AUTOHSCROLL as u32 | WS_TABSTOP.0, border, FontKind::Body),
            EditKind::Password => (
                (ES_AUTOHSCROLL | ES_PASSWORD) as u32 | WS_TABSTOP.0,
                border,
                FontKind::Body,
            ),
            EditKind::MultiLine => (
                MULTI_LINE | ES_WANTRETURN as u32 | WS_TABSTOP.0,
                border,
                FontKind::Body,
            ),
            EditKind::ReadOnlyMultiLine => (
                MULTI_LINE | ES_READONLY as u32 | WS_TABSTOP.0,
                border,
                FontKind::Monospaced,
            ),
            EditKind::SelectableLabel => (
                (ES_READONLY | ES_CENTER) as u32 | WS_TABSTOP.0,
                0,
                FontKind::Body,
            ),
        };
        let control = self.add(WC_EDITW, "", id, area, font, style, extended_style)?;
        if !hint.is_empty() {
            let hint = HSTRING::from(hint);
            control.send(EM_SETCUEBANNER, 1, hint.as_ptr() as isize);
        }
        if kind == EditKind::MultiLine {
            // Far above what can be sent, so that the counter can say so.
            control.send(EM_SETLIMITTEXT, 100_000, 0);
        }
        Ok(control)
    }

    #[expect(clippy::too_many_arguments, reason = "mirrors CreateWindowExW")]
    pub fn add(
        &self,
        class: PCWSTR,
        text: &str,
        id: u16,
        rect: Rect,
        font: FontKind,
        style: u32,
        extended_style: u32,
    ) -> Result<Control> {
        // SAFETY: a child of this thread's window with a predefined class. For child
        // windows the menu argument is the control's ID.
        let handle = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(extended_style),
                class,
                &HSTRING::from(text),
                WINDOW_STYLE(style) | WS_CHILD | WS_VISIBLE,
                0,
                0,
                0,
                0,
                Some(self.window()),
                Some(HMENU(id as usize as *mut _)),
                Some(window::instance()?),
                None,
            )
        }?;
        let placed = Placed {
            control: Control(handle),
            rect,
            font,
            color: Cell::default(),
        };
        self.place(&placed);
        self.controls.borrow_mut().push(placed);
        Ok(Control(handle))
    }
}

/// Fixed text colors could be unreadable on a high contrast background.
fn is_high_contrast() -> bool {
    // SAFETY: only reads system colors.
    let color = |index: SYS_COLOR_INDEX| unsafe { GetSysColor(index) };
    color(COLOR_WINDOW) != 0x00FF_FFFF
}

/// The control ID and notification code of a `WM_COMMAND`.
pub fn command(wparam: WPARAM) -> (u16, u32) {
    (wparam.0 as u16, (wparam.0 >> 16) as u32 & 0xFFFF)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaling_keeps_neighbours_adjacent() {
        for dpi in [96, 120, 144, 168, 192] {
            let left = rect(16, 0, 101, 23).scaled(dpi);
            let right = rect(117, 0, 33, 23).scaled(dpi);
            assert_eq!(left.x + left.width, right.x, "at {dpi} dpi");
        }
        assert_eq!(rect(1, 2, 3, 4).scaled(96), rect(1, 2, 3, 4));
        assert_eq!(rect(10, 10, 10, 10).scaled(144), rect(15, 15, 15, 15));
    }
}
