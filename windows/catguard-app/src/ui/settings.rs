//! The Settings window. It only shows snapshots and sends commands; every decision
//! is the coordinator's.

use super::app;
use super::form::{Control, EditKind, FontKind, Form, GRAY, ORANGE, command, rect};
use super::menu::Action;
use super::window::WindowHandler;
use crate::platform::clipboard::{self, Sensitivity};
use crate::platform::poster::Poster;
use crate::platform::system;
use catguard_core::coordinator::{Command, NewTarget, SecretState, Snapshot, TargetSnapshot};
use catguard_core::runtime::EventSender;
use catguard_core::webhook::target::default_source_id;
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, IDCANCEL, WM_COMMAND, WM_DPICHANGED, WM_NOTIFY, WS_EX_CLIENTEDGE, WS_TABSTOP,
};
use windows::core::{HSTRING, PWSTR, Result};

mod id {
    pub const CLEAR_REMOTE: u16 = 100;
    pub const ARM: u16 = 101;
    pub const LOGIN: u16 = 102;
    pub const CIRCLE: u16 = 103;
    pub const UPDATES: u16 = 104;
    pub const CHECK_UPDATES: u16 = 105;
    pub const REPORT: u16 = 106;
    pub const PHRASE: u16 = 107;
    pub const SAVE_PHRASE: u16 = 108;
    pub const RETRY_PHRASE: u16 = 109;
    pub const INCOMING: u16 = 110;
    pub const PORT: u16 = 111;
    pub const APPLY_PORT: u16 = 112;
    pub const SECRET: u16 = 113;
    pub const SAVE_SECRET: u16 = 114;
    pub const GENERATE_SECRET: u16 = 115;
    pub const COPY_SECRET: u16 = 116;
    pub const RETRY_SECRET: u16 = 117;
    pub const TEST: u16 = 118;
    pub const REMOVE: u16 = 119;
    pub const RESET_LIST: u16 = 120;
    pub const TARGET_FIELD: u16 = 121;
    pub const ADD_TARGET: u16 = 122;
}

const COLUMNS: [(&str, i32); 4] = [
    ("Name", 120),
    ("Address", 180),
    ("Source ID", 110),
    ("Status", 154),
];
/// The list view's encoding of a checked and an unchecked box.
const CHECKED: u32 = 2 << 12;
const UNCHECKED: u32 = 1 << 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    General,
    Webhooks,
}

pub struct SettingsWindow {
    form: Form,
    main: Poster,
    events: EventSender,
    controls: OnceCell<Controls>,
    page: Cell<Page>,
    shown: RefCell<Option<Arc<Snapshot>>>,
    /// The result of a clipboard click, until the next click.
    notice: RefCell<Option<&'static str>>,
    /// Set while the program itself changes the list, whose notifications look the
    /// same as the user's clicks.
    updating_list: Cell<bool>,
}

struct Controls {
    tabs: Control,
    general: Vec<Control>,
    webhooks: Vec<Control>,

    input: Control,
    manual: Control,
    remote: Control,
    clear_remote: Control,
    arm: Control,
    login: Control,
    circle: Control,
    updates: Control,
    phrase: Control,
    phrase_issue: Control,
    retry_phrase: Control,
    message: Control,

    incoming: Control,
    port: Control,
    secret_status: Control,
    secret: Control,
    copy_secret: Control,
    retry_secret: Control,
    incoming_issue: Control,
    list: Control,
    test: Control,
    remove: Control,
    reset_list: Control,
    outgoing_issue: Control,
    target_name: Control,
    target_source: Control,
    target_secret: Control,
    target_url: Control,
    feedback: Control,
}

