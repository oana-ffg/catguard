//! The Win32 half of CatGuard. Everything that decides anything lives in
//! `catguard-core`; this crate connects it to Windows.

pub mod build_info;
pub mod input;
pub mod platform;
pub mod ui;
pub mod updater;
