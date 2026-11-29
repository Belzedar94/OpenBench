//! Calendar formatting of UTC timestamps (seconds since the epoch), the few
//! shapes v1 templates print with Django's `date` filter.

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// `(year, month 1-12, day, hour, minute, second)` of `secs` (UTC).
pub fn civil(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day, (rem / 3600) as u32, ((rem / 60) % 60) as u32, (rem % 60) as u32)
}

/// Django `date:"Y-m-d H:i"`.
pub fn ymd_hm(secs: i64) -> String {
    let (y, m, d, hh, mm, _) = civil(secs);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
}

/// Django `date:"Y-m-d"`.
pub fn ymd(secs: i64) -> String {
    let (y, m, d, ..) = civil(secs);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Django `date:"j M"` / `"j M Y"` / `"j M H:i"` / `"j M Y H:i"`.
pub fn jm(secs: i64, year: bool, time: bool) -> String {
    let (y, m, d, hh, mm, _) = civil(secs);
    let mut s = format!("{d} {}", MONTHS[(m - 1) as usize]);
    if year {
        s.push_str(&format!(" {y}"));
    }
    if time {
        s.push_str(&format!(" {hh:02}:{mm:02}"));
    }
    s
}

/// Django `date:"M d, Y"` (`Jul 23, 2026`).
pub fn md_y(secs: i64) -> String {
    let (y, m, d, ..) = civil(secs);
    format!("{} {d:02}, {y}", MONTHS[(m - 1) as usize])
}

/// Django `date:"M d H:i"` (`Nov 28 14:03`).
pub fn md_hm(secs: i64) -> String {
    let (_, m, d, hh, mm, _) = civil(secs);
    format!("{} {d:02} {hh:02}:{mm:02}", MONTHS[(m - 1) as usize])
}

/// Python `strftime('%b %d')` (`Nov 05`).
pub fn bd(secs: i64) -> String {
    let (_, m, d, ..) = civil(secs);
    format!("{} {d:02}", MONTHS[(m - 1) as usize])
}

/// Python `datetime.isoformat(timespec='minutes')` of a UTC time
/// (`2026-11-28T13:45+00:00`).
pub fn iso_minutes(secs: i64) -> String {
    let (y, m, d, hh, mm, _) = civil(secs);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}+00:00")
}

/// Django `timesince(then, now, depth=1)`: the largest non-zero unit, the
/// number and the unit joined by a no-break space (`3\u{a0}minutes`);
/// `0\u{a0}minutes` when less than a minute passed or `then` is ahead.
pub fn timesince(then: i64, now: i64) -> String {
    timesince_depth(then, now, 1)
}

/// Django `timesince(then, now, depth)`: up to `depth` adjacent units from
/// the largest non-zero one, stopping at a zero, joined by `", "` (the
/// template filter's default is 2: `4\u{a0}hours, 14\u{a0}minutes`).
pub fn timesince_depth(then: i64, now: i64, depth: usize) -> String {
    if now <= then {
        return "0\u{a0}minutes".into();
    }
    let (ty, tm, td, thh, tmm, tss) = civil(then);
    let (ny, nm, nd, nhh, nmm, nss) = civil(now);
    let mut months = (ny - ty) * 12 + (i64::from(nm) - i64::from(tm));
    if td > nd || (td == nd && (thh, tmm, tss) > (nhh, nmm, nss)) {
        months -= 1;
    }
    let (years, months) = (months.div_euclid(12), months.rem_euclid(12));
    // The pivot: `then` plus whole years and months (day clamped to the month).
    let total = ty * 12 + i64::from(tm) - 1 + years * 12 + months;
    let (py, pm) = (total.div_euclid(12), total.rem_euclid(12) as u32 + 1);
    let dim = days_in_month(py, pm);
    let pivot = days_from_civil(py, pm, td.min(dim)) * 86_400 + i64::from(thh) * 3600 + i64::from(tmm) * 60 + i64::from(tss);
    let mut rest = now - pivot;
    let mut parts = vec![years, months];
    for chunk in [604_800, 86_400, 3_600, 60] {
        parts.push(rest / chunk);
        rest %= chunk;
    }
    const NAMES: [(&str, &str); 6] =
        [("year", "years"), ("month", "months"), ("week", "weeks"), ("day", "days"), ("hour", "hours"), ("minute", "minutes")];
    match parts.iter().position(|&v| v != 0) {
        Some(first) => parts[first..]
            .iter()
            .zip(&NAMES[first..])
            .take(depth.max(1))
            .take_while(|(v, _)| **v != 0)
            .map(|(&v, name)| format!("{v}\u{a0}{}", if v == 1 { name.0 } else { name.1 }))
            .collect::<Vec<_>>()
            .join(", "),
        None => "0\u{a0}minutes".into(),
    }
}

/// v1 `contributors._ago`: `3\u{a0}minutes ago`, or `just now`.
pub fn ago(then: i64, now: i64) -> String {
    let t = timesince(then, now);
    if t.starts_with("0\u{a0}") { "just now".into() } else { format!("{t} ago") }
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since the epoch of a civil date (Howard Hinnant's days_from_civil).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timesince_like_django() {
        let t = 1_795_848_240; // 2026-11-28 06:44 UTC
        assert_eq!(ago(t, t + 30), "just now");
        assert_eq!(ago(t, t + 60), "1\u{a0}minute ago");
        assert_eq!(ago(t, t + 3 * 3600 + 59), "3\u{a0}hours ago");
        assert_eq!(ago(t, t + 8 * 86_400), "1\u{a0}week ago");
        assert_eq!(ago(t - 40 * 86_400, t), "1\u{a0}month ago");
        assert_eq!(ago(t - 400 * 86_400, t), "1\u{a0}year ago");
        assert_eq!(ago(t + 5, t), "just now");
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2026, 11, 28) * 86_400 + 6 * 3600 + 44 * 60, t);
        assert_eq!(iso_minutes(t), "2026-11-28T06:44+00:00");
        assert_eq!(md_y(t), "Nov 28, 2026");
        assert_eq!(bd(t - 23 * 86_400), "Nov 05");
        // The template filter's depth 2: adjacent units, a zero stops it.
        assert_eq!(timesince_depth(t, t + 4 * 3600 + 14 * 60 + 5, 2), "4\u{a0}hours, 14\u{a0}minutes");
        assert_eq!(timesince_depth(t, t + 86_400 + 30, 2), "1\u{a0}day");
        assert_eq!(timesince_depth(t, t + 30, 2), "0\u{a0}minutes");
    }

    #[test]
    fn dates() {
        // 2026-11-28 06:44 UTC
        let t = 1_795_848_240;
        assert_eq!(ymd_hm(t), "2026-11-28 06:44");
        assert_eq!(ymd(t), "2026-11-28");
        assert_eq!(jm(t, false, true), "28 Nov 06:44");
        assert_eq!(jm(t, true, false), "28 Nov 2026");
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0));
    }
}
