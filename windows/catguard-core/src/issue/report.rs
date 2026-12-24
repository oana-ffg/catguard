//! Report validation and the exact JSON body.

use serde::Serialize;
use std::fmt;
use uuid::Uuid;

pub const PROJECT: &str = "catguard";
pub const MESSAGE_LIMIT: usize = 4_000;
pub const LOG_BYTE_LIMIT: usize = 50_000;
const BODY_BYTE_LIMIT: usize = 65_536;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssueReportDraft {
    pub summary: String,
    pub message: String,
    pub reply_to: String,
    /// The exact previewed text, or `None` when diagnostics are off.
    pub diagnostics: Option<String>,
}

impl IssueReportDraft {
    /// The description length the service counts, in UTF-16 code units.
    pub fn message_length(&self) -> usize {
        utf16_length(trim(&self.message))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueReportContext {
    pub app_version: String,
    pub os: String,
}

/// Validated report contents. Equality is byte for byte, because retrying under
/// the same report ID requires exactly the same payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueReportDetails {
    pub app_version: String,
    pub os: Option<String>,
    pub summary: Option<String>,
    pub message: String,
    pub reply_to: Option<String>,
    pub logs: Option<String>,
}

impl IssueReportDetails {
    pub fn new(
        draft: &IssueReportDraft,
        context: &IssueReportContext,
    ) -> Result<Self, IssueReportValidation> {
        use IssueReportValidation as Invalid;

        let app_version = line(&context.app_version, 64).ok_or(Invalid::AppVersion)?;
        if app_version.is_empty() {
            return Err(Invalid::AppVersion);
        }
        let os = optional_line(&context.os, 120).ok_or(Invalid::Os)?;
        let summary = optional_line(&draft.summary, 160).ok_or(Invalid::Summary)?;
        let message = trim(&draft.message).to_owned();
        if message.is_empty() || utf16_length(&message) > MESSAGE_LIMIT {
            return Err(Invalid::Message);
        }
        let reply_to = optional_line(&draft.reply_to, 254).ok_or(Invalid::ReplyTo)?;
        if reply_to.as_deref().is_some_and(|email| !is_email(email)) {
            return Err(Invalid::ReplyTo);
        }
        let logs = draft.diagnostics.clone();
        if logs.as_ref().is_some_and(|l| l.len() > LOG_BYTE_LIMIT) {
            return Err(Invalid::Logs);
        }
        Ok(Self {
            app_version,
            os,
            summary,
            message,
            reply_to,
            logs,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueReportValidation {
    AppVersion,
    Os,
    Summary,
    Message,
    ReplyTo,
    Logs,
}

impl fmt::Display for IssueReportValidation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::AppVersion => "CatGuard’s version is unavailable or invalid.",
            Self::Os => "The Windows version could not be included.",
            Self::Summary => "Enter a single-line summary of up to 160 UTF-16 code units.",
            Self::Message => "Enter a description of 1–4,000 UTF-16 code units.",
            Self::ReplyTo => "Enter one valid email address or leave it blank.",
            Self::Logs => "The diagnostics exceed 50,000 bytes. Turn them off to send the report.",
        })
    }
}

#[derive(Debug, Clone)]
pub struct IssueReport {
    pub id: Uuid,
    pub details: IssueReportDetails,
}

#[derive(Debug, PartialEq, Eq)]
pub struct BodyTooLarge;

impl IssueReport {
    /// Uppercase, the form macOS sends and shows.
    pub fn id_text(&self) -> String {
        format_id(self.id)
    }

    pub fn body(&self, token: &str, nonce: &str) -> Result<Vec<u8>, BodyTooLarge> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Payload<'a> {
            report_id: String,
            challenge_token: &'a str,
            challenge_nonce: &'a str,
            project: &'a str,
            app_version: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            os: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            summary: Option<&'a str>,
            message: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            reply_to: Option<&'a str>,
            include_logs: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            logs: Option<&'a str>,
        }

        let details = &self.details;
        let body = serde_json::to_vec(&Payload {
            report_id: self.id_text(),
            challenge_token: token,
            challenge_nonce: nonce,
            project: PROJECT,
            app_version: &details.app_version,
            os: details.os.as_deref(),
            summary: details.summary.as_deref(),
            message: &details.message,
            reply_to: details.reply_to.as_deref(),
            include_logs: details.logs.is_some(),
            logs: details.logs.as_deref(),
        })
        .expect("report payloads always serialize");
        if body.len() > BODY_BYTE_LIMIT {
            return Err(BodyTooLarge);
        }
        Ok(body)
    }
}

pub fn format_id(id: Uuid) -> String {
    id.hyphenated().to_string().to_uppercase()
}

/// Trims exactly what ECMAScript `String.trim()` trims on the intake service.
pub(super) fn trim(text: &str) -> &str {
    text.trim_matches(|c| {
        matches!(
            c,
            '\u{0009}'..='\u{000D}'
                | ' '
                | '\u{00A0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
        )
    })
}

fn utf16_length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Returns the trimmed text, or `None` if it is too long or spans lines.
fn line(text: &str, limit: usize) -> Option<String> {
    let trimmed = trim(text);
    let valid = utf16_length(trimmed) <= limit && !text.contains(['\n', '\r']);
    valid.then(|| trimmed.to_owned())
}

