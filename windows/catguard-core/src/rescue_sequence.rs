//! In-memory matching of the rescue phrase. Only the count of matched letters is
//! kept; typed text is never stored.

use std::time::{Duration, Instant};

const MAXIMUM_GAP: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct RescueSequenceMatcher {
    expected: Vec<u8>,
    matched: usize,
    last_letter_at: Option<Instant>,
}

impl RescueSequenceMatcher {
    pub fn new(phrase: &crate::rescue_phrase::RescuePhrase) -> Self {
        Self {
            expected: phrase.as_str().as_bytes().to_vec(),
            matched: 0,
            last_letter_at: None,
        }
    }

    /// Feeds one lowercase ASCII letter and returns whether it completed the phrase.
    pub fn observe(&mut self, letter: u8, now: Instant) -> bool {
        if let Some(last) = self.last_letter_at
            && now.saturating_duration_since(last) > MAXIMUM_GAP
        {
            self.matched = 0;
        }
        self.last_letter_at = Some(now);

        if letter == self.expected[self.matched] {
            self.matched += 1;
        } else {
            self.matched = usize::from(letter == self.expected[0]);
        }

        if self.matched < self.expected.len() {
            return false;
        }
        self.matched = 0;
        self.last_letter_at = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rescue_phrase::RescuePhrase;

    fn matcher() -> RescueSequenceMatcher {
        RescueSequenceMatcher::new(&RescuePhrase::parse("rescue").unwrap())
    }

    fn type_letters(matcher: &mut RescueSequenceMatcher, text: &str, from: Instant) -> Vec<bool> {
        text.bytes()
            .enumerate()
            .map(|(i, b)| matcher.observe(b, from + Duration::from_millis(100 * i as u64)))
            .collect()
    }

    #[test]
    fn matches_only_on_the_final_letter() {
        let results = type_letters(&mut matcher(), "rescue", Instant::now());
        assert_eq!(results, [false, false, false, false, false, true]);
    }

    #[test]
    fn wrong_letter_restarts_and_may_begin_a_new_match() {
        assert!(
            !type_letters(&mut matcher(), "resxcue", Instant::now()).contains(&true),
            "a wrong letter must break the match"
        );
        assert_eq!(
            type_letters(&mut matcher(), "resrescue", Instant::now()).last(),
            Some(&true)
        );
    }

    #[test]
    fn a_gap_over_two_seconds_restarts() {
        let start = Instant::now();
        for (gap, expected) in [(2_000, true), (2_001, false)] {
            let mut matcher = matcher();
            type_letters(&mut matcher, "rescu", start);
            let last = start + Duration::from_millis(400);
            assert_eq!(
                matcher.observe(b'e', last + Duration::from_millis(gap)),
                expected
            );
        }
    }

    #[test]
    fn can_match_again_after_a_match() {
        let mut matcher = matcher();
        let start = Instant::now();
        assert_eq!(
            type_letters(&mut matcher, "rescue", start).last(),
            Some(&true)
        );
        let later = start + Duration::from_secs(1);
        assert_eq!(
            type_letters(&mut matcher, "rescue", later).last(),
            Some(&true)
        );
    }
}
