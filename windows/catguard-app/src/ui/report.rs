//! The Report Issue window.

use super::dialogs;
use super::form::{Control, EditKind, FontKind, Form, GRAY, RED, command, rect};
use super::window::WindowHandler;
use crate::build_info;
use crate::platform::clipboard::{self, Sensitivity};
use crate::platform::clock::WindowsClock;
use crate::platform::poster::Poster;
use catguard_core::coordinator::Command;
use catguard_core::issue::client::IssueIntakeClient;
use catguard_core::issue::model::{Blocked, IssueReportModel, Submission};
use catguard_core::issue::report::MESSAGE_LIMIT;
use catguard_core::runtime::EventSender;
use catguard_core::session::LocalClock;
use std::cell::{Cell, OnceCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::SystemTime;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, EN_CHANGE, IDCANCEL, SetTimer, WM_COMMAND, WM_DESTROY, WM_TIMER,
};
use windows::core::Result;

mod id {
    pub const SUMMARY: u16 = 100;
    pub const DESCRIPTION: u16 = 101;
    pub const REPLY_TO: u16 = 102;
    pub const DIAGNOSTICS: u16 = 103;
    pub const PREVIEW: u16 = 104;
    pub const COPY_REPORT: u16 = 105;
    pub const COPY_DIAGNOSTICS: u16 = 106;
    pub const GITHUB: u16 = 107;
    pub const RESTORE: u16 = 108;
    pub const CANCEL: u16 = 109;
    pub const SEND: u16 = 110;
    pub const NEW_REPORT: u16 = 111;
    pub const REPORT_ID: u16 = 112;
}

/// The draft outlives the window, so closing it by accident loses nothing. The
/// submission thread shares it, and nobody holds the lock while waiting.
pub type SharedModel = Arc<Mutex<IssueReportModel>>;

pub struct ReportWindow {
    form: Form,
    model: SharedModel,
    client: IssueIntakeClient,
    events: EventSender,
    /// Notified, with this message, when a submission changed the model.
    main: Poster,
    changed_message: u32,
    controls: OnceCell<Controls>,
    notice: Cell<Option<&'static str>>,
    /// Set while the program itself fills in the fields.
    filling: Cell<bool>,
}

struct Controls {
    editor: Vec<Control>,
    confirmation: Vec<Control>,

    summary: Control,
    description: Control,
    counter: Control,
    reply_to: Control,
    diagnostics: Control,
    preview: Control,
    notice: Control,
    copy_report: Control,
    copy_diagnostics: Control,
    github: Control,
    restore: Control,
    progress: Control,
    cancel: Control,
    send: Control,
    report_id: Control,
}

impl ReportWindow {
    /// Creates the hidden window.
    pub fn create(
        main: Poster,
        changed_message: u32,
        events: EventSender,
        client: IssueIntakeClient,
        model: SharedModel,
    ) -> Result<Rc<Self>> {
        let this = Rc::new(Self {
            form: Form::new(600, 556),
            model,
            client,
            events,
            main,
            changed_message,
            controls: OnceCell::new(),
            notice: Cell::default(),
            filling: Cell::new(false),
        });
        let window = this.form.create_window("Report Issue", this.clone())?;
        let context = this.model().context().clone();
        let sent = format!(
            "Always sent: CatGuard {} · {}. Sent to FireFun Games.",
            context.app_version, context.os
        );
        let controls = build(&this.form, &sent)?;
        assert!(
            this.controls.set(controls).is_ok(),
            "the window was just created"
        );
        // Waiting periods end without any other event.
        // SAFETY: the timer belongs to this window and ends with it.
        unsafe { SetTimer(Some(window), 1, 1_000, None) };
        this.fill_in();
        Ok(this)
    }

    pub fn form(&self) -> &Form {
        &self.form
    }

