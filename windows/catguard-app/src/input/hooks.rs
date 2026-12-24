//! The low-level hooks, on a thread that does nothing else.
//!
//! Everything here fails open. Input is only ever blocked while [`ALLOWED_GUARD`]
//! permits it, and the hooks exist only while CatGuard is guarding or bypassed, so an idle
//! CatGuard adds no input latency. Windows removes the hooks when the process ends,
//! however it ends.

use super::decode::{self, MouseEvent};
use super::raw_mouse;
use crate::platform::poster::Poster;
use catguard_core::input_guard::{
    GuardConfig, HookStatus, InputGuard, InputGuardError, InputNotification,
};
use catguard_core::input_policy::{InputPolicy, MotionSource, Verdict, VirtualKey};
use std::cell::RefCell;
use std::collections::HashSet;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics,
    HC_ACTION, HHOOK, HOOKPROC, HWND_MESSAGE, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, SM_SWAPBUTTON,
    SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOW_EX_STYLE,
    WINDOW_STYLE, WINDOWS_HOOK_ID, WM_APP, WM_INPUT,
};
use windows::core::w;

const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
/// Fast mice report 8000 times a second. The circle detector needs far less.
const MOTION_INTERVAL: Duration = Duration::from_millis(8);
const WM_COMMANDS_WAITING: u32 = WM_APP;

const NO_GUARD: u64 = 0;
/// The one guard command that may block input. Only the controlling side changes
/// this, and it takes the permission back when a command fails or takes too long, so
/// a command that is carried out late can never start blocking.
static ALLOWED_GUARD: AtomicU64 = AtomicU64::new(NO_GUARD);

/// Lets all input through at once, from any thread and in any state.
pub fn stop_blocking() {
    ALLOWED_GUARD.store(NO_GUARD, Ordering::SeqCst);
}

enum Request {
    /// Carries the number that [`ALLOWED_GUARD`] has to match.
    Guard(GuardConfig, u64),
    Bypass,
    Deactivate,
    Renew,
}

struct Command {
    request: Request,
    reply: Sender<Result<(), InputGuardError>>,
}

/// Controls the hook thread, which lives as long as this value.
pub struct HookGuard {
    commands: Sender<Command>,
    window: Poster,
    status: HookStatus,
    last_guard: u64,
}

impl HookGuard {
    /// Starts the thread without installing any hooks.
    pub fn start(notify: impl Fn(InputNotification) + Send + 'static) -> io::Result<Self> {
        let (commands, receiver) = mpsc::channel();
        let (ready, started) = mpsc::channel();
        thread::Builder::new()
            .name("input-hooks".to_owned())
            .spawn(move || run(receiver, Box::new(notify), &ready))?;
        let window = started
            .recv()
            .map_err(|_| io::Error::other("the input thread ended while starting"))??;
        Ok(Self {
            commands,
            window,
            status: HookStatus::Stopped,
            last_guard: NO_GUARD,
        })
    }

    fn request(&mut self, request: Request) -> Result<(), InputGuardError> {
        let (reply, response) = mpsc::channel();
        // Both failures mean that the thread is gone, which the reply shows too.
        let _ = self.commands.send(Command { request, reply });
        self.window.post(WM_COMMANDS_WAITING, 0);
        response
            .recv_timeout(REPLY_TIMEOUT)
            .unwrap_or(Err(InputGuardError::Unresponsive))
    }

    fn track(&mut self, result: Result<(), InputGuardError>) -> Result<(), InputGuardError> {
        self.status = match &result {
            Ok(()) => HookStatus::Installed,
            Err(InputGuardError::InstallFailed(_)) => HookStatus::Stopped,
            Err(InputGuardError::Unresponsive) => HookStatus::Unresponsive,
        };
        if result.is_err() {
            stop_blocking();
        }
        result
    }
}

impl InputGuard for HookGuard {
    fn guard(&mut self, config: GuardConfig) -> Result<(), InputGuardError> {
        self.last_guard += 1;
        // Before the request, so that blocking starts in the same instant in which the
        // hook thread notes the held keys. A press between the two would get through
        // while its release would not.
        ALLOWED_GUARD.store(self.last_guard, Ordering::SeqCst);
        let result = self.request(Request::Guard(config, self.last_guard));
        self.track(result)
    }

    fn bypass(&mut self) -> Result<(), InputGuardError> {
        stop_blocking();
        let result = self.request(Request::Bypass);
        self.track(result)
    }

