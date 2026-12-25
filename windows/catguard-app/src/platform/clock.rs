//! Local time from the Windows time zone database.

use catguard_core::session::{LocalClock, LocalDateTime};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::System::Time::{
    FileTimeToSystemTime, GetTimeZoneInformation, SystemTimeToTzSpecificLocalTimeEx,
    TIME_ZONE_INFORMATION,
};

pub struct WindowsClock;

/// 1601-01-01 to 1970-01-01 in 100 ns ticks.
const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
const TIME_ZONE_ID_DAYLIGHT: u32 = 2;

impl LocalClock for WindowsClock {
    fn zone_name(&self) -> String {
        let mut zone = TIME_ZONE_INFORMATION::default();
        // SAFETY: `zone` is a valid out pointer.
        let kind = unsafe { GetTimeZoneInformation(&mut zone) };
        let name = if kind == TIME_ZONE_ID_DAYLIGHT {
            zone.DaylightName
        } else {
            zone.StandardName
        };
        let length = name.iter().position(|c| *c == 0).unwrap_or(name.len());
        String::from_utf16_lossy(&name[..length])
    }

    fn local(&self, at: SystemTime) -> LocalDateTime {
        let since_epoch = at.duration_since(UNIX_EPOCH).unwrap_or_default();
        let ticks = since_epoch.as_nanos() as u64 / 100 + UNIX_EPOCH_TICKS;
        let file_time = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        let mut utc = SYSTEMTIME::default();
        let mut local = SYSTEMTIME::default();
        // SAFETY: all pointers refer to live locals.
        unsafe {
            FileTimeToSystemTime(&file_time, &mut utc)
                .and_then(|()| SystemTimeToTzSpecificLocalTimeEx(None, &utc, &mut local))
        }
        .expect("Windows can represent every time after 1970");
        LocalDateTime {
            year: local.wYear,
            month: local.wMonth as u8,
            day: local.wDay as u8,
            hour: local.wHour as u8,
            minute: local.wMinute as u8,
            second: local.wSecond as u8,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catguard_core::time_format::parse_rfc3339;
    use std::time::Duration;

    #[test]
    fn local_time_is_utc_shifted_by_a_whole_quarter_hour() {
        const UTC: u64 = 1_766_584_996;
        let local = WindowsClock.local(UNIX_EPOCH + Duration::from_secs(UTC));
        let read_as_utc = parse_rfc3339(&format!("{local}Z").replace(' ', "T")).unwrap();
        let shifted = read_as_utc.duration_since(UNIX_EPOCH).unwrap().as_secs();
        let shift = shifted.cast_signed() - UTC.cast_signed();
        assert_eq!(shift % 900, 0);
        assert!((-12 * 3_600..=14 * 3_600).contains(&shift), "{shift}");
        assert!(!WindowsClock.zone_name().is_empty());
    }
}
