//! The state behind the Report Issue window: the draft, its retry identity, and
//! what the user may do next. Contains no UI and starts no threads.

use super::client::{FailureReason, IssueIntakeFailure, SubmitError};
use super::report::{
    IssueReport, IssueReportContext, IssueReportDetails, IssueReportDraft, IssueReportValidation,
    PROJECT, format_id, trim,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

/// How long the service remembers a report ID, minus a safety margin.
const RETRY_WINDOW: Duration = Duration::from_secs(23 * 60 * 60);

struct Attempt {
    report: IssueReport,
    first_post_at: Option<SystemTime>,
    failure: Option<IssueIntakeFailure>,
}

impl Attempt {
    fn retry_deadline(&self) -> Option<SystemTime> {
        Some(self.first_post_at? + RETRY_WINDOW)
    }

    /// The service refuses only this exact payload during its cooldown.
    fn active_duplicate(&self, now: SystemTime) -> Option<IssueIntakeFailure> {
        self.failure.filter(|failure| {
            failure.reason == FailureReason::DuplicateReport
                && failure.retry_at.is_none_or(|at| now < at)
        })
    }
}

/// Handed to the thread that performs the submission.
#[derive(Clone)]
pub struct Submission {
    pub report: IssueReport,
    pub cancelled: Arc<AtomicBool>,
    attempt: usize,
}

/// Why sending is not possible right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    Because(String),
    RetryAt(SystemTime),
}

pub struct IssueReportModel {
    pub draft: IssueReportDraft,
    context: IssueReportContext,
    attempts: Vec<Attempt>,
    last_attempt: Option<usize>,
    new_report_id: Uuid,
    retry_not_before: Option<SystemTime>,
    in_flight: Option<Submission>,
    submitted: Option<Uuid>,
    notice: Option<String>,
    submission_failed: bool,
}

impl IssueReportModel {
    pub fn new(context: IssueReportContext) -> Self {
        Self {
            draft: IssueReportDraft::default(),
            context,
            attempts: Vec::new(),
            last_attempt: None,
            new_report_id: Uuid::new_v4(),
            retry_not_before: None,
            in_flight: None,
            submitted: None,
            notice: None,
            submission_failed: false,
        }
    }

    pub fn context(&self) -> &IssueReportContext {
        &self.context
    }

    pub fn is_submitting(&self) -> bool {
        self.in_flight.is_some()
    }

    pub fn submitted_id(&self) -> Option<String> {
        self.submitted.map(format_id)
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn submit_title(&self) -> &'static str {
        match self.current_attempt() {
            Some(attempt) if attempt.first_post_at.is_some() => "Retry",
            None if self.attempts.iter().any(|a| a.first_post_at.is_some()) => "Send as New Report",
            _ => "Send Report",
        }
    }

    pub fn is_duplicate_blocked(&self, now: SystemTime) -> bool {
        self.current_attempt()
            .is_some_and(|attempt| attempt.active_duplicate(now).is_some())
    }

    /// Whether to offer copying the report and opening GitHub Issues.
    pub fn shows_fallback(&self) -> bool {
        let is_duplicate =
            |failure: IssueIntakeFailure| failure.reason == FailureReason::DuplicateReport;
        self.submission_failed
            || self
                .current_attempt()
                .and_then(|attempt| attempt.failure)
                .is_some_and(is_duplicate)
    }

    /// Whether an uploaded report with an unknown outcome can be brought back.
    pub fn can_restore_previous_details(&self) -> bool {
        let Some(previous) = self.last_attempt.map(|index| &self.attempts[index]) else {
            return false;
        };
        let current_id = self.current_attempt().map(|attempt| attempt.report.id);
        previous.first_post_at.is_some()
            && current_id != Some(previous.report.id)
            // Never turn diagnostics back on behind the user's back.
            && (previous.report.details.logs.is_none() || self.draft.diagnostics.is_some())
    }

    pub fn restore_previous_details(&mut self) {
        if !self.can_restore_previous_details() || self.is_submitting() {
            return;
        }
        let Some(index) = self.last_attempt else {
            return;
        };
        let details = self.attempts[index].report.details.clone();
        self.draft = IssueReportDraft {
            summary: details.summary.unwrap_or_default(),
            message: details.message,
            reply_to: details.reply_to.unwrap_or_default(),
            diagnostics: details.logs,
        };
    }

