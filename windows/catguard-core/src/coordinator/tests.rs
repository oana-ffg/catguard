use super::*;
use crate::input_guard::HookStatus;
use crate::secrets::RESCUE_PHRASE;
use crate::secrets::testing::MemorySecrets;
use crate::update::appcast::{Release, Version};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::mpsc;

const SECRET: &str = "incoming-secret-0123456789";

/// What the fakes were asked to do, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Guard { circle: bool, phrase: String },
    Bypass,
    Deactivate,
    CheckHealth,
    Listen(u16),
    StopListening,
    Reconcile { active: bool, targets: usize },
    Test,
    DispatcherShutdown,
    Notify(GuardSessionReport),
    Install,
}

#[derive(Default)]
struct World {
    calls: Mutex<Vec<Call>>,
    input_error: Mutex<Option<InputGuardError>>,
    listen_error: Mutex<Option<String>>,
    login_enabled: Mutex<bool>,
    login_error: Mutex<Option<String>>,
}

impl World {
    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }

    fn input_result(&self) -> Result<(), InputGuardError> {
        self.input_error.lock().unwrap().clone().map_or(Ok(()), Err)
    }
}

struct Fake(Arc<World>);

impl InputGuard for Fake {
    fn guard(&mut self, config: GuardConfig) -> Result<(), InputGuardError> {
        self.0.record(Call::Guard {
            circle: config.circle_enabled,
            phrase: config.rescue_phrase.as_str().to_owned(),
        });
        self.0.input_result()
    }

    fn bypass(&mut self) -> Result<(), InputGuardError> {
        self.0.record(Call::Bypass);
        self.0.input_result()
    }

    fn deactivate(&mut self) {
        self.0.record(Call::Deactivate);
    }

    fn check_health(&mut self) -> Result<(), InputGuardError> {
        self.0.record(Call::CheckHealth);
        self.0.input_result()
    }

    fn status(&self) -> HookStatus {
        HookStatus::Stopped
    }
}

impl WebhookListener for Fake {
    fn start(&mut self, port: u16) -> Result<(), String> {
        self.0.record(Call::Listen(port));
        self.0
            .listen_error
            .lock()
            .unwrap()
            .clone()
            .map_or(Ok(()), Err)
    }

    fn stop(&mut self) {
        self.0.record(Call::StopListening);
    }
}

impl OutgoingWebhooks for Fake {
    fn reconcile(&self, active: bool, enabled: Vec<TargetDelivery>) {
        self.0.record(Call::Reconcile {
            active,
            targets: enabled.len(),
        });
    }

    fn test(&self, _: TargetDelivery) {
        self.0.record(Call::Test);
    }

    fn shutdown(&self) {
        self.0.record(Call::DispatcherShutdown);
    }
}

impl LoginItem for Fake {
    fn is_enabled(&self) -> Result<bool, String> {
        Ok(*self.0.login_enabled.lock().unwrap())
    }

    fn set_enabled(&self, enabled: bool) -> Result<(), String> {
        if let Some(error) = self.0.login_error.lock().unwrap().clone() {
            return Err(error);
        }
        *self.0.login_enabled.lock().unwrap() = enabled;
        Ok(())
    }
}

impl SessionNotifier for Fake {
    fn session_ended(&self, report: &GuardSessionReport) -> Result<(), String> {
        self.0.record(Call::Notify(report.clone()));
        Ok(())
    }
}

impl UpdateInstaller for Fake {
    fn install(&self, _: &StagedUpdate) -> Result<(), String> {
        self.0.record(Call::Install);
        Ok(())
    }
}

struct Fixture {
    coordinator: Coordinator,
    world: Arc<World>,
    secrets: Arc<MemorySecrets>,
    incoming_secret: SecretBox,
    now: Instant,
    directory: tempfile::TempDir,
}

