//! Decides what happens to each physical input event.
//!
//! This is the whole hook policy with no Win32 in it. Injected (`SendInput`)
//! events never reach it: the hook callbacks pass those straight through.

use crate::input_guard::{GuardConfig, InputNotification};
use crate::key_map::letter_for_scan_code;
use crate::pointer_circle::PointerCircleDetector;
use crate::rescue_sequence::RescueSequenceMatcher;
use std::collections::HashSet;
use std::time::{Duration, Instant};

const MOTION_ACTIVITY_INTERVAL: Duration = Duration::from_millis(250);
/// Mice can report 8,000 times a second, while the detector examines its whole
/// path on every sample. Merging motion keeps the hook thread far away from the
/// Windows hook timeout, at about the event rate the detector was tuned with.
const MOTION_SAMPLE_INTERVAL: Duration = Duration::from_millis(8);
/// How long raw input stays the trusted motion source after its last report.
const RAW_INPUT_PRECEDENCE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Down,
    Up,
}

/// A key or button, by virtual-key code. Used only to pair releases with presses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VirtualKey(pub u32);

#[derive(Debug, Clone, Copy)]
pub struct KeyEvent {
    pub press: Press,
    pub key: VirtualKey,
    pub scan_code: u32,
    pub extended: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionSource {
    /// Unclamped relative motion from an identified device.
    RawInput,
    /// Motion derived from the mouse hook, for devices raw input cannot identify,
    /// such as precision touchpads, or that report absolute positions.
    Hook,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    pub block: bool,
    pub notify: Option<InputNotification>,
}

impl Verdict {
    const PASS: Self = Self {
        block: false,
        notify: None,
    };
    const BLOCK: Self = Self {
        block: true,
        notify: None,
    };

    fn block_and(notify: InputNotification) -> Self {
        Self {
            block: true,
            notify: Some(notify),
        }
    }
}

/// Starts out inactive, passing everything. A completed rescue gesture opens it at
/// once, without waiting for the rest of the app, so a stalled app cannot keep
/// blocking the user.
#[derive(Default)]
pub struct InputPolicy {
    mode: Mode,
}

#[derive(Default)]
enum Mode {
    #[default]
    Inactive,
    Guarded(Box<Guarded>),
    Bypassed {
        last_report: Option<Instant>,
    },
}

struct Guarded {
    /// Pressed before guarding began. Their releases must reach Windows, or a held
    /// Ctrl would stay down and corrupt the synthetic input that is still allowed.
    held: HashSet<VirtualKey>,
    circle: Option<CircleGesture>,
    rescue: RescueSequenceMatcher,
}

impl InputPolicy {
    pub fn guard(&mut self, config: &GuardConfig, held: HashSet<VirtualKey>, now: Instant) {
        self.mode = Mode::Guarded(Box::new(Guarded {
            held,
            circle: config.circle_enabled.then(|| CircleGesture::new(now)),
            rescue: RescueSequenceMatcher::new(&config.rescue_phrase),
        }));
    }

    pub fn bypass(&mut self) {
        self.mode = Mode::Bypassed { last_report: None };
    }

    pub fn deactivate(&mut self) {
        self.mode = Mode::Inactive;
    }

    pub fn is_guarding(&self) -> bool {
        matches!(self.mode, Mode::Guarded(_))
    }

    pub fn is_inactive(&self) -> bool {
        matches!(self.mode, Mode::Inactive)
    }

    pub fn on_key(&mut self, event: KeyEvent, now: Instant) -> Verdict {
        let Mode::Guarded(guarded) = &mut self.mode else {
            return self.pass_through(now);
        };
        if event.press == Press::Up {
            return guarded.release(event.key);
        }
        // macOS reports modifiers separately from key-downs, so the count of blocked
        // keyboard inputs excludes them there and here.
        if is_modifier(event.key) {
            return Verdict::BLOCK;
        }
        if let Some(letter) = letter_for_scan_code(event.scan_code, event.extended)
            && guarded.rescue.observe(letter, now)
        {
            self.bypass();
            return Verdict::block_and(InputNotification::RescuePhrase);
        }
        Verdict::block_and(InputNotification::BlockedKeyboardInput)
    }