    fn deactivate(&mut self) {
        stop_blocking();
        // Nothing is blocked any more, whether or not the thread still answers. It is
        // asked in every state, because a failed command can leave older hooks behind.
        self.status = match self.request(Request::Deactivate) {
            Ok(()) => HookStatus::Stopped,
            Err(_) => HookStatus::Unresponsive,
        };
    }

    fn check_health(&mut self) -> Result<(), InputGuardError> {
        let result = self.request(Request::Renew);
        self.track(result)
    }

    fn status(&self) -> HookStatus {
        self.status
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        self.deactivate();
        // The thread ends when it finds the channel disconnected.
        self.commands = mpsc::channel().0;
        self.window.post(WM_COMMANDS_WAITING, 0);
    }
}

thread_local! {
    static HOOK_THREAD: RefCell<Option<HookThread>> = const { RefCell::new(None) };
}

struct HookThread {
    policy: InputPolicy,
    /// The command that `policy` is guarding for.
    guard: u64,
    notify: Box<dyn Fn(InputNotification)>,
    raw: MotionBuffer,
    hooked: MotionBuffer,
}

/// Runs `action` on the hook thread's state. `None` if the state is in use further
/// up the stack, in which case the event passes.
fn with_state<T>(action: impl FnOnce(&mut HookThread) -> T) -> Option<T> {
    HOOK_THREAD.with(|state| state.try_borrow_mut().ok()?.as_mut().map(action))
}

fn run(
    commands: Receiver<Command>,
    notify: Box<dyn Fn(InputNotification)>,
    ready: &Sender<io::Result<Poster>>,
) {
    HOOK_THREAD.set(Some(HookThread {
        policy: InputPolicy::default(),
        guard: NO_GUARD,
        notify,
        raw: MotionBuffer::default(),
        hooked: MotionBuffer::default(),
    }));
    // SAFETY: creates a message-only window of a predefined class on this thread.
    let window = unsafe {
        // A failure only costs priority. Slow hooks are found by the health check.
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            None,
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    };
    let window = match window {
        Ok(window) => window,
        Err(error) => {
            let _ = ready.send(Err(error.into()));
            return;
        }
    };
    let _ = ready.send(Ok(Poster::new(window)));

    let mut installation = Installation::new(window);
    let mut message = MSG::default();
    // SAFETY: a standard message loop on this thread. The hooks run inside it.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        match message.message {
            WM_INPUT => on_raw_input(message.lParam),
            WM_COMMANDS_WAITING => loop {
                match commands.try_recv() {
                    Ok(command) => {
                        let result = execute(command.request, &mut installation);
                        // Nobody waits any more if this took too long.
                        let _ = command.reply.send(result);
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
            },
            _ => {}
        }
        // SAFETY: the message came from `GetMessageW`. `WM_INPUT` needs the default
        // handling to be cleaned up.
        unsafe { DispatchMessageW(&message) };
    }
}

fn execute(request: Request, installation: &mut Installation) -> Result<(), InputGuardError> {
    match request {
        Request::Guard(config, guard) => {
            installation.ensure_hooks()?;
            installation.watch_motion(config.circle_enabled)?;
            let held = held_keys();
            with_state(|state| {
                state.policy.guard(&config, held, Instant::now());
                state.guard = guard;
            });
            Ok(())
        }
        Request::Bypass => {
            with_state(|state| state.policy.bypass());
            installation.ensure_hooks()?;
            installation.watch_motion(false)
        }
        Request::Deactivate => {
            with_state(|state| state.policy.deactivate());
            installation.hooks = None;
            installation.watch_motion(false)
        }
        Request::Renew => {
            if with_state(|state| state.policy.is_inactive()) != Some(true) {
                // The new hooks are in place before the old ones go.
                installation.hooks = Some(Hooks::install()?);
            }
            Ok(())
        }
    }
}

/// What this thread currently has registered with Windows.
struct Installation {
    window: HWND,
    hooks: Option<Hooks>,
    watching_motion: bool,
}

impl Installation {
    fn new(window: HWND) -> Self {
        Self {
            window,
            hooks: None,
            watching_motion: false,
        }
    }

    fn ensure_hooks(&mut self) -> Result<(), InputGuardError> {
        if self.hooks.is_none() {
            self.hooks = Some(Hooks::install()?);
        }
        Ok(())
    }

