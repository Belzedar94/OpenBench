//! Number and label formatting, byte for byte what v1 prints.
//!
//! Every function names the v1 helper it ports.  The pages never format a
//! number any other way, so a value reads the same on v1 and v2 pages.

/// `3322 -> "3,322"` (Python `f'{n:,}'`).
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The words of a running search's time left: `~12 min`, `~1h 42m`, `under a
/// minute`, `unknown` (Max, 27-Dec-2026: hours and minutes).  The public API
/// keeps its own words (`av2_queue::eta::eta_text`).
pub fn eta(secs: Option<u64>) -> String {
    match secs {
        None => "unknown".into(),
        Some(s) if s < 60 => "under a minute".into(),
        Some(s) => {
            let minutes = (s + 30) / 60;
            match (minutes / 60, minutes % 60) {
                (0, m) => format!("~{m} min"),
                (h, 0) => format!("~{h}h"),
                (h, m) => format!("~{h}h {m}m"),
            }
        }
    }
}

/// The moves of a numbered line, without the numbers.
pub fn moves(line: &str) -> Vec<&str> {
    let number = |w: &str| w.ends_with('.') && w.starts_with(|c: char| c.is_ascii_digit());
    line.split_whitespace().filter(|w| !number(w) && *w != "\u{2026}").collect()
}

/// The last `n` moves of a numbered line: `1. Nf3 f6 2. e3 d5 3. Bb5+` with
/// 2 gives `\u{2026} 2... d5 3. Bb5+`.  A line of `n` moves or fewer stays as
/// it is.
pub fn last_moves(line: &str, n: usize) -> String {
    let words: Vec<&str> = line.split_whitespace().collect();
    let number = |w: &str| w.ends_with('.') && w.starts_with(|c: char| c.is_ascii_digit());
    let moves: Vec<usize> = (0..words.len()).filter(|&i| !number(words[i]) && words[i] != "\u{2026}").collect();
    if moves.len() <= n {
        return line.to_string();
    }
    let first = moves[moves.len() - n];
    let tail = words[first..].join(" ");
    match words[..first].iter().rposition(|w| number(w)) {
        Some(i) if i + 1 == first => format!("\u{2026} {} {tail}", words[i]),
        Some(i) => format!("\u{2026} {}... {tail}", words[i].trim_end_matches('.')),
        None => format!("\u{2026} {tail}"),
    }
}

/// A numbered line whose move numbers stay next to their moves when it wraps
/// (Max, 27-Dec-2026).
pub fn unbroken(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 8);
    for w in line.split(' ') {
        if !out.is_empty() {
            let number = out.rsplit([' ', '\u{a0}']).next().is_some_and(|w| w.ends_with('.') || w == "\u{2026}");
            out.push(if number { '\u{a0}' } else { ' ' });
        }
        out.push_str(w);
    }
    out
}

/// The tooltip of a running search's estimate.
pub const ETA_LEFT_TITLE: &str = "An estimate: the nodes still to search at the speed the worker last reported.";

/// Signed thousands: `-1234 -> "-1,234"`.
pub fn thousands_i(n: i64) -> String {
    if n < 0 { format!("-{}", thousands(n.unsigned_abs())) } else { thousands(n as u64) }
}

/// v1 `views._human`: `3322 -> '3,322'`, `108600000 -> '108.6M'`,
/// `2400000000 -> '2.40B'`, trillions as `T`, quadrillions as `Q` (v2 only:
/// the tree's engine-node total crossed 1000T on 4-Dec-2026).
pub fn human(n: u64) -> String {
    let f = n as f64;
    if n >= 1_000_000_000_000_000 {
        format!("{:.2}Q", f / 1e15)
    } else if n >= 1_000_000_000_000 {
        format!("{:.2}T", f / 1e12)
    } else if n >= 1_000_000_000 {
        format!("{:.2}B", f / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.1}M", f / 1e6)
    } else {
        thousands(n)
    }
}

