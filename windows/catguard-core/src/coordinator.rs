//! The guard state machine: activation reasons in, protection state out.
//!
//! One thread owns a [`Coordinator`] (see [`crate::runtime`]). It never waits for
//! the UI, and the hooks, listener and dispatcher only ever send it events.

use crate::activation::{GuardActivationReasons, Transition};
use crate::input_guard::{GuardConfig, InputGuard, InputGuardError, InputNotification};
use crate::issue::diagnostics::{DiagnosticEvent, DiagnosticLog, IssueDiagnostics};
use crate::issue::report::IssueReportContext;
use crate::protection::{BypassTrigger, ProtectionKind, ProtectionState};
use crate::rescue_phrase::RescuePhrase;
use crate::secrets::{INCOMING_WEBHOOK_SECRET, SecretStore, webhook_target_secret};
use crate::session::{BypassIdleTimer, GuardSessionReport, GuardSessionTracker};
use crate::settings::{MINIMUM_WEBHOOK_PORT, Preferences, SettingsStore};
use crate::update::StagedUpdate;
use crate::update::gate::UpdateInstallationGate;
use crate::url::normalized_webhook_base;
use crate::webhook::auth::{MINIMUM_SECRET_BYTES, generate_secret};
use crate::webhook::dispatcher::{DispatcherEvent, TargetDelivery, WebhookDispatcher};
use crate::webhook::messages::{
    GuardRequest, GuardResponse, PeerError, StatusResponse, WebhookAction, is_valid_source,
};
use crate::webhook::secret_box::SecretBox;
use crate::webhook::server::WebhookServer;
use crate::webhook::target::WebhookTarget;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

const HEALTH_CHECK_INTERVAL: Duration = Duration::from_secs(30);
const UNAVAILABLE_RETRY_INTERVAL: Duration = Duration::from_secs(10);

pub trait WebhookListener: Send {
    /// Starts listening, or does nothing if already listening on `port`.
    fn start(&mut self, port: u16) -> Result<(), String>;
    fn stop(&mut self);
}

impl WebhookListener for WebhookServer {
    fn start(&mut self, port: u16) -> Result<(), String> {
        Self::start(self, port)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn stop(&mut self) {
        Self::stop(self);
    }
}

pub trait OutgoingWebhooks: Send {
    fn reconcile(&self, active: bool, enabled: Vec<TargetDelivery>);
    fn test(&self, target: TargetDelivery);
    fn shutdown(&self);
}

impl OutgoingWebhooks for WebhookDispatcher {
    fn reconcile(&self, active: bool, enabled: Vec<TargetDelivery>) {
        Self::reconcile(self, active, enabled);
    }

    fn test(&self, target: TargetDelivery) {
        Self::test(self, target);
    }

    fn shutdown(&self) {
        Self::shutdown(self);
    }
}

pub trait LoginItem: Send {
    fn is_enabled(&self) -> Result<bool, String>;
    fn set_enabled(&self, enabled: bool) -> Result<(), String>;
}

pub trait SessionNotifier: Send {
    fn session_ended(&self, report: &GuardSessionReport) -> Result<(), String>;
}

pub trait UpdateInstaller: Send {
    /// Launches the replacement process and asks this app to quit.
    fn install(&self, update: &StagedUpdate) -> Result<(), String>;
}

pub struct Dependencies {
    pub input: Box<dyn InputGuard>,
    pub secrets: Arc<dyn SecretStore>,
    pub settings: SettingsStore,
    /// Shared with the webhook listener.
    pub incoming_secret: SecretBox,
    pub listener: Box<dyn WebhookListener>,
    pub dispatcher: Box<dyn OutgoingWebhooks>,
    pub login_item: Box<dyn LoginItem>,
    pub notifier: Box<dyn SessionNotifier>,
    pub installer: Box<dyn UpdateInstaller>,
    pub app_version: String,
}

/// Holds the new target's secret, so it is deliberately not `Debug`.
pub struct NewTarget {
    pub name: String,
    pub base_url: String,
    pub source_id: String,
    pub secret: String,
}

pub enum Command {
    ArmManually,
    BeginBypass,
    RearmNow,
    ClearRemoteSources,
    CheckHealth,
    SetCircleEnabled(bool),
    SetLaunchAtLogin(bool),
    SetAutomaticUpdates(bool),
    SaveRescuePhrase(String),
    RetryRescuePhrase,
    SetIncomingWebhooksEnabled(bool),
    SetIncomingWebhookPort(String),
    SaveIncomingSecret(String),
    RetryIncomingSecret,
    /// Replies with the new secret, for the clipboard.
    GenerateIncomingSecret(Sender<Option<String>>),
    ReadIncomingSecret(Sender<Option<String>>),
    /// Replies whether the target was added.
    AddTarget(NewTarget, Sender<bool>),
    SetTargetEnabled(Uuid, bool),
    TestTarget(Uuid),
    RemoveTarget(Uuid),
    ResetUnreadableTargets,
    InstallUpdate(StagedUpdate),
    ReportUpdateIssue(String),
    Diagnostics(IssueReportContext, Sender<String>),
}

pub enum Event {
    Command(Command),
    Input(InputNotification),
    GuardRequested(GuardRequest, u64, Sender<Option<GuardResponse>>),
    StatusRequested(u64, Sender<Option<StatusResponse>>),
    ListenerFailed(String),
    Dispatcher(DispatcherEvent),
}

/// Everything the tray and Settings show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub protection: ProtectionState,
    pub manual_arm_active: bool,
    pub active_remote_sources: Vec<String>,
    pub launch_at_login: bool,
    pub circle_enabled: bool,
    pub automatic_updates: bool,
    pub update_waiting: bool,
    /// Empty while the saved phrase cannot be read.
    pub rescue_phrase: String,
    pub rescue_phrase_issue: Option<String>,
    pub settings_message: Option<String>,
    pub webhooks: WebhookSnapshot,
}