fn fixture_with(prepare: impl FnOnce(&MemorySecrets, &SettingsStore)) -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let world = Arc::new(World::default());
    let secrets = Arc::new(MemorySecrets::default());
    let settings = SettingsStore::new(directory.path().to_owned());
    prepare(&secrets, &settings);
    let incoming_secret = SecretBox::default();
    let now = Instant::now();
    let deps = Dependencies {
        input: Box::new(Fake(world.clone())),
        secrets: secrets.clone(),
        settings,
        incoming_secret: incoming_secret.clone(),
        listener: Box::new(Fake(world.clone())),
        dispatcher: Box::new(Fake(world.clone())),
        login_item: Box::new(Fake(world.clone())),
        notifier: Box::new(Fake(world.clone())),
        installer: Box::new(Fake(world.clone())),
        app_version: "1.2.3".to_owned(),
    };
    Fixture {
        coordinator: Coordinator::new(deps, now),
        world,
        secrets,
        incoming_secret,
        now,
        directory,
    }
}

fn fixture() -> Fixture {
    fixture_with(|_, _| {})
}

/// The next start with the files and credentials that `previous` left behind.
fn restarted(previous: &Fixture) -> Fixture {
    fixture_with(|secrets, settings| {
        for name in previous.secrets.names() {
            secrets.set(&name, &previous.secrets.get(&name).unwrap());
        }
        for entry in std::fs::read_dir(previous.directory.path()).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), settings.directory().join(entry.file_name())).unwrap();
        }
    })
}

/// Incoming webhooks are enabled and have a secret.
fn webhook_fixture() -> Fixture {
    let mut f = fixture_with(|secrets, _| secrets.set(INCOMING_WEBHOOK_SECRET, SECRET));
    f.run(Command::SetIncomingWebhooksEnabled(true));
    f.take_calls();
    f
}

impl Fixture {
    fn run(&mut self, command: Command) {
        self.coordinator.handle(Event::Command(command), self.now);
    }

    fn input(&mut self, notification: InputNotification) {
        self.coordinator
            .handle(Event::Input(notification), self.now);
    }

    /// Lets time pass, ticking exactly when the coordinator asks to be woken.
    fn advance(&mut self, seconds: u64) {
        let end = self.now + Duration::from_secs(seconds);
        while let Some(delay) = self.coordinator.next_tick_delay(self.now) {
            if self.now + delay > end {
                break;
            }
            self.now += delay;
            self.coordinator.tick(self.now);
        }
        self.now = end;
    }

    fn webhook(&mut self, json: &str) -> Option<GuardResponse> {
        let generation = self.incoming_secret.generation();
        self.webhook_from(json, generation)
    }

    fn webhook_from(&mut self, json: &str, generation: u64) -> Option<GuardResponse> {
        let request = serde_json::from_str(json).unwrap();
        let (reply, response) = mpsc::channel();
        self.coordinator
            .handle(Event::GuardRequested(request, generation, reply), self.now);
        response.recv().unwrap()
    }

    fn ask<T>(&mut self, command: impl FnOnce(Sender<T>) -> Command) -> T {
        let (reply, response) = mpsc::channel();
        self.run(command(reply));
        response.recv().unwrap()
    }

    fn kind(&self) -> ProtectionKind {
        self.coordinator.snapshot().protection.kind()
    }

    fn take_calls(&self) -> Vec<Call> {
        std::mem::take(&mut *self.world.calls.lock().unwrap())
    }

    fn reports(&self) -> Vec<GuardSessionReport> {
        self.take_calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Notify(report) => Some(report),
                _ => None,
            })
            .collect()
    }
}

const ON: &str = r#"{"source":"desk","action":"on"}"#;
const OFF: &str = r#"{"source":"desk","action":"off"}"#;

use ProtectionKind::{Bypassed, Guarded, InputActive, Unavailable};

