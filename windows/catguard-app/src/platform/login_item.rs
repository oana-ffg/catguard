//! Start at login through the per-user `Run` registry key.

use catguard_core::coordinator::LoginItem;
use std::path::Path;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW,
    RegSetKeyValueW,
};
use windows::core::HSTRING;

const EXPLORER: &str = r"Software\Microsoft\Windows\CurrentVersion";

pub struct RunKey {
    run_key: HSTRING,
    /// Where Task Manager and Windows Settings remember a disabled startup app.
    approval_key: HSTRING,
    value_name: HSTRING,
    command: String,
}

impl RunKey {
    pub fn new(executable: &Path) -> Self {
        Self::at(EXPLORER, executable)
    }

    fn at(root: &str, executable: &Path) -> Self {
        Self {
            run_key: HSTRING::from(format!(r"{root}\Run")),
            approval_key: HSTRING::from(format!(r"{root}\Explorer\StartupApproved\Run")),
            value_name: HSTRING::from("CatGuard"),
            command: format!("\"{}\"", executable.display()),
        }
    }

    fn registered_command(&self) -> Result<Option<String>, String> {
        let mut buffer = [0_u16; 1_024];
        let mut size = size_of_val(&buffer) as u32;
        // SAFETY: the buffer is writable and `size` states its length in bytes.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &self.run_key,
                &self.value_name,
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        Ok(found(status)?.then(|| {
            let length = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
            String::from_utf16_lossy(&buffer[..length])
        }))
    }

    /// Windows marks a disabled startup app with an odd first byte.
    fn is_disabled_by_windows(&self) -> Result<bool, String> {
        let mut data = [0_u8; 64];
        let mut size = data.len() as u32;
        // SAFETY: the buffer is writable and `size` states its length in bytes.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &self.approval_key,
                &self.value_name,
                RRF_RT_REG_BINARY,
                None,
                Some(data.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        Ok(found(status)? && data[0] & 1 == 1)
    }

    fn remove(&self, key: &HSTRING) -> Result<(), String> {
        // SAFETY: both strings are valid for the duration of the call.
        found(unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key, &self.value_name) }).map(|_| ())
    }
}

impl LoginItem for RunKey {
    fn is_enabled(&self) -> Result<bool, String> {
        // An entry for another copy of CatGuard does not start this one.
        let registered = self.registered_command()?;
        let is_this_copy =
            registered.is_some_and(|command| command.eq_ignore_ascii_case(&self.command));
        Ok(is_this_copy && !self.is_disabled_by_windows()?)
    }

    fn set_enabled(&self, enabled: bool) -> Result<(), String> {
        if !enabled {
            return self.remove(&self.run_key);
        }
        self.remove(&self.approval_key)?;
        let data: Vec<u16> = self.command.encode_utf16().chain([0]).collect();
        // SAFETY: `data` is live and its size in bytes is stated correctly.
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &self.run_key,
                &self.value_name,
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                size_of_val(data.as_slice()) as u32,
            )
        };
        found(status).map(|_| ())
    }
}

/// Whether the value exists. Any problem other than its absence is an error.
fn found(status: WIN32_ERROR) -> Result<bool, String> {
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    status.ok().map(|()| true).map_err(|error| {
        format!("Windows would not read or change the start at login setting: {error}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Registry::{REG_BINARY, RegDeleteTreeW};

    /// A scratch key, so that tests never touch the real startup list.
    struct Scratch(String);

    impl Scratch {
        fn new() -> Self {
            Self(format!(r"Software\CatGuard-Test-{}", uuid::Uuid::new_v4()))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            // SAFETY: deletes only this test's uniquely named key.
            let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(&self.0)) };
            status.ok().unwrap();
        }
    }

    #[test]
    fn enables_disables_and_respects_task_manager() {
        let scratch = Scratch::new();
        let item = RunKey::at(&scratch.0, Path::new(r"C:\Cat Tools\CatGuard.exe"));
        let elsewhere = RunKey::at(&scratch.0, Path::new(r"D:\CatGuard.exe"));
        assert_eq!(item.is_enabled(), Ok(false));
        item.set_enabled(false).unwrap();
        item.set_enabled(true).unwrap();
        assert_eq!(
            item.registered_command().unwrap().as_deref(),
            Some(r#""C:\Cat Tools\CatGuard.exe""#)
        );
        assert_eq!(item.is_enabled(), Ok(true));
        assert_eq!(elsewhere.is_enabled(), Ok(false));

        let disabled = [3_u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        // SAFETY: `disabled` is live and its size is stated correctly.
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &item.approval_key,
                &item.value_name,
                REG_BINARY.0,
                Some(disabled.as_ptr().cast()),
                disabled.len() as u32,
            )
        }
        .ok()
        .unwrap();
        assert_eq!(item.is_enabled(), Ok(false), "disabled in Task Manager");
        item.set_enabled(true).unwrap();
        assert_eq!(item.is_enabled(), Ok(true));
        item.set_enabled(false).unwrap();
        assert_eq!(item.is_enabled(), Ok(false));
    }
}
