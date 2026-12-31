//! The engines the workers were given, and the net inside each.

use crate::record::NO_CP;

/// The first 12 digits of the sha256 of every engine the workers were
/// given, and the net inside it.  A new engine gets a line here; one that is
/// missing (a person's own build) shows no name.
pub const ENGINES: &[(&str, &str)] = &[
    ("d2d2037696f6", RUN3B),  // macOS, first
    ("7d79a4e31614", RUN3B),  // macOS 1020b, 1021
    ("ecbe067250d6", RUN3B),  // macOS 1028
    ("55f28f7d0c93", RUN3B),  // macOS 1102
    ("2990a6f47cb6", RUN3B),  // Linux, first
    ("00cfb21a54a9", RUN3B),  // Linux 1020b
    ("f4f2f5291b03", RUN3B),  // Linux 1021
    ("a7e868706758", RUN3B),  // Linux 1028
    ("0e830efb0546", RUN3B),  // Linux 1102
    ("88a5c04e8ac1", RUN3B),  // Windows, first
    ("4e48ed37aaac", RUN3B),  // Windows 1020b
    ("e5506f5bda0e", RUN3B),  // Windows 1021
    ("4f93e4b28880", RUN3B),  // Windows 1028
    ("131fe12b1ec7", RUN3B),  // Windows 1102
    ("e89ba21334db", FT3B),   // macOS 1111
    ("96e8d31c1377", FT3B),   // Linux 1111
    ("846508c91246", FT3B),   // Windows 1111
    ("793c0bbcb272", FT5),    // macOS 1114
    ("7666d392452b", FT5),    // macOS 1116
    ("74339e240af5", FT5),    // macOS 1122
    ("0ec90d5a8d70", FT5),    // Linux 1114
    ("5361fdb7c96c", FT5),    // Linux 1116
    ("e273e31ff99d", FT5),    // Linux 1122
    ("590b78b6ac44", FT5),    // Windows 1114
    ("78c6a7b427ce", FT5),    // Windows 1116
    ("24de3ba41232", FT5),    // Windows 1122
    ("c59c0bebe8a2", NEWEST), // Linux 1226
    ("cf9b6062580a", NEWEST), // Windows 1226
    ("6d416333249d", NEWEST), // the browser's, 1230
];
/// A build of a person, with the net of its day.
const OWN_OLD: &str = "3aeef2a3";
const RUN3B: &str = "atomic_run3b_e202_l05.nnue";
const FT3B: &str = "atomic-ft3b-1p2B.nnue";
const FT5: &str = "atomic-ft5-0p8B.nnue";
/// The net new searches run with.
pub const NEWEST: &str = "atomic-a3e16ec61fc6.nnue";

/// The first worker that asks for the engines with the net of 27-Dec-2026.
pub const NEW_NET_BUILD: i64 = 2026122701;

/// Whether a worker searches with an older net: the print of its engine says
/// so, and without one its age (it would have fetched the newer engine).
pub fn worker_is_old(engine_sha: &str, build: i64) -> bool {
    if engine_sha.is_empty() { build < NEW_NET_BUILD } else { !is_new(engine_sha) }
}

/// The last engine for macOS: there is none with the new net.
pub fn last_for_mac(engine_sha: &str) -> bool {
    engine_sha.starts_with("74339e240af5")
}

/// The net of the engine with this sha256.
pub fn net_of(engine_sha: &str) -> Option<&'static str> {
    let head = engine_sha.get(..12)?;
    ENGINES.iter().find(|(sha, _)| *sha == head).map(|(_, net)| *net)
}

/// Whether a search by this engine counts as one of the net of 27-Dec-2026 or
/// a later one (`av2_store::old_net`).  An engine that nobody knows is a later
/// build; no engine at all is a search from before they were written down.
pub fn is_new(engine_sha: &str) -> bool {
    !engine_sha.is_empty() && !engine_sha.starts_with(OWN_OLD) && net_of(engine_sha).is_none_or(|n| n == NEWEST)
}

/// The largest plain eval (`av2_rules::bands::PLAIN_MAX`); above it are the
/// tablebase and mate bands.
const PLAIN_MAX: i16 = 8_999;

/// What an old eval counts as, rounded to the nearest.  `percent` 120: an old
/// +12.00 counts as +10.00; 100: as itself.
#[inline]
pub fn counts(percent: i32, v: i16) -> i16 {
    if v == NO_CP || v.unsigned_abs() > PLAIN_MAX as u16 {
        return v;
    }
    let x = i32::from(v) * 100;
    ((x + x.signum() * percent / 2) / percent) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_evals_are_divided() {
        for (v, now) in
            [(1300, 1083), (-1300, -1083), (1200, 1000), (0, 0), (1, 1), (8_999, 7_499), (9_000, 9_000), (9_990, 9_990), (-9_990, -9_990)]
        {
            assert_eq!(counts(120, v), now, "{v}");
        }
        assert_eq!(counts(120, NO_CP), NO_CP);
        assert_eq!(counts(100, 1_234), 1_234);
        // Never another order.
        assert!((-8_999..8_999).all(|v| counts(120, v) <= counts(120, v + 1)));
    }

    #[test]
    fn which_searches_are_of_the_new_net() {
        assert!(ENGINES.iter().all(|(sha, _)| sha.len() == 12));
        assert!(is_new("c59c0bebe8a2575c3d798c5af6224dbe2b0a43c0658b12f75590d1b9441b7ea8"));
        assert!(is_new("0123456789abcdef"));
        assert!(!is_new("e273e31ff99daf0bbed4638de8bb1f2f763768e0a185f174843d3849f8d08424"));
        assert!(!is_new("3aeef2a3ffffffff") && !is_new(""));
    }

    #[test]
    fn which_workers_have_an_old_net() {
        let (old, new) = ("e273e31ff99d", "c59c0bebe8a2");
        assert!(worker_is_old(old, 2026112501) && worker_is_old(old, 2027010201) && worker_is_old("", 2026112501));
        assert!(!worker_is_old(new, 2026112501) && !worker_is_old(new, 2027010201) && !worker_is_old("", NEW_NET_BUILD));
        assert!(!worker_is_old("0123456789ab", 2026112501), "an engine that nobody knows is a later one");
        let macs: Vec<&str> = ENGINES.iter().map(|e| e.0).filter(|sha| last_for_mac(sha)).collect();
        assert_eq!(macs.len(), 1, "take it out when macOS gets the new net");
    }
}