#[test]
fn starts_idle_without_hooks_listener_or_credential_reads() {
    let f = fixture();
    assert_eq!(f.kind(), InputActive);
    assert_eq!(f.coordinator.next_tick_delay(f.now), None, "no polling");
    let calls = f.take_calls();
    assert_eq!(
        calls,
        [Call::Reconcile {
            active: false,
            targets: 0
        }]
    );
    assert_eq!(
        f.coordinator.snapshot().webhooks.secret,
        SecretState::NotChecked
    );
}

#[test]
fn a_restart_restores_the_saved_setup_without_guarding() {
    let mut before = webhook_fixture();
    before.run(Command::SetIncomingWebhookPort("5000".into()));
    before.run(Command::SaveRescuePhrase("whiskers".into()));
    before.run(Command::SetCircleEnabled(false));
    for _ in 0..2 {
        assert!(before.ask(|reply| Command::AddTarget(new_target(), reply)));
    }
    let id = before.coordinator.snapshot().webhooks.targets[0].target.id;
    before.run(Command::SetTargetEnabled(id, false));
    before.run(Command::ArmManually);

    let mut f = restarted(&before);
    assert_eq!(f.kind(), InputActive, "arming does not outlive the app");
    let calls = f.take_calls();
    assert!(calls.contains(&Call::Listen(5000)), "{calls:?}");
    assert!(f.webhook(ON).is_some(), "the saved secret is in use");
    f.webhook(OFF);
    f.take_calls();
    f.run(Command::ArmManually);
    assert_eq!(
        f.take_calls(),
        [
            Call::Guard {
                circle: false,
                phrase: "whiskers".to_owned()
            },
            Call::Reconcile {
                active: true,
                targets: 1
            }
        ]
    );
}

#[test]
fn unreadable_preferences_are_reported_and_kept() {
    let mut f = fixture_with(|_, settings| {
        std::fs::write(settings.directory().join("settings.json"), "{broken").unwrap();
    });
    let message = f.coordinator.snapshot().settings_message.unwrap();
    assert!(message.contains("settings.unreadable.json"), "{message}");
    f.run(Command::SetCircleEnabled(false));
    let kept = f.directory.path().join("settings.unreadable.json");
    assert_eq!(std::fs::read_to_string(kept).unwrap(), "{broken");
    assert!(!restarted(&f).coordinator.snapshot().circle_enabled);
}

#[test]
fn manual_arm_ends_with_a_circle_and_reports_the_session() {
    let mut f = fixture();
    f.run(Command::ArmManually);
    assert_eq!(f.kind(), Guarded);
    f.input(InputNotification::BlockedKeyboardInput);
    f.input(InputNotification::BlockedKeyboardInput);
    f.input(InputNotification::BlockedPointerClick);
    f.input(InputNotification::Circle);
    assert_eq!(f.kind(), InputActive);
    assert!(!f.coordinator.snapshot().manual_arm_active);
    let reports = f.reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].blocked_keyboard_inputs, 2);
    assert_eq!(reports[0].blocked_pointer_clicks, 1);
    assert_eq!(reports[0].bypass_times.len(), 1);
    assert_eq!(f.coordinator.next_tick_delay(f.now), None);
}

#[test]
fn the_last_rescue_letter_counts_as_a_blocked_key() {
    let mut f = fixture();
    f.run(Command::ArmManually);
    f.input(InputNotification::RescuePhrase);
    assert_eq!(f.reports()[0].blocked_keyboard_inputs, 1);
}

#[test]
fn a_late_duplicate_gesture_is_ignored() {
    let mut f = fixture();
    f.run(Command::ArmManually);
    f.input(InputNotification::Circle);
    f.input(InputNotification::RescuePhrase);
    assert_eq!(f.reports().len(), 1);
    assert_eq!(f.kind(), InputActive);
}