impl SettingsWindow {
    /// Creates the hidden window. Requests that open other windows go to `main`.
    pub fn create(main: Poster, events: EventSender, snapshot: Arc<Snapshot>) -> Result<Rc<Self>> {
        let this = Rc::new(Self {
            form: Form::new(600, 552),
            main,
            events,
            controls: OnceCell::new(),
            page: Cell::new(Page::General),
            shown: RefCell::default(),
            notice: RefCell::default(),
            updating_list: Cell::new(false),
        });
        this.form.create_window("CatGuard Settings", this.clone())?;
        let controls = build(&this.form)?;
        assert!(
            this.controls.set(controls).is_ok(),
            "the window was just created"
        );
        this.resize_columns();
        this.refresh(snapshot);
        this.show_page(Page::General);
        Ok(this)
    }

    pub fn form(&self) -> &Form {
        &self.form
    }

    pub fn show_page(&self, page: Page) {
        self.page.set(page);
        let Some(controls) = self.controls.get() else {
            return;
        };
        controls.tabs.send(TCM_SETCURSEL, page as usize, 0);
        for (of_page, group) in [
            (Page::General, &controls.general),
            (Page::Webhooks, &controls.webhooks),
        ] {
            for control in group {
                control.show(page == of_page);
            }
        }
        self.show_optional_controls();
    }

    pub fn refresh(&self, snapshot: Arc<Snapshot>) {
        let previous = self.shown.replace(Some(Arc::clone(&snapshot)));
        let Some(controls) = self.controls.get() else {
            return;
        };
        self.refresh_general(controls, &snapshot, previous.as_deref());
        self.refresh_webhooks(controls, &snapshot, previous.as_deref());
        self.show_optional_controls();
    }

    fn refresh_general(&self, controls: &Controls, now: &Snapshot, before: Option<&Snapshot>) {
        controls.input.set_text(&now.protection.to_string());
        controls.manual.set_text(if now.manual_arm_active {
            "Latched until bypass"
        } else {
            "Off"
        });
        controls.remote.set_text(&if now.has_auto_rearm_source() {
            now.active_remote_sources.join(", ")
        } else {
            "None".to_owned()
        });
        controls.clear_remote.enable(now.has_auto_rearm_source());
        controls.arm.enable(!now.manual_arm_active);
        controls.login.set_checked(now.launch_at_login);
        controls.circle.set_checked(now.circle_enabled);
        controls.updates.set_checked(now.automatic_updates);
        // Never replaces what the user is typing just because something else changed.
        if before.is_none_or(|before| before.rescue_phrase != now.rescue_phrase) {
            controls.phrase.set_text(&now.rescue_phrase);
        }
        controls
            .phrase_issue
            .set_text(now.rescue_phrase_issue.as_deref().unwrap_or_default());
        controls
            .message
            .set_text(now.settings_message.as_deref().unwrap_or_default());
    }

    fn refresh_webhooks(&self, controls: &Controls, now: &Snapshot, before: Option<&Snapshot>) {
        let (now, before) = (&now.webhooks, before.map(|before| &before.webhooks));
        controls.incoming.set_checked(now.incoming_enabled);
        if before.is_none_or(|before| before.port != now.port) {
            controls.port.set_text(&now.port.to_string());
        }

        let (status, is_problem) = match &now.secret {
            SecretState::NotChecked => ("Not checked while disabled", false),
            SecretState::Missing => ("No secret set", now.incoming_enabled),
            SecretState::Configured if now.listening => ("Listening · Secret saved", false),
            SecretState::Configured => ("Secret saved", false),
            SecretState::Unreadable(_) => ("Secret not readable", true),
        };
        let color = if is_problem { ORANGE } else { GRAY };
        self.form.set_color(controls.secret_status, Some(color));
        controls.secret_status.set_text(status);
        controls
            .copy_secret
            .enable(now.secret == SecretState::Configured);

        let secret_issue = match &now.secret {
            SecretState::Unreadable(issue) => Some(issue.as_str()),
            _ => None,
        };
        let issues: Vec<_> = [now.listener_issue.as_deref(), secret_issue]
            .into_iter()
            .flatten()
            .collect();
        controls.incoming_issue.set_text(&issues.join(" "));

        if before.is_none_or(|before| before.targets != now.targets) {
            self.refresh_list(controls, &now.targets);
        }
        self.refresh_outgoing_issue();
        self.refresh_feedback();
    }

