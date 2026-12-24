//! Native notifications.

use catguard_core::coordinator::SessionNotifier;
use catguard_core::session::GuardSessionReport;
use std::fs;
use std::path::{Path, PathBuf};
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{
    NotificationSetting, ToastNotification, ToastNotificationManager,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};
use windows::core::{HSTRING, Result};

use super::clock::WindowsClock;

const APP_ID: &str = "com.firefungames.catguard";
const ICON: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/CatGuard.png"));
/// Windows refuses a notification whose XML exceeds 5 KB.
const MAX_BYPASS_TIMES: usize = 20;

pub struct Notifier {
    icon: PathBuf,
}

impl Notifier {
    pub fn new(data_directory: &Path) -> Self {
        Self {
            icon: data_directory.join("notification-icon.png"),
        }
    }

    pub fn show(&self, title: &str, lines: &[String]) -> std::result::Result<(), String> {
        let explain = |error: windows::core::Error| error.to_string();
        self.register().map_err(|error| error.to_string())?;
        let app_id = HSTRING::from(APP_ID);
        let notifier =
            ToastNotificationManager::CreateToastNotifierWithId(&app_id).map_err(explain)?;
        if notifier.Setting().map_err(explain)? != NotificationSetting::Enabled {
            return Err("notifications are turned off in Windows Settings.".to_owned());
        }
        let toast = notification(title, lines).map_err(explain)?;
        notifier.Show(&toast).map_err(explain)
    }

    /// Unpackaged apps introduce themselves through the registry.
    fn register(&self) -> std::io::Result<()> {
        if !self.icon.exists() {
            if let Some(directory) = self.icon.parent() {
                fs::create_dir_all(directory)?;
            }
            fs::write(&self.icon, ICON)?;
        }
        let key = HSTRING::from(format!(r"Software\Classes\AppUserModelId\{APP_ID}"));
        for (name, value) in [
            ("DisplayName", "CatGuard".to_owned()),
            ("IconUri", self.icon.display().to_string()),
        ] {
            let data: Vec<u16> = value.encode_utf16().chain([0]).collect();
            // SAFETY: `data` is live and its size in bytes is stated correctly.
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    &key,
                    &HSTRING::from(name),
                    REG_SZ.0,
                    Some(data.as_ptr().cast()),
                    size_of_val(data.as_slice()) as u32,
                )
            }
            .ok()?;
        }
        Ok(())
    }
}

impl SessionNotifier for Notifier {
    fn session_ended(&self, report: &GuardSessionReport) -> std::result::Result<(), String> {
        self.show("CatGuard session ended", &session_lines(report))
    }
}

/// Every count stays exact; only a very long list of times is shortened.
fn session_lines(report: &GuardSessionReport) -> Vec<String> {
    let mut lines = report.notification_lines(&WindowsClock);
    let hidden = report.bypass_times.len().saturating_sub(MAX_BYPASS_TIMES);
    if hidden > 0 {
        let first_time = 2;
        lines.splice(
            first_time..first_time + hidden,
            [format!("• {hidden} earlier")],
        );
    }
    lines
}

/// Plain toast text is cut after four lines, but grouped text is not.
fn notification(title: &str, lines: &[String]) -> Result<ToastNotification> {
    let lines: String = lines
        .iter()
        .map(|line| format!(r#"<text hint-style="body">{}</text>"#, escape(line)))
        .collect();
    let xml = format!(
        r#"<toast><visual><binding template="ToastGeneric"><text>{}</text><group><subgroup>{lines}</subgroup></group></binding></visual></toast>"#,
        escape(title)
    );
    let document = XmlDocument::new()?;
    document.LoadXml(&HSTRING::from(xml))?;
    ToastNotification::CreateToastNotification(&document)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn report(bypasses: usize) -> GuardSessionReport {
        GuardSessionReport {
            blocked_keyboard_inputs: 12,
            blocked_pointer_clicks: 3,
            bypass_times: vec![SystemTime::now(); bypasses],
        }
    }

    #[test]
    fn long_reports_fit_the_payload_limit_with_exact_counts() {
        let lines = session_lines(&report(500));
        assert_eq!(lines[0], "Bypasses: 500");
        assert_eq!(lines[2], "• 480 earlier");
        assert!(lines.contains(&"Blocked keyboard inputs: 12".to_owned()));
        assert!(lines.contains(&"Blocked pointer clicks: 3".to_owned()));
        let toast = notification("CatGuard session ended", &lines).unwrap();
        assert!(toast.Content().unwrap().GetXml().unwrap().len() * 2 < 5 * 1_024);
        assert_eq!(session_lines(&report(0)).len(), 2);
    }

    #[test]
    fn builds_valid_markup_from_any_text() {
        assert!(notification("a < b & c", &["<x> & \"y\"".to_owned()]).is_ok());
    }
}