/// v1 `views._budget_label` / `depth.short_nodes`: an exact multiple of a
/// billion or a million reads as `2B` / `128M`, anything else as [`human`].
pub fn budget_label(n: u64) -> String {
    if n > 0 && n.is_multiple_of(1_000_000_000) {
        format!("{}B", n / 1_000_000_000)
    } else if n > 0 && n.is_multiple_of(1_000_000) {
        format!("{}M", n / 1_000_000)
    } else {
        human(n)
    }
}

/// v1 `proof.PROOF_INFINITY`.
pub const PROOF_INFINITY: u64 = 1 << 62;

/// v1 `proof.format_number`: `None -> "-"`, infinity `"∞"`, else thousands.
pub fn proof_number(n: Option<u64>) -> String {
    match n {
        None => "-".into(),
        Some(v) if v >= PROOF_INFINITY => "\u{221e}".into(),
        Some(v) => thousands(v),
    }
}

/// The entropy cell (display only, solver PLAN section 3): log10 of the
/// estimated number of positions in the finished proof, from the entropy
/// `bits` (log2 of that number): `H * log10(2)`,
/// two decimals, computed at render time (40 bits -> `12.04`); `∞` where no
/// proof is expected.  `H` is clamped to 1000 bits first.
pub fn est_proof_log10(bits: f64) -> String {
    if !bits.is_finite() {
        return "\u{221e}".into();
    }
    format!("{:.2}", est_proof_log10_exact(bits))
}

/// The unrounded value behind [`est_proof_log10`] (the cell's title shows it
/// to 3 decimals).
pub fn est_proof_log10_exact(bits: f64) -> f64 {
    bits.min(1000.0) * std::f64::consts::LOG10_2
}

/// v1 explorer `time_str`: `f'{time_invested:,.1f}s'`.
pub fn seconds(t: f64) -> String {
    let tenths = (t * 10.0).round_ties_even() as i64;
    let whole = tenths / 10;
    let frac = (tenths % 10).abs();
    format!("{}.{}s", thousands_i(whole), frac)
}

/// v1 header eval: `f'{eval_stm:+d}cp'`.
pub fn cp_signed(cp: i32) -> String {
    format!("{cp:+}cp")
}

/// Mate distance of a move-table row (v1 `_child_moves`, views.py:6339):
/// `plies` to the end from the parent, `n = (plies + 1) / 2`; `M{n}` when the
/// side to move wins, `-M{n}` when it loses.
pub fn mate_str(plies: u32, side_to_move_wins: bool) -> String {
    let n = plies.div_ceil(2);
    if side_to_move_wins { format!("M{n}") } else { format!("-M{n}") }
}

/// A proven win or loss of a move-table row that has no mate distance (the
/// stored value is the bare ±10000): `TB win` / `-TB win` for a tablebase
/// closure (the tables only give win/draw/loss), `win` / `-win` otherwise.
/// The second string is the cell's title.
pub fn undistanced_str(tb: bool, side_to_move_wins: bool) -> (String, &'static str) {
    let word = if tb { "TB win" } else { "win" };
    let label = if side_to_move_wins { word.to_string() } else { format!("-{word}") };
    let title = if tb {
        "proven by the 6-piece tablebases, which only tell win, draw or loss: no mate distance is known yet"
    } else {
        "proven, but no mate distance is attached yet"
    };
    (label, title)
}

/// The trust label shown after a closure, when it says something the
/// closure alone hides (jean, 8-Dec-2026): only after MINIMAX, which
/// inherits the label of the moves it stands on and would otherwise read
/// stronger than a MATE_PV child.  `None` for every other closure, or
/// without a label.
pub fn shown_trust<'a>(closure: Option<&str>, trust: Option<&'a str>) -> Option<&'a str> {
    trust.filter(|t| closure == Some("MINIMAX") && !t.is_empty())
}