    /// A row has no room for a long message, so the selected target's is repeated
    /// below the list. Without a selection it is the first one there is.
    fn refresh_outgoing_issue(&self) {
        let (Some(controls), Some(snapshot)) = (self.controls.get(), self.shown.borrow().clone())
        else {
            return;
        };
        let targets = &snapshot.webhooks.targets;
        let selected = self.selected_target();
        controls.test.enable(selected.is_some());
        controls.remove.enable(selected.is_some());
        let issue = snapshot
            .webhooks
            .targets_issue
            .as_deref()
            .or_else(|| selected.as_ref()?.issue.as_deref())
            .or_else(|| targets.iter().find_map(|target| target.issue.as_deref()));
        controls.outgoing_issue.set_text(issue.unwrap_or_default());
    }

    fn refresh_feedback(&self) {
        let (Some(controls), Some(snapshot)) = (self.controls.get(), self.shown.borrow().clone())
        else {
            return;
        };
        let webhooks = &snapshot.webhooks;
        let color = webhooks.form_issue.as_ref().map(|_| ORANGE);
        self.form.set_color(controls.feedback, color.or(Some(GRAY)));
        let message = webhooks.form_issue.as_deref();
        let lines: Vec<_> = [message.or(webhooks.status_message.as_deref())]
            .into_iter()
            .chain([*self.notice.borrow()])
            .flatten()
            .collect();
        controls.feedback.set_text(&lines.join(" "));
    }

    /// These appear only when they are of use, on their own page.
    fn show_optional_controls(&self) {
        let (Some(controls), Some(snapshot)) = (self.controls.get(), self.shown.borrow().clone())
        else {
            return;
        };
        let general = self.page.get() == Page::General;
        controls
            .retry_phrase
            .show(general && snapshot.rescue_phrase_issue.is_some());
        let unreadable = matches!(snapshot.webhooks.secret, SecretState::Unreadable(_));
        controls.retry_secret.show(!general && unreadable);
        controls
            .reset_list
            .show(!general && snapshot.webhooks.targets_issue.is_some());
    }

    fn refresh_list(&self, controls: &Controls, targets: &[TargetSnapshot]) {
        let list = controls.list;
        let selected = selected_row(list);
        self.updating_list.set(true);
        let rows = list.send(LVM_GETITEMCOUNT, 0, 0) as usize;
        for row in (targets.len()..rows).rev() {
            list.send(LVM_DELETEITEM, row, 0);
        }
        for (row, TargetSnapshot { target, issue }) in targets.iter().enumerate() {
            if row >= rows {
                let item = LVITEMW {
                    iItem: row as i32,
                    ..Default::default()
                };
                list.send(LVM_INSERTITEMW, 0, (&raw const item) as isize);
            }
            let status = match issue {
                Some(issue) => issue,
                None if target.enabled => "Enabled",
                None => "Off",
            };
            let cells = [&target.name, &target.base_url, &target.source_id, status];
            for (column, text) in cells.into_iter().enumerate() {
                let mut text: Vec<u16> = text.encode_utf16().chain([0]).collect();
                let item = LVITEMW {
                    iSubItem: column as i32,
                    pszText: PWSTR(text.as_mut_ptr()),
                    ..Default::default()
                };
                list.send(LVM_SETITEMTEXTW, row, (&raw const item) as isize);
            }
            let state = if target.enabled { CHECKED } else { UNCHECKED };
            set_row_state(list, row, state, LVIS_STATEIMAGEMASK);
        }
        if let Some(row) = selected.filter(|row| *row < targets.len()) {
            set_row_state(list, row, LVIS_SELECTED.0, LVIS_SELECTED);
        }
        self.updating_list.set(false);
    }

