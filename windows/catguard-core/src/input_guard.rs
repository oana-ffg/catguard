//! The boundary between the guard state machine and the Win32 input hooks.

use crate::rescue_phrase::RescuePhrase;
use std::fmt;

/// What the hooks need to know to guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardConfig {
    pub circle_enabled: bool,
    pub rescue_phrase: RescuePhrase,
}

/// Something physical happened. Deliberately carries no key or position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputNotification {
    BlockedKeyboardInput,
    BlockedPointerClick,
    Circle,
    /// The rescue phrase was completed. Its last key-down was also blocked.
    RescuePhrase,
    BypassActivity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookStatus {
    Stopped,
    Installed,
    Unresponsive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputGuardError {
    /// Windows refused to install a hook or register raw input.
    InstallFailed(String),
    Unresponsive,
}

impl fmt::Display for InputGuardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InstallFailed(reason) => {
                write!(f, "Windows would not install the input hooks ({reason}).")
            }
            Self::Unresponsive => f.write_str(
                "The input hooks stopped responding. CatGuard is leaving input active and will retry.",
            ),
        }
    }
}

/// Controls the physical-input hooks. Every method fails open: after an error the
/// hooks pass all input through.
pub trait InputGuard: Send {
    /// Starts blocking physical input, installing the hooks if necessary.
    fn guard(&mut self, config: GuardConfig) -> Result<(), InputGuardError>;
    /// Passes physical input through and reports activity.
    fn bypass(&mut self) -> Result<(), InputGuardError>;
    /// Removes the hooks entirely, so idle CatGuard adds no input latency.
    fn deactivate(&mut self);
    /// Renews the hooks, because Windows removes slow low-level hooks silently.
    fn check_health(&mut self) -> Result<(), InputGuardError>;
    fn status(&self) -> HookStatus;
}
