//! Delivers this machine's guard state to its peers.
//!
//! Each target has one worker thread that sends one request at a time, so an `off`
//! can never overtake an earlier `on`. A target "may hold a lease" from the moment
//! an `on` is attempted until an `off` is acknowledged, because a lost or slow
//! reply does not prove that the peer ignored the request.

use super::auth::SignedParts;
use super::messages::{
    GuardRequest, LEASE_REFRESH_INTERVAL, PeerError, StatusResponse, WebhookAction,
};
use crate::http_client::{HttpRequest, HttpResponse, HttpTransport, Method, TransportError};
use crate::url::normalized_webhook_base;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const THREAD_STACK_BYTES: usize = 256 * 1024;

/// Deliberately not `Debug`: it holds the shared secret.
#[derive(Clone, PartialEq, Eq)]
pub struct TargetDelivery {
    pub id: Uuid,
    pub name: String,
    pub base_url: String,
    pub source_id: String,
    pub secret: String,
}

#[derive(Debug)]
pub enum DispatcherEvent {
    /// The outcome of the latest delivery. `None` clears an earlier issue.
    TargetIssue { id: Uuid, issue: Option<String> },
    TestFinished {
        id: Uuid,
        result: Result<StatusResponse, PeerError>,
    },
}

type EventSink = Arc<dyn Fn(DispatcherEvent) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct Timing {
    pub request_timeout: Duration,
    pub retry_delays: Vec<Duration>,
    /// After `retry_delays` are used up.
    pub next_round_delay: Duration,
    pub refresh_interval: Duration,
    pub shutdown_timeout: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(5),
            retry_delays: [2, 5, 15].map(Duration::from_secs).to_vec(),
            next_round_delay: Duration::from_secs(60),
            refresh_interval: LEASE_REFRESH_INTERVAL,
            shutdown_timeout: Duration::from_millis(1_500),
        }
    }
}

pub struct WebhookDispatcher {
    inner: Arc<Inner>,
}

struct Inner {
    transport: Arc<dyn HttpTransport>,
    events: EventSink,
    timing: Timing,
    targets: Mutex<HashMap<Uuid, TargetState>>,
    changed: Condvar,
}

struct TargetState {
    delivery: TargetDelivery,
    desired_active: bool,
    may_hold_lease: bool,
    /// Bumped to make the worker drop its schedule and act on the new wishes now.
    revision: u64,
    /// The peer refused the request, so repeating it unchanged is pointless.
    halted: bool,
    /// Removed or disabled: end the worker once any lease is released.
    retiring: bool,
}

impl TargetState {
    fn pending_action(&self) -> Option<WebhookAction> {
        if self.halted {
            None
        } else if self.desired_active {
            Some(WebhookAction::On)
        } else {
            self.may_hold_lease.then_some(WebhookAction::Off)
        }
    }
}

enum Outcome {
    Delivered,
    Refused(PeerError),
    Retryable(PeerError),
}

impl WebhookDispatcher {
    pub fn new(transport: Arc<dyn HttpTransport>, timing: Timing, events: EventSink) -> Self {
        Self {
            inner: Arc::new(Inner {
                transport,
                events,
                timing,
                targets: Mutex::default(),
                changed: Condvar::new(),
            }),
        }
    }

    /// Makes every enabled target reflect `active`. A target missing from
    /// `enabled` was disabled or removed, and gets a cleanup `off` if needed.
    pub fn reconcile(&self, active: bool, enabled: Vec<TargetDelivery>) {
        let mut targets = self.inner.lock();
        for (id, state) in targets.iter_mut() {
            if !state.retiring && !enabled.iter().any(|delivery| delivery.id == *id) {
                state.retiring = true;
                state.desired_active = false;
                state.halted = false;
                state.revision += 1;
            }
        }
        for delivery in enabled {
            if let Some(state) = targets.get_mut(&delivery.id) {
                let changed = state.retiring
                    || state.halted
                    || state.desired_active != active
                    || state.delivery != delivery;
                if changed {
                    state.delivery = delivery;
                    state.desired_active = active;
                    state.retiring = false;
                    state.halted = false;
                    state.revision += 1;
                }
                continue;
            }
            let id = delivery.id;
            let name = delivery.name.clone();
            targets.insert(
                id,
                TargetState {
                    delivery,
                    desired_active: active,
                    may_hold_lease: false,
                    revision: 0,
                    halted: false,
                    retiring: false,
                },
            );
            let inner = Arc::clone(&self.inner);
            let spawned = thread::Builder::new()
                .name("webhook-target".to_owned())
                .stack_size(THREAD_STACK_BYTES)
                .spawn(move || inner.run_worker(id));
            if let Err(error) = spawned {
                targets.remove(&id);
                self.inner.report(
                    id,
                    Some(format!("Webhook “{name}” could not start: {error}")),
                );
            }
        }
        drop(targets);
        self.inner.changed.notify_all();
    }

