//! Finds, verifies and installs updates. All trust decisions are made in
//! `catguard_core::update`.

pub mod apply;
pub mod stage;

use crate::build_info;
use crate::platform::system;
use catguard_core::coordinator::{Command, Snapshot};
use catguard_core::http_client::HttpTransport;
use catguard_core::runtime::EventSender;
use catguard_core::update::StagedUpdate;
use catguard_core::update::appcast::{Appcast, PublisherKey, UpdateError};
use catguard_core::update::feed::{self, UpdateCheck};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

/// Leaves the first moments after login to other programs.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(60);
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// How soon turning automatic updates on, or waking from sleep, is noticed.
const WAKE_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// The answer to a manual check, for the UI to show.
#[derive(Debug)]
pub enum UpdateNews {
    UpToDate,
    UnsupportedWindows(Appcast),
    Available(Appcast),
    /// Downloaded and verified. Installs as soon as nothing asks for protection.
    Ready,
    Failed(String),
}

enum Request {
    Check,
    Install(Appcast),
}

pub struct UpdaterConfig {
    pub transport: Arc<dyn HttpTransport>,
    pub updates_directory: PathBuf,
    pub events: EventSender,
    /// The current state of the app.
    pub snapshot: Box<dyn Fn() -> Arc<Snapshot> + Send>,
    /// Receives the answers to manual requests.
    pub news: Box<dyn Fn(UpdateNews) + Send>,
}

/// Talks to the update thread, which ends when this is dropped.
pub struct Updater(Sender<Request>);

impl Updater {
    pub fn start(config: UpdaterConfig) -> io::Result<Self> {
        let (sender, requests) = mpsc::channel();
        thread::Builder::new()
            .name("updater".to_owned())
            .spawn(move || {
                let mut next_check = Instant::now() + FIRST_CHECK_DELAY;
                loop {
                    let until_check = next_check.saturating_duration_since(Instant::now());
                    let wait = until_check.clamp(Duration::from_secs(1), WAKE_INTERVAL);
                    match requests.recv_timeout(wait) {
                        Ok(request) => {
                            let news = config
                                .answer(request)
                                .unwrap_or_else(|error| UpdateNews::Failed(error.to_string()));
                            (config.news)(news);
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            let snapshot = (config.snapshot)();
                            if Instant::now() >= next_check
                                && snapshot.automatic_updates
                                && !snapshot.update_waiting
                            {
                                next_check = Instant::now() + CHECK_INTERVAL;
                                config.check_in_background();
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            })?;
        Ok(Self(sender))
    }

    pub fn check(&self) {
        self.request(Request::Check);
    }

    pub fn install(&self, appcast: Appcast) {
        self.request(Request::Install(appcast));
    }

    fn request(&self, request: Request) {
        self.0
            .send(request)
            .expect("the update thread runs until this sender is dropped");
    }
}

impl UpdaterConfig {
    fn answer(&self, request: Request) -> Result<UpdateNews, UpdateFailure> {
        match request {
            // Fetching it again would replace the file that is about to be launched.
            _ if (self.snapshot)().update_waiting => Ok(UpdateNews::Ready),
            Request::Check => Ok(match self.look()? {
                UpdateCheck::UpToDate => UpdateNews::UpToDate,
                UpdateCheck::UnsupportedWindows(appcast) => UpdateNews::UnsupportedWindows(appcast),
                UpdateCheck::Available(appcast) => UpdateNews::Available(appcast),
            }),
            Request::Install(appcast) => {
                self.fetch_and_install(&appcast)?;
                Ok(UpdateNews::Ready)
            }
        }
    }

    fn check_in_background(&self) {
        let result = self.look().map_err(UpdateFailure::from).and_then(|check| {
            if let UpdateCheck::Available(appcast) = check {
                self.fetch_and_install(&appcast)?;
            }
            Ok(())
        });
        if let Err(error) = result {
            let issue = format!("The automatic update check failed: {error}");
            self.events.command(Command::ReportUpdateIssue(issue));
        }
    }

    fn look(&self) -> Result<UpdateCheck, UpdateError> {
        feed::check(
            &*self.transport,
            build_info::release(),
            system::windows_build(),
        )
    }

    fn fetch_and_install(&self, appcast: &Appcast) -> Result<(), UpdateFailure> {
        let publisher = PublisherKey::from_base64(build_info::PUBLISHER_KEY)?;
        let archive = feed::download(&*self.transport, appcast, &publisher)?;
        let executable = archive.executable()?;
        let update: StagedUpdate =
            stage::stage(&self.updates_directory, appcast.release, &executable)?;
        self.events.command(Command::InstallUpdate(update));
        Ok(())
    }
}

#[derive(Debug)]
enum UpdateFailure {
    Refused(UpdateError),
    Staging(stage::StageError),
}

impl From<UpdateError> for UpdateFailure {
    fn from(error: UpdateError) -> Self {
        Self::Refused(error)
    }
}

impl From<stage::StageError> for UpdateFailure {
    fn from(error: stage::StageError) -> Self {
        Self::Staging(error)
    }
}

impl std::fmt::Display for UpdateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(error) => error.fmt(f),
            Self::Staging(error) => error.fmt(f),
        }
    }
}
