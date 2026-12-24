//! Shows how this PC reports physical and synthetic input. It never blocks anything
//! and never says which keys were pressed.
//!
//! The hooks see all input for a few seconds, so this only runs with the consent of
//! whoever is sitting at the PC.

use catguard_app::input::{decode, raw_mouse};
use catguard_app::ui::window::instance;
use std::cell::Cell;
use std::process::{self, ExitCode};
use std::thread;
use std::time::Duration;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
    MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput, VK_F24,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DispatchMessageW, GetMessageW, HC_ACTION, HWND_MESSAGE,
    KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, SetTimer, SetWindowsHookExW, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_INPUT, WM_TIMER,
};
use windows::core::w;

const CONSENT: &str = "--consent-to-live-input-test";
const DEFAULT_SECONDS: u32 = 5;
const MAX_SECONDS: u32 = 9;
/// Whatever happens, the process and with it the hooks are gone after this.
const HARD_LIMIT: Duration = Duration::from_secs(10);
/// Marks this program's own events, so that other automation is not mistaken for it.
const MARKER: usize = 0x4341_5447;
const SEND_TIMER: usize = 1;
const END_TIMER: usize = 2;

const USAGE: &str = "\
Checks how this PC reports physical and synthetic input. Blocks nothing.

catguard-win-hid-test --consent-to-live-input-test [--seconds 1-9]

For the chosen time (5 seconds by default) it observes the keyboard and mouse
through passthrough hooks, and it sends one F24 key press and a one-pixel mouse
movement of its own. Move the mouse and press a few keys meanwhile. It prints only
how many events it saw, never which.";

thread_local! {
    static COUNTS: Cell<Counts> = const { Cell::new(Counts::ZERO) };
}

#[derive(Clone, Copy)]
struct Counts {
    physical_keys: u32,
    physical_mouse: u32,
    own_keys_marked: u32,
    own_keys_unmarked: u32,
    own_mouse_marked: u32,
    own_mouse_unmarked: u32,
    raw_motions: u32,
}

impl Counts {
    const ZERO: Self = Self {
        physical_keys: 0,
        physical_mouse: 0,
        own_keys_marked: 0,
        own_keys_unmarked: 0,
        own_mouse_marked: 0,
        own_mouse_unmarked: 0,
        raw_motions: 0,
    };

    fn update(change: impl FnOnce(&mut Self)) {
        let mut counts = COUNTS.get();
        change(&mut counts);
        COUNTS.set(counts);
    }
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let Some(seconds) = requested_seconds(&arguments) else {
        println!("{USAGE}");
        return ExitCode::from(2);
    };
    let watchdog = thread::Builder::new().spawn(|| {
        thread::sleep(HARD_LIMIT);
        process::exit(3);
    });
    if let Err(error) = watchdog {
        eprintln!("The time limit could not be set up, so nothing was tested: {error}");
        return ExitCode::FAILURE;
    }
    println!("Observing for {seconds} seconds. Move the mouse and press a few keys.");
    match observe(seconds) {
        Ok(()) => summarize(COUNTS.get()),
        Err(error) => {
            eprintln!("Windows refused: {error}");
            ExitCode::FAILURE
        }
    }
}

/// `None` unless the arguments are complete, valid and include the consent.
fn requested_seconds(arguments: &[String]) -> Option<u32> {
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    match arguments[..] {
        [CONSENT] => Some(DEFAULT_SECONDS),
        [CONSENT, "--seconds", seconds] => seconds
            .parse()
            .ok()
            .filter(|seconds| (1..=MAX_SECONDS).contains(seconds)),
        _ => None,
    }
}

fn observe(seconds: u32) -> windows::core::Result<()> {
    // SAFETY: the hooks and the window belong to this thread, which runs the message
    // loop that serves them. All of them end with the process right afterwards.
    unsafe {
        let window = CreateWindowExW(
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
        )?;
        let module = Some(instance()?);
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(on_keyboard), module, 0)?;
        SetWindowsHookExW(WH_MOUSE_LL, Some(on_mouse), module, 0)?;
        raw_mouse::subscribe(window)?;
        SetTimer(Some(window), SEND_TIMER, 500, None);
        SetTimer(Some(window), END_TIMER, seconds * 1_000, None);

        let mut has_sent = false;
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            match (message.message, message.wParam.0) {
                (WM_INPUT, _) if raw_mouse::motion(message.lParam).is_some() => {
                    Counts::update(|counts| counts.raw_motions += 1);
                }
                (WM_TIMER, SEND_TIMER) if !has_sent => {
                    has_sent = true;
                    send_own_events()?;
                }
                (WM_TIMER, END_TIMER) => return Ok(()),
                _ => {}
            }
            DispatchMessageW(&message);
        }
    }
    Ok(())
}

