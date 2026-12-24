//! A complete CatGuard without the parts that touch the desktop: no hooks, no
//! stored credentials, no notifications and no startup entry.

use catguard_app::platform::http::WinHttpTransport;
use catguard_core::coordinator::{
    Coordinator, Dependencies, LoginItem, SessionNotifier, Snapshot, UpdateInstaller,
};
use catguard_core::input_guard::{GuardConfig, HookStatus, InputGuard, InputGuardError};
use catguard_core::runtime::{self, EventSender, Runtime};
use catguard_core::secrets::{INCOMING_WEBHOOK_SECRET, SecretError, SecretStore};
use catguard_core::session::GuardSessionReport;
use catguard_core::settings::{Preferences, SettingsStore};
use catguard_core::update::StagedUpdate;
use catguard_core::webhook::dispatcher::{Timing, WebhookDispatcher};
use catguard_core::webhook::secret_box::SecretBox;
use catguard_core::webhook::server::{ListenScope, WebhookServer};
use std::collections::HashMap;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SECRET: &str = "loopback-secret-0123456789";

pub struct TestApp {
    pub runtime: Runtime,
    pub port: u16,
    _settings: tempfile::TempDir,
}

impl TestApp {
    /// Listens on a free loopback port with [`SECRET`].
    pub fn start() -> Self {
        let settings = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(settings.path().to_owned());
        let port = free_port();
        store
            .save_preferences(&Preferences {
                incoming_webhooks_enabled: true,
                incoming_webhook_port: port,
                ..Default::default()
            })
            .unwrap();
        let secrets = MemorySecrets::default();
        secrets.write(INCOMING_WEBHOOK_SECRET, SECRET).unwrap();

        let (events, receiver) = runtime::channel();
        let incoming_secret = SecretBox::default();
        let transport = Arc::new(WinHttpTransport::new().unwrap());
        let dispatcher = WebhookDispatcher::new(transport, Timing::default(), {
            let events = events.clone();
            Arc::new(move |event| events.dispatcher(event))
        });
        let handler = Arc::new(events.clone());
        let deps = Dependencies {
            input: Box::new(Inert),
            secrets: Arc::new(secrets),
            settings: store,
            incoming_secret: incoming_secret.clone(),
            listener: Box::new(WebhookServer::new(
                ListenScope::Loopback,
                incoming_secret,
                handler,
            )),
            dispatcher: Box::new(dispatcher),
            login_item: Box::new(Inert),
            notifier: Box::new(Inert),
            installer: Box::new(Inert),
            app_version: "1.2.3".to_owned(),
        };
        let coordinator = Coordinator::new(deps, Instant::now());
        let runtime = Runtime::start(coordinator, events, receiver, || {}).unwrap();
        Self {
            runtime,
            port,
            _settings: settings,
        }
    }

    pub fn events(&self) -> &EventSender {
        self.runtime.events()
    }

    pub fn address(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Waits until the published state satisfies `condition`.
    pub fn wait_for(&self, what: &str, condition: impl Fn(&Snapshot) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition(&self.runtime.snapshot()) {
            assert!(
                Instant::now() < deadline,
                "{what} did not happen: {:?}",
                self.runtime.snapshot()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn free_port() -> u16 {
    let probe = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    probe.local_addr().unwrap().port()
}

#[derive(Default)]
struct MemorySecrets(Mutex<HashMap<String, String>>);

impl SecretStore for MemorySecrets {
    fn read(&self, name: &str) -> Result<Option<String>, SecretError> {
        Ok(self.0.lock().unwrap().get(name).cloned())
    }

    fn write(&self, name: &str, value: &str) -> Result<(), SecretError> {
        let mut secrets = self.0.lock().unwrap();
        secrets.insert(name.to_owned(), value.to_owned());
        Ok(())
    }

    fn delete(&self, name: &str) -> Result<(), SecretError> {
        self.0.lock().unwrap().remove(name);
        Ok(())
    }
}

/// Accepts everything and does nothing.
struct Inert;

impl InputGuard for Inert {
    fn guard(&mut self, _: GuardConfig) -> Result<(), InputGuardError> {
        Ok(())
    }

    fn bypass(&mut self) -> Result<(), InputGuardError> {
        Ok(())
    }

    fn deactivate(&mut self) {}

    fn check_health(&mut self) -> Result<(), InputGuardError> {
        Ok(())
    }

    fn status(&self) -> HookStatus {
        HookStatus::Stopped
    }
}

impl LoginItem for Inert {
    fn is_enabled(&self) -> Result<bool, String> {
        Ok(false)
    }

    fn set_enabled(&self, _: bool) -> Result<(), String> {
        Ok(())
    }
}

impl SessionNotifier for Inert {
    fn session_ended(&self, _: &GuardSessionReport) -> Result<(), String> {
        Ok(())
    }
}

impl UpdateInstaller for Inert {
    fn install(&self, _: &StagedUpdate) -> Result<(), String> {
        Ok(())
    }
}