    fn resize_columns(&self) {
        if let Some(controls) = self.controls.get() {
            for (index, (_, width)) in COLUMNS.iter().enumerate() {
                let width = self.form.scale(*width) as isize;
                controls.list.send(LVM_SETCOLUMNWIDTH, index, width);
            }
        }
    }

    fn selected_target(&self) -> Option<TargetSnapshot> {
        let row = selected_row(self.controls.get()?.list)?;
        let snapshot = self.shown.borrow().clone()?;
        snapshot.webhooks.targets.get(row).cloned()
    }

    fn on_command(&self, window: HWND, control_id: u16, notification: u32) -> bool {
        let Some(controls) = self.controls.get() else {
            return false;
        };
        if notification != 0 {
            // Only plain clicks matter; edit fields are read when needed.
            return false;
        }
        if i32::from(control_id) == IDCANCEL.0 {
            // SAFETY: this is the thread's own live window.
            let _ = unsafe { DestroyWindow(window) };
            return true;
        }
        self.notice.take();
        let send = |command| self.events.command(command);
        match control_id {
            id::CLEAR_REMOTE => send(Command::ClearRemoteSources),
            id::ARM => send(Command::ArmManually),
            id::LOGIN => send(Command::SetLaunchAtLogin(controls.login.is_checked())),
            id::CIRCLE => send(Command::SetCircleEnabled(controls.circle.is_checked())),
            id::UPDATES => send(Command::SetAutomaticUpdates(controls.updates.is_checked())),
            id::CHECK_UPDATES => self.request(Action::CheckForUpdates),
            id::REPORT => self.request(Action::ReportIssue),
            id::SAVE_PHRASE => send(Command::SaveRescuePhrase(controls.phrase.text())),
            id::RETRY_PHRASE => send(Command::RetryRescuePhrase),
            id::INCOMING => send(Command::SetIncomingWebhooksEnabled(
                controls.incoming.is_checked(),
            )),
            id::APPLY_PORT => send(Command::SetIncomingWebhookPort(controls.port.text())),
            id::SAVE_SECRET => {
                send(Command::SaveIncomingSecret(controls.secret.text()));
                controls.secret.set_text("");
            }
            id::GENERATE_SECRET => {
                self.copy_secret(self.events.ask(Command::GenerateIncomingSecret).flatten());
            }
            id::COPY_SECRET => {
                self.copy_secret(self.events.ask(Command::ReadIncomingSecret).flatten());
            }
            id::RETRY_SECRET => send(Command::RetryIncomingSecret),
            id::TEST | id::REMOVE => {
                if let Some(TargetSnapshot { target, .. }) = self.selected_target() {
                    send(if control_id == id::TEST {
                        Command::TestTarget(target.id)
                    } else {
                        Command::RemoveTarget(target.id)
                    });
                }
            }
            id::RESET_LIST => send(Command::ResetUnreadableTargets),
            id::ADD_TARGET => self.add_target(controls),
            _ => return false,
        }
        self.refresh_feedback();
        true
    }

    fn request(&self, action: Action) {
        self.main.post(app::WM_ACTION, action.id());
    }

    fn copy_secret(&self, secret: Option<String>) {
        // The reason is already on display as a form or secret issue.
        let Some(secret) = secret else {
            return;
        };
        let copied = clipboard::copy_text(self.form.window(), &secret, Sensitivity::Secret);
        self.notice.replace(Some(match copied {
            Ok(()) => "Secret copied to the clipboard.",
            Err(_) => "The secret could not be copied to the clipboard.",
        }));
    }

    fn add_target(&self, controls: &Controls) {
        let target = NewTarget {
            name: controls.target_name.text(),
            base_url: controls.target_url.text(),
            source_id: controls.target_source.text(),
            secret: controls.target_secret.text(),
        };
        let added = self.events.ask(|reply| Command::AddTarget(target, reply));
        if added == Some(true) {
            for field in [
                controls.target_name,
                controls.target_url,
                controls.target_secret,
            ] {
                field.set_text("");
            }
        }
    }

