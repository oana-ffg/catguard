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
    use catguard_core::time_format::civil_from_unix;
    use std::time::Duration;

    #[test]
    fn local_time_is_utc_shifted_by_a_whole_quarter_hour() {
        let at = UNIX_EPOCH + Duration::from_secs(1_766_584_996);
        let local = WindowsClock.local(at);
        // Every zone from UTC-12 to UTC+14.
        let mut zones = (-12 * 4..=14 * 4).map(|quarters| 1_766_584_996 + quarters * 900);
        assert!(zones.any(|unix| civil_from_unix(unix) == local));
        assert!(!WindowsClock.zone_name().is_empty());
    }
}