/// The trust label's tooltip, one sentence per label (docs/method.html
/// `#trust`).
pub fn trust_title(trust: &str) -> String {
    let why = match trust {
        "ANDOR" => "the relevant continuations were proved exhaustively, or ended in a verified terminal or tablebase result",
        "ENGINE" => "the result still depends on at least one engine line",
        "TB_LINE" => "the defender's moves are the engine's, and the line ends in a tablebase win instead of a mate",
        "DISPUTED" => "a re-check could not confirm a line this result stands on",
        "UNCLASSIFIED" => "no trust label was recorded for this result",
        "VERIFIED" => "a terminal, tablebase or replayed solver result",
        _ => "not proven",
    };
    format!("Trust: {trust} \u{2014} {why}")
}

/// A closure as the page names it (jean, 8-Dec-2026): a MINIMAX closure
/// whose trust is ANDOR (fully proven) reads `ANDOR`; every other closure,
/// MINIMAX at any other trust included, reads as itself.  The trust label
/// stays in the tooltip ([`trust_title`]).
pub fn closure_text(closure: Option<&str>, trust: Option<&str>) -> String {
    match shown_trust(closure, trust) {
        Some("ANDOR") => "ANDOR".to_string(),
        _ => closure.unwrap_or_default().to_string(),
    }
}

/// A result as the pages say it: `WHITE_WIN` is "White wins".
pub fn result_words(status: &str) -> &str {
    match status {
        "WHITE_WIN" => "White wins",
        "BLACK_WIN" => "Black wins",
        "DRAW" => "Draw",
        other => other,
    }
}

/// A solved result in the place of an eval, from White's side as the evals
/// are: "+M5" when White mates in 5, "−M5" when Black does (cz_eclipsia and
/// Max, 29-Dec-2026); in words while no length is known.  `plies` to the end.
#[cfg(feature = "ssr")]
pub fn solved_text(status: crate::read::Status, plies: Option<u32>) -> String {
    use crate::read::Status;
    match (status, plies) {
        (Status::WhiteWin, Some(p)) => format!("+{}", verdict_mate(p)),
        (Status::BlackWin, Some(p)) => format!("\u{2212}{}", verdict_mate(p)),
        _ => result_words(status.v1()).to_string(),
    }
}

/// How a position was solved, in a few words (docs/method.html `#gates`).
pub fn closure_words(closure: &str) -> &str {
    match closure {
        "MATE_PV" => "mate found",
        "MINIMAX" => "from its moves",
        "TB" => "tablebase",
        "TERMINAL" => "game over",
        "SOLVE" => "proof",
        other => other,
    }
}

/// v1 verdict line: `M{(mate_in + 1) // 2}`.
pub fn verdict_mate(mate_in: u32) -> String {
    format!("M{}", mate_in.div_ceil(2))
}

/// v1 `pluralize:"y,ies"` on "pl": `ply` / `plies`.
pub fn plies_word(n: u32) -> &'static str {
    if n == 1 { "ply" } else { "plies" }
}

/// Pawns from White's side (v1 roots page `value_h`): `+1.84`, `−0.40`
/// (U+2212), `0.00`.
pub fn pawns_white(cp: i32) -> String {
    let sign = if cp > 0 {
        "+"
    } else if cp < 0 {
        "\u{2212}"
    } else {
        ""
    };
    format!("{sign}{:.2}", (cp.unsigned_abs() as f64) / 100.0)
}

/// v1 `templatetags/atomicdb_links.lichess_analysis`.
pub fn lichess_analysis(fen: &str) -> String {
    let mut out = String::from("https://lichess.org/analysis/atomic/");
    for c in fen.chars() {
        match c {
            ' ' => out.push('_'),
            'a'..='z' | 'A'..='Z' | '0'..='9' | '/' | '_' | '-' | '.' | '~' => out.push(c),
            _ => {
                let mut b = [0u8; 4];
                for byte in c.encode_utf8(&mut b).bytes() {
                    out.push_str(&format!("%{byte:02X}"));
                }
            }
        }
    }
    out
}

