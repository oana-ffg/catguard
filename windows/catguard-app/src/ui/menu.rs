//! What the tray menu offers in each state.

use catguard_core::coordinator::Snapshot;
use catguard_core::protection::ProtectionKind;

/// Something the user can ask for from the tray menu or a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    ArmManually,
    ClearRemoteSources,
    BeginBypass,
    RearmNow,
    OpenSettings,
    CheckForUpdates,
    ReportIssue,
    OpenAbout,
    Quit,
}

impl Action {
    const ALL: [Self; 9] = [
        Self::ArmManually,
        Self::ClearRemoteSources,
        Self::BeginBypass,
        Self::RearmNow,
        Self::OpenSettings,
        Self::CheckForUpdates,
        Self::ReportIssue,
        Self::OpenAbout,
        Self::Quit,
    ];

    /// Never zero, which Windows uses for a dismissed menu.
    pub fn id(self) -> usize {
        self as usize + 1
    }

    pub fn from_id(id: usize) -> Option<Self> {
        Self::ALL.into_iter().find(|action| action.id() == id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuEntry {
    Label(String),
    Action(Action, &'static str),
    Separator,
}

pub fn entries(snapshot: &Snapshot) -> Vec<MenuEntry> {
    use MenuEntry::{Action as Item, Label, Separator};

    let protection = &snapshot.protection;
    let mut entries = vec![Label(brief(&protection.to_string()))];
    if let Some(issue) = snapshot.webhooks.operational_issue() {
        entries.push(Label(brief(&format!("Webhook issue: {issue}"))));
    }
    if snapshot.update_waiting {
        entries.push(Label(
            "Update ready — installs when protection ends".to_owned(),
        ));
    }
    entries.push(Separator);

    if snapshot.manual_arm_active {
        entries.push(Label("Manual arm latched until bypass".to_owned()));
        if protection.kind() == ProtectionKind::Unavailable {
            let hint = if snapshot.rescue_phrase_issue.is_some() {
                "Manual arm remains latched; open Settings to restore rescue phrase access"
            } else {
                "Manual arm remains latched; CatGuard will retry automatically"
            };
            entries.push(Label(hint.to_owned()));
        }
    } else {
        entries.push(Item(
            Action::ArmManually,
            "Arm now — until circle or rescue phrase",
        ));
    }

    if snapshot.has_auto_rearm_source() {
        let sources = snapshot.active_remote_sources.join(", ");
        entries.push(Label(brief(&format!("Remote triggers: {sources}"))));
        entries.push(Item(Action::ClearRemoteSources, "Clear remote triggers"));
        match protection.kind() {
            ProtectionKind::Guarded => {
                entries.push(Item(Action::BeginBypass, "Bypass until 5 minutes idle"));
            }
            ProtectionKind::Bypassed => entries.push(Item(Action::RearmNow, "Re-arm now")),
            ProtectionKind::InputActive | ProtectionKind::Unavailable => {}
        }
    }

    entries.extend([
        Separator,
        Item(Action::OpenSettings, "Settings…"),
        Item(Action::CheckForUpdates, "Check for Updates…"),
        Item(Action::ReportIssue, "Report Issue…"),
        Item(Action::OpenAbout, "About CatGuard"),
        Separator,
        Item(Action::Quit, "Quit CatGuard"),
    ]);
    entries
}

/// Keeps a menu from growing as wide as the screen. Settings shows the full text.
fn brief(text: &str) -> String {
    const LIMIT: usize = 100;
    if text.chars().count() <= LIMIT {
        return text.to_owned();
    }
    let kept: String = text.chars().take(LIMIT - 1).collect();
    format!("{}…", kept.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use catguard_core::coordinator::{SecretState, WebhookSnapshot};
    use catguard_core::protection::{BypassTrigger, ProtectionState};

    fn snapshot() -> Snapshot {
        Snapshot {
            protection: ProtectionState::InputActive,
            manual_arm_active: false,
            active_remote_sources: Vec::new(),
            launch_at_login: false,
            circle_enabled: true,
            automatic_updates: true,
            update_waiting: false,
            rescue_phrase: "catguard".to_owned(),
            rescue_phrase_issue: None,
            settings_message: None,
            webhooks: WebhookSnapshot {
                incoming_enabled: true,
                port: 38_471,
                listening: true,
                secret: SecretState::Configured,
                targets: Vec::new(),
                listener_issue: None,
                targets_issue: None,
                form_issue: None,
                status_message: None,
            },
        }
    }

    fn actions(snapshot: &Snapshot) -> Vec<Action> {
        entries(snapshot)
            .into_iter()
            .filter_map(|entry| match entry {
                MenuEntry::Action(action, _) => Some(action),
                _ => None,
            })
            .collect()
    }

    fn has_label(snapshot: &Snapshot, part: &str) -> bool {
        entries(snapshot)
            .iter()
            .any(|entry| matches!(entry, MenuEntry::Label(text) if text.contains(part)))
    }

    #[test]
    fn action_ids_round_trip() {
        for action in Action::ALL {
            assert_eq!(Action::from_id(action.id()), Some(action));
        }
        assert_eq!(Action::from_id(0), None);
        assert_eq!(Action::from_id(Action::ALL.len() + 1), None);
    }

    #[test]
    fn offers_what_fits_the_state() {
        use Action::*;
        let always = [OpenSettings, CheckForUpdates, ReportIssue, OpenAbout, Quit];
        let expect = |snapshot: &Snapshot, first: &[Action]| {
            assert_eq!(actions(snapshot), [first, &always].concat());
        };
        let mut state = snapshot();
        expect(&state, &[ArmManually]);

        state.active_remote_sources = vec!["desk".into(), "door".into()];
        state.protection = ProtectionState::Guarded;
        expect(&state, &[ArmManually, ClearRemoteSources, BeginBypass]);
        assert!(has_label(&state, "Remote triggers: desk, door"));

        state.protection = ProtectionState::Bypassed(BypassTrigger::Circle);
        expect(&state, &[ArmManually, ClearRemoteSources, RearmNow]);

        state = snapshot();
        state.manual_arm_active = true;
        state.protection = ProtectionState::Guarded;
        expect(&state, &[]);
        assert!(has_label(&state, "Manual arm latched until bypass"));
        state.protection = ProtectionState::Unavailable("hooks".into());
        assert!(has_label(&state, "retry automatically"));
        state.rescue_phrase_issue = Some("denied".into());
        assert!(has_label(&state, "open Settings"));
    }

    #[test]
    fn shows_operational_issues_briefly_but_no_form_feedback() {
        let mut state = snapshot();
        state.webhooks.form_issue = Some("Enter a port".into());
        assert!(!has_label(&state, "Enter a port"));
        state.webhooks.listener_issue = Some("x".repeat(500));
        assert!(has_label(&state, "Webhook issue: x"));
        for entry in entries(&state) {
            if let MenuEntry::Label(text) = entry {
                assert!(text.chars().count() <= 100);
            }
        }
    }
}
