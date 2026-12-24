//! Physical letter positions, independent of the active keyboard layout.

/// Maps a Windows Set 1 make code to the letter printed at that position on an
/// ANSI QWERTY keyboard. Extended (`E0`) keys share scan codes with letters but
/// are different physical keys, so they never map.
pub fn letter_for_scan_code(scan_code: u32, extended: bool) -> Option<u8> {
    const TOP_ROW: &[u8] = b"qwertyuiop";
    const HOME_ROW: &[u8] = b"asdfghjkl";
    const BOTTOM_ROW: &[u8] = b"zxcvbnm";

    if extended {
        return None;
    }
    let (row, first) = match scan_code {
        0x10..=0x19 => (TOP_ROW, 0x10),
        0x1E..=0x26 => (HOME_ROW, 0x1E),
        0x2C..=0x32 => (BOTTOM_ROW, 0x2C),
        _ => return None,
    };
    Some(row[(scan_code - first) as usize])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_every_letter_exactly_once() {
        let mut letters: Vec<u8> = (0..=0xFF)
            .filter_map(|code| letter_for_scan_code(code, false))
            .collect();
        letters.sort_unstable();
        assert_eq!(letters, (b'a'..=b'z').collect::<Vec<_>>());
    }

    #[test]
    fn maps_known_positions() {
        for (code, letter) in [
            (0x10, b'q'),
            (0x19, b'p'),
            (0x1E, b'a'),
            (0x26, b'l'),
            (0x2C, b'z'),
            (0x32, b'm'),
            (0x2E, b'c'),
            (0x14, b't'),
            (0x22, b'g'),
        ] {
            assert_eq!(letter_for_scan_code(code, false), Some(letter));
        }
    }

    #[test]
    fn ignores_neighbours_and_extended_keys() {
        for code in [0x00, 0x0F, 0x1A, 0x1D, 0x27, 0x2B, 0x33, 0x39, 0x21D] {
            assert_eq!(letter_for_scan_code(code, false), None, "{code:#x}");
        }
        // E0 32 is Browser Home and E0 10 is Previous Track, not M and Q.
        assert_eq!(letter_for_scan_code(0x32, true), None);
        assert_eq!(letter_for_scan_code(0x10, true), None);
    }
}