impl Snapshot {
    pub fn has_auto_rearm_source(&self) -> bool {
        !self.active_remote_sources.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookSnapshot {
    pub incoming_enabled: bool,
    pub port: u16,
    pub listening: bool,
    pub secret: SecretState,
    pub targets: Vec<TargetSnapshot>,
    pub listener_issue: Option<String>,
    pub targets_issue: Option<String>,
    /// Transient feedback for the Settings form, never shown in the tray menu.
    pub form_issue: Option<String>,
    pub status_message: Option<String>,
}

impl WebhookSnapshot {
    /// The most important problem with webhooks that are supposed to be working.
    pub fn operational_issue(&self) -> Option<&str> {
        let secret_issue = match &self.secret {
            SecretState::Unreadable(issue) if self.incoming_enabled => Some(issue),
            _ => None,
        };
        self.listener_issue
            .as_ref()
            .or(secret_issue)
            .or(self.targets_issue.as_ref())
            .or_else(|| self.targets.iter().find_map(|t| t.issue.as_ref()))
            .map(String::as_str)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretState {
    /// The credential is not touched until webhooks are used.
    NotChecked,
    Missing,
    Configured,
    Unreadable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetSnapshot {
    pub target: WebhookTarget,
    pub issue: Option<String>,
}

#[derive(Default)]
struct TargetRuntime {
    secret: Option<String>,
    secret_issue: Option<String>,
    delivery_issue: Option<String>,
}

#[derive(Default)]
struct ListenerStatus {
    listening: bool,
    issue: Option<String>,
    failures: u32,
    retry_at: Option<Instant>,
}

pub struct Coordinator {
    deps: Dependencies,
    preferences: Preferences,
    reasons: GuardActivationReasons,
    protection: ProtectionState,
    session: GuardSessionTracker,
    idle_timer: BypassIdleTimer,
    log: DiagnosticLog,
    launch_at_login: bool,
    rescue_phrase: Result<RescuePhrase, String>,
    settings_message: Option<String>,
    next_health_check: Option<Instant>,
    next_guard_retry: Option<Instant>,
    update_gate: UpdateInstallationGate<StagedUpdate>,

    secret_state: SecretState,
    listener: ListenerStatus,
    targets: Vec<WebhookTarget>,
    target_runtime: HashMap<Uuid, TargetRuntime>,
    targets_issue: Option<String>,
    form_issue: Option<String>,
    status_message: Option<String>,
}

impl Coordinator {
    /// Loads saved state and starts the configured webhooks. Never guards by itself.
    pub fn new(deps: Dependencies, now: Instant) -> Self {
        let mut coordinator = Self {
            deps,
            preferences: Preferences::default(),
            reasons: GuardActivationReasons::default(),
            protection: ProtectionState::InputActive,
            session: GuardSessionTracker::default(),
            idle_timer: BypassIdleTimer::default(),
            log: DiagnosticLog::default(),
            launch_at_login: false,
            rescue_phrase: Ok(RescuePhrase::default()),
            settings_message: None,
            next_health_check: None,
            next_guard_retry: None,
            update_gate: UpdateInstallationGate::default(),
            secret_state: SecretState::NotChecked,
            listener: ListenerStatus::default(),
            targets: Vec::new(),
            target_runtime: HashMap::new(),
            targets_issue: None,
            form_issue: None,
            status_message: None,
        };
        coordinator.load_preferences();
        coordinator.refresh_login_item();
        coordinator.load_rescue_phrase(now);
        coordinator.load_webhooks(now);
        coordinator
    }

    pub fn preferences(&self) -> &Preferences {
        &self.preferences
    }

    pub fn mark_first_launch_done(&mut self) {
        self.preferences.first_launch_done = true;
        self.save_preferences();
    }

    pub fn handle(&mut self, event: Event, now: Instant) {
        // A dropped reply channel means the asker gave up, which needs no action.
        match event {
            Event::Command(command) => self.run(command, now),
            Event::Input(notification) => self.on_input(notification, now),
            Event::GuardRequested(request, generation, reply) => {
                let _ = reply.send(self.apply_guard_request(&request, generation, now));
            }
            Event::StatusRequested(generation, reply) => {
                let _ = reply.send(self.status_response(generation));
            }
            Event::ListenerFailed(message) => self.on_listener_failed(message, now),
            Event::Dispatcher(event) => self.on_dispatcher_event(event),
        }
        self.release_update_if_safe();
    }

    /// Performs whatever work has become due.
    pub fn tick(&mut self, now: Instant) {
        let due = |at: Option<Instant>| at.is_some_and(|at| at <= now);
        if due(self.next_guard_retry) {
            self.next_guard_retry = None;
            self.retry_unavailable_guard(now);
        }
        if due(self.next_health_check) {
            self.check_guard_health(now);
        }
        self.expire_remote_sources(now);
        if self.is(ProtectionKind::Bypassed) && self.idle_timer.should_rearm(now) {
            self.rearm(now);
        }
        if due(self.listener.retry_at) {
            self.reconcile_listener(now);
        }
        self.release_update_if_safe();
    }

    /// How long until [`Self::tick`] has something to do, if ever.
    pub fn next_tick_delay(&self, now: Instant) -> Option<Duration> {
        let until = |at: Option<Instant>| Some(at?.saturating_duration_since(now));
        [
            until(self.next_guard_retry),
            until(self.next_health_check),
            until(self.listener.retry_at),
            self.reasons.next_remote_expiry_delay(now),
            self.idle_timer.remaining(now),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Restores physical input first, and only then does bounded network cleanup.
    pub fn shutdown(&mut self) {
        self.deps.input.deactivate();
        self.deps.incoming_secret.invalidate_in_flight();
        self.deps.listener.stop();
        self.deps.dispatcher.shutdown();
    }

    pub fn snapshot(&self) -> Snapshot {
        let targets = self.targets.iter().map(|target| {
            let runtime = self.target_runtime.get(&target.id);
            let issue = runtime.and_then(|r| r.secret_issue.as_ref().or(r.delivery_issue.as_ref()));
            TargetSnapshot {
                target: target.clone(),
                issue: issue.cloned(),
            }
        });
        let (rescue_phrase, rescue_phrase_issue) = match &self.rescue_phrase {
            Ok(phrase) => (phrase.as_str().to_owned(), None),
            Err(issue) => (String::new(), Some(issue.clone())),
        };
        Snapshot {
            protection: self.protection.clone(),
            manual_arm_active: self.reasons.manual_arm_active(),
            active_remote_sources: self.reasons.active_remote_sources(),
            launch_at_login: self.launch_at_login,
            circle_enabled: self.preferences.circle_enabled,
            automatic_updates: self.preferences.automatic_updates,
            update_waiting: self.update_gate.is_waiting(),
            rescue_phrase,
            rescue_phrase_issue,
            settings_message: self.settings_message.clone(),
            webhooks: WebhookSnapshot {
                incoming_enabled: self.preferences.incoming_webhooks_enabled,
                port: self.preferences.incoming_webhook_port,
                listening: self.listener.listening,
                secret: self.secret_state.clone(),
                targets: targets.collect(),
                listener_issue: self.listener.issue.clone(),
                targets_issue: self.targets_issue.clone(),
                form_issue: self.form_issue.clone(),
                status_message: self.status_message.clone(),
            },
        }
    }

    fn run(&mut self, command: Command, now: Instant) {
        match command {
            Command::ArmManually => self.arm_manually(now),
            Command::BeginBypass => self.begin_bypass(BypassTrigger::Menu, now),
            Command::RearmNow => {
                if self.reasons.has_auto_rearm_source() {
                    self.rearm(now);
                }
            }
            Command::ClearRemoteSources => self.clear_remote_sources(),
            Command::CheckHealth => self.check_guard_health(now),
            Command::SetCircleEnabled(enabled) => {
                self.preferences.circle_enabled = enabled;
                self.save_preferences();
                self.refresh_guard_config(now);
            }
            Command::SetLaunchAtLogin(enabled) => {
                let result = self.deps.login_item.set_enabled(enabled);
                self.settings_message = result.err();
                self.refresh_login_item();
            }
            Command::SetAutomaticUpdates(enabled) => {
                self.preferences.automatic_updates = enabled;
                self.save_preferences();
            }
            Command::SaveRescuePhrase(draft) => self.save_rescue_phrase(&draft, now),
            Command::RetryRescuePhrase => self.load_rescue_phrase(now),
            Command::SetIncomingWebhooksEnabled(enabled) => {
                self.set_incoming_enabled(enabled, now);
            }
            Command::SetIncomingWebhookPort(port) => self.set_incoming_port(&port, now),
            Command::SaveIncomingSecret(secret) => {
                let secret = secret.trim();
                if secret.len() < MINIMUM_SECRET_BYTES {
                    self.form_issue =
                        Some("Webhook secret must be at least 16 characters.".to_owned());
                } else {
                    self.store_incoming_secret(secret, "Incoming webhook secret saved.", now);
                }
            }
            Command::RetryIncomingSecret => self.load_incoming_secret(now),
            Command::GenerateIncomingSecret(reply) => {
                let secret = generate_secret();
                let stored = self.store_incoming_secret(
                    &secret,
                    "Generated a new incoming webhook secret.",
                    now,
                );
                let _ = reply.send(stored.then_some(secret));
            }
            Command::ReadIncomingSecret(reply) => {
                if !self.deps.incoming_secret.is_configured() {
                    self.load_incoming_secret(now);
                }
                let _ = reply.send(self.deps.incoming_secret.snapshot().secret);
            }
            Command::AddTarget(target, reply) => {
                let result = self.add_target(target);
                let _ = reply.send(result.is_ok());
                self.form_issue = result.err();
            }
            Command::SetTargetEnabled(id, enabled) => self.set_target_enabled(id, enabled),
            Command::TestTarget(id) => self.test_target(id),
            Command::RemoveTarget(id) => self.remove_target(id),
            Command::ResetUnreadableTargets => self.reset_unreadable_targets(),
            Command::InstallUpdate(update) => self.update_gate.defer(update),
            Command::ReportUpdateIssue(issue) => self.settings_message = Some(issue),
            Command::Diagnostics(context, reply) => {
                let _ = reply.send(self.diagnostics().preview(&context));
            }
        }
    }

    // Guard control

    fn arm_manually(&mut self, now: Instant) {
        let transition = self.reasons.latch_manual_arm();
        self.settings_message =
            Some("Manual arm latched until a circle or the rescue phrase bypasses it.".to_owned());
        if transition == Transition::Activated {
            self.session.begin();
        }
        if !self.is(ProtectionKind::Guarded) {
            self.rearm(now);
        }
        self.reconcile_outgoing();
    }

    fn begin_bypass(&mut self, trigger: BypassTrigger, now: Instant) {
        if !self.is(ProtectionKind::Guarded) {
            return;
        }
        self.session.record_bypass(SystemTime::now());
        self.reasons.clear_manual_arm();
        if self.reasons.has_auto_rearm_source() {
            let watching = self.deps.input.bypass();
            self.idle_timer.begin(now);
            self.note_bypass_watch(watching, now);
            self.next_health_check = Some(now + HEALTH_CHECK_INTERVAL);
            self.set_protection(ProtectionState::Bypassed(trigger));
        } else {
            self.end_session();
        }
        self.reconcile_outgoing();
    }

    fn rearm(&mut self, now: Instant) {
        self.idle_timer.reset();
        self.arm(now);
    }

    fn arm(&mut self, now: Instant) {
        if !self.reasons.should_guard() {
            return;
        }
        let phrase = match &self.rescue_phrase {
            Ok(phrase) => phrase.clone(),
            Err(issue) => {
                let issue = issue.clone();
                self.block_until_phrase_is_fixed(issue);
                return;
            }
        };
        let config = GuardConfig {
            circle_enabled: self.preferences.circle_enabled,
            rescue_phrase: phrase,
        };
        match self.deps.input.guard(config) {
            Ok(()) => {
                self.next_guard_retry = None;
                self.next_health_check = Some(now + HEALTH_CHECK_INTERVAL);
                self.set_protection(ProtectionState::Guarded);
            }
            Err(error) => self.enter_unavailable(&error, now),
        }
    }

    /// Applies a changed phrase or circle setting to a running guard.
    fn refresh_guard_config(&mut self, now: Instant) {
        if self.is(ProtectionKind::Guarded) {
            self.arm(now);
        }
    }

    fn enter_unavailable(&mut self, error: &InputGuardError, now: Instant) {
        self.deps.input.deactivate();
        self.next_health_check = None;
        self.next_guard_retry = Some(now + UNAVAILABLE_RETRY_INTERVAL);
        self.set_protection(ProtectionState::Unavailable(error.to_string()));
    }

    /// Only an explicit user action can resolve this, so nothing is retried.
    fn block_until_phrase_is_fixed(&mut self, issue: String) {
        self.deps.input.deactivate();
        self.idle_timer.reset();
        self.next_health_check = None;
        self.next_guard_retry = None;
        self.set_protection(ProtectionState::Unavailable(issue));
    }

    fn retry_unavailable_guard(&mut self, now: Instant) {
        if self.is(ProtectionKind::Unavailable) && self.rescue_phrase.is_ok() {
            self.settle(now);
        }
    }

    /// Moves to whatever state the activation reasons ask for.
    fn settle(&mut self, now: Instant) {
        if self.reasons.should_guard() {
            self.arm(now);
        } else {
            self.set_protection(ProtectionState::InputActive);
        }
    }

    fn check_guard_health(&mut self, now: Instant) {
        match self.protection.kind() {
            ProtectionKind::Guarded => match self.deps.input.check_health() {
                Ok(()) => self.next_health_check = Some(now + HEALTH_CHECK_INTERVAL),
                Err(error) => self.enter_unavailable(&error, now),
            },
            ProtectionKind::Bypassed => {
                let watching = self.deps.input.check_health();
                self.note_bypass_watch(watching, now);
                self.next_health_check = Some(now + HEALTH_CHECK_INTERVAL);
            }
            ProtectionKind::InputActive | ProtectionKind::Unavailable => {
                self.next_health_check = None;
            }
        }
    }

    /// Input is open during a bypass, so failed hooks only mean that activity goes
    /// unseen until a health check repairs them. That time must not count as idle.
    fn note_bypass_watch(&mut self, watching: Result<(), InputGuardError>, now: Instant) {
        if let Err(error) = watching {
            self.idle_timer.record_activity(now);
            self.settings_message = Some(error.to_string());
        }
    }

    fn end_session(&mut self) {
        self.deps.input.deactivate();
        self.idle_timer.reset();
        self.next_health_check = None;
        self.next_guard_retry = None;
        self.set_protection(match &self.rescue_phrase {
            Ok(_) => ProtectionState::InputActive,
            Err(issue) => ProtectionState::Unavailable(issue.clone()),
        });
        if let Some(report) = self.session.end()
            && let Err(error) = self.deps.notifier.session_ended(&report)
        {
            self.settings_message = Some(format!("The session report could not be shown: {error}"));
        }
    }

    fn on_input(&mut self, notification: InputNotification, now: Instant) {
        match notification {
            InputNotification::BlockedKeyboardInput => self.session.record_blocked_keyboard_input(),
            InputNotification::BlockedPointerClick => self.session.record_blocked_pointer_click(),
            InputNotification::Circle => self.begin_bypass(BypassTrigger::Circle, now),
            InputNotification::RescuePhrase => {
                self.session.record_blocked_keyboard_input();
                self.begin_bypass(BypassTrigger::RescuePhrase, now);
            }
            InputNotification::BypassActivity => {
                if self.is(ProtectionKind::Bypassed) {
                    self.idle_timer.record_activity(now);
                }
            }
        }
    }

    fn is(&self, kind: ProtectionKind) -> bool {
        self.protection.kind() == kind
    }

    fn set_protection(&mut self, state: ProtectionState) {
        if state.kind() != self.protection.kind() {
            self.log
                .record(DiagnosticEvent::ProtectionChanged(state.kind()));
        }
        self.protection = state;
    }

    // Remote sources

    fn apply_guard_request(
        &mut self,
        request: &GuardRequest,
        generation: u64,
        now: Instant,
    ) -> Option<GuardResponse> {
        if !self.accepts_generation(generation) {
            return None;
        }
        let update = self.reasons.set_remote_source(
            &request.source,
            request.action == WebhookAction::On,
            request.lease().map(|lease| now + lease),
        );
        if update.sources_changed {
            self.log_remote_sources();
        }
        match update.transition {
            Transition::Activated => {
                self.session.begin();
                self.rearm(now);
            }
            Transition::Deactivated => self.end_session(),
            Transition::Unchanged => {
                if request.should_override_bypass(update.became_active)
                    && self.is(ProtectionKind::Bypassed)
                {
                    self.rearm(now);
                }
            }
        }
        Some(GuardResponse {
            ok: true,
            source: request.source.clone(),
            action: request.action,
            protection: self.protection.kind().wire_name().to_owned(),
            active_sources: self.reasons.active_remote_sources(),
        })
    }

    fn status_response(&self, generation: u64) -> Option<StatusResponse> {
        self.accepts_generation(generation).then(|| StatusResponse {
            ok: true,
            platform: "windows".to_owned(),
            app_version: self.deps.app_version.clone(),
            protection: self.protection.kind().wire_name().to_owned(),
            focus_active: false,
            manual_arm_active: self.reasons.manual_arm_active(),
            active_sources: self.reasons.active_remote_sources(),
        })
    }

    /// Rejects requests verified before the secret changed or webhooks were
    /// disabled, which would otherwise re-create a source that was just cleared.
    fn accepts_generation(&self, generation: u64) -> bool {
        self.preferences.incoming_webhooks_enabled
            && generation == self.deps.incoming_secret.generation()
    }

    fn clear_remote_sources(&mut self) {
        if !self.reasons.has_auto_rearm_source() {
            return;
        }
        let transition = self.reasons.clear_all_remote_sources();
        self.after_sources_removed(transition);
    }

    fn expire_remote_sources(&mut self, now: Instant) {
        let (transition, expired) = self.reasons.expire_remote_sources(now);
        if !expired.is_empty() {
            self.after_sources_removed(transition);
        }
    }

    fn after_sources_removed(&mut self, transition: Transition) {
        self.log_remote_sources();
        if transition == Transition::Deactivated {
            self.end_session();
        }
    }

    fn log_remote_sources(&mut self) {
        let active_count = self.reasons.active_remote_sources().len();
        self.log
            .record(DiagnosticEvent::RemoteTriggerChanged { active_count });
    }

    // Preferences and the rescue phrase

    fn load_preferences(&mut self) {
        match self.deps.settings.load_preferences() {
            Ok(preferences) => self.preferences = preferences,
            Err(error) => {
                let kept = match self.deps.settings.set_aside_preferences() {
                    Ok(path) => format!("The old file was kept as {}.", path.display()),
                    Err(error) => format!("The old file could not be kept: {error}"),
                };
                self.settings_message = Some(format!(
                    "Settings could not be read, so defaults are in use. {error}. {kept}"
                ));
            }
        }
    }

    fn save_preferences(&mut self) {
        if let Err(error) = self.deps.settings.save_preferences(&self.preferences) {
            self.settings_message = Some(format!("Settings could not be saved: {error}"));
        }
    }

    fn refresh_login_item(&mut self) {
        match self.deps.login_item.is_enabled() {
            Ok(enabled) => self.launch_at_login = enabled,
            Err(error) => self.settings_message = Some(error),
        }
    }

    fn load_rescue_phrase(&mut self, now: Instant) {
        match RescuePhrase::load(&*self.deps.secrets) {
            Ok(phrase) => {
                self.rescue_phrase = Ok(phrase);
                self.settle(now);
            }
            Err(error) => {
                let issue = format!(
                    "The saved rescue phrase could not be read. Open Settings and retry, \
                     or save a new phrase. {error}"
                );
                self.rescue_phrase = Err(issue.clone());
                self.block_until_phrase_is_fixed(issue);
            }
        }
    }

    fn save_rescue_phrase(&mut self, draft: &str, now: Instant) {
        let Some(phrase) = RescuePhrase::parse(draft) else {
            self.settings_message = Some(
                "The rescue phrase must contain 4–32 English letters with no spaces.".to_owned(),
            );
            return;
        };
        let name = crate::secrets::RESCUE_PHRASE;
        if let Err(error) = self.deps.secrets.write(name, phrase.as_str()) {
            self.settings_message = Some(error.to_string());
            return;
        }
        let was_blocked = self.rescue_phrase.is_err();
        self.rescue_phrase = Ok(phrase);
        self.settings_message =
            Some("Rescue phrase saved in Windows Credential Manager.".to_owned());
        if was_blocked {
            self.settle(now);
        } else {
            self.refresh_guard_config(now);
        }
    }

    // Incoming webhooks

    fn load_webhooks(&mut self, now: Instant) {
        match self.deps.settings.load_targets() {
            Ok(targets) => self.targets = targets,
            Err(error) => {
                self.targets_issue =
                    Some(format!("Saved webhook targets could not be read: {error}"));
            }
        }
        // Credentials are only read for webhooks that are actually in use.
        for index in 0..self.targets.len() {
            if self.targets[index].enabled {
                self.load_target_secret(index);
            }
        }
        if self.preferences.incoming_webhooks_enabled {
            self.load_incoming_secret(now);
        }
        self.reconcile_outgoing();
    }

    fn load_incoming_secret(&mut self, now: Instant) {
        match self.deps.secrets.read(INCOMING_WEBHOOK_SECRET) {
            Ok(secret) => {
                let secret = secret.filter(|secret| !secret.is_empty());
                self.secret_state = match secret {
                    Some(_) => SecretState::Configured,
                    None => SecretState::Missing,
                };
                self.deps.incoming_secret.set(secret);
            }
            Err(error) => {
                self.deps.incoming_secret.set(None);
                self.secret_state = SecretState::Unreadable(format!(
                    "The incoming webhook secret could not be read. Retry in Settings. {error}"
                ));
            }
        }
        self.reconcile_listener(now);
    }

    fn set_incoming_enabled(&mut self, enabled: bool, now: Instant) {
        self.preferences.incoming_webhooks_enabled = enabled;
        self.save_preferences();
        self.status_message = None;
        self.form_issue = None;
        if enabled && self.secret_state != SecretState::Configured {
            self.load_incoming_secret(now);
            return;
        }
        if !enabled {
            self.deps.incoming_secret.invalidate_in_flight();
            self.clear_remote_sources();
        }
        self.reconcile_listener(now);
    }

    fn set_incoming_port(&mut self, text: &str, now: Instant) {
        let port = text.trim().parse::<u16>().ok();
        let Some(port) = port.filter(|port| *port >= MINIMUM_WEBHOOK_PORT) else {
            self.form_issue = Some("Enter a port between 1024 and 65535.".to_owned());
            return;
        };
        self.preferences.incoming_webhook_port = port;
        self.save_preferences();
        self.form_issue = None;
        self.status_message = Some(format!("Webhook port set to {port}."));
        self.reconcile_listener(now);
    }

    /// Returns whether the secret was stored.
    fn store_incoming_secret(&mut self, secret: &str, message: &str, now: Instant) -> bool {
        let result = self.deps.secrets.write(INCOMING_WEBHOOK_SECRET, secret);
        if let Err(error) = result {
            self.form_issue = Some(format!(
                "The incoming webhook secret could not be saved: {error}"
            ));
            return false;
        }
        let previous = self.deps.incoming_secret.generation();
        self.deps.incoming_secret.set(Some(secret.to_owned()));
        if self.deps.incoming_secret.generation() != previous {
            // Senders with the old secret could no longer turn their sources off.
            self.clear_remote_sources();
        }
        self.secret_state = SecretState::Configured;
        self.form_issue = None;
        self.status_message = Some(message.to_owned());
        self.reconcile_listener(now);
        true
    }

    fn reconcile_listener(&mut self, now: Instant) {
        self.listener.retry_at = None;
        if !self.preferences.incoming_webhooks_enabled {
            self.deps.listener.stop();
            self.listener = ListenerStatus::default();
            return;
        }
        if !self.deps.incoming_secret.is_configured() {
            self.deps.listener.stop();
            // An unreadable secret already has its own issue.
            let missing = self.secret_state == SecretState::Missing;
            self.listener = ListenerStatus {
                issue: missing.then(|| {
                    "Generate or save an incoming webhook secret before listening.".to_owned()
                }),
                ..ListenerStatus::default()
            };
            return;
        }
        let port = self.preferences.incoming_webhook_port;
        match self.deps.listener.start(port) {
            Ok(()) => {
                self.listener = ListenerStatus {
                    listening: true,
                    ..ListenerStatus::default()
                };
            }
            Err(error) => {
                let message = format!("Webhooks could not listen on port {port}: {error}");
                self.on_listener_failed(message, now);
            }
        }
    }

    fn on_listener_failed(&mut self, message: String, now: Instant) {
        if !self.preferences.incoming_webhooks_enabled {
            return;
        }
        // 2, 4, 8, 16, 32, then every 60 seconds.
        let seconds = 2_u64.pow(self.listener.failures.min(5) + 1).min(60);
        self.listener.listening = false;
        self.listener.issue = Some(message);
        self.listener.failures += 1;
        self.listener.retry_at = Some(now + Duration::from_secs(seconds));
    }

    // Outgoing webhooks

    /// Outgoing webhooks follow only the manual latch, the one local activation
    /// reason Windows has. Remote sources are never passed on, which prevents loops.
    fn reconcile_outgoing(&self) {
        let enabled = self.targets.iter().filter(|target| target.enabled);
        let deliveries = enabled.filter_map(|target| self.delivery(target)).collect();
        self.deps
            .dispatcher
            .reconcile(self.reasons.manual_arm_active(), deliveries);
    }

    /// `None` when the target's secret is not available.
    fn delivery(&self, target: &WebhookTarget) -> Option<TargetDelivery> {
        let secret = self.target_runtime.get(&target.id)?.secret.clone()?;
        Some(TargetDelivery {
            id: target.id,
            name: target.name.clone(),
            base_url: target.base_url.clone(),
            source_id: target.source_id.clone(),
            secret,
        })
    }

    fn load_target_secret(&mut self, index: usize) {
        let target = &self.targets[index];
        let runtime = self.target_runtime.entry(target.id).or_default();
        if runtime.secret.is_some() {
            return;
        }
        match self.deps.secrets.read(&webhook_target_secret(target.id)) {
            Ok(Some(secret)) if !secret.is_empty() => {
                runtime.secret = Some(secret);
                runtime.secret_issue = None;
            }
            Ok(_) => {
                runtime.secret_issue =
                    Some(format!("Webhook “{}” is missing its secret.", target.name));
            }
            Err(error) => {
                runtime.secret_issue = Some(format!(
                    "The secret for webhook “{}” could not be read: {error}",
                    target.name
                ));
            }
        }
    }

    fn add_target(&mut self, new: NewTarget) -> Result<(), String> {
        if self.targets_issue.is_some() {
            return Err(
                "Saved webhook targets could not be read. Reset the list before adding new ones."
                    .to_owned(),
            );
        }
        let (name, source_id) = (new.name.trim(), new.source_id.trim());
        let secret = new.secret.trim();
        if name.is_empty() {
            return Err("Enter a name for the webhook target.".to_owned());
        }
        let base_url = normalized_webhook_base(&new.base_url).ok_or(
            "Enter an https:// address, or an http:// address on the local network: \
             a private IP, a single-word host name, or a .local name.",
        )?;
        if !is_valid_source(source_id) {
            return Err(
                "Source ID must be 1–64 ASCII letters, digits, ‘.’, ‘_’ or ‘-’, \
                 starting with a letter or digit."
                    .to_owned(),
            );
        }
        if secret.len() < MINIMUM_SECRET_BYTES {
            return Err("The target’s shared secret must be at least 16 characters.".to_owned());
        }

        let target = WebhookTarget {
            id: Uuid::new_v4(),
            name: name.to_owned(),
            base_url: base_url.to_string(),
            source_id: source_id.to_owned(),
            enabled: true,
        };
        let credential = webhook_target_secret(target.id);
        self.deps
            .secrets
            .write(&credential, secret)
            .map_err(|error| format!("The target’s secret could not be saved: {error}"))?;
        let mut updated = self.targets.clone();
        updated.push(target.clone());
        if let Err(error) = self.deps.settings.save_targets(&updated) {
            let mut message = format!("The webhook target could not be saved: {error}");
            if let Err(cleanup) = self.deps.secrets.delete(&credential) {
                message += &format!(" Its secret could not be removed either: {cleanup}");
            }
            return Err(message);
        }

        self.targets = updated;
        let runtime = TargetRuntime {
            secret: Some(secret.to_owned()),
            ..TargetRuntime::default()
        };
        self.target_runtime.insert(target.id, runtime);
        self.status_message = Some(format!("Added webhook target “{}”.", target.name));
        self.reconcile_outgoing();
        Ok(())
    }

    fn set_target_enabled(&mut self, id: Uuid, enabled: bool) {
        let Some(index) = self.target_index(id) else {
            return;
        };
        let mut updated = self.targets.clone();
        updated[index].enabled = enabled;
        if let Err(error) = self.deps.settings.save_targets(&updated) {
            self.form_issue = Some(format!("The webhook target could not be updated: {error}"));
            return;
        }
        self.targets = updated;
        self.form_issue = None;
        if enabled {
            self.load_target_secret(index);
        } else if let Some(runtime) = self.target_runtime.get_mut(&id) {
            runtime.secret_issue = None;
            runtime.delivery_issue = None;
        }
        self.reconcile_outgoing();
    }

    fn remove_target(&mut self, id: Uuid) {
        let Some(index) = self.target_index(id) else {
            return;
        };
        let mut updated = self.targets.clone();
        let removed = updated.remove(index);
        if let Err(error) = self.deps.settings.save_targets(&updated) {
            self.form_issue = Some(format!("The webhook target could not be removed: {error}"));
            return;
        }
        self.targets = updated;
        self.target_runtime.remove(&id);
        self.reconcile_outgoing();
        match self.deps.secrets.delete(&webhook_target_secret(id)) {
            Ok(()) => {
                self.form_issue = None;
                self.status_message = Some(format!("Removed webhook target “{}”.", removed.name));
            }
            Err(error) => {
                self.form_issue = Some(format!(
                    "Removed “{}”, but its secret could not be deleted: {error}",
                    removed.name
                ));
            }
        }
    }

    fn reset_unreadable_targets(&mut self) {
        match self.deps.settings.save_targets(&[]) {
            Ok(()) => {
                self.targets_issue = None;
                self.form_issue = None;
                self.status_message = Some("Cleared the unreadable webhook targets.".to_owned());
            }
            Err(error) => {
                self.form_issue = Some(format!("The webhook targets could not be reset: {error}"));
            }
        }
    }

    fn test_target(&mut self, id: Uuid) {
        let Some(index) = self.target_index(id) else {
            return;
        };
        self.load_target_secret(index);
        let target = &self.targets[index];
        // Without a secret, its issue is already on display.
        if let Some(delivery) = self.delivery(target) {
            self.status_message = Some(format!("Testing “{}”…", target.name));
            self.deps.dispatcher.test(delivery);
        }
    }

    fn on_dispatcher_event(&mut self, event: DispatcherEvent) {
        match event {
            DispatcherEvent::TargetIssue { id, issue } => {
                let enabled = self.targets.iter().any(|t| t.id == id && t.enabled);
                if let Some(runtime) = self.target_runtime.get_mut(&id) {
                    // A disabled target's cleanup is nothing to act on.
                    runtime.delivery_issue = issue.filter(|_| enabled);
                }
            }
            DispatcherEvent::TestFinished { id, result } => self.on_test_finished(id, result),
        }
    }

    fn on_test_finished(&mut self, id: Uuid, result: Result<StatusResponse, PeerError>) {
        let Some(index) = self.target_index(id) else {
            return;
        };
        let name = self.targets[index].name.clone();
        let (message, issue) = match result {
            Ok(status) => {
                // The peer chose these words, so keep them short.
                let brief = |text: &str| text.chars().take(32).collect::<String>();
                let message = format!(
                    "Connected to “{name}” ({} {}, {}).",
                    brief(&status.platform),
                    brief(&status.app_version),
                    brief(&status.protection)
                );
                (Some(message), None)
            }
            Err(error) => (None, Some(format!("Test failed for “{name}”: {error}"))),
        };
        let connected = issue.is_none();
        self.status_message = message;
        if let Some(runtime) = self.target_runtime.get_mut(&id) {
            runtime.delivery_issue = issue;
        }
        if connected {
            // Resumes delivery that had stopped after the peer refused a request.
            self.reconcile_outgoing();
        }
    }

    fn target_index(&self, id: Uuid) -> Option<usize> {
        self.targets.iter().position(|target| target.id == id)
    }

    // Updates and diagnostics

    fn release_update_if_safe(&mut self) {
        self.update_gate
            .set_protection_requested(self.reasons.should_guard());
        if let Some(update) = self.update_gate.take_if_safe()
            && let Err(error) = self.deps.installer.install(&update)
        {
            self.settings_message = Some(format!("The update could not be installed: {error}"));
        }
    }

    fn diagnostics(&self) -> IssueDiagnostics {
        IssueDiagnostics {
            manual_arm_active: self.reasons.manual_arm_active(),
            webhook_listener_enabled: self.preferences.incoming_webhooks_enabled,
            active_remote_source_count: self.reasons.active_remote_sources().len(),
            protection: self.protection.kind(),
            hooks: self.deps.input.status(),
            log: self.log.clone(),
        }
    }
}

#[cfg(test)]
mod tests;
