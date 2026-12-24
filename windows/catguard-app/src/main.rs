#![windows_subsystem = "windows"]

use catguard_app::input::hooks;
use catguard_app::platform::single_instance::{self, SingleInstance};
use catguard_app::platform::system;
use catguard_app::platform::toast::Notifier;
use catguard_app::ui::{app, dialogs};
use catguard_app::updater::apply::{self, APPLY_UPDATE_ARGUMENT};
use std::error::Error;
use std::ffi::OsString;
use std::path::Path;
use std::process::{self, Command, ExitCode};

const CRASH_NOTICE_ARGUMENT: &str = "--crash-notice";

fn main() -> ExitCode {
    let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    let result = match arguments.split_first() {
        None => run(),
        Some((mode, rest)) if mode == APPLY_UPDATE_ARGUMENT => {
            apply_update(rest);
            Ok(())
        }
        Some((mode, rest)) if mode == CRASH_NOTICE_ARGUMENT => show_crash_notice(rest),
        Some(_) => Err("CatGuard was started with an unknown argument.".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            dialogs::report_error(None, &error.to_string());
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let Some(_instance) = SingleInstance::claim(single_instance::NAME)? else {
        app::show_running_instance();
        return Ok(());
    };
    announce_crashes();
    app::run()
}

/// Any panic ends the whole process, which removes the hooks. The user learns about
/// it from a new process, because this one can no longer be trusted to work.
fn announce_crashes() {
    std::panic::set_hook(Box::new(|panic| {
        hooks::stop_blocking();
        let location = panic
            .location()
            .map(|at| format!("{}:{}", at.file(), at.line()))
            .unwrap_or_default();
        if let Ok(executable) = std::env::current_exe() {
            // If even this fails, there is no way left to say so.
            let _ = Command::new(executable)
                .args([CRASH_NOTICE_ARGUMENT, &location])
                .spawn();
        }
        process::abort();
    }));
}

/// Names only the place in the source code. Panic messages can contain user data.
fn show_crash_notice(arguments: &[OsString]) -> Result<(), Box<dyn Error>> {
    let location = arguments
        .first()
        .map(|text| text.to_string_lossy())
        .unwrap_or_default();
    let title = "CatGuard stopped unexpectedly";
    let lines = [
        "The keyboard and pointer work normally, and nothing is guarded.".to_owned(),
        format!("Please report this location: {location}"),
    ];
    Notifier::new(&system::data_directory()?)
        .show(title, &lines)
        .map_err(|error| format!("{title}. {}\n\n({error})", lines.join(" ")).into())
}

/// Either way a complete CatGuard is running again afterwards.
fn apply_update(arguments: &[OsString]) {
    let target = match apply::apply(arguments) {
        Ok(target) => Some(target),
        Err(reason) => {
            dialogs::report_error(
                None,
                &format!("The update failed, and the previous version stays. {reason}"),
            );
            arguments
                .get(1)
                .map(Path::new)
                .filter(|old| old.is_file())
                .map(Path::to_owned)
        }
    };
    if let Some(target) = target
        && let Err(error) = Command::new(&target).spawn()
    {
        dialogs::report_error(
            None,
            &format!("{} could not be started: {error}", target.display()),
        );
    }
}
