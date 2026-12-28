//! Which net a stored search ran with (math_god, 28-Dec-2026): the raw
//! engine output names it, because two nets give the same position
//! different numbers.

/// The first 12 digits of the sha256 of every engine the workers were
/// given, and the net inside it.  A new engine gets a line here; one that is
/// missing (a person's own build) shows no name.
const ENGINES: &[(&str, &str)] = &[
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
];
const RUN3B: &str = "atomic_run3b_e202_l05.nnue";
const FT3B: &str = "atomic-ft3b-1p2B.nnue";
const FT5: &str = "atomic-ft5-0p8B.nnue";
/// The net new searches run with.
const NEWEST: &str = "atomic-a3e16ec61fc6.nnue";

/// The net of the engine with this sha256.
fn net_of(engine_sha: &str) -> Option<&'static str> {
    let head = engine_sha.get(..12)?;
    ENGINES.iter().find(|(sha, _)| *sha == head).map(|(_, net)| *net)
}

/// The net of a pass whose lines end at `nodes`, from the finished searches
/// of its position (nodes, engine).  The last line of a search can come some
/// time before its end, so without an equal count every search at least that
/// long may be the one.  Those that may be the one must agree.
pub fn net_of_pass(nodes: u64, searches: &[(u64, String)]) -> Option<&'static str> {
    let same = searches.iter().any(|(n, _)| *n == nodes);
    let mut may_be = searches.iter().filter(|(n, _)| if same { *n == nodes } else { *n > nodes }).map(|(_, sha)| net_of(sha));
    let first = may_be.next()??;
    may_be.all(|net| net == Some(first)).then_some(first)
}

/// The line that names a net above its raw output.
pub fn heading(net: &str) -> String {
    let age = if net == NEWEST { "new" } else { "old" };
    format!("# {age} net (Atomic-Stockfish + {net})")
}

/// The node count of a raw `info` line.
pub fn nodes_of(raw: &str) -> Option<u64> {
    raw.split(' ').skip_while(|w| *w != "nodes").nth(1)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(nodes: u64, sha: &str) -> (u64, String) {
        (nodes, sha.to_string())
    }
    const OLD: &str = "e273e31ff99daf0bbed4638de8bb1f2f763768e0a185f174843d3849f8d08424";
    const NEW: &str = "c59c0bebe8a2575c3d798c5af6224dbe2b0a43c0658b12f75590d1b9441b7ea8";

    #[test]
    fn the_search_with_the_same_nodes_names_the_net() {
        let both = [s(64_000_120, NEW), s(128_000_311, OLD)];
        assert_eq!(net_of_pass(128_000_311, &both), Some(FT5));
        assert_eq!(net_of_pass(64_000_120, &both), Some(NEWEST));
        // A new search does not always replace the pass on show.
        assert_eq!(net_of_pass(128_000_311, &[s(128_000_311, NEW), s(128_000_311, OLD)]), None);
        assert_eq!(net_of_pass(128_000_311, &[s(128_000_311, OLD), s(128_000_311, OLD)]), Some(FT5));
    }

    #[test]
    fn a_line_that_ends_early_needs_one_answer() {
        // 125.7M can only come from the 128M search.
        assert_eq!(net_of_pass(125_762_774, &[s(64_000_120, NEW), s(128_000_159, OLD)]), Some(FT5));
        // Two searches of that length with different nets: no name.
        assert_eq!(net_of_pass(125_762_774, &[s(128_000_020, NEW), s(128_000_159, OLD)]), None);
        // An engine nobody knows could be the one.
        assert_eq!(net_of_pass(125_762_774, &[s(128_000_020, ""), s(128_000_159, OLD)]), None);
        assert_eq!(net_of_pass(200_000_000, &[s(128_000_159, OLD)]), None);
        assert_eq!(net_of_pass(5, &[]), None);
    }

    #[test]
    fn the_heading_and_the_nodes() {
        assert_eq!(heading(NEWEST), "# new net (Atomic-Stockfish + atomic-a3e16ec61fc6.nnue)");
        assert_eq!(heading(FT5), "# old net (Atomic-Stockfish + atomic-ft5-0p8B.nnue)");
        assert_eq!(nodes_of("info depth 30 score cp -1080 nodes 128000311 nps 1447607 pv a8a2"), Some(128_000_311));
        assert_eq!(nodes_of("info depth 30"), None);
        assert!(ENGINES.iter().all(|(sha, _)| sha.len() == 12));
    }
}
