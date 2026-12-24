//! At most one CatGuard per session: two sets of hooks would fight each other.

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::{HSTRING, Result};

pub const NAME: &str = r"Local\CatGuardSingleInstance";

/// Holds the claim until it is dropped or the process ends.
pub struct SingleInstance(HANDLE);

impl SingleInstance {
    /// `None` if another process already holds the claim.
    pub fn claim(name: &str) -> Result<Option<Self>> {
        // SAFETY: the name is valid, and the last error is read immediately.
        unsafe {
            let claim = Self(CreateMutexW(None, false, &HSTRING::from(name))?);
            Ok((GetLastError() != ERROR_ALREADY_EXISTS).then_some(claim))
        }
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        // SAFETY: this value owns the handle. Closing a valid handle cannot fail.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_claim_at_a_time() {
        let name = format!(r"Local\CatGuard-Test-{}", uuid::Uuid::new_v4());
        let first = SingleInstance::claim(&name).unwrap();
        assert!(first.is_some());
        assert!(SingleInstance::claim(&name).unwrap().is_none());
        drop(first);
        assert!(SingleInstance::claim(&name).unwrap().is_some());
    }
}
