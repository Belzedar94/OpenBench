//! Wall-clock helpers: the inputs' `now` (milliseconds since the epoch) and
//! Python's `datetime.isoformat()` of an aware UTC datetime.

use std::time::{SystemTime, UNIX_EPOCH};

/// Milliseconds since the epoch, the queue's clock.
pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `(year, month, day, hour, minute, second)` of a Unix time (UTC), Howard
/// Hinnant's `civil_from_days`.
pub fn civil(secs: i64) -> (i64, i64, i64, i64, i64, i64) {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day, rem / 3600, (rem / 60) % 60, rem % 60)
}

/// `datetime.isoformat()` of an aware UTC datetime given in milliseconds:
/// `2026-11-28T07:52:40.797000+00:00` (no fraction when it is zero).
pub fn iso_ms(ms: i64) -> String {
    let (y, mo, d, h, mi, s) = civil(ms.div_euclid(1000));
    let frac = ms.rem_euclid(1000);
    if frac == 0 {
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00")
    } else {
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{:06}+00:00", frac * 1000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_like_python() {
        assert_eq!(iso_ms(0), "1970-01-01T00:00:00+00:00");
        // datetime(2026, 11, 28, 7, 52, 40, 797000, tzinfo=timezone.utc).isoformat()
        assert_eq!(iso_ms(1_795_852_360_797), "2026-11-28T07:52:40.797000+00:00");
    }
}
