//! Swaps the running executable for the staged one.
//!
//! Windows locks a running program's file, so the old version launches the staged
//! new one with `--apply-update`, and that replaces the old file after it has quit.

use super::stage;
use crate::platform::files;
use catguard_core::coordinator::UpdateInstaller;
use catguard_core::update::StagedUpdate;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

pub const APPLY_UPDATE_ARGUMENT: &str = "--apply-update";
/// Quitting takes about two seconds at most, for the final webhooks.
const QUIT_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Installer {
    executable: PathBuf,
    quit: Box<dyn Fn() + Send>,
    alert: Box<dyn Fn(&str) + Send>,
}

impl Installer {
    /// `quit` asks the app to quit and returns immediately. `alert` tells the user
    /// why a verified update cannot be installed, which would otherwise go unnoticed
    /// while the app keeps running an old version.
    pub fn new(
        executable: PathBuf,
        quit: impl Fn() + Send + 'static,
        alert: impl Fn(&str) + Send + 'static,
    ) -> Self {
        Self {
            executable,
            quit: Box::new(quit),
            alert: Box::new(alert),
        }
    }

    fn launch(&self, update: &StagedUpdate) -> Result<(), String> {
        // Find out before quitting, not after, and not again after every restart.
        check_replaceable(&self.executable).map_err(|error| {
            format!(
                "CatGuard cannot replace {}: {error}",
                self.executable.display()
            )
        })?;
        stage::recheck(update).map_err(|error| error.to_string())?;
        process::Command::new(&update.executable)
            .arg(APPLY_UPDATE_ARGUMENT)
            .arg(process::id().to_string())
            .arg(&self.executable)
            .spawn()
            .map_err(|error| error.to_string())?;
        Ok(())
    }
}

impl UpdateInstaller for Installer {
    fn install(&self, update: &StagedUpdate) -> Result<(), String> {
        let result = self.launch(update);
        match &result {
            Ok(()) => (self.quit)(),
            Err(reason) => (self.alert)(reason),
        }
        result
    }
}

/// Next to the target, so that the final step stays on one volume.
fn incoming_path(target: &Path) -> PathBuf {
    let mut name = target.as_os_str().to_owned();
    name.push(".new");
    PathBuf::from(name)
}

fn check_replaceable(target: &Path) -> io::Result<()> {
    let probe = incoming_path(target);
    fs::write(&probe, [])?;
    fs::remove_file(probe)
}

/// Runs in the staged executable. Returns the program to launch afterwards, which
/// is the old version if replacing it failed.
pub fn apply(arguments: &[OsString]) -> Result<PathBuf, String> {
    let [parent, target] = arguments else {
        return Err("The update was started with the wrong arguments.".to_owned());
    };
    let parent = parent
        .to_str()
        .and_then(|text| text.parse().ok())
        .ok_or("The update was started with an invalid process ID.")?;
    let target = PathBuf::from(target);
    wait_for_exit(parent).map_err(|error| format!("The old version did not quit: {error}"))?;
    let staged = std::env::current_exe().map_err(|error| error.to_string())?;
    replace(&staged, &target)
        .map_err(|error| format!("{} could not be replaced: {error}", target.display()))?;
    Ok(target)
}

fn wait_for_exit(process: u32) -> io::Result<()> {
    // SAFETY: the handle is checked, used and closed only here.
    unsafe {
        let handle = match OpenProcess(PROCESS_SYNCHRONIZE, false, process) {
            Ok(handle) => handle,
            // It has already exited.
            Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let result = WaitForSingleObject(handle, QUIT_TIMEOUT.as_millis() as u32);
        let _ = CloseHandle(handle);
        if result != WAIT_OBJECT_0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
    }
    Ok(())
}

/// Leaves either the complete old or the complete new file at `target`.
fn replace(staged: &Path, target: &Path) -> io::Result<()> {
    const ATTEMPTS: u32 = 20;
    if !target.is_file() {
        return Err(io::ErrorKind::NotFound.into());
    }
    let incoming = incoming_path(target);
    fs::copy(staged, &incoming)?;
    let mut attempt = 1;
    loop {
        match files::replace(&incoming, target) {
            Ok(()) => return Ok(()),
            // Virus scanners keep a program open for a moment after it exits.
            Err(_) if attempt < ATTEMPTS => thread::sleep(Duration::from_millis(250)),
            Err(error) => {
                fs::remove_file(&incoming)?;
                return Err(error);
            }
        }
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catguard_core::update::appcast::{Release, Version};
    use sha2::{Digest, Sha256};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn replaces_the_target_completely() {
        let directory = tempfile::tempdir().unwrap();
        let staged = directory.path().join("staged.exe");
        let target = directory.path().join("Cat Guard.exe");
        fs::write(&staged, "new version").unwrap();
        assert!(replace(&staged, &target).is_err(), "nothing to replace");
        fs::write(&target, "old").unwrap();
        check_replaceable(&target).unwrap();
        replace(&staged, &target).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new version");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn waits_for_the_old_process() {
        let mut child = process::Command::new("cmd")
            .args(["/c", "exit"])
            .spawn()
            .unwrap();
        wait_for_exit(child.id()).unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn refuses_malformed_arguments() {
        let arguments = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        for bad in [&[][..], &["1"], &["cat", "x.exe"], &["1", "x.exe", "y"]] {
            assert!(apply(&arguments(bad)).is_err());
        }
    }

    #[test]
    fn a_tampered_update_is_never_launched() {
        let directory = tempfile::tempdir().unwrap();
        let staged = directory.path().join("staged.exe");
        let target = directory.path().join("CatGuard.exe");
        fs::write(&staged, "tampered").unwrap();
        fs::write(&target, "old").unwrap();
        let (quit, alerted) = (Arc::new(AtomicBool::new(false)), Arc::default());
        let set = |flag: &Arc<AtomicBool>| {
            let flag = Arc::clone(flag);
            move || flag.store(true, Ordering::SeqCst)
        };
        let alert = set(&alerted);
        let installer = Installer::new(target, set(&quit), move |_| alert());
        let update = StagedUpdate {
            release: Release {
                build: 1,
                version: Version([1, 0, 0]),
            },
            executable: staged,
            sha256: Sha256::digest("verified").into(),
        };
        assert!(installer.install(&update).unwrap_err().contains("changed"));
        assert!(!quit.load(Ordering::SeqCst));
        assert!(alerted.load(Ordering::SeqCst));
    }
}
