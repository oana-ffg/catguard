//! A deliberately small, strict URL parser.
//!
//! The parsed parts go straight to the HTTP client, so the validated host is by
//! construction the contacted host.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Https,
}

impl Scheme {
    fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }
}

/// An absolute `http` or `https` URL without credentials or a fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub scheme: Scheme,
    /// A DNS name, an IPv4 literal, or an IPv6 literal without brackets.
    pub host: String,
    explicit_port: Option<u16>,
    /// The path and query. Empty or starting with `/`.
    pub target: String,
}

impl Url {
    pub fn parse(text: &str) -> Option<Self> {
        if !text.bytes().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        let (scheme, rest) = text.split_once("://")?;
        let scheme = match scheme.to_ascii_lowercase().as_str() {
            "http" => Scheme::Http,
            "https" => Scheme::Https,
            _ => return None,
        };
        let authority_end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
        let (authority, target) = rest.split_at(authority_end);
        if authority.contains('@') || target.contains(['#', '\\']) {
            return None;
        }

        let (host, port) = match authority.strip_prefix('[') {
            Some(bracketed) => {
                let (host, after) = bracketed.split_once(']')?;
                host.parse::<Ipv6Addr>().ok()?;
                (host, after)
            }
            None => {
                let host_end = authority.find(':').unwrap_or(authority.len());
                let (host, after) = authority.split_at(host_end);
                let valid = !host.is_empty()
                    && host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
                if !valid {
                    return None;
                }
                (host, after)
            }
        };
        let explicit_port = match port.strip_prefix(':') {
            Some(digits) if digits.bytes().all(|b| b.is_ascii_digit()) => {
                Some(digits.parse().ok().filter(|port| *port != 0)?)
            }
            None if port.is_empty() => None,
            _ => return None,
        };
        Some(Self {
            scheme,
            host: host.to_owned(),
            explicit_port,
            target: target.to_owned(),
        })
    }

    pub fn port(&self) -> u16 {
        self.explicit_port.unwrap_or(self.scheme.default_port())
    }

    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }

    /// The same origin with a different path.
    pub fn with_path(&self, path: &str) -> Self {
        Self {
            target: path.to_owned(),
            ..self.clone()
        }
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.scheme {
            Scheme::Http => "http://",
            Scheme::Https => "https://",
        })?;
        if self.host.contains(':') {
            write!(f, "[{}]", self.host)?;
        } else {
            f.write_str(&self.host)?;
        }
        if let Some(port) = self.explicit_port {
            write!(f, ":{port}")?;
        }
        f.write_str(&self.target)
    }
}

/// Normalizes a user-entered webhook address to its origin. Accepts
/// `http://host:38471` with or without one of the documented endpoint paths.
pub fn normalized_webhook_base(raw: &str) -> Option<Url> {
    let url = Url::parse(raw.trim())?;
    if url.target.contains('?') || (url.scheme == Scheme::Http && !is_private_http_host(&url.host))
    {
        return None;
    }
    let path = url.path().trim_end_matches('/');
    matches!(path, "" | "/v1/guard" | "/v1/status" | "/v1/health").then(|| url.with_path(""))
}

/// Cleartext HTTP is limited to hosts that can only be local: single-label and
/// `.local` names, and private, loopback or link-local addresses. These are the
/// same rules macOS App Transport Security imposes on the Mac app.
fn is_private_http_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    if host.ends_with(".local") {
        return true;
    }
    if let Ok(address) = host.parse::<Ipv6Addr>() {
        return address.is_loopback()
            || address.is_unicast_link_local()
            || address.is_unique_local();
    }
    if !host.contains('.') {
        // Integer and hexadecimal spellings of an IPv4 address are not host names.
        return !host.bytes().all(|b| b.is_ascii_digit()) && !host.starts_with("0x");
    }
    // The standard parser already rejects ambiguous octal octets.
    host.parse::<Ipv4Addr>().is_ok_and(|address| {
        address.is_private() || address.is_loopback() || address.is_link_local()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normalized(raw: &str) -> Option<String> {
        normalized_webhook_base(raw).map(|url| url.to_string())
    }

    #[test]
    fn accepts_and_normalizes_private_http_and_any_https() {
        for (raw, expected) in [
            ("http://192.168.50.10:38471/", "http://192.168.50.10:38471"),
            (" http://10.0.0.5:38471 ", "http://10.0.0.5:38471"),
            ("http://172.16.4.2:38471", "http://172.16.4.2:38471"),
            ("http://172.31.255.1:38471", "http://172.31.255.1:38471"),
            ("http://169.254.10.20:38471", "http://169.254.10.20:38471"),
            ("http://127.0.0.1:38471", "http://127.0.0.1:38471"),
            ("http://[::1]:38471", "http://[::1]:38471"),
            ("http://[fe80::1]:38471", "http://[fe80::1]:38471"),
            ("http://[fd00::1]:38471", "http://[fd00::1]:38471"),
            ("http://loki:38471", "http://loki:38471"),
            ("HTTP://loki.local:38471", "http://loki.local:38471"),
            (
                "https://cat.home.arpa:38471/v1/guard",
                "https://cat.home.arpa:38471",
            ),
            ("https://100.64.0.10:38471", "https://100.64.0.10:38471"),
            ("https://example.com", "https://example.com"),
        ] {
            assert_eq!(normalized(raw).as_deref(), Some(expected), "{raw}");
        }
    }

    #[test]
    fn rejects_public_http_credentials_and_unexpected_parts() {
        for raw in [
            "",
            "loki:38471",
            "http://cat.home.arpa:38471",
            "http://100.64.0.10:38471",
            "http://172.15.0.1:38471",
            "http://172.32.0.1:38471",
            "http://8.8.8.8:38471",
            "http://134744072:38471",
            "http://0x08080808:38471",
            "http://010.0.0.1:38471",
            "http://[2001:db8::1]:38471",
            "http://[not-an-address]:38471",
            "ftp://192.168.50.10:38471",
            "http://user:pass@192.168.50.10:38471",
            "http://192.168.50.10:38471/unexpected/path",
            "http://192.168.50.10:38471/v1/guard?x=1",
            "http://192.168.50.10:38471/#fragment",
            "http://192.168.50.10\\@example.com",
            "http://loki:0",
            "http://loki:",
            "http://loki:+80",
            "http://loki:99999",
            "http://lo ki:38471",
        ] {
            assert_eq!(normalized(raw), None, "{raw}");
        }
    }

    #[test]
    fn exposes_connection_parts() {
        let url = Url::parse("https://github.com/a/b?c=d").unwrap();
        assert_eq!((url.host.as_str(), url.port()), ("github.com", 443));
        assert_eq!((url.path(), url.target.as_str()), ("/a/b", "/a/b?c=d"));
        let status = normalized_webhook_base("http://loki:38471")
            .unwrap()
            .with_path("/v1/status");
        assert_eq!(status.to_string(), "http://loki:38471/v1/status");
        assert_eq!(status.port(), 38_471);
    }
}
