//! Secrets in Windows Credential Manager, encrypted for the current user.

use catguard_core::secrets::{SecretError, SecretStore};
use windows::Win32::Foundation::ERROR_NOT_FOUND;
use windows::Win32::Security::Credentials::{
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW,
    CredWriteW,
};
use windows::core::{Error, HSTRING, PWSTR};

pub struct CredentialManager;

impl SecretStore for CredentialManager {
    fn read(&self, name: &str) -> Result<Option<String>, SecretError> {
        let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `credential` is a valid out pointer.
        let result = unsafe {
            CredReadW(
                &HSTRING::from(name),
                CRED_TYPE_GENERIC,
                None,
                &mut credential,
            )
        };
        match result {
            Ok(()) => {}
            Err(error) if is_missing(&error) => return Ok(None),
            Err(error) => return Err(failure(&error)),
        }
        // SAFETY: on success Windows returns one credential that stays valid until
        // it is freed with `CredFree`, and its blob has the stated size.
        let secret = unsafe {
            let CREDENTIALW {
                CredentialBlob: blob,
                CredentialBlobSize: size,
                ..
            } = *credential;
            let bytes = if blob.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(blob, size as usize).to_vec()
            };
            CredFree(credential.cast());
            bytes
        };
        String::from_utf8(secret)
            .map(Some)
            .map_err(|_| SecretError("The stored credential is not valid text.".to_owned()))
    }

    fn write(&self, name: &str, value: &str) -> Result<(), SecretError> {
        let mut target: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let mut user: Vec<u16> = "CatGuard".encode_utf16().chain([0]).collect();
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target.as_mut_ptr()),
            UserName: PWSTR(user.as_mut_ptr()),
            CredentialBlobSize: value.len() as u32,
            CredentialBlob: value.as_ptr().cast_mut(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        // SAFETY: every pointer outlives the call, and Windows only reads them.
        unsafe { CredWriteW(&credential, 0) }.map_err(|error| failure(&error))
    }

    fn delete(&self, name: &str) -> Result<(), SecretError> {
        // SAFETY: the name is a valid string for the duration of the call.
        match unsafe { CredDeleteW(&HSTRING::from(name), CRED_TYPE_GENERIC, None) } {
            Err(error) if !is_missing(&error) => Err(failure(&error)),
            _ => Ok(()),
        }
    }
}

fn is_missing(error: &Error) -> bool {
    error.code() == ERROR_NOT_FOUND.to_hresult()
}

fn failure(error: &Error) -> SecretError {
    SecretError(format!("Windows Credential Manager: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Removes its uniquely named credential even when the test fails.
    struct Throwaway(String);

    impl Drop for Throwaway {
        fn drop(&mut self) {
            CredentialManager.delete(&self.0).unwrap();
        }
    }

    #[test]
    fn round_trips_replaces_and_deletes() {
        let name = Throwaway(format!("CatGuard-Test/{}", uuid::Uuid::new_v4()));
        let store = CredentialManager;
        assert_eq!(store.read(&name.0), Ok(None));
        for value in ["whiskers", "", "Tüdelü-🐈"] {
            store.write(&name.0, value).unwrap();
            assert_eq!(store.read(&name.0).unwrap().as_deref(), Some(value));
        }
        store.delete(&name.0).unwrap();
        assert_eq!(store.read(&name.0), Ok(None));
        store.delete(&name.0).unwrap();
        assert!(store.write(&name.0, &"x".repeat(10_000)).is_err());
    }
}