    /// Raw motion is only needed for detecting circles.
    fn watch_motion(&mut self, watch: bool) -> Result<(), InputGuardError> {
        if watch != self.watching_motion {
            let result = if watch {
                raw_mouse::subscribe(self.window)
            } else {
                raw_mouse::unsubscribe()
            };
            result.map_err(install_failed)?;
            self.watching_motion = watch;
        }
        Ok(())
    }
}

/// Dropping this removes the hooks.
struct Hooks {
    _keyboard: Hook,
    _mouse: Hook,
}

impl Hooks {
    fn install() -> Result<Self, InputGuardError> {
        Ok(Self {
            _keyboard: Hook::install(WH_KEYBOARD_LL, Some(on_keyboard))?,
            _mouse: Hook::install(WH_MOUSE_LL, Some(on_mouse))?,
        })
    }
}

struct Hook(HHOOK);

impl Hook {
    fn install(kind: WINDOWS_HOOK_ID, callback: HOOKPROC) -> Result<Self, InputGuardError> {
        // SAFETY: the callback is a function of this module and has the right type.
        unsafe {
            let module = GetModuleHandleW(None).map_err(install_failed)?;
            SetWindowsHookExW(kind, callback, Some(HINSTANCE::from(module)), 0)
                .map(Self)
                .map_err(install_failed)
        }
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        // Fails if Windows already removed a hook it found too slow.
        // SAFETY: the handle came from `SetWindowsHookExW` on this thread.
        let _ = unsafe { UnhookWindowsHookEx(self.0) };
    }
}

fn install_failed(error: windows::core::Error) -> InputGuardError {
    InputGuardError::InstallFailed(error.to_string())
}

/// Keys and buttons that are down right now. Their releases must still get through.
fn held_keys() -> HashSet<VirtualKey> {
    let (left, right) = (u32::from(VK_LBUTTON.0), u32::from(VK_RBUTTON.0));
    // SAFETY: both functions only read system state.
    let (swapped, is_down) = unsafe {
        (GetSystemMetrics(SM_SWAPBUTTON) != 0, |key: &u32| {
            GetAsyncKeyState(*key as i32) < 0
        })
    };
    (1..=0xFE)
        .filter(is_down)
        .map(|key| match key {
            // This function reports physical buttons, the hook swapped ones.
            _ if swapped && key == left => right,
            _ if swapped && key == right => left,
            _ => key,
        })
        .map(VirtualKey)
        .collect()
}

unsafe extern "system" fn on_keyboard(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: Windows passes this structure for `HC_ACTION`.
        let info = unsafe { &*(data.0 as *const KBDLLHOOKSTRUCT) };
        if !decode::is_injected_key(info) {
            let event = decode::key_event(info);
            if handle(|state| state.policy.on_key(event, Instant::now())) {
                return LRESULT(1);
            }
        }
    }
    // SAFETY: passes on exactly what Windows passed in.
    unsafe { CallNextHookEx(None, code, message, data) }
}

unsafe extern "system" fn on_mouse(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: Windows passes this structure for `HC_ACTION`.
        let info = unsafe { &*(data.0 as *const MSLLHOOKSTRUCT) };
        if !decode::is_injected_mouse(info)
            && let Some(event) = decode::mouse_event(message.0 as u32, info)
        {
            let now = Instant::now();
            let block = handle(|state| match event {
                MouseEvent::Button(press, button) => state.policy.on_button(press, button, now),
                MouseEvent::Wheel => state.policy.on_wheel(now),
                MouseEvent::Move => Verdict {
                    block: false,
                    notify: state.on_hooked_move(info.pt, now),
                },
            });
            if block {
                return LRESULT(1);
            }
        }
    }
    // SAFETY: passes on exactly what Windows passed in.
    unsafe { CallNextHookEx(None, code, message, data) }
}

fn on_raw_input(message: LPARAM) {
    if let Some((dx, dy)) = raw_mouse::motion(message) {
        let now = Instant::now();
        handle(|state| Verdict {
            block: false,
            notify: state
                .raw
                .add(dx, dy, now)
                .and_then(|(dx, dy)| state.policy.on_motion(MotionSource::RawInput, dx, dy, now)),
        });
    }
}

/// Lets the policy decide about an event, reports it, and returns whether to block
/// it. Events pass the policy by while it guards for a command that may not block.
fn handle(decide: impl FnOnce(&mut HookThread) -> Verdict) -> bool {
    with_state(|state| {
        if state.policy.is_guarding() && state.guard != ALLOWED_GUARD.load(Ordering::SeqCst) {
            return false;
        }
        let verdict = decide(state);
        if let Some(notification) = verdict.notify {
            (state.notify)(notification);
        }
        verdict.block
    })
    .unwrap_or(false)
}