    fn on_notify(&self, lparam: LPARAM) {
        let Some(controls) = self.controls.get() else {
            return;
        };
        // SAFETY: every `WM_NOTIFY` starts with this header.
        let header = unsafe { *(lparam.0 as *const NMHDR) };
        if header.hwndFrom == controls.tabs.handle() && header.code == TCN_SELCHANGE {
            let is_webhooks = controls.tabs.send(TCM_GETCURSEL, 0, 0) == Page::Webhooks as isize;
            self.show_page(if is_webhooks {
                Page::Webhooks
            } else {
                Page::General
            });
        }
        if header.hwndFrom != controls.list.handle()
            || header.code != LVN_ITEMCHANGED
            || self.updating_list.get()
        {
            return;
        }
        // SAFETY: a list view sends this structure with `LVN_ITEMCHANGED`.
        let change = unsafe { *(lparam.0 as *const NMLISTVIEW) };
        let checkbox = change.uNewState & LVIS_STATEIMAGEMASK.0;
        let checkbox_changed = checkbox != change.uOldState & LVIS_STATEIMAGEMASK.0;
        let snapshot = self.shown.borrow().clone();
        if checkbox_changed
            && checkbox != 0
            && let Some(changed) = snapshot
                .as_ref()
                .and_then(|now| now.webhooks.targets.get(change.iItem as usize))
        {
            let command = Command::SetTargetEnabled(changed.target.id, checkbox == CHECKED);
            self.events.command(command);
        }
        self.refresh_outgoing_issue();
    }
}

impl WindowHandler for SettingsWindow {
    fn on_message(
        &self,
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        match message {
            WM_COMMAND => {
                let (control_id, notification) = command(wparam);
                self.on_command(window, control_id, notification)
                    .then_some(LRESULT(0))
            }
            WM_NOTIFY => {
                self.on_notify(lparam);
                None
            }
            WM_DPICHANGED => {
                let result = self.form.on_message(message, wparam, lparam);
                self.resize_columns();
                result
            }
            _ => self.form.on_message(message, wparam, lparam),
        }
    }
}

