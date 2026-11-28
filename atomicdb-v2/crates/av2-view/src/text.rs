//! The words and number formats v1's pages print, byte for byte: what the
//! explorer's rows say about a number (`_claim_note`, `_own_search`,
//! `_FLOOR_NOTE`), the header's sentences (`_moves_summary`,
//! `_node_story`) and the number formats (`_human`, `_budget_label`,
//! `_signed_pawns`, `proof.format_number`).

/// `views._human`: `3322 -> "3,322"`, `108600000 -> "108.6M"`,
/// `2400000000 -> "2.40B"`, `1.2e12 -> "1.20T"`.
pub fn human(n: u64) -> String {
    if n >= 1_000_000_000_000 {
        format!("{:.2}T", n as f64 / 1e12)
    } else if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else {
        thousands(n)
    }
}

/// Python's `f'{n:,}'` for a non-negative integer.
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// `depth.short_nodes`: `128_000_000 -> "128M"`, `2e9 -> "2B"`, else `f'{n:,}'`.
pub fn short_nodes(n: u64) -> String {
    for (size, suffix) in [(1_000_000_000u64, 'B'), (1_000_000, 'M')] {
        if n >= size && n.is_multiple_of(size) {
            return format!("{}{suffix}", n / size);
        }
    }
    thousands(n)
}

/// `views._budget_label`: a budget as the depth slider names it.
pub fn budget_label(n: u64) -> String {
    let label = short_nodes(n);
    if label.ends_with('M') || label.ends_with('B') { label } else { human(n) }
}

/// `views._signed_pawns`: `+0.29`, `−1.50` (U+2212), `0.00`; empty for `None`.
pub fn signed_pawns(cp: Option<i32>) -> String {
    let Some(cp) = cp else { return String::new() };
    let sign = if cp > 0 {
        "+"
    } else if cp < 0 {
        "\u{2212}"
    } else {
        ""
    };
    format!("{sign}{:.2}", (cp.unsigned_abs() as f64) / 100.0)
}

/// `proof.format_number`: `-` absent, `∞` saturated, thousands with `,`.
pub fn format_proof_number(v: Option<u64>) -> String {
    av2_proof::numbers::format_number(v)
}

/// Python's `f'{v:+d}'`.
pub fn signed(v: i32) -> String {
    format!("{v:+}")
}

/// `views._own_search(point, nodes)`: what the engine said looking at the
/// position itself, for the tooltip of a backed row.
pub fn own_search(point: Option<i32>, nodes: u64) -> String {
    let Some(point) = point else { return "no direct search yet".into() };
    if nodes == 0 {
        return format!("{} from an engine line (passes seed their top moves over time), no direct search yet", signed(point));
    }
    format!("own search: {} @ {} nodes", signed(point), human(nodes))
}

/// `views._claim_note(line_no, line_score, score, borrowed)`.
pub fn claim_note(line_no: Option<usize>, line_score: Option<i32>, score: Option<i32>, borrowed: bool) -> String {
    let line_no = line_no.filter(|&n| n > 0);
    if borrowed {
        if let (Some(n), Some(ls)) = (line_no, line_score) {
            return format!(
                "engine line {n} of this node's current analysis has this move at {ls}; the number shown is from \
                 another position's search; no direct search yet"
            );
        }
        return "no engine line of this node's analysis gives this move this number; it is from another \
                position's search; no direct search yet"
            .into();
    }
    if let (Some(n), Some(ls), Some(s)) = (line_no, line_score, score)
        && ls != s
    {
        return format!(
            "engine line {n} of this node's current analysis has this move at {ls}; the number shown is the latest \
             value stored for the resulting position, seeded from another line or move order; no direct search of \
             it yet"
        );
    }
    if let Some(n) = line_no {
        return format!("from engine line {n} of this node's current analysis; no direct search of the resulting position yet");
    }
    "seeded by an earlier pass (passes seed their top moves over time); no direct search yet".into()
}

/// `views._FLOOR_NOTE`.
pub const FLOOR_NOTE: &str = "nothing has searched this move and only some of the replies to it are known, so this \
    number is what the side replying gets at least, not what the move is worth. The search of this position rated \
    every move outside its lines no better than the last of them, so it does not use this number until the move \
    itself is searched";

