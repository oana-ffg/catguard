//! The incoming HTTP/1.1 listener. One short-lived thread per connection, one
//! request per connection, and a hard limit on both.

use super::auth::{self, AuthError, ReplayCache, SignedParts};
use super::http::{self, HttpError, ParseResult, Request};
use super::messages::{ErrorResponse, GuardRequest, GuardResponse, StatusResponse};
use super::secret_box::SecretBox;
use serde::Serialize;
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

const CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECTIONS: usize = 16;
const BACKLOG: i32 = 16;
const MAX_REQUEST_BYTES: usize = http::MAX_HEADER_BYTES + 4 + http::MAX_BODY_BYTES;
const THREAD_STACK_BYTES: usize = 256 * 1024;

/// Applies verified requests. `None` means the request's secret generation is no
/// longer current, which callers cannot tell apart from a wrong signature.
pub trait RequestHandler: Send + Sync {
    fn guard(&self, request: GuardRequest, generation: u64) -> Option<GuardResponse>;
    fn status(&self, generation: u64) -> Option<StatusResponse>;
    /// The listener stopped by itself after it had started successfully.
    fn listener_failed(&self, message: String);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenScope {
    /// Every IPv4 and IPv6 interface.
    AllInterfaces,
    /// IPv4 loopback only, which never triggers a Windows Firewall prompt.
    Loopback,
}

pub struct WebhookServer {
    scope: ListenScope,
    context: Arc<Context>,
    running: Option<RunningListener>,
}

struct Context {
    secrets: SecretBox,
    handler: Arc<dyn RequestHandler>,
    /// Outlives restarts, so restarting the listener cannot enable a replay.
    replay_cache: Mutex<ReplayCache>,
}

struct RunningListener {
    requested_port: u16,
    bound_port: u16,
    shared: Arc<ListenerState>,
    thread: JoinHandle<()>,
}

#[derive(Default)]
struct ListenerState {
    stopping: AtomicBool,
    connections: Mutex<HashMap<u64, TcpStream>>,
    next_connection: AtomicU64,
}

impl WebhookServer {
    pub fn new(scope: ListenScope, secrets: SecretBox, handler: Arc<dyn RequestHandler>) -> Self {
        Self {
            scope,
            context: Arc::new(Context {
                secrets,
                handler,
                replay_cache: Mutex::default(),
            }),
            running: None,
        }
    }

    /// Listens on `port` and returns the bound port. Does nothing if already
    /// listening there. The previous listener has fully released its port before a
    /// new one binds, so restarting on the same port is safe.
    pub fn start(&mut self, port: u16) -> io::Result<u16> {
        if let Some(running) = &self.running
            && running.requested_port == port
            && !running.thread.is_finished()
        {
            return Ok(running.bound_port);
        }
        self.stop();

        let listener = bind(self.scope, port)?;
        let bound_port = listener.local_addr()?.port();
        let shared = Arc::new(ListenerState::default());
        let thread = {
            let (shared, context) = (Arc::clone(&shared), Arc::clone(&self.context));
            thread::Builder::new()
                .name("webhook-listener".to_owned())
                .stack_size(THREAD_STACK_BYTES)
                .spawn(move || accept_loop(&listener, &shared, &context))?
        };
        self.running = Some(RunningListener {
            requested_port: port,
            bound_port,
            shared,
            thread,
        });
        Ok(bound_port)
    }

    /// Stops listening and drops every open connection.
    pub fn stop(&mut self) {
        let Some(running) = self.running.take() else {
            return;
        };
        running.shared.stopping.store(true, Ordering::SeqCst);
        for connection in lock(&running.shared.connections).values() {
            // Already closed by the peer is fine: the goal is only to unblock it.
            let _ = connection.shutdown(Shutdown::Both);
        }
        // `accept` has no timeout, so one last connection wakes the thread. If that
        // fails, the thread still ends at the next connection. Until then a restart
        // reports the port as busy and the coordinator retries it.
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, running.bound_port));
        let woken = running.thread.is_finished()
            || (0..3)
                .any(|_| TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok());
        if woken && running.thread.join().is_err() {
            self.context
                .handler
                .listener_failed("The webhook listener thread crashed.".to_owned());
        }
    }
}