    pub fn blocked(&self, now: SystemTime) -> Option<Blocked> {
        let because = |failure: IssueIntakeFailure| Some(Blocked::Because(failure.to_string()));
        let attempt = self.current_attempt();
        if let Some(attempt) = attempt {
            if let Some(duplicate) = attempt.active_duplicate(now) {
                return because(duplicate);
            }
            if attempt.retry_deadline().is_some_and(|at| now >= at) {
                return because(IssueIntakeFailure::new(FailureReason::RetryWindowExpired));
            }
            if let Some(failure) = attempt.failure
                && failure.reason == FailureReason::Conflict
            {
                return because(failure);
            }
        }
        let attempt_retry = attempt.and_then(|a| a.failure).and_then(|f| f.retry_at);
        self.retry_not_before
            .max(attempt_retry)
            .filter(|at| now < *at)
            .map(Blocked::RetryAt)
    }

    /// Validates the draft and starts an attempt. The caller runs it and then
    /// reports back with [`Self::finish`].
    pub fn begin_submission(&mut self, now: SystemTime) -> Option<Submission> {
        if self.is_submitting() || self.submitted.is_some() || self.blocked(now).is_some() {
            return None;
        }
        let details = match IssueReportDetails::new(&self.draft, &self.context) {
            Ok(details) => details,
            Err(error) => {
                self.notice = Some(error.to_string());
                // The user cannot fix these two, so offer another way.
                self.submission_failed |= matches!(
                    error,
                    IssueReportValidation::AppVersion | IssueReportValidation::Os
                );
                return None;
            }
        };
        let attempt = self.attempt_index(&details).unwrap_or_else(|| {
            let id = std::mem::replace(&mut self.new_report_id, Uuid::new_v4());
            self.attempts.push(Attempt {
                report: IssueReport { id, details },
                first_post_at: None,
                failure: None,
            });
            self.attempts.len() - 1
        });
        self.last_attempt = Some(attempt);
        self.notice = None;
        let submission = Submission {
            report: self.attempts[attempt].report.clone(),
            cancelled: Arc::default(),
            attempt,
        };
        self.in_flight = Some(submission.clone());
        Some(submission)
    }

    /// Call right before each upload.
    pub fn will_post(
        &mut self,
        submission: &Submission,
        now: SystemTime,
    ) -> Result<(), SubmitError> {
        if !self.is_current(submission) {
            return Err(SubmitError::Cancelled);
        }
        let attempt = &mut self.attempts[submission.attempt];
        if attempt.retry_deadline().is_some_and(|at| now >= at) {
            return Err(IssueIntakeFailure::new(FailureReason::RetryWindowExpired).into());
        }
        attempt.first_post_at.get_or_insert(now);
        Ok(())
    }

    /// Records the outcome. Ignored after the submission was cancelled.
    pub fn finish(&mut self, submission: &Submission, result: Result<(), SubmitError>) {
        if !self.is_current(submission) {
            return;
        }
        match result {
            Ok(()) => {
                self.in_flight = None;
                self.submitted = Some(submission.report.id);
            }
            Err(SubmitError::Cancelled) => self.cancel(),
            Err(SubmitError::Failed(failure)) => {
                self.in_flight = None;
                self.submission_failed = true;
                self.attempts[submission.attempt].failure = Some(failure);
                if failure.reason != FailureReason::DuplicateReport {
                    self.retry_not_before = self.retry_not_before.max(failure.retry_at);
                }
                // `blocked` already explains these.
                let explained = matches!(
                    failure.reason,
                    FailureReason::Conflict
                        | FailureReason::DuplicateReport
                        | FailureReason::RetryWindowExpired
                );
                if !explained {
                    self.notice = Some(failure.to_string());
                }
            }
        }
    }

    /// Abandons the running submission at once. Its thread may still be waiting
    /// for a reply, so an upload that already started has an unknown outcome.
    pub fn cancel(&mut self) {
        let Some(submission) = self.in_flight.take() else {
            return;
        };
        submission.cancelled.store(true, Ordering::Relaxed);
        self.submission_failed = true;
        let uploaded = self.attempts[submission.attempt].first_post_at.is_some();
        let notice = if uploaded {
            "Submission was cancelled. Retry this report to check whether it went through."
        } else {
            "Submission was cancelled. Your draft is still here."
        };
        self.notice = Some(notice.to_owned());
    }

