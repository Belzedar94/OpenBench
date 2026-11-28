//! The logical clock of a landing.  v1 reads `timezone.now()` inside the
//! transaction (the pass history's `at`, task completion times); v2 carries
//! the time in the input (plan 2.2: no wall clock inside the writer), in
//! microseconds since the Unix epoch, UTC.

/// Microseconds since the Unix epoch, UTC.
pub type Micros = i64;

/// Days since 1970-01-01 to (year, month, day) (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Python's `datetime.isoformat()` of an aware UTC datetime:
/// `2026-11-28T07:43:49.190726+00:00`, without the fraction when the
/// microseconds are 0 (as Python prints it).
pub fn isoformat(us: Micros) -> String {
    let secs = us.div_euclid(1_000_000);
    let frac = us.rem_euclid(1_000_000);
    let (days, sod) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    let (hh, mm, ss) = (sod / 3600, sod % 3600 / 60, sod % 60);
    if frac == 0 {
        format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}+00:00")
    } else {
        format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{frac:06}+00:00")
    }
}

/// The inverse of [`isoformat`] for what Python prints (and what Postgres
/// gives back for a `timestamptz` in UTC): `YYYY-MM-DDTHH:MM:SS[.ffffff]` with
/// `+00:00`, `Z` or no offset.  `None` for anything else.
pub fn parse_isoformat(s: &str) -> Option<Micros> {
    let s = s.trim();
    let s = s.strip_suffix("+00:00").or_else(|| s.strip_suffix('Z')).unwrap_or(s);
    let (date, time) = s.split_once(['T', ' '])?;
    let mut dp = date.split('-');
    let (y, m, d) = (dp.next()?.parse::<i64>().ok()?, dp.next()?.parse::<u32>().ok()?, dp.next()?.parse::<u32>().ok()?);
    let (hms, frac) = match time.split_once('.') {
        Some((a, b)) => (a, b),
        None => (time, ""),
    };
    let mut tp = hms.split(':');
    let (hh, mm, ss) = (tp.next()?.parse::<i64>().ok()?, tp.next()?.parse::<i64>().ok()?, tp.next()?.parse::<i64>().ok()?);
    let mut f = 0i64;
    if !frac.is_empty() {
        let digits: String = frac.chars().take(6).collect();
        f = digits.parse::<i64>().ok()? * 10i64.pow(6 - digits.len() as u32);
    }
    Some(((days_from_civil(y, m, d) * 86_400 + hh * 3600 + mm * 60 + ss) * 1_000_000) + f)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_isoformat() {
        for s in [
            "2026-11-28T07:43:49.190726+00:00",
            "1970-01-01T00:00:00+00:00",
            "2000-02-29T23:59:59.000001+00:00",
            "2026-11-28T07:43:49+00:00",
        ] {
            assert_eq!(isoformat(parse_isoformat(s).unwrap()), s);
        }
        assert_eq!(isoformat(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(parse_isoformat("2026-11-28T07:43:49.19Z"), parse_isoformat("2026-11-28T07:43:49.190000+00:00"));
    }
}
