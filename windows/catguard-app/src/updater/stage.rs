//! Keeps a verified executable on disk until it may be installed.

use crate::platform::files;
use catguard_core::update::StagedUpdate;
use catguard_core::update::appcast::Release;
use catguard_core::update::archive::EXECUTABLE_NAME;
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

#[derive(Debug)]
pub enum StageError {
    Io(io::Error),
    /// The signed archive holds a different release than the feed announced, as it
    /// would if someone replayed an old, genuinely signed archive.
    WrongRelease {
        announced: Release,
        actual: Release,
    },
    Changed,
}

impl From<io::Error> for StageError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "The update could not be saved: {error}"),
            Self::WrongRelease { announced, actual } => write!(
                f,
                "The update was announced as {} (build {}) but contains {} (build {}), \
                 and was refused.",
                announced.version, announced.build, actual.version, actual.build
            ),
            Self::Changed => {
                f.write_str("The downloaded update was changed on disk and was refused.")
            }
        }
    }
}

pub fn stage(
    updates_directory: &Path,
    announced: Release,
    executable: &[u8],
) -> Result<StagedUpdate, StageError> {
    let directory = updates_directory.join("staged");
    fs::create_dir_all(&directory)?;
    let path = directory.join(EXECUTABLE_NAME);
    fs::write(&path, executable)?;
    let actual = files::executable_release(&path)?;
    if actual != announced {
        fs::remove_file(&path)?;
        return Err(StageError::WrongRelease { announced, actual });
    }
    Ok(StagedUpdate {
        release: announced,
        executable: path,
        sha256: Sha256::digest(executable).into(),
    })
}

/// Checks that the staged file is still the verified one.
pub fn recheck(update: &StagedUpdate) -> Result<(), StageError> {
    let current = Sha256::digest(fs::read(&update.executable)?);
    if current[..] != update.sha256 {
        return Err(StageError::Changed);
    }
    Ok(())
}

/// Removes what an earlier update left behind.
pub fn clean_up(updates_directory: &Path) -> io::Result<()> {
    match fs::remove_file(updates_directory.join("staged").join(EXECUTABLE_NAME)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_info;

    #[test]
    fn stages_only_the_announced_release_and_notices_changes() {
        let directory = tempfile::tempdir().unwrap();
        // The test program carries the same version resource as CatGuard itself.
        let program = fs::read(std::env::current_exe().unwrap()).unwrap();
        let announced = build_info::release();

        let newer = Release {
            build: announced.build + 1,
            ..announced
        };
        let refused = stage(directory.path(), newer, &program);
        assert!(matches!(refused, Err(StageError::WrongRelease { .. })));
        let expected = directory.path().join("staged").join("CatGuard.exe");
        assert!(!expected.exists());

        let update = stage(directory.path(), announced, &program).unwrap();
        assert_eq!(update.executable, expected);
        recheck(&update).unwrap();
        fs::write(&update.executable, b"MZ something else").unwrap();
        assert!(matches!(recheck(&update), Err(StageError::Changed)));

        clean_up(directory.path()).unwrap();
        assert!(!expected.exists());
        clean_up(directory.path()).unwrap();
    }
}