fn send_own_events() -> windows::core::Result<()> {
    let key = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_F24,
                dwFlags: flags,
                dwExtraInfo: MARKER,
                ..Default::default()
            },
        },
    };
    let movement = |dx: i32| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dwFlags: MOUSEEVENTF_MOVE,
                dwExtraInfo: MARKER,
                ..Default::default()
            },
        },
    };
    let events = [
        key(KEYBD_EVENT_FLAGS(0)),
        key(KEYEVENTF_KEYUP),
        movement(1),
        movement(-1),
    ];
    // SAFETY: the events are complete and their size is stated correctly.
    let sent = unsafe { SendInput(&events, size_of::<INPUT>() as i32) };
    if sent as usize == events.len() {
        Ok(())
    } else {
        Err(windows::core::Error::from_thread())
    }
}

unsafe extern "system" fn on_keyboard(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: Windows passes this structure for `HC_ACTION`.
        let info = unsafe { &*(data.0 as *const KBDLLHOOKSTRUCT) };
        let (own, injected) = (info.dwExtraInfo == MARKER, decode::is_injected_key(info));
        Counts::update(|counts| match (own, injected) {
            (true, true) => counts.own_keys_marked += 1,
            (true, false) => counts.own_keys_unmarked += 1,
            (false, false) => counts.physical_keys += 1,
            (false, true) => {}
        });
    }
    // SAFETY: always passes on exactly what Windows passed in.
    unsafe { CallNextHookEx(None, code, message, data) }
}

unsafe extern "system" fn on_mouse(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: Windows passes this structure for `HC_ACTION`.
        let info = unsafe { &*(data.0 as *const MSLLHOOKSTRUCT) };
        let (own, injected) = (info.dwExtraInfo == MARKER, decode::is_injected_mouse(info));
        Counts::update(|counts| match (own, injected) {
            (true, true) => counts.own_mouse_marked += 1,
            (true, false) => counts.own_mouse_unmarked += 1,
            (false, false) => counts.physical_mouse += 1,
            (false, true) => {}
        });
    }
    // SAFETY: always passes on exactly what Windows passed in.
    unsafe { CallNextHookEx(None, code, message, data) }
}

fn summarize(counts: Counts) -> ExitCode {
    let keys_work = counts.own_keys_marked > 0 && counts.own_keys_unmarked == 0;
    let mouse_works = counts.own_mouse_marked > 0 && counts.own_mouse_unmarked == 0;
    let verdict = |works| if works { "PASS" } else { "FAIL" };
    let seen = |count: u32| match count {
        0 => "none seen, so nothing was learned".to_owned(),
        count => format!("{count} seen"),
    };
    println!(
        "Synthetic keys are marked as injected:   {}",
        verdict(keys_work)
    );
    println!(
        "Synthetic motion is marked as injected:  {}",
        verdict(mouse_works)
    );
    println!(
        "Physical key events without the mark:    {}",
        seen(counts.physical_keys)
    );
    println!(
        "Physical mouse events without the mark:  {}",
        seen(counts.physical_mouse)
    );
    println!(
        "Raw Input motion from a real device:     {}",
        seen(counts.raw_motions)
    );
    if keys_work && mouse_works {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_only_with_consent_and_a_short_time() {
        let parse = |line: &str| {
            let arguments: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            requested_seconds(&arguments)
        };
        assert_eq!(parse(CONSENT), Some(5));
        assert_eq!(parse(&format!("{CONSENT} --seconds 9")), Some(9));
        for refused in ["", "--help", "--seconds 5", "--consent"] {
            assert_eq!(parse(refused), None, "{refused}");
        }
        for seconds in ["0", "10", "-1", "x", ""] {
            assert_eq!(parse(&format!("{CONSENT} --seconds {seconds}")), None);
        }
    }
}
