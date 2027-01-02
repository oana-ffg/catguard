//! The issue intake protocol: fetch a challenge, solve it, post the report.

use super::proof_of_work;
use super::report::{BodyTooLarge, IssueReport};
use crate::http_client::{HttpRequest, HttpResponse, HttpTransport, Method};
use crate::time_format::{parse_http_date, parse_rfc3339};
use crate::url::Url;
use serde::Deserialize;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

const BASE_URL: &str = "https://issue-intake.firefungames.workers.dev";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// Challenges last five minutes. Leave a margin when the server clock is unknown.
const CHALLENGE_LIFETIME: Duration = Duration::from_secs(300);
const FALLBACK_CHALLENGE_LIFETIME: Duration = Duration::from_secs(270);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerTokenLookup {
    Absent,
    Present(String),
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureReason {
    ExpiredChallenge,
    InvalidChallenge,
    InvalidReport,
    Unauthorized,
    CredentialError,
    Pending,
    Conflict,
    TooLarge,
    UnsupportedMediaType,
    RateLimited,
    DuplicateReport,
    DeliveryFailed,
    Unavailable,
    Network,
    UnexpectedResponse,
    RetryWindowExpired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IssueIntakeFailure {
    pub reason: FailureReason,
    pub retry_at: Option<SystemTime>,
}

impl IssueIntakeFailure {
    pub fn new(reason: FailureReason) -> Self {
        Self {
            reason,
            retry_at: None,
        }
    }

    fn from_response(response: &HttpResponse, now: SystemTime) -> Self {
        use FailureReason as Reason;

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Problem {
            error: String,
            retry_after_seconds: Option<i64>,
        }

        let problem: Option<Problem> = serde_json::from_slice(&response.body).ok();
        let code = problem.as_ref().map(|problem| problem.error.as_str());
        let reason = match (response.status, code) {
            (400, Some("invalid_challenge")) => Reason::InvalidChallenge,
            (400, _) => Reason::InvalidReport,
            (401, _) => Reason::Unauthorized,
            (409, Some("report_pending")) => Reason::Pending,
            (409, Some("report_id_conflict")) => Reason::Conflict,
            (413, _) => Reason::TooLarge,
            (415, _) => Reason::UnsupportedMediaType,
            (429, Some("duplicate_report")) => Reason::DuplicateReport,
            (429, _) => Reason::RateLimited,
            (502, _) => Reason::DeliveryFailed,
            (503, _) => Reason::Unavailable,
            _ => Reason::UnexpectedResponse,
        };
        let after = |seconds: u64| now.checked_add(Duration::from_secs(seconds));
        let default_delay = match reason {
            Reason::Pending | Reason::DeliveryFailed => Some(30),
            Reason::RateLimited => Some(60),
            _ => None,
        };
        let retry_at = response
            .header("retry-after")
            .and_then(|value| match value.trim().parse() {
                Ok(seconds) => after(seconds),
                Err(_) => parse_http_date(value),
            })
            .or_else(|| {
                let seconds = problem.as_ref()?.retry_after_seconds?;
                after(u64::try_from(seconds).ok()?)
            })
            .or_else(|| after(default_delay?));
        Self { reason, retry_at }
    }
}

impl fmt::Display for IssueIntakeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use FailureReason as Reason;
        f.write_str(match self.reason {
            Reason::ExpiredChallenge | Reason::InvalidChallenge => {
                "CatGuard couldn’t complete the submission challenge. Try sending again."
            }
            Reason::InvalidReport => {
                "The reporting service rejected the report. Check the fields and try again."
            }
            Reason::Unauthorized => {
                "The local reporter token was rejected by the reporting service."
            }
            Reason::CredentialError => {
                "Could not read the local reporter token from Windows Credential Manager."
            }
            Reason::Pending => {
                "Your previous submission is still being delivered. Retry when the wait ends."
            }
            Reason::Conflict => {
                "This report ID is already in use with different details. You can copy this report or edit it to send a separate report."
            }
            Reason::TooLarge => {
                "This report exceeds the size limit. Shorten the description or turn off diagnostics before retrying."
            }
            Reason::UnsupportedMediaType => {
                "The reporting service couldn’t read CatGuard’s report format. You can copy the report and use GitHub Issues."
            }
            Reason::RateLimited => {
                "The reporting service received too many requests. Try again after the wait."
            }
            Reason::DuplicateReport => {
                "An identical report was recently submitted or is still being delivered."
            }
            Reason::DeliveryFailed => {
                "The reporting service couldn’t deliver your report. Retry when the wait ends."
            }
            Reason::Unavailable => {
                "The reporting service is temporarily unavailable. Try again later."
            }
            Reason::Network => {
                "CatGuard couldn’t reach the reporting service. Check your connection and try again."
            }
            Reason::UnexpectedResponse => {
                "CatGuard received an unexpected reply from the reporting service. Try again later."
            }
            Reason::RetryWindowExpired => {
                "The outcome of the previous submission is unknown. Use Copy Report or GitHub Issues to follow up."
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    Cancelled,
    Failed(IssueIntakeFailure),
}

impl From<IssueIntakeFailure> for SubmitError {
    fn from(failure: IssueIntakeFailure) -> Self {
        Self::Failed(failure)
    }
}

impl From<BodyTooLarge> for SubmitError {
    fn from(_: BodyTooLarge) -> Self {
        Self::Failed(IssueIntakeFailure::new(FailureReason::TooLarge))
    }
}

struct Challenge {
    token: String,
    difficulty: u32,
    deadline: SystemTime,
}

#[derive(Clone)]
pub struct IssueIntakeClient {
    transport: Arc<dyn HttpTransport>,
    now: Arc<dyn Fn() -> SystemTime + Send + Sync>,
    owner_token: Arc<dyn Fn() -> OwnerTokenLookup + Send + Sync>,
}

impl IssueIntakeClient {
    pub fn new(transport: Arc<dyn HttpTransport>) -> Self {
        Self::with_clock(transport, Arc::new(SystemTime::now))
    }

    pub fn with_clock(
        transport: Arc<dyn HttpTransport>,
        now: Arc<dyn Fn() -> SystemTime + Send + Sync>,
    ) -> Self {
        Self {
            transport,
            now,
            owner_token: Arc::new(|| OwnerTokenLookup::Absent),
        }
    }

    pub fn with_owner_token(
        mut self,
        owner_token: Arc<dyn Fn() -> OwnerTokenLookup + Send + Sync>,
    ) -> Self {
        self.owner_token = owner_token;
        self
    }

    pub fn validate_owner_token(raw: &str) -> Option<String> {
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() || !trimmed.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
            return None;
        }
        Some(trimmed.to_owned())
    }

    /// Submits the report, blocking the calling thread. `will_post` runs right
    /// before each upload and can still veto it.
    pub fn submit(
        &self,
        report: &IssueReport,
        cancelled: &AtomicBool,
        will_post: &mut dyn FnMut(SystemTime) -> Result<(), SubmitError>,
    ) -> Result<(), SubmitError> {
        // Find a report that cannot fit even without a challenge before using one.
        report.body("", "")?;
        let mut refreshed_expired = false;
        let mut retried_invalid = false;
        loop {
            let result = self.attempt(report, cancelled, will_post);
            let Err(SubmitError::Failed(failure)) = result else {
                return result;
            };
            let retry = match failure.reason {
                FailureReason::ExpiredChallenge => &mut refreshed_expired,
                FailureReason::InvalidChallenge
                    if failure.retry_at.is_none_or(|at| at <= (self.now)()) =>
                {
                    &mut retried_invalid
                }
                _ => return result,
            };
            if std::mem::replace(retry, true) {
                return result;
            }
        }
    }

    fn attempt(
        &self,
        report: &IssueReport,
        cancelled: &AtomicBool,
        will_post: &mut dyn FnMut(SystemTime) -> Result<(), SubmitError>,
    ) -> Result<(), SubmitError> {
        let check_cancelled = || {
            if cancelled.load(Ordering::Relaxed) {
                return Err(SubmitError::Cancelled);
            }
            Ok(())
        };
        let check_deadline = |deadline| {
            let now = (self.now)();
            if now < deadline {
                return Ok(now);
            }
            Err(IssueIntakeFailure::new(FailureReason::ExpiredChallenge))
        };

        check_cancelled()?;
        let challenge = self.fetch_challenge()?;
        let nonce = proof_of_work::solve(
            &challenge.token,
            challenge.difficulty,
            challenge.deadline,
            &*self.now,
            cancelled,
        )?;
        let body = report.body(&challenge.token, &nonce)?;
        let post_time = check_deadline(challenge.deadline)?;
        check_cancelled()?;
        will_post(post_time)?;
        check_deadline(challenge.deadline)?;
        self.post(report, body)?;
        Ok(())
    }

    fn fetch_challenge(&self) -> Result<Challenge, IssueIntakeFailure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire {
            token: String,
            difficulty: u32,
            expires_at: String,
        }

        let response = self.send(Method::Get, "/v1/challenge", Vec::new())?;
        let received_at = (self.now)();
        if response.status != 200 {
            return Err(IssueIntakeFailure::from_response(&response, received_at));
        }
        let unexpected = || IssueIntakeFailure::new(FailureReason::UnexpectedResponse);
        let wire: Wire = serde_json::from_slice(&response.body).map_err(|_| unexpected())?;
        let expires_at = parse_rfc3339(&wire.expires_at).ok_or_else(unexpected)?;
        if wire.token.trim().is_empty() || wire.difficulty > proof_of_work::MAX_DIFFICULTY {
            return Err(unexpected());
        }
        // Measure the lifetime on the server's clock: the local one may be wrong.
        let lifetime = match response.header("date").and_then(parse_http_date) {
            Some(server_now) => expires_at
                .duration_since(server_now)
                .unwrap_or_default()
                .min(CHALLENGE_LIFETIME),
            None => FALLBACK_CHALLENGE_LIFETIME,
        };
        Ok(Challenge {
            token: wire.token,
            difficulty: wire.difficulty,
            deadline: received_at + lifetime,
        })
    }

    fn post(&self, report: &IssueReport, body: Vec<u8>) -> Result<(), IssueIntakeFailure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Receipt {
            ok: bool,
            report_id: String,
            duplicate: Option<bool>,
        }

        let response = self.send(Method::Post, "/v1/reports", body)?;
        if !matches!(response.status, 200 | 201) {
            return Err(IssueIntakeFailure::from_response(&response, (self.now)()));
        }
        let accepted = serde_json::from_slice::<Receipt>(&response.body).is_ok_and(|receipt| {
            receipt.ok
                && receipt.report_id.eq_ignore_ascii_case(&report.id_text())
                && (response.status == 201 || receipt.duplicate == Some(true))
        });
        if !accepted {
            return Err(IssueIntakeFailure::new(FailureReason::UnexpectedResponse));
        }
        Ok(())
    }

    fn send(
        &self,
        method: Method,
        path: &str,
        body: Vec<u8>,
    ) -> Result<HttpResponse, IssueIntakeFailure> {
        let mut headers = Vec::new();
        if method == Method::Post {
            headers.push(("Content-Type", "application/json".to_owned()));
            if path == "/v1/reports" {
                match (self.owner_token)() {
                    OwnerTokenLookup::Absent => {}
                    OwnerTokenLookup::Present(raw) => {
                        let token = Self::validate_owner_token(&raw).ok_or_else(|| {
                            IssueIntakeFailure::new(FailureReason::CredentialError)
                        })?;
                        headers.push(("Authorization", format!("Bearer {token}")));
                    }
                    OwnerTokenLookup::Failed => {
                        return Err(IssueIntakeFailure::new(FailureReason::CredentialError));
                    }
                }
            }
        }
        let request = HttpRequest {
            method,
            url: Url::parse(BASE_URL)
                .expect("the service address is valid")
                .with_path(path),
            headers,
            body,
            timeout: REQUEST_TIMEOUT,
            max_response_bytes: MAX_RESPONSE_BYTES,
        };
        self.transport
            .send(&request)
            .map_err(|_| IssueIntakeFailure::new(FailureReason::Network))
    }
}

#[cfg(test)]
pub(super) mod testing {
    use super::*;
    use crate::http_client::TransportError;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// 1970-01-01, so that server timestamps in tests stay readable.
    pub const SERVER_DATE: &str = "Thu, 01 Jan 1970 00:00:00 GMT";

    pub enum Reply {
        Offline,
        Http(HttpResponse),
        /// Accepts whatever report was just posted.
        Receipt(u16),
    }

    pub fn http(status: u16, headers: &[(&str, &str)], body: &str) -> Reply {
        Reply::Http(HttpResponse {
            status,
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: body.as_bytes().to_vec(),
        })
    }

    pub fn challenge(token: &str) -> Reply {
        http(
            200,
            &[],
            &format!(
                r#"{{"token":"{token}","difficulty":0,"expiresAt":"1970-01-01T00:05:00.000Z"}}"#
            ),
        )
    }

    pub fn problem(status: u16, code: &str, retry_after: Option<&str>) -> Reply {
        let headers: Vec<_> = retry_after
            .map(|v| ("retry-after", v))
            .into_iter()
            .collect();
        http(status, &headers, &format!(r#"{{"error":"{code}"}}"#))
    }

    #[derive(Default)]
    pub struct IntakeStub {
        replies: Mutex<VecDeque<Reply>>,
        pub requests: Mutex<Vec<HttpRequest>>,
    }

    impl IntakeStub {
        pub fn new(replies: Vec<Reply>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into()),
                requests: Mutex::default(),
            })
        }

        pub fn methods(&self) -> Vec<Method> {
            let requests = self.requests.lock().unwrap();
            requests.iter().map(|request| request.method).collect()
        }

        pub fn posts(&self) -> Vec<serde_json::Value> {
            let requests = self.requests.lock().unwrap();
            requests
                .iter()
                .filter(|request| request.method == Method::Post)
                .map(|request| serde_json::from_slice(&request.body).unwrap())
                .collect()
        }
    }

    impl HttpTransport for IntakeStub {
        fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            self.requests.lock().unwrap().push(request.clone());
            let reply = self.replies.lock().unwrap().pop_front();
            match reply.expect("an unscripted request") {
                Reply::Offline => Err(TransportError("offline".to_owned())),
                Reply::Http(response) => Ok(response),
                Reply::Receipt(status) => {
                    let posted: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                    let id = posted["reportId"].as_str().unwrap().to_lowercase();
                    let body = format!(r#"{{"ok":true,"reportId":"{id}","duplicate":true}}"#);
                    Ok(HttpResponse {
                        status,
                        body: body.into_bytes(),
                        ..HttpResponse::default()
                    })
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::issue::report::testing::report;
    use FailureReason as Reason;
    use Method::{Get, Post};
    use std::sync::Mutex;

    fn epoch(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn submit_at(stub: &Arc<IntakeStub>, now: SystemTime) -> Result<(), SubmitError> {
        IssueIntakeClient::with_clock(stub.clone(), Arc::new(move || now)).submit(
            &report(None),
            &AtomicBool::new(false),
            &mut |_| Ok(()),
        )
    }

    fn failure(reason: Reason, retry_at: Option<SystemTime>) -> Result<(), SubmitError> {
        Err(SubmitError::Failed(IssueIntakeFailure { reason, retry_at }))
    }

    #[test]
    fn replaces_a_rejected_challenge_once_and_accepts_the_receipt() {
        for status in [200, 201] {
            let stub = IntakeStub::new(vec![
                challenge("old"),
                problem(400, "invalid_challenge", None),
                challenge("fresh"),
                Reply::Receipt(status),
            ]);
            assert_eq!(submit_at(&stub, epoch(0)), Ok(()));
            assert_eq!(stub.methods(), [Get, Post, Get, Post]);
            let posts = stub.posts();
            assert_eq!(posts[0]["challengeToken"], "old");
            assert_eq!(posts[1]["challengeToken"], "fresh");
            assert_eq!(posts[1]["challengeNonce"], "0");
            assert_eq!(posts[0]["reportId"], posts[1]["reportId"]);
            let requests = stub.requests.lock().unwrap();
            assert_eq!(
                requests[1].url.to_string(),
                "https://issue-intake.firefungames.workers.dev/v1/reports"
            );
            assert!(
                requests[1]
                    .headers
                    .contains(&("Content-Type", "application/json".to_owned()))
            );
        }
        let stub = IntakeStub::new(vec![
            challenge("old"),
            problem(400, "invalid_challenge", None),
            challenge("fresh"),
            problem(400, "invalid_challenge", None),
        ]);
        assert_eq!(
            submit_at(&stub, epoch(0)),
            failure(Reason::InvalidChallenge, None)
        );
    }

    #[test]
    fn measures_the_challenge_on_the_server_clock() {
        // The local clock is a day off in both directions of the 1970 server time.
        for now in [epoch(86_400), epoch(4_000_000_000)] {
            let valid = r#"{"token":"t","difficulty":0,"expiresAt":"1970-01-01T00:05:00Z"}"#;
            let stub = IntakeStub::new(vec![
                http(200, &[("date", SERVER_DATE)], valid),
                Reply::Receipt(201),
            ]);
            assert_eq!(submit_at(&stub, now), Ok(()));
        }
        let expired = r#"{"token":"t","difficulty":0,"expiresAt":"1969-12-31T23:59:59Z"}"#;
        let stub = IntakeStub::new(vec![
            http(200, &[("date", SERVER_DATE)], expired),
            challenge("fresh"),
            Reply::Receipt(201),
        ]);
        assert_eq!(submit_at(&stub, epoch(0)), Ok(()));
        assert_eq!(stub.methods(), [Get, Get, Post]);
    }

    #[test]
    fn does_not_post_when_the_challenge_expires_before_upload() {
        for (elapsed, posts_first) in [(269, true), (270, false)] {
            let clock = Arc::new(Mutex::new(epoch(1_000)));
            let mut replies = vec![challenge("first")];
            if !posts_first {
                replies.push(challenge("second"));
            }
            replies.push(Reply::Receipt(201));
            let stub = IntakeStub::new(replies);
            let reader = Arc::clone(&clock);
            let client = IssueIntakeClient::with_clock(
                stub.clone(),
                Arc::new(move || *reader.lock().unwrap()),
            );
            let mut advanced = false;
            let result = client.submit(&report(None), &AtomicBool::new(false), &mut |_| {
                if !std::mem::replace(&mut advanced, true) {
                    *clock.lock().unwrap() += Duration::from_secs(elapsed);
                }
                Ok(())
            });
            assert_eq!(result, Ok(()));
            let expected = if posts_first { "first" } else { "second" };
            assert_eq!(stub.posts()[0]["challengeToken"], expected);
        }
    }

    #[test]
    fn maps_service_errors_without_resubmitting() {
        for (status, code, reason) in [
            (400, "invalid_report", Reason::InvalidReport),
            (409, "report_pending", Reason::Pending),
            (409, "report_id_conflict", Reason::Conflict),
            (413, "body_too_large", Reason::TooLarge),
            (415, "unsupported_media_type", Reason::UnsupportedMediaType),
            (429, "rate_limited", Reason::RateLimited),
            (429, "duplicate_report", Reason::DuplicateReport),
            (502, "delivery_failed", Reason::DeliveryFailed),
            (503, "service_unavailable", Reason::Unavailable),
            (418, "teapot", Reason::UnexpectedResponse),
        ] {
            let stub = IntakeStub::new(vec![challenge("t"), problem(status, code, Some("30"))]);
            assert_eq!(
                submit_at(&stub, epoch(0)),
                failure(reason, Some(epoch(30))),
                "{code}"
            );
            assert_eq!(stub.methods(), [Get, Post]);
        }
    }

    #[test]
    fn retry_time_prefers_the_header_then_json_then_a_default() {
        let limited = |headers: &[(&str, &str)], body: &str| {
            let stub = IntakeStub::new(vec![http(429, headers, body)]);
            match submit_at(&stub, epoch(0)) {
                Err(SubmitError::Failed(failure)) => failure.retry_at,
                other => panic!("{other:?}"),
            }
        };
        let json = r#"{"error":"rate_limited","retryAfterSeconds":100}"#;
        let date = [("retry-after", "Thu, 01 Jan 1970 00:00:37 GMT")];
        assert_eq!(limited(&date, json), Some(epoch(37)));
        assert_eq!(limited(&[], json), Some(epoch(100)));
        assert_eq!(limited(&[], "gateway error"), Some(epoch(60)));
    }

    #[test]
    fn rejects_malformed_challenges_and_receipts() {
        let unexpected = failure(Reason::UnexpectedResponse, None);
        for body in [
            "{}",
            r#"{"token":" ","difficulty":0,"expiresAt":"1970-01-01T00:05:00Z"}"#,
            r#"{"token":"t","difficulty":25,"expiresAt":"1970-01-01T00:05:00Z"}"#,
            r#"{"token":"t","difficulty":0,"expiresAt":"soon"}"#,
        ] {
            let stub = IntakeStub::new(vec![http(200, &[], body)]);
            assert_eq!(submit_at(&stub, epoch(0)), unexpected, "{body}");
        }
        let id = report(None).id_text();
        for (status, body) in [
            (201, r#"{"ok":true,"reportId":"other"}"#.to_owned()),
            (201, format!(r#"{{"ok":false,"reportId":"{id}"}}"#)),
            (200, format!(r#"{{"ok":true,"reportId":"{id}"}}"#)),
        ] {
            let stub = IntakeStub::new(vec![challenge("t"), http(status, &[], &body)]);
            assert_eq!(submit_at(&stub, epoch(0)), unexpected, "{body}");
        }
    }

    #[test]
    fn oversized_reports_never_reach_the_network() {
        let stub = IntakeStub::new(vec![]);
        let result = IssueIntakeClient::new(stub.clone()).submit(
            &report(Some("\\".repeat(50_000))),
            &AtomicBool::new(false),
            &mut |_| Ok(()),
        );
        assert_eq!(result, failure(Reason::TooLarge, None));
        assert!(stub.methods().is_empty());
    }

    #[test]
    fn cancellation_stops_before_the_upload() {
        let stub = IntakeStub::new(vec![]);
        let result = IssueIntakeClient::new(stub.clone()).submit(
            &report(None),
            &AtomicBool::new(true),
            &mut |_| Ok(()),
        );
        assert_eq!(result, Err(SubmitError::Cancelled));
        assert!(stub.methods().is_empty());
    }

    #[test]
    fn attaches_owner_bearer_token_only_to_report_post_and_surfaces_unauthorized() {
        let stub = IntakeStub::new(vec![challenge("t"), Reply::Receipt(201)]);
        let client = IssueIntakeClient::with_clock(stub.clone(), Arc::new(|| epoch(0)))
            .with_owner_token(Arc::new(|| {
                OwnerTokenLookup::Present("cg_win_token\r\n".to_owned())
            }));
        assert_eq!(
            client.submit(&report(None), &AtomicBool::new(false), &mut |_| Ok(())),
            Ok(())
        );
        let requests = stub.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0]
                .headers
                .iter()
                .all(|(k, _)| *k != "Authorization")
        );
        assert!(
            requests[1]
                .headers
                .iter()
                .any(|(k, v)| *k == "Authorization" && v == "Bearer cg_win_token")
        );

        let rejected = IntakeStub::new(vec![
            challenge("t2"),
            http(401, &[], r#"{"ok":false,"error":"unauthorized"}"#),
        ]);
        let rejecting = IssueIntakeClient::with_clock(rejected.clone(), Arc::new(|| epoch(0)))
            .with_owner_token(Arc::new(|| OwnerTokenLookup::Present("revoked".to_owned())));
        assert_eq!(
            rejecting.submit(&report(None), &AtomicBool::new(false), &mut |_| Ok(())),
            failure(Reason::Unauthorized, None)
        );

        let cred_fail_stub = IntakeStub::new(vec![challenge("t3")]);
        let cred_fail_client =
            IssueIntakeClient::with_clock(cred_fail_stub.clone(), Arc::new(|| epoch(0)))
                .with_owner_token(Arc::new(|| OwnerTokenLookup::Failed));
        assert_eq!(
            cred_fail_client.submit(&report(None), &AtomicBool::new(false), &mut |_| Ok(())),
            failure(Reason::CredentialError, None)
        );
        assert_eq!(cred_fail_stub.methods(), vec![Method::Get]);
        assert_eq!(IssueIntakeClient::validate_owner_token("bad token"), None);
    }
}