    fn model(&self) -> MutexGuard<'_, IssueReportModel> {
        lock(&self.model)
    }

    /// Copies the draft into the fields.
    fn fill_in(&self) {
        let Some(controls) = self.controls.get() else {
            return;
        };
        let draft = self.model().draft.clone();
        self.filling.set(true);
        controls.summary.set_text(&draft.summary);
        controls
            .description
            .set_text(&draft.message.replace('\n', "\r\n"));
        controls.reply_to.set_text(&draft.reply_to);
        controls
            .diagnostics
            .set_checked(draft.diagnostics.is_some());
        self.filling.set(false);
        self.refresh();
    }

    /// Copies the fields into the draft.
    fn read_fields(&self) {
        let (Some(controls), false) = (self.controls.get(), self.filling.get()) else {
            return;
        };
        let summary = controls.summary.text();
        let message = controls.description.text().replace("\r\n", "\n");
        let reply_to = controls.reply_to.text();
        let mut model = self.model();
        if model.is_submitting() || model.submitted_id().is_some() {
            return;
        }
        model.draft.summary = summary;
        model.draft.message = message;
        model.draft.reply_to = reply_to;
        drop(model);
        self.notice.take();
        self.refresh();
    }

    /// Shows the model's state. The model must not be locked by the caller, because
    /// changing a control can call back into this window.
    pub fn refresh(&self) {
        let Some(controls) = self.controls.get() else {
            return;
        };
        let now = SystemTime::now();
        let model = self.model();
        let submitting = model.is_submitting();
        let submitted = model.submitted_id();
        let blocked = model.blocked(now);
        let duplicate = model.is_duplicate_blocked(now);
        let length = model.draft.message_length();
        let diagnostics = model.draft.diagnostics.clone();
        let fallback = model.shows_fallback();
        let can_restore = model.can_restore_previous_details();
        let model_notice = model.notice().map(str::to_owned);
        let title = model.submit_title();
        drop(model);

        let editing = submitted.is_none();
        for control in &controls.editor {
            control.show(editing);
        }
        for control in &controls.confirmation {
            control.show(!editing);
        }
        if let Some(report_id) = submitted {
            controls
                .report_id
                .set_text(&format!("Report ID: {report_id}"));
        }

        for field in [
            controls.summary,
            controls.description,
            controls.reply_to,
            controls.diagnostics,
        ] {
            field.enable(!submitting);
        }
        let too_long = length > MESSAGE_LIMIT;
        self.form
            .set_color(controls.counter, Some(if too_long { RED } else { GRAY }));
        controls
            .counter
            .set_text(&format!("{length} / 4,000 UTF-16 code units"));
        controls.preview.set_text(&match &diagnostics {
            Some(text) => text.replace('\n', "\r\n"),
            None => {
                "Turn on diagnostic logs to review the exact text that would be sent.".to_owned()
            }
        });

        let waiting = blocked.as_ref().map(|blocked| match blocked {
            Blocked::Because(reason) => reason.clone(),
            Blocked::RetryAt(at) => {
                let at = WindowsClock.local(*at);
                format!(
                    "You can try again at {:02}:{:02}:{:02}.",
                    at.hour, at.minute, at.second
                )
            }
        });
        let notices: Vec<_> = [model_notice, waiting, self.notice.get().map(str::to_owned)]
            .into_iter()
            .flatten()
            .collect();
        controls.notice.set_text(&notices.join(" "));

        controls.copy_report.show(editing && fallback);
        controls.github.show(editing && fallback);
        controls
            .copy_diagnostics
            .show(editing && fallback && diagnostics.is_some());
        controls.restore.show(editing && can_restore && !submitting);
        controls.progress.show(editing && submitting);
        controls.cancel.show(editing && submitting);
        controls.send.show(editing && !submitting);
        controls
            .send
            .set_text(if duplicate { "New Report" } else { title });
        controls
            .send
            .enable(duplicate || (blocked.is_none() && length > 0));
    }

    fn on_command(&self, window: HWND, control_id: u16, notification: u32) -> bool {
        if notification == EN_CHANGE {
            self.read_fields();
            return true;
        }
        if notification != 0 {
            return false;
        }
        match control_id {
            id::DIAGNOSTICS => self.toggle_diagnostics(),
            id::COPY_REPORT => {
                let report = self.model().report_for_clipboard();
                self.copy(&report, "Report copied.");
            }
            id::COPY_DIAGNOSTICS => {
                let diagnostics = self.model().draft.diagnostics.clone();
                if let Some(diagnostics) = diagnostics {
                    self.copy(&diagnostics, "Diagnostics copied.");
                }
            }
            id::GITHUB => {
                dialogs::open_link(window, &format!("{}/issues", build_info::REPOSITORY_URL));
            }
            id::RESTORE => {
                self.model().restore_previous_details();
                self.notice.take();
                self.fill_in();
            }
            id::CANCEL => {
                self.model().cancel();
                self.refresh();
            }
            id::SEND => {
                self.notice.take();
                if self.model().is_duplicate_blocked(SystemTime::now()) {
                    self.start_new_report();
                } else {
                    self.submit();
                }
            }
            id::NEW_REPORT => self.start_new_report(),
            id if i32::from(id) == IDCANCEL.0 => {
                // SAFETY: this is the thread's own live window.
                let _ = unsafe { DestroyWindow(window) };
            }
            _ => return false,
        }
        true
    }

    fn toggle_diagnostics(&self) {
        let Some(controls) = self.controls.get() else {
            return;
        };
        let wanted = controls.diagnostics.is_checked();
        let context = self.model().context().clone();
        let diagnostics = wanted
            .then(|| {
                self.events
                    .ask(|reply| Command::Diagnostics(context, reply))
            })
            .flatten();
        self.notice.set(
            (wanted && diagnostics.is_none())
                .then_some("Diagnostics couldn’t be prepared. You can still send the report."),
        );
        controls.diagnostics.set_checked(diagnostics.is_some());
        self.model().draft.diagnostics = diagnostics;
        self.refresh();
    }

    fn copy(&self, text: &str, confirmation: &'static str) {
        let copied = clipboard::copy_text(self.form.window(), text, Sensitivity::Ordinary);
        self.notice.set(Some(match copied {
            Ok(()) => confirmation,
            Err(_) => "Couldn’t copy to the clipboard.",
        }));
        self.refresh();
    }

    fn start_new_report(&self) {
        self.notice.take();
        self.model().start_new_report();
        self.fill_in();
    }

    fn submit(&self) {
        let submission = self.model().begin_submission(SystemTime::now());
        if let Some(submission) = submission {
            let (model, client) = (Arc::clone(&self.model), self.client.clone());
            let (main, changed_message) = (self.main, self.changed_message);
            let started = thread::Builder::new()
                .name("issue-report".to_owned())
                .spawn({
                    let submission = submission.clone();
                    move || {
                        run(&client, &model, &submission);
                        main.post(changed_message, 0);
                    }
                });
            if started.is_err() {
                self.model().cancel();
            }
        }
        self.refresh();
    }
}

