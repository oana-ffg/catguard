//! Puts everything together and runs the message loop.

use super::about::AboutWindow;
use super::dialogs;
use super::form::Form;
use super::menu::Action;
use super::report::{ReportWindow, SharedModel};
use super::settings::SettingsWindow;
use super::tray::Tray;
use super::window::{self, WindowHandler};
use crate::build_info;
use crate::input::hooks::HookGuard;
use crate::platform::credentials::CredentialManager;
use crate::platform::http::WinHttpTransport;
use crate::platform::login_item::RunKey;
use crate::platform::poster::Poster;
use crate::platform::system;
use crate::platform::toast::Notifier;
use crate::updater::apply::Installer;
use crate::updater::{UpdateNews, Updater, UpdaterConfig, stage};
use catguard_core::coordinator::{Command, Coordinator, Dependencies, Snapshot};
use catguard_core::http_client::HttpTransport;
use catguard_core::issue::client::IssueIntakeClient;
use catguard_core::issue::model::IssueReportModel;
use catguard_core::issue::report::IssueReportContext;
use catguard_core::runtime::{self, Runtime};
use catguard_core::settings::SettingsStore;
use catguard_core::webhook::dispatcher::{Timing, WebhookDispatcher};
use catguard_core::webhook::secret_box::SecretBox;
use catguard_core::webhook::server::{ListenScope, WebhookServer};
use std::cell::{OnceCell, RefCell};
use std::error::Error;
use std::path::Path;
use std::rc::{Rc, Weak};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Shell::{NIN_SELECT, NINF_KEY};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, DispatchMessageW, FindWindowW, GetMessageW, GetWindowThreadProcessId,
    IsDialogMessageW, MSG, PBT_APMRESUMEAUTOMATIC, PostQuitMessage, RegisterWindowMessageW,
    TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_CONTEXTMENU, WM_ENDSESSION, WM_POWERBROADCAST,
    WS_POPUP,
};
use windows::core::{PCWSTR, w};

/// Carries an [`Action`] ID.
pub const WM_ACTION: u32 = WM_APP + 1;
const WM_TRAY: u32 = WM_APP + 2;
const WM_STATE_CHANGED: u32 = WM_APP + 3;
const WM_UPDATE_NEWS: u32 = WM_APP + 4;
const WM_REPORT_CHANGED: u32 = WM_APP + 5;
/// The icon was chosen with the keyboard.
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

/// Also how a second instance finds the first one.
const MAIN_CLASS: PCWSTR = w!("CatGuardMain");

/// Asks the instance that is already running to show its settings.
pub fn show_running_instance() {
    // SAFETY: only takes handles and a valid out pointer.
    unsafe {
        // The other instance may just be quitting, and then there is nothing to show.
        let Ok(window) = FindWindowW(MAIN_CLASS, None) else {
            return;
        };
        let mut process = 0;
        GetWindowThreadProcessId(window, Some(&mut process));
        // Without this permission its window would open behind the others.
        let _ = AllowSetForegroundWindow(process);
        Poster::new(window).post(WM_ACTION, Action::OpenSettings.id());
    }
}

/// Runs until the user quits.
pub fn run() -> Result<(), Box<dyn Error>> {
    // SAFETY: the name is a valid string literal.
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    let app = Rc::new(App {
        taskbar_created,
        window: OnceCell::new(),
        tray: OnceCell::new(),
        services: RefCell::default(),
        settings: RefCell::default(),
        about: RefCell::default(),
        report: RefCell::default(),
    });
    // A real but never shown window, because message-only windows do not hear about
    // the taskbar, power changes and the end of the session.
    let window = window::create(
        MAIN_CLASS,
        "CatGuard",
        WS_POPUP,
        WINDOW_EX_STYLE(0),
        app.clone(),
    )?;
    app.window.get_or_init(|| window);
    app.tray.get_or_init(|| Tray::new(window, WM_TRAY));

    let (services, is_first_launch) = Services::start(Poster::new(window))?;
    app.services.replace(Some(services));
    app.refresh();
    let phrase_needs_attention = app
        .snapshot()
        .is_some_and(|now| now.rescue_phrase_issue.is_some());
    if is_first_launch || phrase_needs_attention {
        app.perform(Action::OpenSettings);
    }

    let mut message = MSG::default();
    // SAFETY: a standard message loop for this thread's windows.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            if !app.is_dialog_message(&message) {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    Ok(())
}

