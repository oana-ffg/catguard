//! JSON messages and their validation.

use crate::http_client::TransportError;
use serde::{Deserialize, Serialize};
use std::time::Duration;

const MAX_SOURCE_LENGTH: usize = 64;
const MAX_TTL_SECONDS: i64 = 86_400;
/// Outgoing `on` webhooks are leases, so a peer recovers if this machine vanishes.
pub const LEASE_TTL_SECONDS: i64 = 300;
pub const LEASE_REFRESH_INTERVAL: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebhookAction {
    On,
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardRequest {
    pub source: String,
    pub action: WebhookAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_bypass: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force_rearm: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<i64>,
}

impl GuardRequest {
    /// The request this machine sends to its own peers.
    pub fn outgoing(source: &str, action: WebhookAction) -> Self {
        let is_on = action == WebhookAction::On;
        Self {
            source: source.to_owned(),
            action,
            override_bypass: is_on.then_some(true),
            force_rearm: None,
            ttl_seconds: is_on.then_some(LEASE_TTL_SECONDS),
        }
    }

    /// Returns the documented error code for an invalid request.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !is_valid_source(&self.source) {
            return Err("invalid_source");
        }
        if self
            .ttl_seconds
            .is_some_and(|ttl| !(0..=MAX_TTL_SECONDS).contains(&ttl))
        {
            return Err("invalid_ttl");
        }
        Ok(())
    }

    /// `overrideBypass` applies only when the source just became active, so lease
    /// refreshes and retries never interrupt a bypass. `forceRearm` always does.
    pub fn should_override_bypass(&self, became_active: bool) -> bool {
        self.action == WebhookAction::On
            && (self.force_rearm == Some(true)
                || (became_active && self.override_bypass.unwrap_or(true)))
    }

    /// The lease length, or `None` when the source never expires.
    pub fn lease(&self) -> Option<Duration> {
        let seconds = self.ttl_seconds.and_then(|ttl| u64::try_from(ttl).ok())?;
        (self.action == WebhookAction::On && seconds > 0).then(|| Duration::from_secs(seconds))
    }
}

/// `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`
pub fn is_valid_source(value: &str) -> bool {
    value.len() <= MAX_SOURCE_LENGTH
        && value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value.bytes().all(is_token_byte)
}

pub(super) fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardResponse {
    pub ok: bool,
    pub source: String,
    pub action: WebhookAction,
    pub protection: String,
    pub active_sources: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusResponse {
    pub ok: bool,
    pub platform: String,
    pub app_version: String,
    pub protection: String,
    pub focus_active: bool,
    pub manual_arm_active: bool,
    pub active_sources: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub ok: bool,
    pub error: String,
}

/// Why a peer could not be reached or refused a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerError {
    InvalidUrl,
    Transport(TransportError),
    Status {
        code: u16,
        api_error: Option<String>,
    },
    UnexpectedResponse,
}

impl PeerError {
    pub(super) fn from_status(code: u16, body: &[u8]) -> Self {
        // A peer's text reaches the tray menu, so accept only documented-looking codes.
        let api_error = serde_json::from_slice::<ErrorResponse>(body)
            .ok()
            .map(|response| response.error)
            .filter(|error| is_valid_source(error));
        Self::Status { code, api_error }
    }
}

impl std::fmt::Display for PeerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl => f.write_str("The saved address is not a valid webhook URL."),
            Self::Transport(error) => error.fmt(f),
            Self::Status {
                code,
                api_error: Some(error),
            } => write!(f, "HTTP {code} ({error})."),
            Self::Status { code, .. } => write!(f, "HTTP {code}."),
            Self::UnexpectedResponse => f.write_str("Peer returned an unexpected response."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> GuardRequest {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn validates_source_and_ttl() {
        let check = |source: &str, ttl: Option<i64>| {
            GuardRequest {
                source: source.to_owned(),
                action: WebhookAction::On,
                override_bypass: None,
                force_rearm: None,
                ttl_seconds: ttl,
            }
            .validate()
        };
        for source in ["focus-brunnr", "cat_desk.1", "9", &"a".repeat(64)] {
            assert_eq!(check(source, None), Ok(()), "{source}");
        }
        for source in ["", "bad source", "-dash", ".dot", "kät", &"a".repeat(65)] {
            assert_eq!(check(source, None), Err("invalid_source"), "{source}");
        }
        for ttl in [0, 1, 86_400] {
            assert_eq!(check("ok", Some(ttl)), Ok(()));
        }
        for ttl in [-1, 86_401] {
            assert_eq!(check("ok", Some(ttl)), Err("invalid_ttl"));
        }
    }

    #[test]
    fn override_applies_only_to_newly_active_sources_unless_forced() {
        let default_on = parse(r#"{"source":"ok","action":"on"}"#);
        assert!(default_on.should_override_bypass(true));
        assert!(!default_on.should_override_bypass(false));

        let declined = parse(r#"{"source":"ok","action":"on","overrideBypass":false}"#);
        assert!(!declined.should_override_bypass(true));

        let forced =
            parse(r#"{"source":"ok","action":"on","overrideBypass":false,"forceRearm":true}"#);
        assert!(forced.should_override_bypass(false));

        let off = parse(r#"{"source":"ok","action":"off","forceRearm":true}"#);
        assert!(!off.should_override_bypass(true));
    }

    #[test]
    fn lease_exists_only_for_a_positive_ttl_on() {
        assert_eq!(parse(r#"{"source":"ok","action":"on"}"#).lease(), None);
        assert_eq!(
            parse(r#"{"source":"ok","action":"on","ttlSeconds":0}"#).lease(),
            None
        );
        assert_eq!(
            parse(r#"{"source":"ok","action":"off","ttlSeconds":9}"#).lease(),
            None
        );
        assert_eq!(
            parse(r#"{"source":"ok","action":"on","ttlSeconds":9}"#).lease(),
            Some(Duration::from_secs(9))
        );
    }

    #[test]
    fn outgoing_requests_match_the_documented_shape() {
        let json =
            |action| serde_json::to_string(&GuardRequest::outgoing("manual-loki", action)).unwrap();
        assert_eq!(
            json(WebhookAction::On),
            r#"{"source":"manual-loki","action":"on","overrideBypass":true,"ttlSeconds":300}"#
        );
        assert_eq!(
            json(WebhookAction::Off),
            r#"{"source":"manual-loki","action":"off"}"#
        );
    }

    #[test]
    fn unexpected_peer_error_text_is_not_repeated() {
        let error = |body: &str| PeerError::from_status(401, body.as_bytes()).to_string();
        assert_eq!(
            error(r#"{"ok":false,"error":"invalid_signature"}"#),
            "HTTP 401 (invalid_signature)."
        );
        assert_eq!(
            error(r#"{"ok":false,"error":"<b>call us</b>"}"#),
            "HTTP 401."
        );
        assert_eq!(error("not json"), "HTTP 401.");
    }
}
