//! Signed updates, as specified in `docs/WINDOWS.md`.

pub mod appcast;
pub mod archive;
pub mod feed;
pub mod gate;

use appcast::Release;
use std::path::PathBuf;

/// A verified executable on disk, ready to replace the running one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub release: Release,
    pub executable: PathBuf,
    /// Checked again right before launch, since installation may wait for hours.
    pub sha256: [u8; 32],
}
