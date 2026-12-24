//! File operations the standard library does not offer.

use catguard_core::update::appcast::{Release, Version};
use std::io;
use std::path::Path;
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, MOVEFILE_REPLACE_EXISTING,
    MOVEFILE_WRITE_THROUGH, MoveFileExW, VS_FIXEDFILEINFO, VerQueryValueW,
};
use windows::core::{HSTRING, w};

/// Replaces `target` with `source` in one step on the same volume, and returns once
/// the change is on disk.
pub fn replace(source: &Path, target: &Path) -> io::Result<()> {
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
    // SAFETY: both strings are valid for the duration of the call.
    unsafe { MoveFileExW(&HSTRING::from(source), &HSTRING::from(target), flags) }?;
    Ok(())
}

/// The release a CatGuard executable says it is, from its version resource.
pub fn executable_release(path: &Path) -> io::Result<Release> {
    let path = HSTRING::from(path);
    // SAFETY: the buffer has the size Windows asked for, and the queried structure
    // points into it and is copied out before it is dropped.
    let info = unsafe {
        let size = GetFileVersionInfoSizeW(&path, None);
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0_u8; size as usize];
        GetFileVersionInfoW(&path, None, size, buffer.as_mut_ptr().cast())?;
        let mut value = std::ptr::null_mut();
        let mut length = 0;
        let found = VerQueryValueW(buffer.as_ptr().cast(), w!("\\"), &mut value, &mut length);
        if !found.as_bool() || (length as usize) < size_of::<VS_FIXEDFILEINFO>() {
            return Err(io::Error::other("the program has no version"));
        }
        value.cast::<VS_FIXEDFILEINFO>().read_unaligned()
    };
    let (high, low) = (info.dwFileVersionMS, info.dwFileVersionLS);
    Ok(Release {
        build: low & 0xFFFF,
        version: Version([(high >> 16) as u16, high as u16, (low >> 16) as u16]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_info;

    #[test]
    fn reads_the_version_embedded_by_the_build() {
        let this = std::env::current_exe().unwrap();
        assert_eq!(executable_release(&this).unwrap(), build_info::release());
        assert!(executable_release(Path::new("missing.exe")).is_err());
    }

    #[test]
    fn replaces_existing_files() {
        let directory = tempfile::tempdir().unwrap();
        let (new, old) = (directory.path().join("new"), directory.path().join("old"));
        std::fs::write(&new, "new").unwrap();
        std::fs::write(&old, "old").unwrap();
        replace(&new, &old).unwrap();
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "new");
        assert!(!new.exists());
        assert!(replace(&new, &old).is_err());
    }
}
