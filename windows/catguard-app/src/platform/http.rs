//! Outgoing HTTP through WinHTTP, which uses the Windows certificate store.
//!
//! Runs in asynchronous mode because that is the only mode in which WinHTTP allows
//! a request to be abandoned, and every request here has one overall deadline.

use crate::build_info;
use catguard_core::http_client::{HttpRequest, HttpResponse, HttpTransport, TransportError};
use catguard_core::url::Scheme;
use std::ffi::c_void;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, WIN32_ERROR};
use windows::Win32::Networking::WinHttp::*;
use windows::core::{Error, HSTRING, PCWSTR};

/// One session per proxy policy: webhook peers on the local network are contacted
/// directly, public services the way Windows is configured.
pub struct WinHttpTransport {
    direct: Session,
    system_proxy: Session,
}

impl WinHttpTransport {
    pub fn new() -> windows::core::Result<Self> {
        Ok(Self {
            direct: Session::open(WINHTTP_ACCESS_TYPE_NO_PROXY)?,
            system_proxy: Session::open(WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY)?,
        })
    }
}

impl HttpTransport for WinHttpTransport {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let session = match request.url.scheme {
            Scheme::Http => &self.direct,
            Scheme::Https => &self.system_proxy,
        };
        Exchange::start(session, request)
            .and_then(Exchange::finish)
            .map_err(|failure| TransportError(failure.describe()))
    }
}

enum Failure {
    TimedOut,
    TooLarge,
    Windows(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Windows(error)
    }
}

impl Failure {
    fn from_code(code: u32) -> Self {
        Self::Windows(WIN32_ERROR(code).to_hresult().into())
    }

    fn describe(&self) -> String {
        let error = match self {
            Self::TimedOut => return "No reply in time.".to_owned(),
            Self::TooLarge => return "The reply is too large.".to_owned(),
            Self::Windows(error) => error,
        };
        // Windows keeps WinHTTP's messages in a separate module, so they would
        // otherwise be shown as bare numbers.
        let code = error.code().0 as u32 & 0xFFFF;
        match code {
            ERROR_WINHTTP_TIMEOUT => "No reply in time.".to_owned(),
            ERROR_WINHTTP_NAME_NOT_RESOLVED => "The host name was not found.".to_owned(),
            ERROR_WINHTTP_CANNOT_CONNECT => "The connection was refused.".to_owned(),
            ERROR_WINHTTP_CONNECTION_ERROR => "The connection was interrupted.".to_owned(),
            ERROR_WINHTTP_SECURE_FAILURE => "The server’s certificate is not trusted.".to_owned(),
            _ => format!("Windows HTTP error {code}."),
        }
    }
}

/// An owned WinHTTP handle.
struct Handle(*mut c_void);

// SAFETY: WinHTTP handles may be used from any thread.
unsafe impl Send for Handle {}
// SAFETY: as above; concurrent requests on one session are explicitly supported.
unsafe impl Sync for Handle {}