impl HookThread {
    /// The hook reports where the cursor is about to go, so the current position is
    /// where it comes from.
    fn on_hooked_move(&mut self, next: POINT, now: Instant) -> Option<InputNotification> {
        let mut current = POINT::default();
        // SAFETY: `current` is a valid out pointer.
        unsafe { GetCursorPos(&mut current) }.ok()?;
        let (dx, dy) = self
            .hooked
            .add(next.x - current.x, next.y - current.y, now)?;
        self.policy.on_motion(MotionSource::Hook, dx, dy, now)
    }
}

/// Adds up motion between reports.
#[derive(Default)]
struct MotionBuffer {
    pending: (i32, i32),
    last_report: Option<Instant>,
}

impl MotionBuffer {
    fn add(&mut self, dx: i32, dy: i32, now: Instant) -> Option<(i32, i32)> {
        self.pending = (
            self.pending.0.saturating_add(dx),
            self.pending.1.saturating_add(dy),
        );
        let due = self
            .last_report
            .is_none_or(|at| now.saturating_duration_since(at) >= MOTION_INTERVAL);
        due.then(|| {
            self.last_report = Some(now);
            std::mem::take(&mut self.pending)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catguard_core::input_policy::Press;
    use catguard_core::rescue_phrase::RescuePhrase;
    use std::sync::Mutex;

    /// Held by the tests that change [`ALLOWED_GUARD`].
    static PERMISSION: Mutex<()> = Mutex::new(());

    /// Uses the state of a hook thread on this thread, without any hooks.
    #[test]
    fn only_the_allowed_guard_blocks_and_reports() {
        let _permission = PERMISSION.lock().unwrap();
        let (notify, notified) = mpsc::channel();
        let config = GuardConfig {
            circle_enabled: true,
            rescue_phrase: RescuePhrase::default(),
        };
        let mut policy = InputPolicy::default();
        policy.guard(&config, HashSet::new(), Instant::now());
        HOOK_THREAD.set(Some(HookThread {
            policy,
            guard: 7,
            notify: Box::new(move |notification| notify.send(notification).unwrap()),
            raw: MotionBuffer::default(),
            hooked: MotionBuffer::default(),
        }));
        let click = |state: &mut HookThread| {
            let button = VirtualKey(u32::from(VK_LBUTTON.0));
            state.policy.on_button(Press::Down, button, Instant::now())
        };

        // A command that was given up on, or replaced by a newer one.
        for allowed in [NO_GUARD, 8] {
            ALLOWED_GUARD.store(allowed, Ordering::SeqCst);
            assert!(!handle(click));
            assert!(notified.try_recv().is_err());
        }
        ALLOWED_GUARD.store(7, Ordering::SeqCst);
        assert!(handle(click));
        assert_eq!(
            notified.try_recv(),
            Ok(InputNotification::BlockedPointerClick)
        );
        stop_blocking();
        assert!(!handle(click));
        HOOK_THREAD.set(None);
    }

    #[test]
    fn motion_is_added_up_between_reports_without_loss() {
        let mut buffer = MotionBuffer::default();
        let start = Instant::now();
        let mut total = 0;
        for step in 0..=800 {
            let now = start + Duration::from_micros(125) * step;
            total += buffer.add(1, 0, now).map_or(0, |(dx, _)| dx);
        }
        assert_eq!(total + buffer.pending.0, 801);
        assert!(buffer.pending.0 < 64);
    }

    /// Never guards or bypasses, so it installs no hooks.
    #[test]
    fn the_thread_starts_answers_and_ends_without_hooks() {
        let _permission = PERMISSION.lock().unwrap();
        // The thread owns the sender, so the channel closes when the thread ends.
        let (alive, thread_ended) = mpsc::channel();
        let mut guard = HookGuard::start(move |_| {
            let _ = alive.send(());
        })
        .unwrap();
        assert_eq!(guard.status(), HookStatus::Stopped);
        assert_eq!(guard.request(Request::Deactivate), Ok(()));
        // Renewing has nothing to renew here.
        assert_eq!(guard.request(Request::Renew), Ok(()));
        assert_eq!(ALLOWED_GUARD.load(Ordering::SeqCst), NO_GUARD);
        drop(guard);
        assert_eq!(
            thread_ended.recv_timeout(REPLY_TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
