//! A strict HTTP/1.1 request parser for one small request per connection.

use std::collections::HashMap;

pub const MAX_BODY_BYTES: usize = 4_096;
pub const MAX_HEADER_BYTES: usize = 8_192;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    /// Without any query string.
    pub path: String,
    /// Names are lowercase.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseResult {
    Incomplete,
    Complete(Request),
    Invalid(HttpError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpError {
    pub status: u16,
    pub code: &'static str,
}

impl HttpError {
    pub const fn new(status: u16, code: &'static str) -> Self {
        Self { status, code }
    }
}

pub fn parse(buffer: &[u8]) -> ParseResult {
    match try_parse(buffer) {
        Ok(Some(request)) => ParseResult::Complete(request),
        Ok(None) => ParseResult::Incomplete,
        Err(error) => ParseResult::Invalid(error),
    }
}

fn try_parse(buffer: &[u8]) -> Result<Option<Request>, HttpError> {
    const TOO_LARGE: HttpError = HttpError::new(431, "headers_too_large");
    const BAD_REQUEST_LINE: HttpError = HttpError::new(400, "invalid_request_line");
    const BAD_HEADER: HttpError = HttpError::new(400, "invalid_header");

    let Some(header_end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
        return if buffer.len() > MAX_HEADER_BYTES {
            Err(TOO_LARGE)
        } else {
            Ok(None)
        };
    };
    if header_end > MAX_HEADER_BYTES {
        return Err(TOO_LARGE);
    }
    let head = std::str::from_utf8(&buffer[..header_end])
        .map_err(|_| HttpError::new(400, "invalid_headers"))?;
    let mut lines = head.split("\r\n");

    let request_line: Vec<&str> = lines.next().unwrap_or_default().split(' ').collect();
    let [method, target, "HTTP/1.1" | "HTTP/1.0"] = request_line[..] else {
        return Err(BAD_REQUEST_LINE);
    };
    if method.is_empty() {
        return Err(BAD_REQUEST_LINE);
    }
    if !target.starts_with('/') {
        return Err(HttpError::new(400, "invalid_target"));
    }
    let path = target.split('?').next().unwrap_or_default();

    let mut headers = HashMap::new();
    let mut content_length: Option<usize> = None;
    for line in lines {
        let (name, value) = line.split_once(':').ok_or(BAD_HEADER)?;
        // Whitespace around the name enables request smuggling behind a proxy.
        if name.is_empty() || name.contains([' ', '\t']) {
            return Err(BAD_HEADER);
        }
        let name = name.to_ascii_lowercase();
        let value = value.trim_matches([' ', '\t']);
        match name.as_str() {
            "transfer-encoding" => {
                return Err(HttpError::new(415, "unsupported_transfer_encoding"));
            }
            "content-length" => {
                let length = Some(value)
                    .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                    .ok_or(HttpError::new(400, "invalid_content_length"))?
                    // Only overflow can fail here, which is certainly too large.
                    .parse()
                    .unwrap_or(usize::MAX);
                if content_length.is_some_and(|existing| existing != length) {
                    return Err(HttpError::new(400, "conflicting_content_length"));
                }
                content_length = Some(length);
            }
            _ => {}
        }
        headers.insert(name, value.to_owned());
    }

    let body_length = content_length.unwrap_or(0);
    if body_length > MAX_BODY_BYTES {
        return Err(HttpError::new(413, "payload_too_large"));
    }
    let body_start = header_end + 4;
    Ok(buffer
        .get(body_start..body_start + body_length)
        .map(|body| Request {
            method: method.to_owned(),
            path: path.to_owned(),
            headers,
            body: body.to_vec(),
        }))
}

pub fn format_response(status: u16, json: &[u8]) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        json.len()
    )
    .into_bytes();
    response.extend_from_slice(json);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invalid(raw: &str) -> (u16, &'static str) {
        match parse(raw.as_bytes()) {
            ParseResult::Invalid(error) => (error.status, error.code),
            other => panic!("expected {raw:?} to be invalid, got {other:?}"),
        }
    }

    #[test]
    fn parses_split_and_complete_requests() {
        let body = r#"{"source":"cat-desk-detector","action":"on"}"#;
        let raw = format!(
            "POST /v1/guard?ignored=1 HTTP/1.1\r\nHost: loki:38471\r\n\
             Content-Length: {}\r\nX-CatGuard-Nonce:  abcdef0123456789 \r\n\r\n{body}",
            body.len()
        );
        for end in 0..raw.len() {
            assert_eq!(parse(&raw.as_bytes()[..end]), ParseResult::Incomplete);
        }
        let ParseResult::Complete(request) = parse(raw.as_bytes()) else {
            panic!("expected a complete request");
        };
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/guard");
        assert_eq!(request.headers["x-catguard-nonce"], "abcdef0123456789");
        assert_eq!(request.body, body.as_bytes());
    }

    #[test]
    fn rejects_chunked_and_oversized_requests() {
        assert_eq!(
            invalid("POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"),
            (415, "unsupported_transfer_encoding")
        );
        for length in ["4097", "99999999999999999999999999"] {
            assert_eq!(
                invalid(&format!(
                    "POST / HTTP/1.1\r\nContent-Length: {length}\r\n\r\n"
                )),
                (413, "payload_too_large")
            );
        }
        assert_eq!(invalid(&"a".repeat(8_193)), (431, "headers_too_large"));
        let long = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(8_192));
        assert_eq!(invalid(&long), (431, "headers_too_large"));
    }

    #[test]
    fn rejects_malformed_requests() {
        for (raw, code) in [
            ("GET /\r\n\r\n", "invalid_request_line"),
            ("GET / HTTP/2\r\n\r\n", "invalid_request_line"),
            ("GET  / HTTP/1.1\r\n\r\n", "invalid_request_line"),
            (" / HTTP/1.1\r\n\r\n", "invalid_request_line"),
            ("GET http://x/ HTTP/1.1\r\n\r\n", "invalid_target"),
            ("GET / HTTP/1.1\r\nNoColon\r\n\r\n", "invalid_header"),
            ("GET / HTTP/1.1\r\n: x\r\n\r\n", "invalid_header"),
            ("GET / HTTP/1.1\r\nA : x\r\n\r\n", "invalid_header"),
            (
                "GET / HTTP/1.1\r\nContent-Length: +5\r\n\r\n",
                "invalid_content_length",
            ),
            (
                "GET / HTTP/1.1\r\nContent-Length:\r\n\r\n",
                "invalid_content_length",
            ),
            (
                "GET / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
                "conflicting_content_length",
            ),
        ] {
            assert_eq!(invalid(raw), (400, code), "{raw:?}");
        }
        assert_eq!(
            parse(b"GET / HTTP/1.1\r\nX: \xFF\r\n\r\n"),
            ParseResult::Invalid(HttpError::new(400, "invalid_headers"))
        );
    }
}