impl Handle {
    fn new(raw: *mut c_void) -> windows::core::Result<Self> {
        if raw.is_null() {
            Err(Error::from_thread())
        } else {
            Ok(Self(raw))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: this value owns the handle. Closing a valid handle cannot fail.
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

struct Session(Handle);

impl Session {
    fn open(access: WINHTTP_ACCESS_TYPE) -> windows::core::Result<Self> {
        let agent = HSTRING::from(format!("CatGuard/{}", build_info::VERSION));
        // SAFETY: all strings are valid for the duration of the call.
        let raw = unsafe {
            WinHttpOpen(
                &agent,
                access,
                PCWSTR::null(),
                PCWSTR::null(),
                WINHTTP_FLAG_ASYNC,
            )
        };
        Handle::new(raw).map(Self)
    }
}

enum Signal {
    Sent,
    HeadersAvailable,
    Read(usize),
    Failed(u32),
}

/// Runs on WinHTTP's threads.
unsafe extern "system" fn on_status(
    _: *mut c_void,
    context: usize,
    status: u32,
    information: *mut c_void,
    length: u32,
) {
    let sender = context as *mut Sender<Signal>;
    if sender.is_null() {
        return;
    }
    if status == WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        // SAFETY: created by `Box::into_raw`, and this is the last callback. Freeing
        // the sender here disconnects the channel, which `Exchange::drop` waits for.
        drop(unsafe { Box::from_raw(sender) });
        return;
    }
    let signal = match status {
        WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => Signal::Sent,
        WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => Signal::HeadersAvailable,
        WINHTTP_CALLBACK_STATUS_READ_COMPLETE => Signal::Read(length as usize),
        WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => {
            // SAFETY: WinHTTP passes a `WINHTTP_ASYNC_RESULT` with this status.
            Signal::Failed(unsafe { (*information.cast::<WINHTTP_ASYNC_RESULT>()).dwError })
        }
        _ => return,
    };
    // The receiver lives as long as the sender does.
    // SAFETY: the sender is only freed by the last callback, above.
    let _ = unsafe { &*sender }.send(signal);
}

/// One request and its reply. WinHTTP writes into and reads from this memory until
/// the request handle has closed, which `drop` waits for.
struct Exchange {
    request: *mut c_void,
    signals: Receiver<Signal>,
    deadline: Instant,
    max_response_bytes: usize,
    body: Vec<u8>,
    chunk: Box<[u8; 16 * 1024]>,
    _connection: Handle,
}

impl Exchange {
    fn start(session: &Session, request: &HttpRequest) -> Result<Self, Failure> {
        let url = &request.url;
        let host = if url.host.contains(':') {
            format!("[{}]", url.host)
        } else {
            url.host.clone()
        };
        let path = if url.target.starts_with('/') {
            url.target.clone()
        } else {
            format!("/{}", url.target)
        };
        let flags = match url.scheme {
            Scheme::Http => WINHTTP_OPEN_REQUEST_FLAGS(0),
            Scheme::Https => WINHTTP_FLAG_SECURE,
        };
        // SAFETY: all strings are valid for the duration of each call.
        let (connection, raw) = unsafe {
            let connection = WinHttpConnect(session.0.0, &HSTRING::from(host), url.port(), 0);
            let connection = Handle::new(connection)?;
            let raw = WinHttpOpenRequest(
                connection.0,
                &HSTRING::from(request.method.as_str()),
                &HSTRING::from(path),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                flags,
            );
            (connection, raw)
        };
        let handle = Handle::new(raw)?;

        let (sender, signals) = mpsc::channel();
        let sender = Box::into_raw(Box::new(sender));
        let configured = configure(&handle, sender, request.timeout);
        if let Err(error) = configured {
            // The callback is not in use yet, so nothing else refers to the sender.
            drop(handle);
            // SAFETY: created by `Box::into_raw` above and not freed before.
            drop(unsafe { Box::from_raw(sender) });
            return Err(error.into());
        }
        let raw = handle.0;
        std::mem::forget(handle);
        let exchange = Self {
            request: raw,
            signals,
            deadline: Instant::now() + request.timeout,
            max_response_bytes: request.max_response_bytes,
            body: request.body.clone(),
            chunk: Box::new([0; 16 * 1024]),
            _connection: connection,
        };

        let headers: Vec<u16> = request
            .headers
            .iter()
            .flat_map(|(name, value)| {
                format!("{name}: {value}\r\n")
                    .encode_utf16()
                    .collect::<Vec<_>>()
            })
            .collect();
        let length = exchange.body.len() as u32;
        // SAFETY: the body belongs to the exchange, which outlives the request.
        unsafe {
            WinHttpSendRequest(
                exchange.request,
                (!headers.is_empty()).then_some(headers.as_slice()),
                (length > 0).then_some(exchange.body.as_ptr().cast()),
                length,
                length,
                sender as usize,
            )
        }?;
        Ok(exchange)
    }

    fn finish(mut self) -> Result<HttpResponse, Failure> {
        self.wait_until(|signal| matches!(signal, Signal::Sent).then_some(()))?;
        // SAFETY: the handle is open, and the reserved argument must be null.
        unsafe { WinHttpReceiveResponse(self.request, std::ptr::null_mut()) }?;
        self.wait_until(|signal| matches!(signal, Signal::HeadersAvailable).then_some(()))?;

        let mut response = HttpResponse {
            status: self.status()?,
            headers: self.headers()?,
            body: Vec::new(),
        };
        loop {
            // SAFETY: the chunk belongs to the exchange, which outlives the request,
            // and is not touched again before the read has completed.
            unsafe {
                WinHttpReadData(
                    self.request,
                    self.chunk.as_mut_ptr().cast(),
                    self.chunk.len() as u32,
                    std::ptr::null_mut(),
                )
            }?;
            let count = self.wait_until(|signal| match signal {
                Signal::Read(count) => Some(count),
                _ => None,
            })?;
            if count == 0 {
                return Ok(response);
            }
            if response.body.len() + count > self.max_response_bytes {
                return Err(Failure::TooLarge);
            }
            response.body.extend_from_slice(&self.chunk[..count]);
        }
    }

    fn wait_until<T>(&self, pick: impl Fn(Signal) -> Option<T>) -> Result<T, Failure> {
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            let signal = self
                .signals
                .recv_timeout(remaining)
                .map_err(|_| Failure::TimedOut)?;
            if let Signal::Failed(code) = signal {
                return Err(Failure::from_code(code));
            }
            if let Some(value) = pick(signal) {
                return Ok(value);
            }
        }
    }

    fn status(&self) -> Result<u16, Failure> {
        let mut status = 0_u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: the buffer is a `u32` and `size` states its length.
        unsafe {
            WinHttpQueryHeaders(
                self.request,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&raw mut status).cast()),
                &mut size,
                std::ptr::null_mut(),
            )
        }?;
        Ok(status as u16)
    }

    fn headers(&self) -> Result<Vec<(String, String)>, Failure> {
        let query = |buffer: Option<*mut c_void>, size: &mut u32| {
            // SAFETY: `size` states the length of the buffer in bytes, and is zero
            // when there is none.
            unsafe {
                WinHttpQueryHeaders(
                    self.request,
                    WINHTTP_QUERY_RAW_HEADERS_CRLF,
                    PCWSTR::null(),
                    buffer,
                    size,
                    std::ptr::null_mut(),
                )
            }
        };
        let mut size = 0;
        if let Err(error) = query(None, &mut size)
            && error.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult()
        {
            return Err(error.into());
        }
        let mut buffer = vec![0_u16; size as usize / 2];
        query(Some(buffer.as_mut_ptr().cast()), &mut size)?;
        let text = String::from_utf16_lossy(&buffer[..size as usize / 2]);
        Ok(text
            .lines()
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
            .collect())
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        // SAFETY: the exchange owns the handle and closes it exactly once.
        let _ = unsafe { WinHttpCloseHandle(self.request) };
        // The channel disconnects with the last callback. Afterwards WinHTTP no longer
        // uses the body or the chunk.
        while self.signals.recv().is_ok() {}
    }
}

