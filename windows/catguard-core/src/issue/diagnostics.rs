//! Opt-in diagnostics built only from a fixed vocabulary.
//!
//! No field or event can hold free-form text apart from the version strings, so
//! URLs, secrets, source names, error messages and input can never leak into one.

use super::report::{IssueReportContext, LOG_BYTE_LIMIT};
use crate::input_guard::HookStatus;
use crate::protection::ProtectionKind;
use std::collections::VecDeque;

const EVENT_CAPACITY: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticEvent {
    RemoteTriggerChanged { active_count: usize },
    ProtectionChanged(ProtectionKind),
}

impl DiagnosticEvent {
    fn text(self) -> String {
        match self {
            Self::RemoteTriggerChanged { active_count } => {
                format!("Remote triggers active: {active_count}.")
            }
            Self::ProtectionChanged(kind) => {
                format!("Protection changed to {}.", protection_name(kind))
            }
        }
    }
}

/// The most recent events, oldest first.
#[derive(Debug, Clone, Default)]
pub struct DiagnosticLog(VecDeque<DiagnosticEvent>);

impl DiagnosticLog {
    pub fn record(&mut self, event: DiagnosticEvent) {
        if self.0.len() == EVENT_CAPACITY {
            self.0.pop_front();
        }
        self.0.push_back(event);
    }
}

#[derive(Debug, Clone)]
pub struct IssueDiagnostics {
    pub manual_arm_active: bool,
    pub webhook_listener_enabled: bool,
    pub active_remote_source_count: usize,
    pub protection: ProtectionKind,
    pub hooks: HookStatus,
    pub log: DiagnosticLog,
}

impl IssueDiagnostics {
    /// The exact text that is previewed and sent.
    pub fn preview(&self, context: &IssueReportContext) -> String {
        let either = |on, yes, no| if on { yes } else { no };
        let mut lines = vec![
            format!("CatGuard version: {}", context.app_version),
            format!("Windows version: {}", context.os),
            format!("Architecture: {}", std::env::consts::ARCH),
            format!(
                "Manual arm: {}",
                either(self.manual_arm_active, "active", "inactive")
            ),
            format!(
                "Webhook listener: {}",
                either(self.webhook_listener_enabled, "enabled", "disabled")
            ),
            format!(
                "Active remote triggers: {}",
                self.active_remote_source_count
            ),
            format!("Protection: {}", protection_name(self.protection)),
            format!(
                "Input hooks: {}",
                match self.hooks {
                    HookStatus::Stopped => "stopped",
                    HookStatus::Installed => "installed",
                    HookStatus::Unresponsive => "unresponsive",
                }
            ),
            String::new(),
            "Recent CatGuard events".to_owned(),
        ];
        if self.log.0.is_empty() {
            lines.push("No events recorded.".to_owned());
        }
        lines.extend(self.log.0.iter().map(|event| event.text()));
        let text = lines.join("\n");
        debug_assert!(text.len() <= LOG_BYTE_LIMIT);
        text
    }
}

fn protection_name(kind: ProtectionKind) -> &'static str {
    match kind {
        ProtectionKind::InputActive => "input active",
        ProtectionKind::Guarded => "guarded",
        ProtectionKind::Bypassed => "bypassed",
        ProtectionKind::Unavailable => "unavailable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::issue::report::testing::context;

    #[test]
    fn preview_contains_only_the_allowlisted_lines() {
        let mut log = DiagnosticLog::default();
        log.record(DiagnosticEvent::RemoteTriggerChanged { active_count: 2 });
        log.record(DiagnosticEvent::ProtectionChanged(ProtectionKind::Guarded));
        let diagnostics = IssueDiagnostics {
            manual_arm_active: true,
            webhook_listener_enabled: true,
            active_remote_source_count: 2,
            protection: ProtectionKind::Guarded,
            hooks: HookStatus::Installed,
            log,
        };
        let expected = format!(
            "CatGuard version: 0.4.0\n\
             Windows version: Windows 11 (build 26100)\n\
             Architecture: {}\n\
             Manual arm: active\n\
             Webhook listener: enabled\n\
             Active remote triggers: 2\n\
             Protection: guarded\n\
             Input hooks: installed\n\
             \n\
             Recent CatGuard events\n\
             Remote triggers active: 2.\n\
             Protection changed to guarded.",
            std::env::consts::ARCH
        );
        assert_eq!(diagnostics.preview(&context()), expected);
    }

    #[test]
    fn log_keeps_only_the_latest_events() {
        let mut log = DiagnosticLog::default();
        for active_count in 0..100 {
            log.record(DiagnosticEvent::RemoteTriggerChanged { active_count });
        }
        assert_eq!(log.0.len(), EVENT_CAPACITY);
        assert_eq!(
            log.0.front(),
            Some(&DiagnosticEvent::RemoteTriggerChanged { active_count: 36 })
        );
    }
}
