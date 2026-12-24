//! Facts about this computer.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::{
    ComputerNamePhysicalDnsHostname, GetComputerNameExW, OSVERSIONINFOW,
};
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::PWSTR;

pub fn windows_build() -> u32 {
    version().dwBuildNumber
}

/// For example `Windows 11 (10.0.26300)`.
pub fn windows_description() -> String {
    let version = version();
    // Windows 11 still reports major version 10.
    let name = if version.dwBuildNumber >= 22_000 {
        "11".to_owned()
    } else {
        version.dwMajorVersion.to_string()
    };
    format!(
        "Windows {name} ({}.{}.{})",
        version.dwMajorVersion, version.dwMinorVersion, version.dwBuildNumber
    )
}

fn version() -> OSVERSIONINFOW {
    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: `version` is a correctly sized out structure. The call always succeeds.
    let _ = unsafe { RtlGetVersion(&mut version) };
    version
}

/// Empty if Windows does not know its own name, which the caller handles anyway,
/// since a name may also contain no usable characters.
pub fn computer_name() -> String {
    let mut buffer = [0_u16; 256];
    let mut length = buffer.len() as u32;
    // SAFETY: the buffer is writable and `length` states its size.
    let result = unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            Some(PWSTR(buffer.as_mut_ptr())),
            &mut length,
        )
    };
    match result {
        Ok(()) => String::from_utf16_lossy(&buffer[..length as usize]),
        Err(_) => String::new(),
    }
}

/// `%LOCALAPPDATA%\CatGuard`, asked of Windows rather than of the environment.
pub fn data_directory() -> io::Result<PathBuf> {
    // SAFETY: on success Windows returns a string that the caller must free.
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None)?;
        let folder = PathBuf::from(OsString::from_wide(path.as_wide()));
        CoTaskMemFree(Some(path.0.cast_const().cast()));
        Ok(folder.join("CatGuard"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_this_computer() {
        assert!(windows_build() >= 10_240);
        assert!(windows_description().starts_with("Windows 1"));
        assert!(!computer_name().is_empty());
        assert!(data_directory().unwrap().ends_with("CatGuard"));
    }
}