impl Drop for WebhookServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn bind(scope: ListenScope, port: u16) -> io::Result<TcpListener> {
    let ipv4 = |address: Ipv4Addr| -> io::Result<TcpListener> {
        TcpListener::bind(SocketAddr::from((address, port)))
    };
    match scope {
        ListenScope::Loopback => ipv4(Ipv4Addr::LOCALHOST),
        ListenScope::AllInterfaces => match bind_dual_stack(port) {
            Err(error) if error.kind() != io::ErrorKind::AddrInUse => {
                // IPv6 can be disabled entirely.
                ipv4(Ipv4Addr::UNSPECIFIED)
            }
            result => result,
        },
    }
}

fn bind_dual_stack(port: u16) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(false)?;
    socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
    socket.listen(BACKLOG)?;
    Ok(socket.into())
}

fn accept_loop(listener: &TcpListener, shared: &Arc<ListenerState>, context: &Arc<Context>) {
    const MAX_CONSECUTIVE_FAILURES: u32 = 20;
    let mut failures = 0;
    loop {
        let accepted = listener.accept();
        if shared.stopping.load(Ordering::SeqCst) {
            return;
        }
        match accepted {
            Ok((stream, _)) => {
                failures = 0;
                accept(stream, shared, context);
            }
            Err(error) => {
                failures += 1;
                if failures == MAX_CONSECUTIVE_FAILURES {
                    context
                        .handler
                        .listener_failed(format!("Webhook listener failed: {error}"));
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn accept(stream: TcpStream, shared: &Arc<ListenerState>, context: &Arc<Context>) {
    let id = shared.next_connection.fetch_add(1, Ordering::Relaxed);
    {
        let mut connections = lock(&shared.connections);
        if connections.len() >= MAX_CONNECTIONS {
            return;
        }
        let Ok(handle) = stream.try_clone() else {
            return;
        };
        connections.insert(id, handle);
    }
    let spawned = {
        let (shared, context) = (Arc::clone(shared), Arc::clone(context));
        thread::Builder::new()
            .name("webhook-connection".to_owned())
            .stack_size(THREAD_STACK_BYTES)
            .spawn(move || {
                // A connection that fails mid-request has nobody left to tell.
                let _ = serve(stream, &context);
                lock(&shared.connections).remove(&id);
            })
    };
    if spawned.is_err() {
        lock(&shared.connections).remove(&id);
    }
}

fn serve(mut stream: TcpStream, context: &Context) -> io::Result<()> {
    let deadline = Instant::now() + CONNECTION_TIMEOUT;
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4_096];
    let (status, body) = loop {
        let count = read_before(deadline, &mut stream, &mut chunk)?;
        buffer.extend_from_slice(&chunk[..count]);
        match http::parse(&buffer) {
            ParseResult::Complete(request) => break respond(&request, context),
            ParseResult::Invalid(error) => break error_body(error),
            ParseResult::Incomplete if count == 0 => {
                break error_body(HttpError::new(400, "incomplete_request"));
            }
            ParseResult::Incomplete if buffer.len() > MAX_REQUEST_BYTES => {
                break error_body(HttpError::new(413, "payload_too_large"));
            }
            ParseResult::Incomplete => {}
        }
    };
    stream.set_write_timeout(Some(CONNECTION_TIMEOUT))?;
    stream.write_all(&http::format_response(status, &body))?;
    stream.shutdown(Shutdown::Write)?;
    drain(&mut stream)
}

/// Closing a socket with unread input makes Windows reset the connection, which can
/// destroy the response before the peer reads it.
fn drain(stream: &mut TcpStream) -> io::Result<()> {
    const MAX_DRAIN_BYTES: usize = 64 * 1024;
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut chunk = [0_u8; 4_096];
    let mut drained = 0;
    while drained < MAX_DRAIN_BYTES {
        match read_before(deadline, stream, &mut chunk)? {
            0 => break,
            count => drained += count,
        }
    }
    Ok(())
}

/// A read timeout alone would start over with every byte, so a peer could keep its
/// connection, and one of the few slots, for hours.
fn read_before(deadline: Instant, stream: &mut TcpStream, chunk: &mut [u8]) -> io::Result<usize> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    stream.set_read_timeout(Some(remaining))?;
    stream.read(chunk)
}

fn respond(request: &Request, context: &Context) -> (u16, Vec<u8>) {
    route(request, context).unwrap_or_else(error_body)
}

fn route(request: &Request, context: &Context) -> Result<(u16, Vec<u8>), HttpError> {
    const STALE_SECRET: HttpError = HttpError::new(401, AuthError::InvalidSignature.code());
    let expected_method = match request.path.as_str() {
        "/v1/guard" => "POST",
        "/v1/status" | "/v1/health" => "GET",
        _ => return Err(HttpError::new(404, "not_found")),
    };
    if request.method != expected_method {
        return Err(HttpError::new(405, "method_not_allowed"));
    }
    if request.path == "/v1/health" {
        return Ok((200, br#"{"ok":true}"#.to_vec()));
    }

    let snapshot = context.secrets.snapshot();
    let parts = SignedParts {
        method: &request.method,
        path: &request.path,
        body: &request.body,
    };
    auth::verify(
        &parts,
        |name| request.headers.get(name).map(String::as_str),
        snapshot.secret.as_deref().unwrap_or_default(),
        SystemTime::now(),
        &mut lock(&context.replay_cache),
    )
    .map_err(|error| HttpError::new(error.status(), error.code()))?;

    if request.path == "/v1/status" {
        let status = context.handler.status(snapshot.generation);
        return Ok((200, encode(&status.ok_or(STALE_SECRET)?)));
    }
    let guard: GuardRequest =
        serde_json::from_slice(&request.body).map_err(|_| HttpError::new(400, "invalid_json"))?;
    guard.validate().map_err(|code| HttpError::new(400, code))?;
    let response = context.handler.guard(guard, snapshot.generation);
    Ok((200, encode(&response.ok_or(STALE_SECRET)?)))
}

fn error_body(error: HttpError) -> (u16, Vec<u8>) {
    let body = ErrorResponse {
        ok: false,
        error: error.code.to_owned(),
    };
    (error.status, encode(&body))
}

fn encode(value: &impl Serialize) -> Vec<u8> {
    serde_json::to_vec(value).expect("plain response structs always serialize")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webhook::messages::WebhookAction;

    const SECRET: &str = "loopback-secret-0123456789";

    /// Answers like the coordinator, but only for the current generation.
    struct Recorder {
        secrets: SecretBox,
        /// Runs after verification and before the generation check.
        before_apply: Box<dyn Fn(&SecretBox) + Send + Sync>,
        applied: Mutex<Vec<GuardRequest>>,
    }

    impl RequestHandler for Recorder {
        fn guard(&self, request: GuardRequest, generation: u64) -> Option<GuardResponse> {
            (self.before_apply)(&self.secrets);
            if generation != self.secrets.generation() {
                return None;
            }
            lock(&self.applied).push(request.clone());
            Some(GuardResponse {
                ok: true,
                active_sources: vec![request.source.clone()],
                source: request.source,
                action: request.action,
                protection: "guarded".to_owned(),
            })
        }

        fn status(&self, generation: u64) -> Option<StatusResponse> {
            (generation == self.secrets.generation()).then(|| StatusResponse {
                ok: true,
                platform: "windows".to_owned(),
                app_version: "1.2.3".to_owned(),
                protection: "input_active".to_owned(),
                focus_active: false,
                manual_arm_active: false,
                active_sources: vec![],
            })
        }

        fn listener_failed(&self, message: String) {
            panic!("{message}");
        }
    }

    struct Fixture {
        server: WebhookServer,
        recorder: Arc<Recorder>,
        port: u16,
    }

    fn fixture_with(before_apply: impl Fn(&SecretBox) + Send + Sync + 'static) -> Fixture {
        let secrets = SecretBox::default();
        secrets.set(Some(SECRET.to_owned()));
        let recorder = Arc::new(Recorder {
            secrets: secrets.clone(),
            before_apply: Box::new(before_apply),
            applied: Mutex::default(),
        });
        let handler: Arc<dyn RequestHandler> = recorder.clone();
        let mut server = WebhookServer::new(ListenScope::Loopback, secrets, handler);
        let port = server.start(0).unwrap();
        Fixture {
            server,
            recorder,
            port,
        }
    }

    fn fixture() -> Fixture {
        fixture_with(|_| {})
    }

    fn signed(method: &str, path: &str, body: &str, secret: &str) -> String {
        let parts = SignedParts {
            method,
            path,
            body: body.as_bytes(),
        };
        let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
        for (name, value) in parts.signed_headers(secret, SystemTime::now()) {
            raw += &format!("{name}: {value}\r\n");
        }
        raw + &format!("Content-Length: {}\r\n\r\n{body}", body.len())
    }

    /// Returns the status code and body.
    fn exchange(port: u16, raw: &str) -> (u16, String) {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream.write_all(raw.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, body.to_owned())
    }

    const ON: &str = r#"{"source":"desk","action":"on"}"#;

    fn error(code: &str) -> String {
        format!(r#"{{"ok":false,"error":"{code}"}}"#)
    }

    #[test]
    fn health_is_open_and_reveals_nothing() {
        let f = fixture();
        assert_eq!(
            exchange(f.port, "GET /v1/health HTTP/1.1\r\n\r\n"),
            (200, r#"{"ok":true}"#.to_owned())
        );
    }

    #[test]
    fn applies_signed_guard_and_status_requests() {
        let f = fixture();
        assert_eq!(
            exchange(f.port, &signed("POST", "/v1/guard", ON, SECRET)),
            (
                200,
                r#"{"ok":true,"source":"desk","action":"on","protection":"guarded","activeSources":["desk"]}"#
                    .to_owned()
            )
        );
        assert_eq!(lock(&f.recorder.applied)[0].action, WebhookAction::On);
        assert_eq!(
            exchange(f.port, &signed("GET", "/v1/status", "", SECRET)),
            (
                200,
                r#"{"ok":true,"platform":"windows","appVersion":"1.2.3","protection":"input_active","focusActive":false,"manualArmActive":false,"activeSources":[]}"#
                    .to_owned()
            )
        );
    }

    #[test]
    fn rejects_unsigned_forged_and_replayed_requests() {
        let f = fixture();
        let unsigned = format!(
            "POST /v1/guard HTTP/1.1\r\nContent-Length: {}\r\n\r\n{ON}",
            ON.len()
        );
        assert_eq!(
            exchange(f.port, &unsigned),
            (401, error("missing_auth_headers"))
        );
        let forged = signed("POST", "/v1/guard", ON, "some-other-secret-value");
        assert_eq!(exchange(f.port, &forged), (401, error("invalid_signature")));

        let genuine = signed("POST", "/v1/guard", ON, SECRET);
        let tampered = genuine.replace("\"desk\"", "\"dusk\"");
        assert_eq!(
            exchange(f.port, &tampered),
            (401, error("invalid_signature"))
        );
        assert_eq!(exchange(f.port, &genuine).0, 200);
        assert_eq!(exchange(f.port, &genuine), (401, error("replayed_nonce")));
        assert_eq!(lock(&f.recorder.applied).len(), 1);
    }

    #[test]
    fn rejects_wrong_routes_methods_and_bodies() {
        let f = fixture();
        for (raw, expected) in [
            ("GET /nope HTTP/1.1\r\n\r\n".to_owned(), (404, "not_found")),
            (
                "GET /v1/guard HTTP/1.1\r\n\r\n".to_owned(),
                (405, "method_not_allowed"),
            ),
            (
                "POST /v1/health HTTP/1.1\r\n\r\n".to_owned(),
                (405, "method_not_allowed"),
            ),
            (
                "POST /v1/guard HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n".to_owned(),
                (415, "unsupported_transfer_encoding"),
            ),
            (
                format!(
                    "POST /v1/guard HTTP/1.1\r\nContent-Length: 5000\r\n\r\n{}",
                    "x".repeat(5_000)
                ),
                (413, "payload_too_large"),
            ),
            (
                signed("POST", "/v1/guard", "{", SECRET),
                (400, "invalid_json"),
            ),
            (
                signed(
                    "POST",
                    "/v1/guard",
                    r#"{"source":"","action":"on"}"#,
                    SECRET,
                ),
                (400, "invalid_source"),
            ),
        ] {
            assert_eq!(exchange(f.port, &raw), (expected.0, error(expected.1)));
        }
        assert!(lock(&f.recorder.applied).is_empty());
    }

    #[test]
    fn missing_secret_is_service_unavailable() {
        let f = fixture();
        f.recorder.secrets.set(None);
        assert_eq!(
            exchange(f.port, &signed("GET", "/v1/status", "", SECRET)),
            (503, error("webhook_secret_unavailable"))
        );
    }

    #[test]
    fn request_verified_before_rotation_or_disable_is_not_applied() {
        let rotate = |secrets: &SecretBox| secrets.set(Some("rotated-secret-9876543210".into()));
        for change in [rotate, SecretBox::invalidate_in_flight] {
            let f = fixture_with(change);
            assert_eq!(
                exchange(f.port, &signed("POST", "/v1/guard", ON, SECRET)),
                (401, error("invalid_signature"))
            );
            assert!(lock(&f.recorder.applied).is_empty());
        }
    }

    #[test]
    fn restarts_repeatedly_on_the_same_port_without_allowing_replays() {
        let mut f = fixture();
        let genuine = signed("POST", "/v1/guard", ON, SECRET);
        assert_eq!(exchange(f.port, &genuine).0, 200);
        for _ in 0..5 {
            f.server.stop();
            drop(TcpListener::bind((Ipv4Addr::LOCALHOST, f.port)).expect("port is released"));
            assert_eq!(f.server.start(f.port).unwrap(), f.port);
            assert_eq!(f.server.start(f.port).unwrap(), f.port, "idempotent");
            assert_eq!(exchange(f.port, &genuine), (401, error("replayed_nonce")));
        }
    }

    #[test]
    fn stopping_drops_idle_connections_promptly() {
        let mut f = fixture();
        let mut idle = TcpStream::connect((Ipv4Addr::LOCALHOST, f.port)).unwrap();
        // Proves the idle connection was accepted before stopping.
        assert_eq!(exchange(f.port, "GET /v1/health HTTP/1.1\r\n\r\n").0, 200);
        let started = Instant::now();
        f.server.stop();
        let mut buffer = [0_u8; 256];
        while matches!(idle.read(&mut buffer), Ok(count) if count > 0) {}
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn trickling_bytes_after_the_reply_does_not_hold_the_connection() {
        let f = fixture();
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, f.port)).unwrap();
        stream
            .write_all(b"GET /v1/health HTTP/1.1\r\n\r\n")
            .unwrap();
        let started = Instant::now();
        // Writing fails once the server has closed its side completely.
        while stream.write_all(b"x").is_ok() {
            assert!(started.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn reports_a_port_that_is_already_in_use() {
        let f = fixture();
        let handler: Arc<dyn RequestHandler> = f.recorder.clone();
        let mut second = WebhookServer::new(ListenScope::Loopback, SecretBox::default(), handler);
        let error = second.start(f.port).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
    }
}
