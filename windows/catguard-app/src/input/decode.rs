//! Pure translation of Win32 input structures.

use catguard_core::input_policy::{KeyEvent, Press, VirtualKey};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED, LLKHF_UP,
    LLMHF_INJECTED, LLMHF_LOWER_IL_INJECTED, MSLLHOOKSTRUCT, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

/// Whether software such as Computer Use created the event with `SendInput`.
pub fn is_injected_key(info: &KBDLLHOOKSTRUCT) -> bool {
    info.flags.0 & (LLKHF_INJECTED.0 | LLKHF_LOWER_IL_INJECTED.0) != 0
}

/// Whether software such as Computer Use created the event with `SendInput`.
pub fn is_injected_mouse(info: &MSLLHOOKSTRUCT) -> bool {
    info.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED) != 0
}

pub fn key_event(info: &KBDLLHOOKSTRUCT) -> KeyEvent {
    KeyEvent {
        press: if info.flags.contains(LLKHF_UP) {
            Press::Up
        } else {
            Press::Down
        },
        key: VirtualKey(info.vkCode),
        scan_code: info.scanCode,
        extended: info.flags.contains(LLKHF_EXTENDED),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseEvent {
    Move,
    Button(Press, VirtualKey),
    Wheel,
}

/// `None` for a message this version of CatGuard does not know.
pub fn mouse_event(message: u32, info: &MSLLHOOKSTRUCT) -> Option<MouseEvent> {
    let extra_button = if info.mouseData >> 16 == 1 {
        VK_XBUTTON1
    } else {
        VK_XBUTTON2
    };
    let (press, button) = match message {
        WM_MOUSEMOVE => return Some(MouseEvent::Move),
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => return Some(MouseEvent::Wheel),
        WM_LBUTTONDOWN => (Press::Down, VK_LBUTTON),
        WM_LBUTTONUP => (Press::Up, VK_LBUTTON),
        WM_RBUTTONDOWN => (Press::Down, VK_RBUTTON),
        WM_RBUTTONUP => (Press::Up, VK_RBUTTON),
        WM_MBUTTONDOWN => (Press::Down, VK_MBUTTON),
        WM_MBUTTONUP => (Press::Up, VK_MBUTTON),
        WM_XBUTTONDOWN => (Press::Down, extra_button),
        WM_XBUTTONUP => (Press::Up, extra_button),
        _ => return None,
    };
    Some(MouseEvent::Button(press, VirtualKey(u32::from(button.0))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::KBDLLHOOKSTRUCT_FLAGS;

    fn key(flags: u32) -> KBDLLHOOKSTRUCT {
        KBDLLHOOKSTRUCT {
            vkCode: 0x43,
            scanCode: 0x2E,
            flags: KBDLLHOOKSTRUCT_FLAGS(flags),
            ..Default::default()
        }
    }

    #[test]
    fn recognizes_every_kind_of_injected_input() {
        for (flags, injected) in [
            (0x00, false),
            (0x81, false),
            (0x10, true),
            (0x12, true),
            (0x02, true),
        ] {
            assert_eq!(is_injected_key(&key(flags)), injected, "{flags:#x}");
        }
        for (flags, injected) in [(0, false), (1, true), (2, true), (3, true)] {
            let info = MSLLHOOKSTRUCT {
                flags,
                ..Default::default()
            };
            assert_eq!(is_injected_mouse(&info), injected, "{flags}");
        }
    }

    #[test]
    fn decodes_keys() {
        let down = key_event(&key(0));
        assert_eq!((down.press, down.extended), (Press::Down, false));
        assert_eq!((down.key, down.scan_code), (VirtualKey(0x43), 0x2E));
        let up = key_event(&key(0x81));
        assert_eq!((up.press, up.extended), (Press::Up, true));
    }

    #[test]
    fn decodes_mouse_messages() {
        let info = |data: u32| MSLLHOOKSTRUCT {
            mouseData: data << 16,
            ..Default::default()
        };
        let button = |press, key| Some(MouseEvent::Button(press, VirtualKey(key)));
        assert_eq!(mouse_event(WM_MOUSEMOVE, &info(0)), Some(MouseEvent::Move));
        assert_eq!(
            mouse_event(WM_MOUSEHWHEEL, &info(120)),
            Some(MouseEvent::Wheel)
        );
        assert_eq!(
            mouse_event(WM_LBUTTONDOWN, &info(0)),
            button(Press::Down, 1)
        );
        assert_eq!(mouse_event(WM_RBUTTONUP, &info(0)), button(Press::Up, 2));
        assert_eq!(
            mouse_event(WM_XBUTTONDOWN, &info(1)),
            button(Press::Down, 5)
        );
        assert_eq!(mouse_event(WM_XBUTTONUP, &info(2)), button(Press::Up, 6));
        assert_eq!(mouse_event(0x0400, &info(0)), None);
    }
}