/// Everything that runs behind the windows.
struct Services {
    runtime: Runtime,
    updater: Updater,
    news: Receiver<UpdateNews>,
    issue_client: IssueIntakeClient,
    report: SharedModel,
}

impl Services {
    /// Also returns whether CatGuard has never been started before.
    fn start(main: Poster) -> Result<(Self, bool), Box<dyn Error>> {
        let executable = std::env::current_exe()?;
        let data = system::data_directory()?;
        let transport: Arc<dyn HttpTransport> = Arc::new(WinHttpTransport::new()?);
        let (events, receiver) = runtime::channel();

        let mut coordinator = Coordinator::new(
            dependencies(&executable, &data, main, &transport, &events)?,
            Instant::now(),
        );
        let is_first_launch = !coordinator.preferences().first_launch_done;
        if is_first_launch {
            coordinator.mark_first_launch_done();
        }
        let runtime = Runtime::start(coordinator, events.clone(), receiver, move || {
            main.post(WM_STATE_CHANGED, 0);
        })?;

        let updates_directory = data.join("updates");
        if let Err(error) = stage::clean_up(&updates_directory) {
            // The process that applied it may still be ending. The next start or the
            // next update takes care of the file.
            let issue = format!("An old update file could not be removed yet: {error}");
            events.command(Command::ReportUpdateIssue(issue));
        }
        let (news_sender, news) = mpsc::channel();
        let updater = Updater::start(UpdaterConfig {
            transport: Arc::clone(&transport),
            updates_directory,
            events,
            snapshot: Box::new(runtime.snapshot_reader()),
            news: Box::new(move |item| {
                // The receiver is gone only while quitting.
                let _ = news_sender.send(item);
                main.post(WM_UPDATE_NEWS, 0);
            }),
        })?;

        let context = IssueReportContext {
            app_version: build_info::VERSION.to_owned(),
            os: system::windows_description(),
        };
        let services = Self {
            runtime,
            updater,
            news,
            issue_client: IssueIntakeClient::new(transport).with_owner_token(Arc::new(
                crate::platform::credentials::CredentialManager::read_owner_intake_token,
            )),
            report: Arc::new(Mutex::new(IssueReportModel::new(context))),
        };
        Ok((services, is_first_launch))
    }
}

fn dependencies(
    executable: &Path,
    data: &Path,
    main: Poster,
    transport: &Arc<dyn HttpTransport>,
    events: &runtime::EventSender,
) -> Result<Dependencies, Box<dyn Error>> {
    let incoming_secret = SecretBox::default();
    let input = HookGuard::start({
        let events = events.clone();
        move |notification| events.input(notification)
    })?;
    let dispatcher = WebhookDispatcher::new(Arc::clone(transport), Timing::default(), {
        let events = events.clone();
        Arc::new(move |event| events.dispatcher(event))
    });
    let listener = WebhookServer::new(
        ListenScope::AllInterfaces,
        incoming_secret.clone(),
        Arc::new(events.clone()),
    );
    let installer = Installer::new(
        executable.to_owned(),
        move || main.post(WM_ACTION, Action::Quit.id()),
        {
            let (notifier, events) = (Notifier::new(data), events.clone());
            move |reason| {
                let shown = notifier.show("CatGuard could not update", &[reason.to_owned()]);
                if let Err(error) = shown {
                    let issue = format!("CatGuard could not update: {reason} Also, {error}");
                    events.command(Command::ReportUpdateIssue(issue));
                }
            }
        },
    );
    Ok(Dependencies {
        input: Box::new(input),
        secrets: Arc::new(CredentialManager),
        settings: SettingsStore::new(data.to_owned()),
        incoming_secret,
        listener: Box::new(listener),
        dispatcher: Box::new(dispatcher),
        login_item: Box::new(RunKey::new(executable)),
        notifier: Box::new(Notifier::new(data)),
        installer: Box::new(installer),
        app_version: build_info::VERSION.to_owned(),
    })
}