fn selected_row(list: Control) -> Option<usize> {
    let row = list.send(LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
    usize::try_from(row).ok()
}

fn set_row_state(list: Control, row: usize, state: u32, mask: LIST_VIEW_ITEM_STATE_FLAGS) {
    let item = LVITEMW {
        state: LIST_VIEW_ITEM_STATE_FLAGS(state),
        stateMask: mask,
        ..Default::default()
    };
    list.send(LVM_SETITEMSTATE, row, (&raw const item) as isize);
}

/// Creates every control. The order is also the keyboard's tab order.
fn build(form: &Form) -> Result<Controls> {
    let caption = |text: &str, area| form.styled_label(text, area, FontKind::Body, Some(GRAY));
    let issue = |area| form.styled_label("", area, FontKind::Body, Some(ORANGE));

    let tabs = form.add(
        WC_TABCONTROLW,
        "",
        0,
        rect(8, 8, 584, 26),
        FontKind::Body,
        WS_TABSTOP.0,
        0,
    )?;
    for (index, title) in ["General", "Webhooks"].into_iter().enumerate() {
        let mut title: Vec<u16> = title.encode_utf16().chain([0]).collect();
        let item = TCITEMW {
            mask: TCIF_TEXT,
            pszText: PWSTR(title.as_mut_ptr()),
            ..Default::default()
        };
        tabs.send(TCM_INSERTITEMW, index, (&raw const item) as isize);
    }

    // General
    let status_heading = form.heading("Status", rect(16, 46, 200, 18))?;
    let input_label = form.label("Input", rect(16, 70, 110, 18))?;
    let input = form.label("", rect(130, 70, 454, 34))?;
    let manual_label = form.label("Manual arm", rect(16, 108, 110, 18))?;
    let manual = form.label("", rect(130, 108, 454, 18))?;
    let remote_label = form.label("Remote triggers", rect(16, 132, 110, 18))?;
    let remote = form.label("", rect(130, 132, 296, 34))?;
    let clear_remote = form.button(
        id::CLEAR_REMOTE,
        "Clear remote triggers",
        rect(436, 128, 148, 26),
    )?;
    let arm = form.button(
        id::ARM,
        "Arm now — until circle or rescue phrase",
        rect(16, 170, 270, 28),
    )?;

    let general_heading = form.heading("General", rect(16, 212, 200, 18))?;
    let login = form.checkbox(id::LOGIN, "Start CatGuard at login", rect(16, 234, 568, 20))?;
    let circle = form.checkbox(
        id::CIRCLE,
        "Allow a pointer circle to bypass",
        rect(16, 258, 568, 20),
    )?;
    let circle_caption = caption(
        "A circle works with an ordinary mouse or touchpad. If a remote trigger is still \
         active after a bypass, CatGuard re-arms after five continuous minutes without \
         physical input.",
        rect(34, 280, 550, 34),
    )?;
    let updates = form.checkbox(
        id::UPDATES,
        "Install updates automatically",
        rect(16, 318, 568, 20),
    )?;
    let check_updates = form.button(
        id::CHECK_UPDATES,
        "Check for Updates…",
        rect(16, 344, 150, 26),
    )?;
    let report = form.button(id::REPORT, "Report Issue…", rect(174, 344, 120, 26))?;

    let phrase_heading = form.heading("Fallback rescue phrase", rect(16, 386, 300, 18))?;
    let phrase = form.edit(
        id::PHRASE,
        EditKind::SingleLine,
        "4–32 letters",
        rect(16, 408, 300, 24),
    )?;
    let save_phrase = form.button(id::SAVE_PHRASE, "Save", rect(324, 407, 90, 26))?;
    let phrase_caption = caption(
        "Type these 4–32 letters on the guarded keyboard to bypass. A fresh install uses \
         “catguard”.",
        rect(16, 438, 568, 18),
    )?;
    let phrase_issue = issue(rect(16, 460, 440, 50))?;
    let retry_phrase = form.button(id::RETRY_PHRASE, "Retry", rect(464, 460, 120, 26))?;
    let message = caption("", rect(16, 512, 568, 34))?;

    // Webhooks
    let incoming_heading = form.heading("Incoming", rect(16, 46, 200, 18))?;
    let incoming = form.checkbox(
        id::INCOMING,
        "Accept incoming webhooks (HMAC-SHA256)",
        rect(16, 68, 568, 20),
    )?;
    let port_label = form.label("Listen port", rect(16, 98, 90, 18))?;
    let port = form.edit(id::PORT, EditKind::SingleLine, "", rect(110, 95, 70, 24))?;
    let apply_port = form.button(id::APPLY_PORT, "Apply Port", rect(188, 94, 100, 26))?;
    let secret_status = caption("", rect(300, 98, 284, 18))?;
    let secret_label = form.label("Shared secret", rect(16, 130, 90, 18))?;
    let secret = form.edit(
        id::SECRET,
        EditKind::Password,
        "Paste a secret of at least 16 characters",
        rect(110, 127, 350, 24),
    )?;
    let save_secret = form.button(id::SAVE_SECRET, "Save Secret", rect(468, 126, 116, 26))?;
    let generate_secret = form.button(
        id::GENERATE_SECRET,
        "Generate && Copy Secret",
        rect(110, 158, 170, 26),
    )?;
    let copy_secret = form.button(id::COPY_SECRET, "Copy Secret", rect(288, 158, 110, 26))?;
    let retry_secret = form.button(id::RETRY_SECRET, "Retry", rect(406, 158, 90, 26))?;
    let incoming_issue = issue(rect(16, 188, 568, 34))?;

    let outgoing_heading = form.heading("Outgoing", rect(16, 228, 200, 18))?;
    let outgoing_caption = caption(
        "Targets follow Manual Arm on this PC. Incoming webhooks are never passed on.",
        rect(16, 248, 568, 18),
    )?;
    let list = build_list(form)?;
    let test = form.button(id::TEST, "Test", rect(16, 372, 80, 26))?;
    let remove = form.button(id::REMOVE, "Remove", rect(102, 372, 80, 26))?;
    let reset_list = form.button(id::RESET_LIST, "Reset List", rect(188, 372, 90, 26))?;
    let outgoing_issue = issue(rect(16, 402, 568, 34))?;

    let add_heading = form.heading("Add outgoing target", rect(16, 440, 300, 18))?;
    let field = |kind, hint, area| form.edit(id::TARGET_FIELD, kind, hint, area);
    let target_name = field(
        EditKind::SingleLine,
        "Name, such as Brunnr",
        rect(16, 462, 184, 24),
    )?;
    let target_source = field(EditKind::SingleLine, "Source ID", rect(208, 462, 184, 24))?;
    target_source.set_text(&default_source_id(&system::computer_name()));
    let target_secret = field(EditKind::Password, "Shared secret", rect(400, 462, 184, 24))?;
    let target_url = field(
        EditKind::SingleLine,
        "Address, such as http://brunnr.local:38471",
        rect(16, 492, 444, 24),
    )?;
    let add_target = form.button(id::ADD_TARGET, "Add Target", rect(468, 491, 116, 26))?;
    let feedback = caption("", rect(16, 520, 568, 30))?;

    Ok(Controls {
        tabs,
        general: vec![
            status_heading,
            input_label,
            input,
            manual_label,
            manual,
            remote_label,
            remote,
            clear_remote,
            arm,
            general_heading,
            login,
            circle,
            circle_caption,
            updates,
            check_updates,
            report,
            phrase_heading,
            phrase,
            save_phrase,
            phrase_caption,
            phrase_issue,
            message,
        ],
        webhooks: vec![
            incoming_heading,
            incoming,
            port_label,
            port,
            apply_port,
            secret_status,
            secret_label,
            secret,
            save_secret,
            generate_secret,
            copy_secret,
            incoming_issue,
            outgoing_heading,
            outgoing_caption,
            list,
            test,
            remove,
            outgoing_issue,
            add_heading,
            target_name,
            target_source,
            target_secret,
            target_url,
            add_target,
            feedback,
        ],
        input,
        manual,
        remote,
        clear_remote,
        arm,
        login,
        circle,
        updates,
        phrase,
        phrase_issue,
        retry_phrase,
        message,
        incoming,
        port,
        secret_status,
        secret,
        copy_secret,
        retry_secret,
        incoming_issue,
        list,
        test,
        remove,
        reset_list,
        outgoing_issue,
        target_name,
        target_source,
        target_secret,
        target_url,
        feedback,
    })
}

fn build_list(form: &Form) -> Result<Control> {
    let list = form.add(
        WC_LISTVIEWW,
        "Outgoing targets",
        0,
        rect(16, 270, 568, 96),
        FontKind::Body,
        LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS | LVS_NOSORTHEADER | WS_TABSTOP.0,
        WS_EX_CLIENTEDGE.0,
    )?;
    let extended = LVS_EX_CHECKBOXES | LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
    list.send(LVM_SETEXTENDEDLISTVIEWSTYLE, 0, extended as isize);
    for (index, (title, _)) in COLUMNS.into_iter().enumerate() {
        let title = HSTRING::from(title);
        let column = LVCOLUMNW {
            mask: LVCF_TEXT,
            pszText: PWSTR(title.as_ptr().cast_mut()),
            ..Default::default()
        };
        list.send(LVM_INSERTCOLUMNW, index, (&raw const column) as isize);
    }
    Ok(list)
}