    pub fn on_button(&mut self, press: Press, button: VirtualKey, now: Instant) -> Verdict {
        match (&mut self.mode, press) {
            (Mode::Guarded(_), Press::Down) => {
                Verdict::block_and(InputNotification::BlockedPointerClick)
            }
            (Mode::Guarded(guarded), Press::Up) => guarded.release(button),
            _ => self.pass_through(now),
        }
    }

    pub fn on_wheel(&mut self, now: Instant) -> Verdict {
        if self.is_guarding() {
            return Verdict::BLOCK;
        }
        self.pass_through(now)
    }

    /// Cursor movement is never blocked.
    pub fn on_motion(
        &mut self,
        source: MotionSource,
        delta_x: i32,
        delta_y: i32,
        now: Instant,
    ) -> Option<InputNotification> {
        match &mut self.mode {
            Mode::Inactive => None,
            Mode::Bypassed { last_report } => {
                let due = last_report
                    .is_none_or(|at| now.saturating_duration_since(at) >= MOTION_ACTIVITY_INTERVAL);
                due.then(|| {
                    *last_report = Some(now);
                    InputNotification::BypassActivity
                })
            }
            Mode::Guarded(guarded) => {
                let circle = guarded.circle.as_mut()?;
                if !circle.observe(source, delta_x, delta_y, now) {
                    return None;
                }
                self.bypass();
                Some(InputNotification::Circle)
            }
        }
    }

    /// Anything other than motion counts as activity immediately during a bypass.
    fn pass_through(&mut self, now: Instant) -> Verdict {
        let Mode::Bypassed { last_report } = &mut self.mode else {
            return Verdict::PASS;
        };
        *last_report = Some(now);
        Verdict {
            block: false,
            notify: Some(InputNotification::BypassActivity),
        }
    }
}

impl Guarded {
    fn release(&mut self, key: VirtualKey) -> Verdict {
        if self.held.remove(&key) {
            Verdict::PASS
        } else {
            Verdict::BLOCK
        }
    }
}

/// Shift, Ctrl, Alt, Windows and Caps Lock, in their generic and sided forms.
fn is_modifier(key: VirtualKey) -> bool {
    matches!(key.0, 0x10..=0x12 | 0x14 | 0x5B | 0x5C | 0xA0..=0xA5)
}

/// Feeds the detector from exactly one motion source at a time.
struct CircleGesture {
    detector: PointerCircleDetector,
    epoch: Instant,
    source: MotionSource,
    last_raw_at: Option<Instant>,
    pending: (f64, f64),
    last_sample_at: Option<Instant>,
}

impl CircleGesture {
    fn new(now: Instant) -> Self {
        Self {
            detector: PointerCircleDetector::default(),
            epoch: now,
            source: MotionSource::Hook,
            last_raw_at: None,
            pending: (0.0, 0.0),
            last_sample_at: None,
        }
    }

