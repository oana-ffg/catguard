//! Request signing, verification and replay protection.

use super::messages::is_token_byte;
use crate::hex;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::{Duration, SystemTime};

pub const TIMESTAMP_HEADER: &str = "X-CatGuard-Timestamp";
pub const NONCE_HEADER: &str = "X-CatGuard-Nonce";
pub const SIGNATURE_HEADER: &str = "X-CatGuard-Signature";
pub const MINIMUM_SECRET_BYTES: usize = 16;

const MAX_CLOCK_SKEW_SECONDS: u64 = 60;
const REPLAY_RETENTION: Duration = Duration::from_secs(120);
const REPLAY_CAPACITY: usize = 2_048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    NotConfigured,
    MissingHeaders,
    InvalidTimestamp,
    TimestampOutOfRange,
    InvalidNonce,
    InvalidSignature,
    ReplayedNonce,
}

impl AuthError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotConfigured => "webhook_secret_unavailable",
            Self::MissingHeaders => "missing_auth_headers",
            Self::InvalidTimestamp => "invalid_timestamp",
            Self::TimestampOutOfRange => "timestamp_out_of_range",
            Self::InvalidNonce => "invalid_nonce",
            Self::InvalidSignature => "invalid_signature",
            Self::ReplayedNonce => "replayed_nonce",
        }
    }

    pub fn status(self) -> u16 {
        match self {
            Self::NotConfigured => 503,
            _ => 401,
        }
    }
}

/// The signed parts of a request. `path` excludes any query string.
#[derive(Debug, Clone, Copy)]
pub struct SignedParts<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub body: &'a [u8],
}

impl SignedParts<'_> {
    fn mac(&self, timestamp: &str, nonce: &str, secret: &str) -> Hmac<Sha256> {
        let canonical = format!(
            "{}\n{}\n{timestamp}\n{nonce}\n{}",
            self.method.to_ascii_uppercase(),
            self.path,
            hex::encode(&Sha256::digest(self.body)),
        );
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
            .expect("HMAC accepts keys of any length");
        mac.update(canonical.as_bytes());
        mac
    }

    pub fn sign(&self, timestamp: u64, nonce: &str, secret: &str) -> String {
        let mac = self.mac(&timestamp.to_string(), nonce, secret);
        format!("v1={}", hex::encode(&mac.finalize().into_bytes()))
    }

    /// The three authentication headers for a new request.
    pub fn signed_headers(&self, secret: &str, now: SystemTime) -> Vec<(&'static str, String)> {
        let timestamp = unix_seconds(now);
        let nonce = generate_nonce();
        let signature = self.sign(timestamp, &nonce, secret);
        vec![
            (TIMESTAMP_HEADER, timestamp.to_string()),
            (NONCE_HEADER, nonce),
            (SIGNATURE_HEADER, signature),
        ]
    }
}

/// Nonces accepted recently. Only correctly signed requests are ever recorded, so
/// an unauthenticated sender can neither fill the cache nor burn a nonce.
#[derive(Debug, Default)]
pub struct ReplayCache {
    seen: HashMap<String, SystemTime>,
}

impl ReplayCache {
    /// Records `nonce` and returns whether it was new.
    fn insert(&mut self, nonce: &str, now: SystemTime) -> bool {
        self.seen
            .retain(|_, seen_at| *seen_at + REPLAY_RETENTION > now);
        if self.seen.contains_key(nonce) {
            return false;
        }
        if self.seen.len() >= REPLAY_CAPACITY
            && let Some(oldest) = self.seen.iter().min_by_key(|(_, at)| **at)
        {
            let oldest = oldest.0.clone();
            self.seen.remove(&oldest);
        }
        self.seen.insert(nonce.to_owned(), now);
        true
    }
}

/// `header` looks a header up by its lowercase name.
pub fn verify<'a>(
    parts: &SignedParts<'_>,
    header: impl Fn(&str) -> Option<&'a str>,
    secret: &str,
    now: SystemTime,
    replay_cache: &mut ReplayCache,
) -> Result<(), AuthError> {
    if secret.is_empty() {
        return Err(AuthError::NotConfigured);
    }
    let required = |name: &str| {
        header(&name.to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .ok_or(AuthError::MissingHeaders)
    };
    let timestamp_text = required(TIMESTAMP_HEADER)?;
    let nonce = required(NONCE_HEADER)?;
    let signature = required(SIGNATURE_HEADER)?;

    if !timestamp_text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AuthError::InvalidTimestamp);
    }
    let timestamp: u64 = timestamp_text
        .parse()
        .map_err(|_| AuthError::InvalidTimestamp)?;
    if unix_seconds(now).abs_diff(timestamp) > MAX_CLOCK_SKEW_SECONDS {
        return Err(AuthError::TimestampOutOfRange);
    }
    if !(16..=64).contains(&nonce.len()) || !nonce.bytes().all(is_token_byte) {
        return Err(AuthError::InvalidNonce);
    }

    let signature = signature
        .strip_prefix("v1=")
        .and_then(hex::decode)
        .ok_or(AuthError::InvalidSignature)?;
    // Constant-time comparison, which also rejects any other length.
    parts
        .mac(timestamp_text, nonce, secret)
        .verify_slice(&signature)
        .map_err(|_| AuthError::InvalidSignature)?;

    if replay_cache.insert(nonce, now) {
        Ok(())
    } else {
        Err(AuthError::ReplayedNonce)
    }
}

pub fn generate_nonce() -> String {
    random_hex::<16>()
}

pub fn generate_secret() -> String {
    random_hex::<32>()
}

fn random_hex<const BYTES: usize>() -> String {
    let mut bytes = [0_u8; BYTES];
    getrandom::fill(&mut bytes).expect("the operating system must provide randomness");
    hex::encode(&bytes)
}

