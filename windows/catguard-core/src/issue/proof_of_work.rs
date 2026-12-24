//! Finds a nonce whose `SHA-256(token ":" nonce)` starts with enough zero bits.

use super::client::{FailureReason, IssueIntakeFailure, SubmitError};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

pub const MAX_DIFFICULTY: u32 = 24;
const CHECK_INTERVAL: u64 = 1_024;

pub fn solve(
    token: &str,
    difficulty: u32,
    deadline: SystemTime,
    now: &dyn Fn() -> SystemTime,
    cancelled: &AtomicBool,
) -> Result<String, SubmitError> {
    if difficulty > MAX_DIFFICULTY {
        return Err(IssueIntakeFailure::new(FailureReason::UnexpectedResponse).into());
    }
    let prefix = Sha256::new_with_prefix(format!("{token}:"));
    let mut candidate = 0_u64;
    loop {
        if candidate.is_multiple_of(CHECK_INTERVAL) {
            if cancelled.load(Ordering::Relaxed) {
                return Err(SubmitError::Cancelled);
            }
            if now() >= deadline {
                return Err(IssueIntakeFailure::new(FailureReason::ExpiredChallenge).into());
            }
        }
        let nonce = candidate.to_string();
        let digest = prefix.clone().chain_update(&nonce).finalize();
        if leading_zero_bits(&digest) >= difficulty {
            return Ok(nonce);
        }
        candidate += 1;
    }
}

fn leading_zero_bits(bytes: &[u8]) -> u32 {
    let zero_bytes = bytes.iter().take_while(|byte| **byte == 0).count();
    let next = bytes.get(zero_bytes).map_or(0, |byte| byte.leading_zeros());
    zero_bytes as u32 * 8 + next
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn solve_now(difficulty: u32, cancelled: bool, lifetime: i32) -> Result<String, SubmitError> {
        let now = SystemTime::now();
        let deadline = if lifetime < 0 {
            now - Duration::from_secs(1)
        } else {
            now + Duration::from_secs(60)
        };
        solve(
            "token",
            difficulty,
            deadline,
            &|| now,
            &AtomicBool::new(cancelled),
        )
    }

    #[test]
    fn counts_leading_zero_bits() {
        assert_eq!(leading_zero_bits(&[0xFF]), 0);
        assert_eq!(leading_zero_bits(&[0x00, 0x1F]), 11);
        assert_eq!(leading_zero_bits(&[0x00, 0x00]), 16);
    }

    #[test]
    fn finds_the_first_nonce_that_meets_the_difficulty() {
        assert_eq!(solve_now(0, false, 1).unwrap(), "0");
        let nonce = solve_now(12, false, 1).unwrap();
        let bits = |n: &str| leading_zero_bits(&Sha256::digest(format!("token:{n}")));
        assert!(bits(&nonce) >= 12);
        let first: u64 = nonce.parse().unwrap();
        assert!((0..first).all(|n| bits(&n.to_string()) < 12));
    }

    #[test]
    fn stops_for_cancellation_deadline_and_absurd_difficulty() {
        assert!(matches!(
            solve_now(24, true, 1),
            Err(SubmitError::Cancelled)
        ));
        let reason = |result| match result {
            Err(SubmitError::Failed(failure)) => failure.reason,
            other => panic!("expected a failure, got {other:?}"),
        };
        assert_eq!(
            reason(solve_now(24, false, -1)),
            FailureReason::ExpiredChallenge
        );
        assert_eq!(
            reason(solve_now(25, false, 1)),
            FailureReason::UnexpectedResponse
        );
    }
}