#[test]
fn bypassed_remote_source_rearms_after_five_idle_minutes() {
    let mut f = webhook_fixture();
    assert_eq!(f.webhook(ON).unwrap().protection, "guarded");
    f.input(InputNotification::Circle);
    assert_eq!(
        f.coordinator.snapshot().protection,
        ProtectionState::Bypassed(BypassTrigger::Circle)
    );
    f.advance(299);
    f.input(InputNotification::BypassActivity);
    f.advance(299);
    assert_eq!(f.kind(), Bypassed);
    f.advance(1);
    assert_eq!(f.kind(), Guarded);
    assert!(f.reports().is_empty(), "the session continues");
    f.webhook(OFF);
    assert_eq!(f.kind(), InputActive);
    assert_eq!(f.reports()[0].bypass_times.len(), 1);
}

#[test]
fn bypassing_clears_the_manual_latch_but_not_remote_sources() {
    let mut f = webhook_fixture();
    f.webhook(ON);
    f.run(Command::ArmManually);
    f.run(Command::BeginBypass);
    let snapshot = f.coordinator.snapshot();
    assert!(!snapshot.manual_arm_active);
    assert_eq!(snapshot.active_remote_sources, ["desk"]);
    assert_eq!(snapshot.protection.kind(), Bypassed);
    f.run(Command::RearmNow);
    assert_eq!(f.kind(), Guarded);
}