struct App {
    taskbar_created: u32,
    window: OnceCell<HWND>,
    tray: OnceCell<Tray>,
    /// Empty while starting and after quitting.
    services: RefCell<Option<Services>>,
    // Open windows keep themselves alive.
    settings: RefCell<Weak<SettingsWindow>>,
    about: RefCell<Weak<AboutWindow>>,
    report: RefCell<Weak<ReportWindow>>,
}

impl App {
    /// `action` must not make calls that can bring messages to this thread's windows,
    /// because handling them may need the services too.
    fn with_services<T>(&self, action: impl FnOnce(&Services) -> T) -> Option<T> {
        self.services.borrow().as_ref().map(action)
    }

    fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.with_services(|services| services.runtime.snapshot())
    }

    fn command(&self, command: Command) {
        self.with_services(|services| services.runtime.events().command(command));
    }

    fn refresh(&self) {
        let (Some(tray), Some(snapshot)) = (self.tray.get(), self.snapshot()) else {
            return;
        };
        if let Err(error) = tray.update(&snapshot.protection) {
            self.report_failure("The tray icon could not be updated", &error);
        }
        let settings = self.settings.borrow().upgrade();
        if let Some(settings) = settings {
            settings.refresh(snapshot);
        }
    }

    fn perform(&self, action: Action) {
        match action {
            Action::ArmManually => self.command(Command::ArmManually),
            Action::ClearRemoteSources => self.command(Command::ClearRemoteSources),
            Action::BeginBypass => self.command(Command::BeginBypass),
            Action::RearmNow => self.command(Command::RearmNow),
            Action::CheckForUpdates => {
                self.with_services(|services| services.updater.check());
            }
            Action::OpenSettings => self.open(&self.settings, SettingsWindow::form, |main| {
                let (events, snapshot) = self.with_services(|services| {
                    let runtime = &services.runtime;
                    (runtime.events().clone(), runtime.snapshot())
                })?;
                Some(SettingsWindow::create(main, events, snapshot))
            }),
            Action::OpenAbout => {
                self.open(&self.about, AboutWindow::form, |main| {
                    Some(AboutWindow::create(main))
                });
            }
            Action::ReportIssue => self.open(&self.report, ReportWindow::form, |main| {
                let (events, client, model) = self.with_services(|services| {
                    (
                        services.runtime.events().clone(),
                        services.issue_client.clone(),
                        Arc::clone(&services.report),
                    )
                })?;
                Some(ReportWindow::create(
                    main,
                    WM_REPORT_CHANGED,
                    events,
                    client,
                    model,
                ))
            }),
            Action::Quit => {
                self.stop();
                // SAFETY: ends this thread's message loop.
                unsafe { PostQuitMessage(0) };
            }
        }
    }

    /// Shows the existing window, or creates it.
    fn open<T>(
        &self,
        slot: &RefCell<Weak<T>>,
        form: impl Fn(&T) -> &Form,
        create: impl FnOnce(Poster) -> Option<windows::core::Result<Rc<T>>>,
    ) {
        let existing = slot.borrow().upgrade();
        let window = match existing {
            Some(window) => window,
            None => match create(Poster::new(self.main_window())) {
                Some(Ok(window)) => {
                    slot.replace(Rc::downgrade(&window));
                    window
                }
                Some(Err(error)) => {
                    return self.report_failure("The window could not be opened", &error);
                }
                None => return,
            },
        };
        form(&window).present();
    }

    fn main_window(&self) -> HWND {
        *self.window.get().expect("set before the first message")
    }

    fn report_failure(&self, what: &str, error: &windows::core::Error) {
        dialogs::report_error(None, &format!("{what}: {error}"));
    }

    fn on_tray_event(&self, event: u32, position: WPARAM) {
        if !matches!(event, WM_CONTEXTMENU | NIN_SELECT | NIN_KEYSELECT) {
            return;
        }
        let (Some(tray), Some(snapshot)) = (self.tray.get(), self.snapshot()) else {
            return;
        };
        // Two signed 16-bit coordinates.
        let at = POINT {
            x: i32::from(position.0 as u16 as i16),
            y: i32::from((position.0 >> 16) as u16 as i16),
        };
        match tray.choose(&snapshot, at) {
            Ok(Some(action)) => self.perform(action),
            Ok(None) => {}
            Err(error) => self.report_failure("The menu could not be shown", &error),
        }
    }

    fn on_update_news(&self) {
        let Some(Ok(news)) = self.with_services(|services| services.news.try_recv()) else {
            return;
        };
        let current = build_info::VERSION;
        match news {
            UpdateNews::UpToDate => {
                dialogs::inform(None, &format!("CatGuard {current} is up to date."));
            }
            UpdateNews::UnsupportedWindows(appcast) => dialogs::inform(
                None,
                &format!(
                    "CatGuard {} is available, but needs Windows build {} or later. \
                     This PC has build {}.",
                    appcast.release.version,
                    appcast.minimum_windows_build,
                    system::windows_build()
                ),
            ),
            UpdateNews::Available(appcast) => {
                let question = format!(
                    "CatGuard {} is available. You have {current}.\n\n\
                     Install it now? CatGuard restarts to finish the update.",
                    appcast.release.version
                );
                if dialogs::confirm(None, &question) {
                    self.with_services(|services| services.updater.install(appcast));
                }
            }
            UpdateNews::Ready => {
                let is_waiting = self
                    .snapshot()
                    .is_some_and(|now| now.manual_arm_active || now.has_auto_rearm_source());
                // Otherwise CatGuard is already restarting.
                if is_waiting {
                    dialogs::inform(
                        None,
                        "The update is ready. It installs as soon as Manual Arm and all \
                         remote triggers are off.",
                    );
                }
            }
            UpdateNews::Failed(reason) => dialogs::report_error(None, &reason),
        }
    }

    /// Restores input first, then says goodbye to webhook peers within two seconds.
    fn stop(&self) {
        let services = self.services.take();
        if let Some(services) = services {
            services.runtime.shutdown();
        }
        if let Some(tray) = self.tray.get() {
            tray.remove();
        }
    }

    /// Gives open windows their keyboard navigation.
    fn is_dialog_message(&self, message: &MSG) -> bool {
        let settings = self.settings.borrow().upgrade();
        let about = self.about.borrow().upgrade();
        let report = self.report.borrow().upgrade();
        [
            settings.as_ref().map(|window| window.form().window()),
            about.as_ref().map(|window| window.form().window()),
            report.as_ref().map(|window| window.form().window()),
        ]
        .into_iter()
        .flatten()
        // SAFETY: these are live windows of this thread.
        .any(|window| unsafe { IsDialogMessageW(window, message) }.as_bool())
    }
}

impl WindowHandler for App {
    fn on_message(&self, _: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match message {
            WM_ACTION => {
                if let Some(action) = Action::from_id(wparam.0) {
                    self.perform(action);
                }
            }
            WM_TRAY => self.on_tray_event(lparam.0 as u32 & 0xFFFF, wparam),
            WM_STATE_CHANGED => self.refresh(),
            WM_UPDATE_NEWS => self.on_update_news(),
            WM_REPORT_CHANGED => {
                let report = self.report.borrow().upgrade();
                if let Some(report) = report {
                    report.refresh();
                }
            }
            // Windows may have dropped the hooks while everything was frozen.
            WM_POWERBROADCAST if wparam.0 as u32 == PBT_APMRESUMEAUTOMATIC => {
                self.command(Command::CheckHealth);
                return None;
            }
            // The process is ended right after this returns.
            WM_ENDSESSION if wparam.0 != 0 => self.stop(),
            _ if message == self.taskbar_created => {
                if let Some(tray) = self.tray.get() {
                    tray.add();
                }
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }
}