    /// Checks a target's address and secret without changing its state.
    pub fn test(&self, target: TargetDelivery) {
        let inner = Arc::clone(&self.inner);
        let id = target.id;
        let spawned = thread::Builder::new()
            .name("webhook-test".to_owned())
            .stack_size(THREAD_STACK_BYTES)
            .spawn(move || {
                let result = inner.fetch_status(&target);
                (inner.events)(DispatcherEvent::TestFinished { id, result });
            });
        if let Err(error) = spawned {
            (self.inner.events)(DispatcherEvent::TestFinished {
                id,
                result: Err(PeerError::Transport(TransportError(error.to_string()))),
            });
        }
    }

    /// Ends all workers and sends a final `off` to every peer that may hold a
    /// lease. Returns within the shutdown timeout whatever the peers do; a peer
    /// that was missed recovers when its lease runs out.
    pub fn shutdown(&self) {
        let deadline = Instant::now() + self.inner.timing.shutdown_timeout;
        let leased: Vec<TargetDelivery> = self
            .inner
            .lock()
            .drain()
            .filter(|(_, state)| state.may_hold_lease)
            .map(|(_, state)| state.delivery)
            .collect();
        self.inner.changed.notify_all();

        let (done, finished) = mpsc::channel::<()>();
        for target in leased {
            let (inner, done) = (Arc::clone(&self.inner), done.clone());
            // If a thread cannot start, `done` is dropped and the lease expires.
            let _ = thread::Builder::new()
                .stack_size(THREAD_STACK_BYTES)
                .spawn(move || {
                    let timeout = inner.timing.shutdown_timeout;
                    inner.send(WebhookAction::Off, &target, timeout);
                    drop(done);
                });
        }
        drop(done);
        // Disconnects as soon as every sender is gone.
        let _ = finished.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
}

impl Inner {
    fn run_worker(&self, id: Uuid) {
        let mut seen_revision = None;
        let mut attempt = 0;
        let mut due = Instant::now();
        while let Some((action, delivery, revision)) =
            self.next_delivery(id, &mut seen_revision, &mut attempt, &mut due)
        {
            let outcome = self.send(action, &delivery, self.timing.request_timeout);

            let mut targets = self.lock();
            let Some(state) = targets.get_mut(&id) else {
                return;
            };
            if action == WebhookAction::Off && matches!(outcome, Outcome::Delivered) {
                state.may_hold_lease = false;
            }
            if state.revision != revision {
                // Superseded while in flight, so its outcome is no longer news.
                continue;
            }
            let failure =
                |error: &PeerError| Some(format!("Webhook “{}” failed: {error}", delivery.name));
            let issue = match &outcome {
                Outcome::Delivered => {
                    attempt = 0;
                    due = Instant::now() + self.timing.refresh_interval;
                    None
                }
                Outcome::Refused(error) => {
                    state.halted = true;
                    failure(error)
                }
                Outcome::Retryable(error) => match self.timing.retry_delays.get(attempt) {
                    Some(delay) => {
                        attempt += 1;
                        due = Instant::now() + *delay;
                        continue;
                    }
                    None => {
                        attempt = 0;
                        due = Instant::now() + self.timing.next_round_delay;
                        // Nobody is left to configure a retiring target, and its
                        // lease expires on its own.
                        state.halted = state.retiring;
                        failure(error)
                    }
                },
            };
            drop(targets);
            self.report(id, issue);
        }
    }

