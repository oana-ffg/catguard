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

        self.matched = self.matched_after(letter);
        if self.matched < self.expected.len() {
            return false;
        }
        self.matched = 0;
        self.last_letter_at = None;
        true
    }

    /// The length of the longest beginning of the phrase that the typed letters now
    /// end with. A letter that breaks one match can continue a shorter one: typing
    /// `lololcat` completes `lolcat`.
    fn matched_after(&self, letter: u8) -> usize {
        let typed = &self.expected[..self.matched];
        (0..=self.matched)
            .rev()
            .find(|&kept| self.expected[kept] == letter && typed.ends_with(&self.expected[..kept]))
            .map_or(0, |kept| kept + 1)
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
    fn stray_letters_that_look_like_the_beginning_do_not_hide_the_phrase() {
        for (phrase, typed) in [
            ("lolcat", "lololcat"),
            ("aabc", "aaabc"),
            ("cocoa", "cococoa"),
        ] {
            let mut matcher = RescueSequenceMatcher::new(&RescuePhrase::parse(phrase).unwrap());
            let results = type_letters(&mut matcher, typed, Instant::now());
            assert_eq!(results.last(), Some(&true), "{phrase} in {typed}");
        }
    }

    #[test]
    fn matches_exactly_when_the_typed_text_first_ends_with_the_phrase() {
        const LENGTH: usize = 10;
        let start = Instant::now();
        for phrase in ["aaab", "abab", "aabaa", "abaab"] {
            for bits in 0..1_u32 << LENGTH {
                let typed: String = (0..LENGTH)
                    .map(|index| if bits >> index & 1 == 0 { 'a' } else { 'b' })
                    .collect();
                let mut matcher = RescueSequenceMatcher::new(&RescuePhrase::parse(phrase).unwrap());
                let results = type_letters(&mut matcher, &typed, start);
                assert_eq!(
                    results.iter().position(|matched| *matched),
                    (0..LENGTH).position(|last| typed[..=last].ends_with(phrase)),
                    "{phrase} in {typed}"
                );
            }
        }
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