/// An account name as the header search compares it (Eclipsia,
/// 18-Dec-2026): letters and digits only, lower case, so "cz eclipsia",
/// "CZ-Eclipsia" and "cz_eclipsia" are one name.
pub fn loose_name(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Percent-encode a query value (Django `urlencode` / JS `encodeURIComponent`
/// for the characters a route holds: UCI moves and commas).
pub fn query_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---------------------------------------------------------------- W/D/L

const WDL_MIDPOINT_CP: f64 = 400.0;
const WDL_SCALE_CP: f64 = 150.0;

pub(crate) fn win_per_mille(cp: f64) -> f64 {
    let e = (WDL_MIDPOINT_CP - cp) / WDL_SCALE_CP;
    if e > 50.0 {
        0.0
    } else if e < -50.0 {
        1000.0
    } else {
        1000.0 / (1.0 + e.exp())
    }
}

/// v1 `wdl.estimate`: whole percent, win and loss rounded half to even
/// (Python `round`), draw takes the rest.
pub fn wdl_estimate(cp: i32) -> (u32, u32, u32) {
    let w = (win_per_mille(cp as f64) / 10.0).round_ties_even() as u32;
    let l = (win_per_mille(-(cp as f64)) / 10.0).round_ties_even() as u32;
    (w, 100u32.saturating_sub(w + l), l)
}

/// One W/D/L bar (v1 `wdl._bar`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wdl {
    pub w: u32,
    pub d: u32,
    pub l: u32,
    pub proven: bool,
    pub title: String,
}

impl Wdl {
    pub fn new(w: u32, d: u32, l: u32, proven: bool, label: &str) -> Wdl {
        Wdl { w, d, l, proven, title: format!("{label}: win {w}% \u{b7} draw {d}% \u{b7} loss {l}%, for the side to move") }
    }
    pub fn estimate(cp: i32) -> Wdl {
        let (w, d, l) = wdl_estimate(cp);
        Wdl::new(w, d, l, false, "estimate from score")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_estimate_in_hours_and_minutes() {
        let words = [
            (None, "unknown"),
            (Some(59), "under a minute"),
            (Some(60), "~1 min"),
            (Some(59 * 60), "~59 min"),
            (Some(3_600), "~1h"),
            (Some(102 * 60), "~1h 42m"),
            (Some(119 * 60 + 40), "~2h"),
        ];
        for (s, w) in words {
            assert_eq!(eta(s), w, "{s:?}");
        }
    }

    #[test]
    fn the_last_moves_of_a_line() {
        let line = "1. Nf3 f6 2. e3 d5 3. Bb5+";
        assert_eq!(last_moves(line, 5), line);
        assert_eq!(last_moves(line, 3), "\u{2026} 2. e3 d5 3. Bb5+");
        assert_eq!(last_moves(line, 2), "\u{2026} 2... d5 3. Bb5+");
        assert_eq!(last_moves("the start position", 4), "the start position");
        assert_eq!(last_moves("", 4), "");
        assert_eq!(unbroken("\u{2026} 2... d5 3. Bb5+ c6"), "\u{2026}\u{a0}2...\u{a0}d5 3.\u{a0}Bb5+ c6");
        assert_eq!(unbroken("the start position"), "the start position");
    }

    #[test]
    fn human_matches_v1() {
        assert_eq!(human(3322), "3,322");
        assert_eq!(human(108_600_000), "108.6M");
        assert_eq!(human(2_400_000_000), "2.40B");
        assert_eq!(human(12_776_005_537), "12.78B");
        assert_eq!(human(1_500_000_000_000), "1.50T");
        assert_eq!(human(999_994_999_999_999), "999.99T");
        assert_eq!(human(1_001_960_000_000_000), "1.00Q");
        assert_eq!(human(12_345_000_000_000_000), "12.35Q");
        assert_eq!(human(0), "0");
    }

    #[test]
    fn budget_labels() {
        assert_eq!(budget_label(10_000_000_000), "10B");
        assert_eq!(budget_label(128_000_000), "128M");
        assert_eq!(budget_label(12_000_123_456), "12.00B");
    }

    #[test]
    fn seconds_like_python() {
        assert_eq!(seconds(3504.93), "3,504.9s");
        assert_eq!(seconds(0.04), "0.0s");
        assert_eq!(seconds(12.25), "12.2s"); // binary 12.25 is exact: half to even
    }

    #[test]
    fn wdl_matches_v1_docstring_and_page() {
        // wdl.py docstring: at 0 the bar reads 6 / 88 / 6, at +100 12 / 85 / 3,
        // at +400 50 / 50 / 0, at +1000 98 / 2 / 0.
        assert_eq!(wdl_estimate(0), (6, 88, 6));
        assert_eq!(wdl_estimate(100), (12, 85, 3));
        assert_eq!(wdl_estimate(400), (50, 50, 0));
        assert_eq!(wdl_estimate(1000), (98, 2, 0));
        // Production explorer, 28-Nov-2026: Nf3 1184 -> 99/1/0, Nh3 632 -> 82/18/0.
        assert_eq!(wdl_estimate(1184), (99, 1, 0));
        assert_eq!(wdl_estimate(632), (82, 18, 0));
        assert_eq!(Wdl::estimate(632).title, "estimate from score: win 82% \u{b7} draw 18% \u{b7} loss 0%, for the side to move");
    }

    #[test]
    fn mates_and_signs() {
        assert_eq!(mate_str(1, true), "M1");
        assert_eq!(mate_str(4, false), "-M2");
        assert_eq!(undistanced_str(true, true).0, "TB win");
        assert_eq!(undistanced_str(true, false).0, "-TB win");
        assert_eq!(undistanced_str(false, false).0, "-win");
        assert_eq!(verdict_mate(5), "M3");
        use crate::read::Status;
        assert_eq!((solved_text(Status::WhiteWin, Some(9)), solved_text(Status::BlackWin, Some(2))), ("+M5".into(), "\u{2212}M1".into()));
        assert_eq!((solved_text(Status::BlackWin, None), solved_text(Status::Draw, Some(3))), ("Black wins".into(), "Draw".into()));
        assert_eq!((result_words("BLACK_WIN"), closure_words("MATE_PV")), ("Black wins", "mate found"));
        assert_eq!((result_words("?"), closure_words("ANDOR")), ("?", "ANDOR"));
        assert_eq!(cp_signed(1184), "+1184cp");
        assert_eq!(cp_signed(0), "+0cp");
        assert_eq!(cp_signed(-40), "-40cp");
        assert_eq!(pawns_white(184), "+1.84");
        assert_eq!(pawns_white(-40), "\u{2212}0.40");
        assert_eq!(proof_number(Some(1_234)), "1,234");
        assert_eq!(proof_number(Some(PROOF_INFINITY)), "\u{221e}");
        assert_eq!(proof_number(None), "-");
    }

    #[test]
    fn lichess_link() {
        assert_eq!(
            lichess_analysis("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1"),
            "https://lichess.org/analysis/atomic/rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR_w_KQkq_-_0_1"
        );
    }
}

#[cfg(test)]
mod est_proof_tests {
    use super::est_proof_log10;

    #[test]
    fn est_proof_log10_of_the_node_count() {
        assert_eq!(est_proof_log10(f64::INFINITY), "\u{221e}");
        assert_eq!(est_proof_log10(40.0), "12.04");
        assert_eq!(est_proof_log10(19.93), "6.00", "one million positions");
        assert_eq!(est_proof_log10(30.0), "9.03");
        assert_eq!(est_proof_log10(80.0), "24.08");
        assert_eq!(est_proof_log10(0.0), "0.00");
        assert_eq!(est_proof_log10(5_000.0), "301.03", "clamped to 1000 bits");
    }
}