    fn observe(&mut self, source: MotionSource, delta_x: i32, delta_y: i32, now: Instant) -> bool {
        match source {
            MotionSource::RawInput => self.last_raw_at = Some(now),
            // Windows reports the same mouse movement through both sources.
            MotionSource::Hook => {
                if self
                    .last_raw_at
                    .is_some_and(|at| now.saturating_duration_since(at) < RAW_INPUT_PRECEDENCE)
                {
                    return false;
                }
            }
        }
        if source != self.source {
            self.source = source;
            self.detector = PointerCircleDetector::default();
            self.pending = (0.0, 0.0);
            self.last_sample_at = None;
        }

        self.pending.0 += f64::from(delta_x);
        self.pending.1 += f64::from(delta_y);
        if self
            .last_sample_at
            .is_some_and(|at| now.saturating_duration_since(at) < MOTION_SAMPLE_INTERVAL)
        {
            return false;
        }
        self.last_sample_at = Some(now);
        let (x, y) = std::mem::take(&mut self.pending);
        let seconds = now.saturating_duration_since(self.epoch).as_secs_f64();
        self.detector.observe(x, y, seconds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rescue_phrase::RescuePhrase;
    use std::f64::consts::TAU;

    const CTRL: VirtualKey = VirtualKey(0xA2);
    const LEFT_BUTTON: VirtualKey = VirtualKey(0x01);

    fn guarded(circle_enabled: bool, held: &[VirtualKey]) -> (InputPolicy, Instant) {
        let now = Instant::now();
        let mut policy = InputPolicy::default();
        let config = GuardConfig {
            circle_enabled,
            rescue_phrase: RescuePhrase::default(),
        };
        policy.guard(&config, held.iter().copied().collect(), now);
        (policy, now)
    }

    fn key(press: Press, key: VirtualKey, scan_code: u32) -> KeyEvent {
        KeyEvent {
            press,
            key,
            scan_code,
            extended: false,
        }
    }

    /// Reports a circle `rate` times a second and counts detections.
    fn draw_circle(
        policy: &mut InputPolicy,
        sources: &[MotionSource],
        rate: u32,
        from: Instant,
    ) -> usize {
        let steps = rate; // One second per circle.
        let position = |step: u32| {
            let angle = TAU * f64::from(step) / f64::from(steps);
            ((200.0 * angle.cos()) as i32, (200.0 * angle.sin()) as i32)
        };
        let mut detections = 0;
        for step in 1..=steps {
            let (previous, current) = (position(step - 1), position(step));
            let now = from + Duration::from_secs(1) * step / rate;
            for source in sources {
                let (dx, dy) = (current.0 - previous.0, current.1 - previous.1);
                let notified = policy.on_motion(*source, dx, dy, now);
                detections += usize::from(notified == Some(InputNotification::Circle));
            }
        }
        detections
    }

    #[test]
    fn inactive_passes_everything_silently() {
        let mut policy = InputPolicy::default();
        let now = Instant::now();
        let press = key(Press::Down, VirtualKey(0x41), 0x1E);
        assert_eq!(policy.on_key(press, now), Verdict::PASS);
        assert_eq!(
            policy.on_button(Press::Down, LEFT_BUTTON, now),
            Verdict::PASS
        );
        assert_eq!(policy.on_wheel(now), Verdict::PASS);
        assert_eq!(policy.on_motion(MotionSource::Hook, 5, 5, now), None);
    }

    #[test]
    fn guarded_blocks_and_counts_only_presses() {
        let (mut policy, now) = guarded(true, &[]);
        let a = VirtualKey(0x41);
        assert_eq!(
            policy.on_key(key(Press::Down, a, 0x1E), now),
            Verdict::block_and(InputNotification::BlockedKeyboardInput)
        );
        assert_eq!(policy.on_key(key(Press::Up, a, 0x1E), now), Verdict::BLOCK);
        assert_eq!(
            policy.on_button(Press::Down, LEFT_BUTTON, now),
            Verdict::block_and(InputNotification::BlockedPointerClick)
        );
        assert_eq!(
            policy.on_button(Press::Up, LEFT_BUTTON, now),
            Verdict::BLOCK
        );
        assert_eq!(policy.on_wheel(now), Verdict::BLOCK);
    }

    #[test]
    fn guarded_blocks_modifiers_without_counting_them() {
        let (mut policy, now) = guarded(true, &[]);
        for modifier in [0x10, 0x11, 0x12, 0x14, 0x5B, 0x5C, 0xA0, 0xA3, 0xA5] {
            let event = key(Press::Down, VirtualKey(modifier), 0x1D);
            assert_eq!(policy.on_key(event, now), Verdict::BLOCK, "{modifier:#x}");
        }
    }

    #[test]
    fn releases_of_input_held_before_guarding_pass_once() {
        let (mut policy, now) = guarded(true, &[CTRL, LEFT_BUTTON]);
        // Auto-repeat of the held key is blocked but must not lose its release.
        assert!(policy.on_key(key(Press::Down, CTRL, 0x1D), now).block);
        assert!(!policy.on_key(key(Press::Up, CTRL, 0x1D), now).block);
        assert!(policy.on_key(key(Press::Up, CTRL, 0x1D), now).block);
        assert!(!policy.on_button(Press::Up, LEFT_BUTTON, now).block);
        assert!(policy.on_button(Press::Up, LEFT_BUTTON, now).block);
    }

    #[test]
    fn rescue_phrase_opens_input_at_once_and_its_last_letter_is_blocked() {
        // c a t g u a r d
        const CODES: [u32; 8] = [0x2E, 0x1E, 0x14, 0x22, 0x16, 0x1E, 0x13, 0x20];
        let (mut policy, now) = guarded(true, &[]);
        for (index, code) in CODES.into_iter().enumerate() {
            assert!(policy.is_guarding());
            let verdict = policy.on_key(key(Press::Down, VirtualKey(0), code), now);
            let expected = if index == CODES.len() - 1 {
                InputNotification::RescuePhrase
            } else {
                InputNotification::BlockedKeyboardInput
            };
            assert_eq!(verdict, Verdict::block_and(expected));
        }
        assert!(!policy.is_guarding());
        assert!(
            !policy
                .on_key(key(Press::Down, VirtualKey(0), 0x2E), now)
                .block
        );
    }

    #[test]
    fn a_circle_opens_input_at_once() {
        let (mut policy, now) = guarded(true, &[]);
        draw_circle(&mut policy, &[MotionSource::RawInput], 125, now);
        assert!(!policy.on_button(Press::Down, LEFT_BUTTON, now).block);
    }

    #[test]
    fn detects_one_circle_from_either_source_at_any_report_rate() {
        for rate in [60, 125, 1_000, 8_000] {
            for source in [MotionSource::RawInput, MotionSource::Hook] {
                let (mut policy, now) = guarded(true, &[]);
                assert_eq!(
                    draw_circle(&mut policy, &[source], rate, now),
                    1,
                    "{source:?} at {rate} Hz"
                );
            }
        }
    }

    #[test]
    fn duplicate_reports_from_both_sources_do_not_double_the_path() {
        let (mut policy, now) = guarded(true, &[]);
        let both = [MotionSource::Hook, MotionSource::RawInput];
        assert_eq!(draw_circle(&mut policy, &both, 125, now), 1);
    }

    #[test]
    fn hook_motion_takes_over_when_raw_input_goes_quiet() {
        let (mut policy, now) = guarded(true, &[]);
        policy.on_motion(MotionSource::RawInput, 1, 1, now);
        let later = now + Duration::from_secs(2);
        assert_eq!(
            draw_circle(&mut policy, &[MotionSource::Hook], 125, later),
            1
        );
    }

    #[test]
    fn disabled_circle_never_fires() {
        let (mut policy, now) = guarded(false, &[]);
        assert_eq!(
            draw_circle(&mut policy, &[MotionSource::RawInput], 125, now),
            0
        );
    }

    #[test]
    fn bypass_passes_input_and_throttles_only_motion() {
        let (mut policy, now) = guarded(true, &[]);
        policy.bypass();
        let activity = Some(InputNotification::BypassActivity);
        let after = |ms| now + Duration::from_millis(ms);
        let motion = |policy: &mut InputPolicy, at| policy.on_motion(MotionSource::Hook, 1, 0, at);

        assert_eq!(motion(&mut policy, after(0)), activity);
        assert_eq!(motion(&mut policy, after(249)), None);
        assert_eq!(motion(&mut policy, after(250)), activity);
        for at in [251, 252] {
            let verdict = policy.on_key(key(Press::Down, VirtualKey(0x41), 0x1E), after(at));
            assert_eq!((verdict.block, verdict.notify), (false, activity));
        }
        assert_eq!(policy.on_wheel(after(253)).notify, activity);
    }
}