fn configure(
    request: &Handle,
    sender: *mut Sender<Signal>,
    timeout: Duration,
) -> windows::core::Result<()> {
    let disabled =
        WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_AUTHENTICATION;
    // The exchange enforces the overall deadline. These only stop WinHTTP's own
    // shorter defaults from cutting a long download off early.
    let timeout = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: the handle is open. The callback is registered last, so no failure
    // before it can leave a callback that refers to the sender.
    unsafe {
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&disabled.to_ne_bytes()),
        )?;
        WinHttpSetTimeouts(request.0, timeout, timeout, timeout, timeout)?;
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_CONTEXT_VALUE,
            Some(&(sender as usize).to_ne_bytes()),
        )?;
        // Returns the previous callback, or -1 on failure.
        let previous = WinHttpSetStatusCallback(
            request.0,
            Some(on_status),
            WINHTTP_CALLBACK_FLAG_ALL_NOTIFICATIONS,
            0,
        );
        if previous.is_some_and(|callback| callback as usize == usize::MAX) {
            return Err(Error::from_thread());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use catguard_core::http_client::Method;
    use catguard_core::url::Url;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    /// Serves one connection with a fixed reply and returns what it received.
    fn serve(address: &str, reply: Option<String>) -> (u16, thread::JoinHandle<String>) {
        let listener = TcpListener::bind((address, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut received = Vec::new();
            let mut chunk = [0; 1_024];
            // Closing a socket with unread input would reset the connection.
            while !received.ends_with(b"\r\n\r\nbody") {
                let count = stream.read(&mut chunk).unwrap();
                received.extend_from_slice(&chunk[..count]);
            }
            match reply {
                Some(reply) => stream.write_all(reply.as_bytes()).unwrap(),
                // Say nothing until the client gives up.
                None => while matches!(stream.read(&mut chunk), Ok(count) if count > 0) {},
            }
            String::from_utf8(received).unwrap()
        });
        (port, server)
    }

    fn request(url: &str) -> HttpRequest {
        HttpRequest {
            method: Method::Post,
            url: Url::parse(url).unwrap(),
            headers: vec![("X-Test", "yes".to_owned())],
            body: b"body".to_vec(),
            timeout: Duration::from_secs(5),
            max_response_bytes: 1_000,
        }
    }

    fn reply(head: &str, body: &str) -> Option<String> {
        Some(format!(
            "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ))
    }

    #[test]
    fn sends_the_request_and_returns_the_reply() {
        for (bind, host) in [("127.0.0.1", "127.0.0.1"), ("::1", "[::1]")] {
            let (port, server) = serve(bind, reply("201 Created\r\nX-Reply: a:b", "hello"));
            let transport = WinHttpTransport::new().unwrap();
            let response = transport
                .send(&request(&format!("http://{host}:{port}/v1/guard?x=1")))
                .unwrap();
            assert_eq!(response.status, 201);
            assert_eq!(response.body, b"hello");
            assert_eq!(response.header("x-reply"), Some("a:b"));
            let received = server.join().unwrap();
            assert!(received.starts_with("POST /v1/guard?x=1 HTTP/1.1\r\n"));
            assert!(received.contains("X-Test: yes\r\n"));
            assert!(received.contains("Content-Length: 4\r\n"));
            assert!(received.contains(&format!("Host: {host}:{port}\r\n")));
        }
    }

    #[test]
    fn redirects_are_returned_and_never_followed() {
        let head = "302 Found\r\nLocation: http://127.0.0.1:9/\r\nSet-Cookie: a=b";
        let (port, server) = serve("127.0.0.1", reply(head, ""));
        let transport = WinHttpTransport::new().unwrap();
        let response = transport
            .send(&request(&format!("http://127.0.0.1:{port}")))
            .unwrap();
        assert_eq!(response.status, 302);
        assert_eq!(response.header("location"), Some("http://127.0.0.1:9/"));
        assert!(server.join().unwrap().starts_with("POST / HTTP/1.1"));
    }

    #[test]
    fn a_silent_server_is_abandoned_at_the_deadline() {
        let (port, server) = serve("127.0.0.1", None);
        let mut request = request(&format!("http://127.0.0.1:{port}"));
        request.timeout = Duration::from_millis(300);
        let started = Instant::now();
        let error = WinHttpTransport::new().unwrap().send(&request).unwrap_err();
        assert_eq!(error.0, "No reply in time.");
        assert!(started.elapsed() < Duration::from_secs(2));
        // The server only finishes because the connection was closed.
        server.join().unwrap();
    }

    #[test]
    fn oversized_replies_are_refused() {
        let (port, server) = serve("127.0.0.1", reply("200 OK", &"x".repeat(1_001)));
        let url = format!("http://127.0.0.1:{port}");
        let error = WinHttpTransport::new().unwrap().send(&request(&url));
        assert_eq!(error.unwrap_err().0, "The reply is too large.");
        server.join().unwrap();
    }
}