fn run(client: &IssueIntakeClient, model: &SharedModel, submission: &Submission) {
    let result = client.submit(&submission.report, &submission.cancelled, &mut |now| {
        lock(model).will_post(submission, now)
    });
    lock(model).finish(submission, result);
}

fn lock(model: &SharedModel) -> MutexGuard<'_, IssueReportModel> {
    model.lock().unwrap_or_else(PoisonError::into_inner)
}

impl WindowHandler for ReportWindow {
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
            WM_TIMER => {
                self.refresh();
                Some(LRESULT(0))
            }
            WM_DESTROY => {
                self.model().cancel();
                None
            }
            _ => self.form.on_message(message, wparam, lparam),
        }
    }
}

/// Creates every control. The order is also the keyboard's tab order.
fn build(form: &Form, always_sent: &str) -> Result<Controls> {
    let caption = |text: &str, area| form.styled_label(text, area, FontKind::Body, Some(GRAY));

    let summary_label = form.label("Summary (optional)", rect(16, 12, 568, 18))?;
    let summary = form.edit(id::SUMMARY, EditKind::SingleLine, "", rect(16, 32, 568, 24))?;
    let description_label = form.label("Description (required)", rect(16, 64, 568, 18))?;
    let description = form.edit(
        id::DESCRIPTION,
        EditKind::MultiLine,
        "",
        rect(16, 84, 568, 116),
    )?;
    let counter = caption("", rect(16, 204, 568, 18))?;
    let reply_label = form.label("Reply email (optional)", rect(16, 228, 568, 18))?;
    let reply_to = form.edit(
        id::REPLY_TO,
        EditKind::SingleLine,
        "",
        rect(16, 248, 568, 24),
    )?;
    let diagnostics = form.checkbox(
        id::DIAGNOSTICS,
        "Include diagnostic logs",
        rect(16, 284, 568, 20),
    )?;
    let sent = caption(always_sent, rect(34, 304, 550, 18))?;
    let preview = form.edit(
        id::PREVIEW,
        EditKind::ReadOnlyMultiLine,
        "",
        rect(16, 328, 568, 90),
    )?;
    let notice = form.label("", rect(16, 426, 568, 50))?;
    let copy_report = form.button(id::COPY_REPORT, "Copy Report", rect(16, 482, 110, 26))?;
    let github = form.button(
        id::GITHUB,
        "Open Public GitHub Issues",
        rect(134, 482, 180, 26),
    )?;
    let copy_diagnostics = form.button(
        id::COPY_DIAGNOSTICS,
        "Copy Diagnostics",
        rect(322, 482, 130, 26),
    )?;
    let restore = form.button(
        id::RESTORE,
        "Restore Previous Details",
        rect(16, 516, 180, 28),
    )?;
    let progress = caption("Submitting report…", rect(16, 521, 300, 18))?;
    let cancel = form.button(id::CANCEL, "Cancel", rect(434, 516, 150, 28))?;
    let send = form.button(id::SEND, "Send Report", rect(434, 516, 150, 28))?;

    let submitted =
        form.centered_label("Report submitted", rect(50, 180, 500, 40), FontKind::Title)?;
    let report_id = form.edit(
        id::REPORT_ID,
        EditKind::SelectableLabel,
        "",
        rect(50, 232, 500, 20),
    )?;
    let new_report = form.button(id::NEW_REPORT, "New Report", rect(225, 270, 150, 28))?;

    Ok(Controls {
        editor: vec![
            summary_label,
            summary,
            description_label,
            description,
            counter,
            reply_label,
            reply_to,
            diagnostics,
            sent,
            preview,
            notice,
        ],
        confirmation: vec![submitted, report_id, new_report],
        summary,
        description,
        counter,
        reply_to,
        diagnostics,
        preview,
        notice,
        copy_report,
        copy_diagnostics,
        github,
        restore,
        progress,
        cancel,
        send,
        report_id,
    })
}