/// The outer `None` means invalid, the inner one blank.
fn optional_line(text: &str, limit: usize) -> Option<Option<String>> {
    line(text, limit).map(|text| (!text.is_empty()).then_some(text))
}

/// The service's rule: an unquoted ASCII local part and a dotted domain name.
fn is_email(text: &str) -> bool {
    let Some((local, domain)) = text.split_once('@') else {
        return false;
    };
    let is_atom = |atom: &str| {
        !atom.is_empty()
            && atom
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+/=?^_`{|}~-".contains(&b))
    };
    let is_label = |label: &str| {
        (1..=63).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    local.len() <= 64
        && local.split('.').all(is_atom)
        && domain.contains('.')
        && domain.split('.').all(is_label)
}

#[cfg(test)]
pub(super) mod testing {
    use super::*;

    pub fn context() -> IssueReportContext {
        IssueReportContext {
            app_version: "0.4.0".to_owned(),
            os: "Windows 11 (build 26100)".to_owned(),
        }
    }

    pub fn report(diagnostics: Option<String>) -> IssueReport {
        let draft = IssueReportDraft {
            message: "Hook stopped.".to_owned(),
            diagnostics,
            ..IssueReportDraft::default()
        };
        IssueReport {
            id: Uuid::from_u128(0xABCD),
            details: IssueReportDetails::new(&draft, &context()).unwrap(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::context;
    use super::*;

    fn validate(
        change: impl FnOnce(&mut IssueReportDraft),
    ) -> Result<IssueReportDetails, IssueReportValidation> {
        let mut draft = IssueReportDraft {
            message: "Hook stopped.".to_owned(),
            ..IssueReportDraft::default()
        };
        change(&mut draft);
        IssueReportDetails::new(&draft, &context())
    }

    #[test]
    fn counts_the_description_in_utf16_units_after_trimming() {
        // The emoji is two UTF-16 units and four UTF-8 bytes.
        let at_limit = format!("\u{FEFF} {}🐈\n", "a".repeat(3_998));
        assert_eq!(
            validate(|d| d.message = at_limit).unwrap().message.len(),
            3_998 + 4
        );
        let over_limit = format!("{}🐈", "a".repeat(3_999));
        for invalid in [over_limit, " \n\u{3000}".to_owned(), String::new()] {
            assert_eq!(
                validate(|d| d.message = invalid),
                Err(IssueReportValidation::Message)
            );
        }
    }

    #[test]
    fn validates_summary_logs_and_context() {
        assert_eq!(validate(|d| d.summary = "  ".into()).unwrap().summary, None);
        for invalid in ["two\nlines".to_owned(), "a".repeat(161)] {
            assert_eq!(
                validate(|d| d.summary = invalid),
                Err(IssueReportValidation::Summary)
            );
        }
        assert!(validate(|d| d.diagnostics = Some("a".repeat(50_000))).is_ok());
        assert_eq!(
            validate(|d| d.diagnostics = Some("a".repeat(50_001))),
            Err(IssueReportValidation::Logs)
        );
        let draft = IssueReportDraft {
            message: "x".to_owned(),
            ..IssueReportDraft::default()
        };
        let no_version = IssueReportContext {
            app_version: String::new(),
            ..context()
        };
        assert_eq!(
            IssueReportDetails::new(&draft, &no_version),
            Err(IssueReportValidation::AppVersion)
        );
    }

    #[test]
    fn validates_reply_addresses() {
        for valid in ["", "a@b.co", "first.last+tag@sub.example.org"] {
            assert!(validate(|d| d.reply_to = valid.into()).is_ok(), "{valid}");
        }
        let long_local = format!("{}@example.org", "a".repeat(65));
        for invalid in [
            "plain",
            "a@b",
            "a@@b.co",
            "a@b@c.co",
            ".a@b.co",
            "a..b@c.co",
            "a@-b.co",
            "a@b-.co",
            "a@b..co",
            "a b@c.co",
            "ä@b.co",
            "a@b.co, c@d.co",
            &long_local,
        ] {
            assert_eq!(
                validate(|d| d.reply_to = invalid.into()),
                Err(IssueReportValidation::ReplyTo),
                "{invalid}"
            );
        }
    }

    #[test]
    fn body_has_the_service_fields_and_omits_blank_ones() {
        let report = testing::report(None);
        assert_eq!(
            String::from_utf8(report.body("tok/en", "7").unwrap()).unwrap(),
            r#"{"reportId":"00000000-0000-0000-0000-00000000ABCD","challengeToken":"tok/en","challengeNonce":"7","project":"catguard","appVersion":"0.4.0","os":"Windows 11 (build 26100)","message":"Hook stopped.","includeLogs":false}"#
        );
        let with_logs = testing::report(Some("Protection: guarded".into()));
        let body: serde_json::Value =
            serde_json::from_slice(&with_logs.body("t", "0").unwrap()).unwrap();
        assert_eq!(body["includeLogs"], true);
        assert_eq!(body["logs"], "Protection: guarded");
    }

    #[test]
    fn body_limit_counts_json_escaping() {
        let escaped = testing::report(Some("\\".repeat(40_000)));
        assert_eq!(escaped.body("", ""), Err(BodyTooLarge));
    }
}
