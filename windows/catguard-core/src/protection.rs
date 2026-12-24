//! The four visible protection states.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BypassTrigger {
    Circle,
    RescuePhrase,
    Menu,
}

impl fmt::Display for BypassTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Circle => "pointer circle",
            Self::RescuePhrase => "rescue phrase",
            Self::Menu => "menu command",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtectionState {
    InputActive,
    Guarded,
    Bypassed(BypassTrigger),
    Unavailable(String),
}

impl ProtectionState {
    pub fn kind(&self) -> ProtectionKind {
        match self {
            Self::InputActive => ProtectionKind::InputActive,
            Self::Guarded => ProtectionKind::Guarded,
            Self::Bypassed(_) => ProtectionKind::Bypassed,
            Self::Unavailable(_) => ProtectionKind::Unavailable,
        }
    }
}

impl fmt::Display for ProtectionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InputActive => f.write_str("Input active"),
            Self::Guarded => f.write_str("CatGuard armed"),
            Self::Bypassed(trigger) => {
                write!(f, "Bypassed by {trigger} until 5 minutes idle")
            }
            Self::Unavailable(message) => write!(f, "Protection unavailable: {message}"),
        }
    }
}

/// A protection state without its free-form detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectionKind {
    InputActive,
    Guarded,
    Bypassed,
    Unavailable,
}

impl ProtectionKind {
    /// The `protection` value documented in `docs/WEBHOOKS.md`.
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::InputActive => "input_active",
            Self::Guarded => "guarded",
            Self::Bypassed => "bypassed",
            Self::Unavailable => "unavailable",
        }
    }
}