fn unix_seconds(at: SystemTime) -> u64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "test-secret-0123456789abcdef";
    const BODY: &[u8] = br#"{"source":"cat-desk-detector","action":"on"}"#;
    const POST: SignedParts = SignedParts {
        method: "POST",
        path: "/v1/guard",
        body: BODY,
    };

    fn vector_time() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_798_142_400)
    }

    fn check(
        parts: &SignedParts,
        headers: &[(&'static str, String)],
        now: SystemTime,
        cache: &mut ReplayCache,
    ) -> Result<(), AuthError> {
        let lookup = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        verify(parts, lookup, SECRET, now, cache)
    }

    #[test]
    fn matches_the_documented_post_vector() {
        assert_eq!(
            hex::encode(&Sha256::digest(BODY)),
            "2341c1dfe45def612f7667d19e9211eeaf2021f9a7d61445ffac3d586ae0f68f"
        );
        assert_eq!(
            POST.sign(1_798_142_400, "0123456789abcdef0123456789abcdef", SECRET),
            "v1=dbcdae772e74b647d08014c0c011b668a36c60a0e76660efabd712cbe03d52ef"
        );
    }

    #[test]
    fn matches_the_documented_get_vector() {
        assert_eq!(
            hex::encode(&Sha256::digest(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let status = SignedParts {
            method: "get",
            path: "/v1/status",
            body: b"",
        };
        assert_eq!(
            status.sign(1_798_142_400, "fedcba9876543210fedcba9876543210", SECRET),
            "v1=728cb673c226742de49cd3d6581a2941a766ef126b1495002dc7ea4ff5fe8677"
        );
    }

    #[test]
    fn accepts_once_then_rejects_the_replay() {
        let now = vector_time();
        let headers = POST.signed_headers(SECRET, now);
        let mut cache = ReplayCache::default();
        assert_eq!(check(&POST, &headers, now, &mut cache), Ok(()));
        for seconds in [0, 1, 59] {
            let later = now + Duration::from_secs(seconds);
            assert_eq!(
                check(&POST, &headers, later, &mut cache),
                Err(AuthError::ReplayedNonce)
            );
        }
    }

    #[test]
    fn tampering_is_rejected_without_burning_the_nonce() {
        let now = vector_time();
        let headers = POST.signed_headers(SECRET, now);
        let mut cache = ReplayCache::default();
        let tampered = SignedParts {
            body: br#"{"source":"cat-desk-detector","action":"off"}"#,
            ..POST
        };
        let other_path = SignedParts {
            path: "/v1/status",
            ..POST
        };
        for parts in [tampered, other_path] {
            assert_eq!(
                check(&parts, &headers, now, &mut cache),
                Err(AuthError::InvalidSignature)
            );
        }
        assert_eq!(check(&POST, &headers, now, &mut cache), Ok(()));
    }

    #[test]
    fn allows_sixty_seconds_of_clock_skew_either_way() {
        let now = vector_time();
        for (offset, expected) in [(60, Ok(())), (61, Err(AuthError::TimestampOutOfRange))] {
            for signed_at in [
                now + Duration::from_secs(offset),
                now - Duration::from_secs(offset),
            ] {
                let headers = POST.signed_headers(SECRET, signed_at);
                assert_eq!(
                    check(&POST, &headers, now, &mut ReplayCache::default()),
                    expected
                );
            }
        }
    }

    #[test]
    fn reports_each_malformed_header() {
        let now = vector_time();
        let valid = POST.signed_headers(SECRET, now);
        let with = |name: &str, value: &str| {
            let mut headers = valid.clone();
            headers.iter_mut().find(|(key, _)| *key == name).unwrap().1 = value.to_owned();
            check(&POST, &headers, now, &mut ReplayCache::default())
        };
        assert_eq!(with(TIMESTAMP_HEADER, ""), Err(AuthError::MissingHeaders));
        for timestamp in ["soon", "+1798142400", "-1", "99999999999999999999999"] {
            assert_eq!(
                with(TIMESTAMP_HEADER, timestamp),
                Err(AuthError::InvalidTimestamp)
            );
        }
        for nonce in ["short", "has space in it!!", &"a".repeat(65)] {
            assert_eq!(with(NONCE_HEADER, nonce), Err(AuthError::InvalidNonce));
        }
        for signature in ["v1=", "v1=abcd", "v2=00", "v1=zz"] {
            assert_eq!(
                with(SIGNATURE_HEADER, signature),
                Err(AuthError::InvalidSignature)
            );
        }
        assert_eq!(
            verify(&POST, |_| None, "", now, &mut ReplayCache::default()),
            Err(AuthError::NotConfigured)
        );
    }

    #[test]
    fn replay_cache_forgets_after_retention_and_stays_bounded() {
        let now = vector_time();
        let mut cache = ReplayCache::default();
        assert!(cache.insert("first", now));
        assert!(!cache.insert("first", now + Duration::from_secs(119)));
        assert!(cache.insert("first", now + Duration::from_secs(120)));

        let later = now + Duration::from_secs(1_000);
        for index in 0..REPLAY_CAPACITY + 10 {
            let at = later + Duration::from_millis(index as u64);
            assert!(cache.insert(&format!("nonce-{index}"), at));
        }
        assert_eq!(cache.seen.len(), REPLAY_CAPACITY);
        assert!(!cache.seen.contains_key("nonce-0"), "oldest goes first");
    }

    #[test]
    fn generated_tokens_are_random_hex() {
        assert_eq!(generate_nonce().len(), 32);
        assert_eq!(generate_secret().len(), 64);
        assert_ne!(generate_secret(), generate_secret());
    }
}
