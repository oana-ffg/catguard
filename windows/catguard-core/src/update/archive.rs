//! Extraction of the one file an update may contain.

use super::appcast::UpdateError;
use std::io::{Cursor, Read};
use zip::ZipArchive;

pub const EXECUTABLE_NAME: &str = "CatGuard.exe";
const MAX_EXECUTABLE_BYTES: u64 = 64 * 1024 * 1024;

/// Archive bytes whose publisher signature has been checked.
#[derive(Debug)]
pub struct VerifiedArchive(Vec<u8>);

impl VerifiedArchive {
    pub(super) fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Returns the contents of `CatGuard.exe`. Entry names are only compared and
    /// never used as paths, so nothing in the archive can choose where it lands.
    pub fn executable(&self) -> Result<Vec<u8>, UpdateError> {
        let refuse = |reason: String| UpdateError::UnsafeArchive(reason);
        let malformed = |error: zip::result::ZipError| refuse(error.to_string());
        let mut archive = ZipArchive::new(Cursor::new(self.0.as_slice())).map_err(malformed)?;
        if archive.len() != 1 {
            return Err(refuse(format!(
                "expected one file, found {}",
                archive.len()
            )));
        }
        let entry = archive.by_index(0).map_err(malformed)?;
        let name = entry.name().map_err(malformed)?;
        if name != EXECUTABLE_NAME || !entry.is_file() {
            return Err(refuse(format!("unexpected entry {name:?}")));
        }

        let mut executable = Vec::new();
        entry
            .take(MAX_EXECUTABLE_BYTES + 1)
            .read_to_end(&mut executable)
            .map_err(|error| refuse(error.to_string()))?;
        if executable.len() as u64 > MAX_EXECUTABLE_BYTES {
            return Err(refuse(format!("{EXECUTABLE_NAME} is too large")));
        }
        if !executable.starts_with(b"MZ") {
            return Err(refuse(format!("{EXECUTABLE_NAME} is not a program")));
        }
        Ok(executable)
    }
}

#[cfg(test)]
pub(super) mod testing {
    use std::io::{Cursor, Write};
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    pub fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, contents) in entries {
            writer
                .start_file(*name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(contents).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::zip;
    use super::*;

    fn executable(entries: &[(&str, &[u8])]) -> Result<Vec<u8>, UpdateError> {
        VerifiedArchive::new(zip(entries)).executable()
    }

    #[test]
    fn extracts_the_single_expected_file() {
        let program = [b"MZ".as_slice(), &[7; 10_000]].concat();
        assert_eq!(executable(&[("CatGuard.exe", &program)]).unwrap(), program);
    }

    #[test]
    fn refuses_traversal_extra_and_unexpected_entries() {
        let program = b"MZ program".as_slice();
        for entries in [
            vec![],
            vec![("../CatGuard.exe", program)],
            vec![("..\\CatGuard.exe", program)],
            vec![("C:\\CatGuard.exe", program)],
            vec![("/CatGuard.exe", program)],
            vec![("bin/CatGuard.exe", program)],
            vec![("catguard.exe", program)],
            vec![("CatGuard.app/Contents/MacOS/CatGuard", program)],
            vec![("CatGuard.exe", program), ("extra.dll", program)],
            vec![("CatGuard.exe", program), ("../evil.exe", program)],
        ] {
            assert!(
                matches!(executable(&entries), Err(UpdateError::UnsafeArchive(_))),
                "{entries:?}"
            );
        }
    }

    #[test]
    fn refuses_files_that_are_not_programs_or_archives() {
        assert!(executable(&[("CatGuard.exe", b"#!/bin/sh")]).is_err());
        assert!(VerifiedArchive::new(b"junk".to_vec()).executable().is_err());
    }
}
