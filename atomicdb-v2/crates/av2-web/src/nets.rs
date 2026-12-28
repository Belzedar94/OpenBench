//! Which net a stored search ran with (math_god, 28-Dec-2026): the raw
//! engine output names it, because two nets give the same position
//! different numbers.

use av2_model::nets::{NEWEST, net_of};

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

/// The line that names a net above its raw output; `divided`: 120 when its
/// evals count divided by 1.2.
pub fn heading(net: Option<&str>, divided: Option<i32>) -> Option<String> {
    let age = if net == Some(NEWEST) { "new" } else { "old" };
    let named = net.map(|n| format!(" (Atomic-Stockfish + {n})")).unwrap_or_default();
    let counts = divided.map(|p| format!(", its evals count divided by {}", f64::from(p) / 100.0)).unwrap_or_default();
    (net.is_some() || divided.is_some()).then(|| format!("# {age} net{named}{counts}"))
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
    const FT5: &str = "atomic-ft5-0p8B.nnue";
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
        let says = |net, divided| heading(net, divided).unwrap_or_default();
        assert_eq!(says(Some(NEWEST), None), "# new net (Atomic-Stockfish + atomic-a3e16ec61fc6.nnue)");
        assert_eq!(says(Some(FT5), None), "# old net (Atomic-Stockfish + atomic-ft5-0p8B.nnue)");
        assert_eq!(says(Some(FT5), Some(120)), "# old net (Atomic-Stockfish + atomic-ft5-0p8B.nnue), its evals count divided by 1.2");
        assert_eq!((says(None, Some(120)), heading(None, None)), ("# old net, its evals count divided by 1.2".into(), None));
        assert_eq!(nodes_of("info depth 30 score cp -1080 nodes 128000311 nps 1447607 pv a8a2"), Some(128_000_311));
        assert_eq!(nodes_of("info depth 30"), None);
    }
}
