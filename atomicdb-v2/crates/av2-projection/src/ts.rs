//! Timestamps written as text.

/// Postgres `timestamptz` text (ISO DateStyle) -> Unix milliseconds:
/// `2026-11-28 09:00:00[.ffffff][+HH[:MM[:SS]]]` (also `T` and `Z`).  A
/// bare number is taken as Unix milliseconds already.
pub fn parse_ts(s: &str) -> Option<i64> {
    let s = s.trim();
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse().ok();
    }
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> { std::str::from_utf8(&b[r]).ok()?.parse().ok() };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if b[4] != b'-' || b[7] != b'-' || !(b[10] == b' ' || b[10] == b'T') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut i = 19;
    let mut micros = 0i64;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let frac = std::str::from_utf8(&b[start..i]).ok()?;
        let mut f = frac.chars().take(6).collect::<String>();
        while f.len() < 6 {
            f.push('0');
        }
        micros = f.parse().ok()?;
    }
    let mut offset_s = 0i64;
    if i < b.len() {
        match b[i] {
            b'Z' => {}
            b'+' | b'-' => {
                let sign = if b[i] == b'-' { -1 } else { 1 };
                let rest = std::str::from_utf8(&b[i + 1..]).ok()?;
                let parts: Vec<&str> = rest.split(':').collect();
                let hh: i64 = parts.first()?.parse().ok()?;
                let mm: i64 = parts.get(1).map(|x| x.parse().ok()).unwrap_or(Some(0))?;
                let ss: i64 = parts.get(2).map(|x| x.parse().ok()).unwrap_or(Some(0))?;
                offset_s = sign * (hh * 3600 + mm * 60 + ss);
            }
            _ => return None,
        }
    }
    let days = days_from_civil(y, mo, d);
    let secs = days * 86_400 + h * 3600 + mi * 60 + se - offset_s;
    Some(secs * 1000 + micros / 1000)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::parse_ts;

    #[test]
    fn timestamps() {
        assert_eq!(parse_ts("1970-01-01 00:00:00+00"), Some(0));
        assert_eq!(parse_ts("1970-01-01 00:00:01.5+00"), Some(1500));
        assert_eq!(parse_ts("2026-11-28 09:00:00.123456+00"), Some(1_795_856_400_123));
        assert_eq!(parse_ts("2026-11-28 10:00:00.123456+01"), Some(1_795_856_400_123));
        assert_eq!(parse_ts("2026-11-28T09:00:00Z"), Some(1_795_856_400_000));
        assert_eq!(parse_ts("2026-11-28 03:30:00-05:30"), Some(1_795_856_400_000));
        assert_eq!(parse_ts("1795856400123"), Some(1_795_856_400_123));
        assert_eq!(parse_ts("garbage"), None);
    }
}