    /// Waits for the next request to send. Returns `None` when the worker is done.
    fn next_delivery(
        &self,
        id: Uuid,
        seen_revision: &mut Option<u64>,
        attempt: &mut usize,
        due: &mut Instant,
    ) -> Option<(WebhookAction, TargetDelivery, u64)> {
        let mut targets = self.lock();
        loop {
            let state = targets.get_mut(&id)?;
            if *seen_revision != Some(state.revision) {
                *seen_revision = Some(state.revision);
                *attempt = 0;
                *due = Instant::now();
            }
            let Some(action) = state.pending_action() else {
                if state.retiring {
                    targets.remove(&id);
                    return None;
                }
                targets = self
                    .changed
                    .wait(targets)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            let delay = due.saturating_duration_since(Instant::now());
            if delay.is_zero() {
                state.may_hold_lease |= action == WebhookAction::On;
                return Some((action, state.delivery.clone(), state.revision));
            }
            targets = self
                .changed
                .wait_timeout(targets, delay)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn send(&self, action: WebhookAction, target: &TargetDelivery, timeout: Duration) -> Outcome {
        let body = serde_json::to_vec(&GuardRequest::outgoing(&target.source_id, action))
            .expect("guard requests always serialize");
        match self.exchange(Method::Post, "/v1/guard", body, target, timeout) {
            Ok(response) if response.status == 200 => Outcome::Delivered,
            Ok(response) => {
                let error = PeerError::from_status(response.status, &response.body);
                if (400..500).contains(&response.status) {
                    Outcome::Refused(error)
                } else {
                    Outcome::Retryable(error)
                }
            }
            Err(error @ PeerError::InvalidUrl) => Outcome::Refused(error),
            Err(error) => Outcome::Retryable(error),
        }
    }

    fn fetch_status(&self, target: &TargetDelivery) -> Result<StatusResponse, PeerError> {
        let timeout = self.timing.request_timeout;
        let response = self.exchange(Method::Get, "/v1/status", Vec::new(), target, timeout)?;
        if response.status != 200 {
            return Err(PeerError::from_status(response.status, &response.body));
        }
        serde_json::from_slice(&response.body).map_err(|_| PeerError::UnexpectedResponse)
    }

    fn exchange(
        &self,
        method: Method,
        path: &str,
        body: Vec<u8>,
        target: &TargetDelivery,
        timeout: Duration,
    ) -> Result<HttpResponse, PeerError> {
        let base = normalized_webhook_base(&target.base_url).ok_or(PeerError::InvalidUrl)?;
        let parts = SignedParts {
            method: method.as_str(),
            path,
            body: &body,
        };
        let mut headers = parts.signed_headers(&target.secret, SystemTime::now());
        if method == Method::Post {
            headers.push(("Content-Type", "application/json".to_owned()));
        }
        let request = HttpRequest {
            method,
            url: base.with_path(path),
            headers,
            body,
            timeout,
            max_response_bytes: MAX_RESPONSE_BYTES,
        };
        self.transport.send(&request).map_err(PeerError::Transport)
    }

    fn report(&self, id: Uuid, issue: Option<String>) {
        (self.events)(DispatcherEvent::TargetIssue { id, issue });
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<Uuid, TargetState>> {
        self.targets.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plays back scripted replies and records which actions were sent when.
    struct ScriptedPeer {
        reply: Box<dyn Fn(usize) -> Result<u16, TransportError> + Send + Sync>,
        sent: mpsc::Sender<WebhookAction>,
        count: Mutex<usize>,
    }

    impl HttpTransport for ScriptedPeer {
        fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            let message: GuardRequest = serde_json::from_slice(&request.body).unwrap();
            let index = {
                let mut count = self.count.lock().unwrap();
                *count += 1;
                *count - 1
            };
            self.sent.send(message.action).unwrap();
            Ok(HttpResponse {
                status: (self.reply)(index)?,
                ..HttpResponse::default()
            })
        }
    }

    struct Fixture {
        dispatcher: WebhookDispatcher,
        sent: mpsc::Receiver<WebhookAction>,
        issues: mpsc::Receiver<Option<String>>,
    }

    const SOON: Duration = Duration::from_secs(5);
    const QUIET: Duration = Duration::from_millis(120);

    impl Fixture {
        fn new(
            timing: Timing,
            reply: impl Fn(usize) -> Result<u16, TransportError> + Send + Sync + 'static,
        ) -> Self {
            let (sent_tx, sent) = mpsc::channel();
            let (issue_tx, issues) = mpsc::channel();
            let issue_tx = Mutex::new(issue_tx);
            let peer = ScriptedPeer {
                reply: Box::new(reply),
                sent: sent_tx,
                count: Mutex::new(0),
            };
            let events: EventSink = Arc::new(move |event| {
                if let DispatcherEvent::TargetIssue { issue, .. } = event {
                    // The test may already be over.
                    let _ = issue_tx.lock().unwrap().send(issue);
                }
            });
            Self {
                dispatcher: WebhookDispatcher::new(Arc::new(peer), timing, events),
                sent,
                issues,
            }
        }

        fn next(&self) -> WebhookAction {
            self.sent.recv_timeout(SOON).expect("a request")
        }

        fn assert_quiet(&self) {
            assert!(self.sent.recv_timeout(QUIET).is_err(), "unexpected request");
        }
    }

    fn fast() -> Timing {
        Timing {
            retry_delays: vec![Duration::from_millis(5); 3],
            next_round_delay: Duration::from_secs(60),
            refresh_interval: Duration::from_secs(60),
            shutdown_timeout: Duration::from_millis(300),
            ..Timing::default()
        }
    }

    fn target() -> TargetDelivery {
        TargetDelivery {
            id: Uuid::from_u128(1),
            name: "Peer".to_owned(),
            base_url: "http://127.0.0.1:38471".to_owned(),
            source_id: "manual-loki".to_owned(),
            secret: "0123456789abcdef".to_owned(),
        }
    }

    use WebhookAction::{Off, On};

    #[test]
    fn production_timing_matches_the_protocol() {
        let timing = Timing::default();
        assert_eq!(timing.refresh_interval, Duration::from_secs(120));
        assert_eq!(timing.shutdown_timeout, Duration::from_millis(1_500));
        assert_eq!(timing.retry_delays, [2, 5, 15].map(Duration::from_secs));
    }

    #[test]
    fn sends_nothing_while_inactive_and_follows_state_changes() {
        let f = Fixture::new(fast(), |_| Ok(200));
        f.dispatcher.reconcile(false, vec![target()]);
        f.assert_quiet();
        f.dispatcher.reconcile(true, vec![target()]);
        assert_eq!(f.next(), On);
        f.dispatcher.reconcile(true, vec![target()]);
        f.assert_quiet();
        f.dispatcher.reconcile(false, vec![target()]);
        assert_eq!(f.next(), Off);
        f.assert_quiet();
    }

    #[test]
    fn refreshes_the_lease_while_active() {
        let timing = Timing {
            refresh_interval: Duration::from_millis(20),
            ..fast()
        };
        let f = Fixture::new(timing, |_| Ok(200));
        f.dispatcher.reconcile(true, vec![target()]);
        assert_eq!([f.next(), f.next(), f.next()], [On, On, On]);
    }

    #[test]
    fn a_lost_on_reply_still_leads_to_off() {
        let f = Fixture::new(fast(), |index| match index {
            0..=3 => Err(TransportError("timed out".into())),
            _ => Ok(200),
        });
        f.dispatcher.reconcile(true, vec![target()]);
        assert_eq!([f.next(), f.next(), f.next(), f.next()], [On; 4]);
        let issue = f.issues.recv_timeout(SOON).unwrap().unwrap();
        assert_eq!(issue, "Webhook “Peer” failed: timed out");
        f.dispatcher.reconcile(false, vec![target()]);
        assert_eq!(f.next(), Off);
        assert_eq!(f.issues.recv_timeout(SOON).unwrap(), None);
        f.assert_quiet();
    }

    #[test]
    fn a_refused_request_is_not_repeated_until_reconciled() {
        let f = Fixture::new(fast(), |index| Ok(if index == 0 { 401 } else { 200 }));
        f.dispatcher.reconcile(true, vec![target()]);
        assert_eq!(f.next(), On);
        let issue = f.issues.recv_timeout(SOON).unwrap().unwrap();
        assert!(issue.contains("HTTP 401"));
        f.assert_quiet();
        f.dispatcher.reconcile(true, vec![target()]);
        assert_eq!(f.next(), On);
        assert_eq!(f.issues.recv_timeout(SOON).unwrap(), None);
    }

    #[test]
    fn removing_a_leased_target_sends_off_even_after_a_refusal() {
        let f = Fixture::new(fast(), |index| Ok(if index == 0 { 401 } else { 200 }));
        f.dispatcher.reconcile(true, vec![target()]);
        assert_eq!(f.next(), On);
        f.issues.recv_timeout(SOON).unwrap();
        f.dispatcher.reconcile(true, vec![]);
        assert_eq!(f.next(), Off);
        f.assert_quiet();
        assert!(f.dispatcher.inner.lock().is_empty());
    }

    #[test]
    fn removing_an_unleased_target_sends_nothing() {
        let f = Fixture::new(fast(), |_| Ok(200));
        f.dispatcher.reconcile(false, vec![target()]);
        f.dispatcher.reconcile(false, vec![]);
        f.assert_quiet();
    }

    #[test]
    fn disabling_and_enabling_again_ends_active() {
        let f = Fixture::new(fast(), |_| Ok(200));
        f.dispatcher.reconcile(true, vec![target()]);
        assert_eq!(f.next(), On);
        f.dispatcher.reconcile(true, vec![]);
        f.dispatcher.reconcile(true, vec![target()]);
        let mut last = f.next();
        while let Ok(action) = f.sent.recv_timeout(QUIET) {
            last = action;
        }
        assert_eq!(last, On);
    }

    #[test]
    fn shutdown_releases_leases_and_is_bounded_when_the_peer_hangs() {
        let f = Fixture::new(fast(), |index| {
            if index > 0 {
                thread::sleep(Duration::from_secs(3));
            }
            Ok(200)
        });
        f.dispatcher.reconcile(true, vec![target()]);
        assert_eq!(f.next(), On);
        let started = Instant::now();
        f.dispatcher.shutdown();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(f.next(), Off);
    }

    #[test]
    fn shutdown_without_a_lease_is_silent_and_immediate() {
        let f = Fixture::new(fast(), |_| Ok(200));
        f.dispatcher.reconcile(false, vec![target()]);
        let started = Instant::now();
        f.dispatcher.shutdown();
        assert!(started.elapsed() < Duration::from_millis(200));
        f.assert_quiet();
    }
}