/// `views.PENDING_MARKS`: `(label, tooltip)` of each state.
pub fn pending_mark(state: crate::source::Pending) -> (&'static str, &'static str) {
    use crate::source::Pending;
    match state {
        Pending::Writing => ("writing", "a search of this move has finished and its result is waiting to be written into the tree"),
        Pending::Running => ("running", "a worker is searching this move right now"),
        Pending::Queued => ("queued", "analysis of this move is requested and waiting for a worker"),
    }
}

/// `_with_pending_marks`' `claim_mark`: `(label, tooltip)` of an open claim.
pub fn claim_mark(kind: crate::source::ClaimKind) -> (&'static str, &'static str) {
    use crate::source::ClaimKind;
    match kind {
        ClaimKind::Mate => (
            "unconfirmed mate",
            "a worker reported a forced mate from this position that the server could not prove, from an account \
             whose unproven lines are not used. The position stays open until it is closed another way or the line \
             is refuted",
        ),
        ClaimKind::Tb => (
            "unconfirmed win",
            "a worker reported a line from this position that ends in a tablebase win the server could not prove, \
             from an account whose unproven lines are not used. The position stays open until it is closed another \
             way or the line is refuted",
        ),
    }
}

/// `views._node_story(pos)`: what this position has behind it, or `""`.
pub fn node_story(nodes_invested: u64, visits: u64) -> String {
    if nodes_invested == 0 {
        return String::new();
    }
    if visits == 0 {
        return format!("This position: analysed ({} nodes)", human(nodes_invested));
    }
    format!("This position: analysed ({} nodes across {visits} pass{})", human(nodes_invested), if visits == 1 { "" } else { "es" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_formats_match_v1() {
        assert_eq!(human(3322), "3,322");
        assert_eq!(human(108_600_000), "108.6M");
        assert_eq!(human(2_400_000_000), "2.40B");
        assert_eq!(human(1_234_000_000_000), "1.23T");
        assert_eq!(human(0), "0");
        assert_eq!(short_nodes(128_000_000), "128M");
        assert_eq!(short_nodes(2_000_000_000), "2B");
        assert_eq!(short_nodes(1_500_000), "1,500,000");
        assert_eq!(budget_label(512_000_000), "512M");
        assert_eq!(budget_label(1_500_000), "1.5M");
        assert_eq!(budget_label(999), "999");
        assert_eq!(signed_pawns(Some(29)), "+0.29");
        assert_eq!(signed_pawns(Some(-150)), "\u{2212}1.50");
        assert_eq!(signed_pawns(Some(0)), "0.00");
        assert_eq!(signed_pawns(None), "");
        assert_eq!(format_proof_number(Some(1234567)), "1,234,567");
        assert_eq!(format_proof_number(None), "-");
    }

    #[test]
    fn own_search_words() {
        assert_eq!(own_search(None, 5), "no direct search yet");
        assert_eq!(own_search(Some(12), 0), "+12 from an engine line (passes seed their top moves over time), no direct search yet");
        assert_eq!(own_search(Some(-388), 128_000_000), "own search: -388 @ 128.0M nodes");
    }

    #[test]
    fn claim_note_words() {
        assert!(claim_note(Some(2), Some(589), Some(809), false).starts_with("engine line 2 of"));
        assert!(claim_note(Some(2), Some(589), Some(589), false).starts_with("from engine line 2"));
        assert!(claim_note(None, None, Some(3), false).starts_with("seeded by an earlier pass"));
        assert!(claim_note(None, None, Some(3), true).starts_with("no engine line"));
        assert!(
            claim_note(Some(1), Some(5), Some(3), true)
                .starts_with("engine line 1 of this node's current analysis has this move at 5; the number shown is from")
        );
    }

    #[test]
    fn node_story_words() {
        assert_eq!(node_story(0, 3), "");
        assert_eq!(node_story(136_000_000, 0), "This position: analysed (136.0M nodes)");
        assert_eq!(node_story(136_000_000, 1), "This position: analysed (136.0M nodes across 1 pass)");
        assert_eq!(node_story(2_000_000, 4), "This position: analysed (2.0M nodes across 4 passes)");
    }
}