    pub fn start_new_report(&mut self) {
        let is_duplicate = self
            .current_attempt()
            .and_then(|attempt| attempt.failure)
            .is_some_and(|failure| failure.reason == FailureReason::DuplicateReport);
        if self.is_submitting() || (self.submitted.is_none() && !is_duplicate) {
            return;
        }
        if self.submitted.take().is_some() {
            self.attempts.clear();
        }
        self.draft = IssueReportDraft::default();
        self.last_attempt = None;
        self.notice = None;
        self.submission_failed = false;
    }

    /// For pasting into a public issue, so it leaves out the reply address and
    /// the diagnostics.
    pub fn report_for_clipboard(&self) -> String {
        let id = self
            .current_attempt()
            .map_or(self.new_report_id, |attempt| attempt.report.id);
        let mut lines = vec![
            format!("Project: {PROJECT}"),
            format!("Version: {}", self.context.app_version),
            format!("OS: {}", self.context.os),
            format!("Report ID: {}", format_id(id)),
        ];
        let summary = trim(&self.draft.summary);
        if !summary.is_empty() {
            lines.push(format!("Summary: {summary}"));
        }
        lines.push(String::new());
        lines.push(self.draft.message.clone());
        lines.join("\n")
    }

    fn is_current(&self, submission: &Submission) -> bool {
        self.in_flight
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(&current.cancelled, &submission.cancelled))
    }

    /// The earlier attempt with exactly the current draft's contents.
    fn current_attempt(&self) -> Option<&Attempt> {
        let details = IssueReportDetails::new(&self.draft, &self.context).ok()?;
        self.attempt_index(&details)
            .map(|index| &self.attempts[index])
    }

    fn attempt_index(&self, details: &IssueReportDetails) -> Option<usize> {
        self.attempts
            .iter()
            .rposition(|attempt| attempt.report.details == *details)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::issue::client::IssueIntakeClient;
    use crate::issue::client::testing::{IntakeStub, Reply, challenge, problem};
    use crate::issue::report::testing::context;

    struct Fixture {
        model: IssueReportModel,
        stub: Arc<IntakeStub>,
        now: SystemTime,
    }

    impl Fixture {
        fn new(replies: Vec<Reply>) -> Self {
            let mut model = IssueReportModel::new(context());
            model.draft.message = "Hook stopped.".to_owned();
            Self {
                model,
                stub: IntakeStub::new(replies),
                now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
            }
        }

        /// Returns whether an attempt was allowed to start.
        fn submit(&mut self) -> bool {
            let now = self.now;
            let Some(submission) = self.model.begin_submission(now) else {
                return false;
            };
            let client = IssueIntakeClient::with_clock(self.stub.clone(), Arc::new(move || now));
            let result = client.submit(&submission.report, &submission.cancelled, &mut |at| {
                self.model.will_post(&submission, at)
            });
            self.model.finish(&submission, result);
            true
        }

        fn advance(&mut self, seconds: u64) {
            self.now += Duration::from_secs(seconds);
        }

        fn blocked_text(&self) -> String {
            match self.model.blocked(self.now) {
                Some(Blocked::Because(text)) => text,
                other => panic!("expected an explanation, got {other:?}"),
            }
        }
    }

    #[test]
    fn retry_waits_for_the_cooldown_and_keeps_the_report_id() {
        let mut f = Fixture::new(vec![
            challenge("one"),
            problem(409, "report_pending", Some("37")),
            challenge("two"),
            Reply::Receipt(200),
        ]);
        assert!(f.submit());
        assert!(f.model.shows_fallback());
        assert!(f.model.notice().unwrap().contains("still being delivered"));
        assert_eq!(f.model.draft.message, "Hook stopped.");
        f.advance(36);
        assert!(matches!(f.model.blocked(f.now), Some(Blocked::RetryAt(_))));
        assert!(!f.submit());
        f.advance(1);
        assert_eq!(f.model.submit_title(), "Retry");
        assert!(f.submit());
        let posts = f.stub.posts();
        assert_eq!(posts[0]["reportId"], posts[1]["reportId"]);
        assert_eq!(
            f.model.submitted_id().as_deref(),
            posts[0]["reportId"].as_str()
        );

        f.model.start_new_report();
        assert_eq!(f.model.draft, IssueReportDraft::default());
        assert_eq!(f.model.submitted_id(), None);
    }

    #[test]
    fn clipboard_text_omits_the_reply_address_and_diagnostics() {
        let mut f = Fixture::new(vec![]);
        f.model.draft.summary = " Hook health ".to_owned();
        f.model.draft.reply_to = "private@example.org".to_owned();
        f.model.draft.diagnostics = Some("Protection: unavailable".to_owned());
        let text = f.model.report_for_clipboard();
        assert!(text.starts_with(
            "Project: catguard\nVersion: 0.4.0\nOS: Windows 11 (build 26100)\nReport ID: "
        ));
        assert!(text.ends_with("\nSummary: Hook health\n\nHook stopped."));
        assert!(!text.contains("private@example.org") && !text.contains("unavailable"));
    }

    #[test]
    fn restoring_details_never_re_enables_diagnostics() {
        let mut f = Fixture::new(vec![challenge("one"), Reply::Offline]);
        f.model.draft.diagnostics = Some("old".to_owned());
        assert!(f.submit());
        let before = f.model.report_for_clipboard();

        f.model.draft.diagnostics = None;
        assert!(!f.model.can_restore_previous_details());
        f.model.restore_previous_details();
        assert_eq!(f.model.draft.diagnostics, None);

        f.model.draft.diagnostics = Some("new".to_owned());
        assert!(f.model.can_restore_previous_details());
        f.model.restore_previous_details();
        assert_eq!(f.model.draft.diagnostics.as_deref(), Some("old"));
        assert_eq!(f.model.report_for_clipboard(), before);
    }

    #[test]
    fn changed_details_are_a_new_report_and_uncertain_ones_expire() {
        let mut f = Fixture::new(vec![
            challenge("one"),
            Reply::Offline,
            challenge("two"),
            Reply::Offline,
        ]);
        assert!(f.submit());
        f.model.draft.message = "Another issue.".to_owned();
        assert_eq!(f.model.submit_title(), "Send as New Report");
        assert!(f.submit());
        let posts = f.stub.posts();
        assert_ne!(posts[0]["reportId"], posts[1]["reportId"]);

        f.model.draft.message = "Hook stopped.".to_owned();
        f.advance(23 * 60 * 60);
        assert!(f.blocked_text().contains("outcome"));
        assert!(!f.submit());
    }

    #[test]
    fn conflict_blocks_only_that_payload() {
        let mut f = Fixture::new(vec![
            challenge("one"),
            problem(409, "report_id_conflict", None),
        ]);
        assert!(f.submit());
        assert!(f.blocked_text().contains("already in use"));
        assert!(!f.submit());
        f.model.draft.message = "Another issue.".to_owned();
        assert_eq!(f.model.blocked(f.now), None);
    }

    #[test]
    fn duplicate_blocks_until_its_cooldown_and_offers_a_new_report() {
        let mut f = Fixture::new(vec![
            challenge("one"),
            problem(429, "duplicate_report", Some("30")),
        ]);
        assert!(f.submit());
        assert!(f.model.is_duplicate_blocked(f.now) && f.model.shows_fallback());
        assert!(!f.submit());

        f.model.start_new_report();
        assert!(f.model.draft.message.is_empty() && !f.model.shows_fallback());
        f.model.draft.message = "Hook stopped.".to_owned();
        assert!(f.model.is_duplicate_blocked(f.now));
        f.advance(30);
        assert!(!f.model.is_duplicate_blocked(f.now));
        assert_eq!(f.model.blocked(f.now), None);
    }

    #[test]
    fn invalid_input_is_explained_without_offering_the_fallback() {
        let mut f = Fixture::new(vec![]);
        f.model.draft.reply_to = "invalid".to_owned();
        assert!(!f.submit());
        assert!(f.model.notice().unwrap().contains("email address"));
        assert!(!f.model.shows_fallback());
        assert!(f.stub.methods().is_empty());
    }

    #[test]
    fn cancelling_is_immediate_and_ignores_the_late_result() {
        let mut f = Fixture::new(vec![]);
        let submission = f.model.begin_submission(f.now).unwrap();
        assert!(f.model.is_submitting());
        f.model.will_post(&submission, f.now).unwrap();
        f.model.cancel();
        assert!(submission.cancelled.load(Ordering::Relaxed));
        assert!(!f.model.is_submitting());
        assert!(
            f.model
                .notice()
                .unwrap()
                .contains("check whether it went through")
        );
        assert_eq!(f.model.submit_title(), "Retry");

        f.model.finish(&submission, Ok(()));
        assert_eq!(f.model.submitted_id(), None);
        assert_eq!(
            f.model.will_post(&submission, f.now),
            Err(SubmitError::Cancelled)
        );
    }
}