#[test]
fn only_a_newly_active_source_or_force_interrupts_a_bypass() {
    let mut f = webhook_fixture();
    f.webhook(ON);
    let bypass = |f: &mut Fixture| {
        f.run(Command::BeginBypass);
        assert_eq!(f.kind(), Bypassed);
    };
    bypass(&mut f);
    f.webhook(r#"{"source":"desk","action":"on","ttlSeconds":300}"#);
    assert_eq!(f.kind(), Bypassed, "a lease refresh keeps the bypass");
    f.webhook(r#"{"source":"camera","action":"on","overrideBypass":false}"#);
    assert_eq!(f.kind(), Bypassed, "the sender declined to override");
    f.webhook(r#"{"source":"door","action":"on"}"#);
    assert_eq!(f.kind(), Guarded, "a new source overrides by default");
    bypass(&mut f);
    f.webhook(r#"{"source":"desk","action":"on","forceRearm":true}"#);
    assert_eq!(f.kind(), Guarded, "force always re-arms");
    bypass(&mut f);
    f.webhook(OFF);
    assert_eq!(f.kind(), Bypassed, "other sources remain");
}

#[test]
fn an_expired_lease_ends_the_session_unless_refreshed() {
    const LEASED: &str = r#"{"source":"desk","action":"on","ttlSeconds":100}"#;
    let mut f = webhook_fixture();
    f.webhook(LEASED);
    f.advance(99);
    f.webhook(LEASED);
    f.advance(99);
    assert_eq!(f.kind(), Guarded);
    f.advance(1);
    assert_eq!(f.kind(), InputActive);
    assert_eq!(f.reports().len(), 1);
}

#[test]
fn stale_generations_are_never_applied() {
    let mut f = webhook_fixture();
    let verified_under = f.incoming_secret.generation();
    f.run(Command::SetIncomingWebhooksEnabled(false));
    assert!(f.webhook(ON).is_none(), "disabled");
    f.run(Command::SetIncomingWebhooksEnabled(true));
    assert!(f.webhook_from(ON, verified_under).is_none(), "stale");
    assert_eq!(f.kind(), InputActive);
    assert!(f.webhook(ON).is_some());
}

#[test]
fn disabling_or_rotating_clears_remote_sources_but_not_the_manual_arm() {
    let mut f = webhook_fixture();
    f.webhook(ON);
    f.run(Command::SetIncomingWebhooksEnabled(false));
    assert_eq!(f.kind(), InputActive);
    assert!(f.take_calls().contains(&Call::StopListening));

    f.run(Command::SetIncomingWebhooksEnabled(true));
    f.webhook(ON);
    f.run(Command::ArmManually);
    let rotated = f.ask(Command::GenerateIncomingSecret).unwrap();
    assert_ne!(rotated, SECRET);
    assert_eq!(
        f.secrets.get(INCOMING_WEBHOOK_SECRET),
        Some(rotated.clone())
    );
    let snapshot = f.coordinator.snapshot();
    assert!(snapshot.active_remote_sources.is_empty());
    assert_eq!(snapshot.protection.kind(), Guarded);

    f.webhook(ON);
    f.run(Command::SaveIncomingSecret(rotated));
    assert_eq!(
        f.coordinator.snapshot().active_remote_sources,
        ["desk"],
        "saving the same secret is not a rotation"
    );
}

#[test]
fn status_reports_the_documented_fields() {
    let mut f = webhook_fixture();
    f.run(Command::ArmManually);
    let (reply, response) = mpsc::channel();
    let generation = f.incoming_secret.generation();
    f.coordinator
        .handle(Event::StatusRequested(generation, reply), f.now);
    let status = response.recv().unwrap().unwrap();
    assert_eq!(
        (status.platform.as_str(), status.app_version.as_str()),
        ("windows", "1.2.3")
    );
    assert_eq!(status.protection, "guarded");
    assert!(status.manual_arm_active && !status.focus_active);
}

#[test]
fn hook_failure_fails_open_and_recovers() {
    let mut f = fixture();
    *f.world.input_error.lock().unwrap() = Some(InputGuardError::Unresponsive);
    f.run(Command::ArmManually);
    assert_eq!(f.kind(), Unavailable);
    assert_eq!(
        f.take_calls().last(),
        Some(&Call::Reconcile {
            active: true,
            targets: 0
        })
    );
    f.advance(9);
    assert!(f.take_calls().is_empty());
    f.advance(1);
    assert!(matches!(
        f.take_calls()[..],
        [Call::Guard { .. }, Call::Deactivate]
    ));
    *f.world.input_error.lock().unwrap() = None;
    f.advance(10);
    assert_eq!(f.kind(), Guarded);
}

#[test]
fn health_is_checked_every_thirty_seconds_only_while_hooks_matter() {
    let mut f = webhook_fixture();
    f.webhook(ON);
    f.take_calls();
    f.advance(60);
    assert_eq!(f.take_calls(), [Call::CheckHealth, Call::CheckHealth]);

    f.run(Command::BeginBypass);
    f.take_calls();
    f.advance(30);
    assert_eq!(f.take_calls(), [Call::CheckHealth]);
    *f.world.input_error.lock().unwrap() = Some(InputGuardError::Unresponsive);
    f.advance(30);
    assert_eq!(f.kind(), Bypassed, "input is open either way");
    f.run(Command::RearmNow);
    assert_eq!(f.kind(), Unavailable);
}

#[test]
fn time_without_working_hooks_does_not_count_as_idle() {
    let mut f = webhook_fixture();
    f.webhook(ON);
    *f.world.input_error.lock().unwrap() = Some(InputGuardError::Unresponsive);
    f.input(InputNotification::Circle);
    assert!(f.coordinator.snapshot().settings_message.is_some());
    f.advance(600);
    assert_eq!(f.kind(), Bypassed);
    f.world.input_error.lock().unwrap().take();
    f.advance(299);
    assert_eq!(f.kind(), Bypassed);
    f.advance(1);
    assert_eq!(f.kind(), Guarded);
}

#[test]
fn failed_health_check_while_guarded_becomes_unavailable() {
    let mut f = fixture();
    f.run(Command::ArmManually);
    f.take_calls();
    *f.world.input_error.lock().unwrap() = Some(InputGuardError::Unresponsive);
    f.run(Command::CheckHealth);
    assert_eq!(f.kind(), Unavailable);
    assert_eq!(f.take_calls(), [Call::CheckHealth, Call::Deactivate]);
}

#[test]
fn unreadable_phrase_blocks_arming_until_the_user_retries() {
    let mut f = fixture_with(|secrets, _| {
        secrets.set(RESCUE_PHRASE, "whiskers");
        secrets.fail_reads(true);
    });
    assert_eq!(f.kind(), Unavailable);
    f.run(Command::ArmManually);
    assert_eq!(f.kind(), Unavailable);
    assert_eq!(
        f.coordinator.next_tick_delay(f.now),
        None,
        "never automatic"
    );
    assert_eq!(f.secrets.get(RESCUE_PHRASE).as_deref(), Some("whiskers"));

    f.secrets.fail_reads(false);
    f.take_calls();
    f.run(Command::RetryRescuePhrase);
    assert_eq!(f.kind(), Guarded, "the latch survived");
    assert_eq!(
        f.take_calls(),
        [Call::Guard {
            circle: true,
            phrase: "whiskers".to_owned()
        }]
    );
}

#[test]
fn saving_a_phrase_replaces_an_unreadable_one_and_updates_a_running_guard() {
    let mut f = fixture_with(|secrets, _| secrets.set(RESCUE_PHRASE, "x"));
    assert_eq!(f.kind(), Unavailable);
    f.run(Command::SaveRescuePhrase("no".into()));
    assert_eq!(f.secrets.get(RESCUE_PHRASE).as_deref(), Some("x"));
    f.run(Command::SaveRescuePhrase("Whiskers".into()));
    assert_eq!(f.kind(), InputActive);

    f.run(Command::ArmManually);
    f.take_calls();
    f.run(Command::SaveRescuePhrase("meowmeow".into()));
    f.run(Command::SetCircleEnabled(false));
    let guard = |circle, phrase: &str| Call::Guard {
        circle,
        phrase: phrase.to_owned(),
    };
    assert_eq!(
        f.take_calls(),
        [guard(true, "meowmeow"), guard(false, "meowmeow")]
    );
}

#[test]
fn listener_failures_back_off_and_recover() {
    let mut f = webhook_fixture();
    *f.world.listen_error.lock().unwrap() = Some("busy".to_owned());
    f.run(Command::SetIncomingWebhookPort("5000".into()));
    assert_eq!(f.take_calls(), [Call::Listen(5000)]);
    let issue = |f: &Fixture| f.coordinator.snapshot().webhooks.listener_issue;
    assert!(issue(&f).unwrap().contains("busy"));
    f.advance(2 + 4 + 8);
    assert_eq!(f.take_calls(), vec![Call::Listen(5000); 3]);
    *f.world.listen_error.lock().unwrap() = None;
    f.advance(16);
    assert_eq!(issue(&f), None);
    assert!(f.coordinator.snapshot().webhooks.listening);
}

#[test]
fn a_listener_that_dies_while_running_is_reported_and_restarted() {
    let mut f = webhook_fixture();
    let failure = Event::ListenerFailed("the network went away".to_owned());
    f.coordinator.handle(failure, f.now);
    let webhooks = f.coordinator.snapshot().webhooks;
    assert!(!webhooks.listening);
    assert_eq!(webhooks.operational_issue(), Some("the network went away"));
    f.advance(2);
    assert_eq!(f.take_calls(), [Call::Listen(38_471)]);
    let webhooks = f.coordinator.snapshot().webhooks;
    assert!(webhooks.listening);
    assert_eq!(webhooks.operational_issue(), None);
}

#[test]
fn enabling_without_a_secret_asks_for_one_and_does_not_listen() {
    let mut f = fixture();
    f.run(Command::SetIncomingWebhooksEnabled(true));
    let webhooks = f.coordinator.snapshot().webhooks;
    assert_eq!(webhooks.secret, SecretState::Missing);
    assert!(webhooks.operational_issue().unwrap().contains("Generate"));
    assert!(!f.take_calls().iter().any(|c| matches!(c, Call::Listen(_))));
    f.run(Command::SaveIncomingSecret("too short".into()));
    assert!(f.coordinator.snapshot().webhooks.form_issue.is_some());
    f.run(Command::SaveIncomingSecret(SECRET.into()));
    assert!(f.coordinator.snapshot().webhooks.listening);
}

#[test]
fn form_mistakes_never_become_operational_issues() {
    let mut f = webhook_fixture();
    for port in ["80", "nope", "70000", ""] {
        f.run(Command::SetIncomingWebhookPort(port.into()));
        let webhooks = f.coordinator.snapshot().webhooks;
        assert!(webhooks.form_issue.is_some());
        assert_eq!(webhooks.operational_issue(), None);
        assert_eq!(webhooks.port, 38_471);
    }
}

fn new_target() -> NewTarget {
    NewTarget {
        name: " Brunnr ".into(),
        base_url: "http://brunnr.local:38471/v1/guard".into(),
        source_id: "manual-loki".into(),
        secret: "peer-secret-0123456789".into(),
    }
}

#[test]
fn outgoing_webhooks_follow_only_the_manual_latch() {
    let mut f = webhook_fixture();
    assert!(f.ask(|reply| Command::AddTarget(new_target(), reply)));
    f.take_calls();
    f.webhook(ON);
    f.webhook(OFF);
    let reconciled = |f: &Fixture| {
        f.take_calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Reconcile { active, targets } => Some((active, targets)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(reconciled(&f), [], "incoming webhooks are not passed on");
    f.run(Command::ArmManually);
    f.input(InputNotification::Circle);
    assert_eq!(reconciled(&f), [(true, 1), (false, 1)]);
}

#[test]
fn targets_are_validated_stored_and_removed_with_their_secret() {
    let mut f = fixture();
    for change in [
        (|t: &mut NewTarget| t.name = " ".into()) as fn(&mut NewTarget),
        |t| t.base_url = "http://example.com".into(),
        |t| t.source_id = "bad source".into(),
        |t| t.secret = "short".into(),
    ] {
        let mut target = new_target();
        change(&mut target);
        assert!(!f.ask(|reply| Command::AddTarget(target, reply)));
        assert!(f.coordinator.snapshot().webhooks.form_issue.is_some());
    }
    assert!(f.ask(|reply| Command::AddTarget(new_target(), reply)));
    let webhooks = f.coordinator.snapshot().webhooks;
    assert_eq!(webhooks.form_issue, None);
    let target = webhooks.targets[0].target.clone();
    assert_eq!(target.name, "Brunnr");
    assert_eq!(target.base_url, "http://brunnr.local:38471");
    let credential = webhook_target_secret(target.id);
    assert!(f.secrets.get(&credential).is_some());
    let file = std::fs::read_to_string(f.directory.path().join("webhook-targets.json")).unwrap();
    assert!(!file.contains("peer-secret"), "secrets stay out of files");

    f.run(Command::RemoveTarget(target.id));
    assert_eq!(f.secrets.get(&credential), None);
    assert!(f.coordinator.snapshot().webhooks.targets.is_empty());
}

#[test]
fn a_target_that_cannot_be_stored_is_not_added() {
    let mut f = fixture();
    f.secrets.fail_writes(true);
    assert!(!f.ask(|reply| Command::AddTarget(new_target(), reply)));
    assert!(f.coordinator.snapshot().webhooks.targets.is_empty());
}

#[test]
fn target_issues_appear_until_resolved_and_not_for_disabled_targets() {
    let mut f = fixture();
    f.ask(|reply| Command::AddTarget(new_target(), reply));
    let id = f.coordinator.snapshot().webhooks.targets[0].target.id;
    let report = |f: &mut Fixture, issue: Option<&str>| {
        let issue = issue.map(str::to_owned);
        let event = DispatcherEvent::TargetIssue { id, issue };
        f.coordinator.handle(Event::Dispatcher(event), f.now);
        let webhooks = f.coordinator.snapshot().webhooks;
        webhooks.operational_issue().map(str::to_owned)
    };
    assert_eq!(report(&mut f, Some("offline")).as_deref(), Some("offline"));
    assert_eq!(report(&mut f, None), None);
    f.run(Command::SetTargetEnabled(id, false));
    assert_eq!(report(&mut f, Some("offline")), None);

    f.take_calls();
    f.run(Command::TestTarget(id));
    assert_eq!(f.take_calls(), [Call::Test]);
    let result = Err(PeerError::UnexpectedResponse);
    let event = DispatcherEvent::TestFinished { id, result };
    f.coordinator.handle(Event::Dispatcher(event), f.now);
    assert!(f.coordinator.snapshot().webhooks.targets[0].issue.is_some());
}

#[test]
fn unreadable_targets_are_preserved_until_reset() {
    let mut f = fixture_with(|_, settings| {
        std::fs::write(settings.directory().join("webhook-targets.json"), "{broken").unwrap();
    });
    assert!(!f.ask(|reply| Command::AddTarget(new_target(), reply)));
    let file = f.directory.path().join("webhook-targets.json");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{broken");
    f.run(Command::ResetUnreadableTargets);
    assert_eq!(f.coordinator.snapshot().webhooks.targets_issue, None);
    assert!(f.ask(|reply| Command::AddTarget(new_target(), reply)));
}

#[test]
fn updates_wait_for_every_activation_reason_even_during_a_bypass() {
    let update = StagedUpdate {
        release: Release {
            build: 9,
            version: Version([1, 0, 0]),
        },
        executable: PathBuf::from("CatGuard.exe"),
        sha256: [0; 32],
    };
    let mut f = webhook_fixture();
    f.webhook(ON);
    f.run(Command::BeginBypass);
    f.take_calls();
    f.run(Command::InstallUpdate(update.clone()));
    assert!(f.coordinator.snapshot().update_waiting);
    assert_eq!(f.take_calls(), []);
    f.webhook(OFF);
    assert_eq!(f.take_calls().last(), Some(&Call::Install));
    assert!(!f.coordinator.snapshot().update_waiting);

    *f.world.input_error.lock().unwrap() = Some(InputGuardError::Unresponsive);
    f.run(Command::ArmManually);
    f.run(Command::InstallUpdate(update));
    assert_eq!(f.kind(), Unavailable);
    assert!(f.coordinator.snapshot().update_waiting);
}

#[test]
fn shutdown_restores_input_before_any_network_cleanup() {
    let mut f = webhook_fixture();
    f.run(Command::ArmManually);
    f.take_calls();
    f.coordinator.shutdown();
    assert_eq!(
        f.take_calls(),
        [
            Call::Deactivate,
            Call::StopListening,
            Call::DispatcherShutdown
        ]
    );
}

#[test]
fn login_item_failure_is_shown_and_the_real_state_kept() {
    let mut f = fixture();
    f.run(Command::SetLaunchAtLogin(true));
    assert!(f.coordinator.snapshot().launch_at_login);
    *f.world.login_error.lock().unwrap() = Some("denied".to_owned());
    f.run(Command::SetLaunchAtLogin(false));
    let snapshot = f.coordinator.snapshot();
    assert!(snapshot.launch_at_login);
    assert_eq!(snapshot.settings_message.as_deref(), Some("denied"));
}

#[test]
fn diagnostics_never_contain_names_addresses_or_secrets() {
    let mut f = webhook_fixture();
    f.ask(|reply| Command::AddTarget(new_target(), reply));
    f.webhook(r#"{"source":"bedroom-camera","action":"on"}"#);
    let context = IssueReportContext {
        app_version: "1.2.3".to_owned(),
        os: "Windows 11".to_owned(),
    };
    let text = f.ask(|reply| Command::Diagnostics(context, reply));
    assert!(text.contains("Active remote triggers: 1"));
    for private in ["bedroom", "brunnr", "loki", "38471", SECRET, "catguard\n"] {
        assert!(!text.to_lowercase().contains(private), "{private}");
    }
}
