//! Platform-neutral CatGuard logic, mirroring `Sources/CatGuardCore` on macOS.
//!
//! Nothing in this crate touches real input devices, the credential vault or the
//! desktop. Those live behind traits that `catguard-app` implements with Win32,
//! which is what lets the whole state machine be tested without blocking anyone's
//! keyboard.

pub mod activation;
pub mod coordinator;
pub mod hex;
pub mod http_client;
pub mod input_guard;
pub mod input_policy;
pub mod issue;
pub mod key_map;
pub mod pointer_circle;
pub mod protection;
pub mod rescue_phrase;
pub mod rescue_sequence;
pub mod runtime;
pub mod secrets;
pub mod session;
pub mod settings;
pub mod time_format;
pub mod update;
pub mod url;
pub mod webhook;
