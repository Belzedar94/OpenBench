//! av2-tree-count: two counts promised on Discord (26-Dec-2026).  Read-only,
//! beside the live writer.
//!
//! ```text
//! av2-tree-count --db DIR [--limit N] [--json OUT]
//! ```
//!
//! * `lengths` (cz_eclipsia): positions the side to move loses, with every
//!   reply in the tree and a mate length on each.  The true length is one
//!   more than the longest reply's; the stored one may be shorter, because
//!   DTM-3.1 leaves out a reply whose own length comes back to the position.
//! * `men` (jean_heibig): open positions of 6 and 7 men, and tablebase wins
//!   without a mate length, by the pieces on the board.

use av2_model::{Closure, GraphRead, PosId, Proof, Status};
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die, emit};
use serde_json::json;
use std::collections::BTreeMap;
use std::time::Instant;

/// `(stored, one more than the longest reply's)` of a position its side to
/// move loses, when every reply has a mate length.
fn lengths(g: &dyn GraphRead, id: PosId, n: u64, buf: &mut Vec<av2_model::Edge>) -> Option<(u16, u16)> {
    let c = g.core(id);
    if !c.lost_to_move() || c.closure() == Closure::Tb || c.proof() == Proof::Provari || !c.expanded() {
        return None;
    }
    let stored = c.mate()?;
    buf.clear();
    g.children(id, buf);
    let mut longest = None;
    for e in buf.iter() {
        let k = if e.child.0 < n { g.core(e.child) } else { return None };
        if k.status() != c.status() {
            return None;
        }
        longest = longest.max(Some(k.mate()?));
    }
    Some((stored, longest? + 1))
}

/// The pieces of a FEN's board: how many, and their names with the longer
/// side first ("KQP v KR").
fn pieces(fen: &str) -> (usize, String) {
    let board = fen.split(' ').next().unwrap_or("");
    let side = |white: bool| {
        let mut s: Vec<char> = board.chars().filter(|c| c.is_ascii_alphabetic() && c.is_ascii_uppercase() == white).collect();
        s.iter_mut().for_each(|c| c.make_ascii_uppercase());
        s.sort_by_key(|c| "KQRBNP".find(*c));
        s.into_iter().collect::<String>()
    };
    let (w, b) = (side(true), side(false));
    let rank = |s: &String| (std::cmp::Reverse(s.len()), s.chars().map(|c| "KQRBNP".find(c)).collect::<Vec<_>>());
    let men = w.len() + b.len();
    let (x, y) = if rank(&w) <= rank(&b) { (w, b) } else { (b, w) };
    (men, format!("{x} v {y}"))
}

type Classes = BTreeMap<(usize, String), u64>;

fn top(m: &Classes) -> serde_json::Value {
    let mut by_men = BTreeMap::<usize, (u64, Vec<(&str, u64)>)>::new();
    for ((men, class), k) in m {
        let e = by_men.entry(*men).or_default();
        e.0 += k;
        e.1.push((class, *k));
    }
    json!(
        by_men
            .into_iter()
            .map(|(men, (all, mut v))| {
                v.sort_by_key(|x| std::cmp::Reverse(x.1));
                let classes = v.len();
                v.truncate(60);
                json!({"men": men, "positions": all, "classes": classes, "top": v})
            })
            .collect::<Vec<_>>()
    )
}

fn main() {
    let a = Args::parse();
    let out = a.get("json").map(std::path::PathBuf::from);
    let maps = Maps::open_read_only(&a.path("db").join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let v = View::new(&maps);
    let mut n = v.len();
    if a.n("limit", 0) > 0 {
        n = n.min(a.n("limit", 0));
    }
    let t0 = Instant::now();
    let mut buf = Vec::new();
    let (mut checked, mut shorter, mut longer) = (0u64, 0u64, 0u64);
    let mut worst: Vec<(u16, u64, u16, u16)> = Vec::new();
    let mut gaps = BTreeMap::<u16, u64>::new();
    for i in 0..n {
        let Some((stored, true_len)) = lengths(&v, PosId(i), n, &mut buf) else { continue };
        checked += 1;
        longer += u64::from(stored > true_len);
        if stored < true_len {
            shorter += 1;
            // In moves, rounded up: 1, 2, 4, 8, ... the group's upper end.
            *gaps.entry((true_len - stored).div_ceil(2).next_power_of_two()).or_default() += 1;
            worst.push((true_len - stored, i, stored, true_len));
            if worst.len() > 20_000 {
                worst.sort_unstable_by(|a, b| b.cmp(a));
                worst.truncate(50);
            }
        }
    }
    worst.sort_unstable_by(|a, b| b.cmp(a));
    worst.truncate(50);
    let rows: Vec<_> = worst.iter().map(|w| json!({"fen": v.fen(PosId(w.1)), "stored_plies": w.2, "true_plies": w.3})).collect();
    emit(
        &out,
        &json!({"stage": "lengths", "positions": n, "lost_with_all_lengths": checked, "too_short": shorter, "too_long": longer,
            "too_short_by_moves_up_to": gaps, "worst": rows, "secs": t0.elapsed().as_secs()})
        .to_string(),
    );
    let (mut open, mut searched, mut tb) = (Classes::new(), Classes::new(), Classes::new());
    let mut castling = BTreeMap::<usize, u64>::new();
    for i in 0..n {
        let id = PosId(i);
        let c = v.core(id);
        let table = c.closure() == Closure::Tb && matches!(c.status(), Status::WhiteWin | Status::BlackWin) && c.mate().is_none();
        if !c.is_open() && !table {
            continue;
        }
        let Some(fen) = v.fen(id) else { continue };
        let (men, class) = pieces(&fen);
        if table {
            *tb.entry((men, class)).or_default() += 1;
        } else if men == 6 || men == 7 {
            *castling.entry(men).or_default() += u64::from(fen.split(' ').nth(2) != Some("-"));
            if v.ext(id).is_some_and(|e| e.visits > 0) {
                *searched.entry((men, class.clone())).or_default() += 1;
            }
            *open.entry((men, class)).or_default() += 1;
        }
    }
    emit(
        &out,
        &json!({"stage": "men", "open": top(&open), "open_searched": top(&searched), "open_with_castling": castling,
            "tb_wins_without_length": top(&tb), "secs": t0.elapsed().as_secs()})
        .to_string(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_rules::testkit::Fixture;

    #[test]
    fn a_length_shorter_than_its_longest_reply_is_found() {
        let mut f = Fixture::new();
        let lost = f.named("lost", true);
        let (a, b) = (f.named("a", false), f.named("b", false));
        for (id, mate) in [(lost, 6), (a, 5), (b, 65)] {
            f.closed(id, Status::WhiteWin, Closure::Minimax, Proof::Engine, Some(mate), None, "");
        }
        f.edge(lost, "a7a6", a);
        f.edge(lost, "b7b6", b);
        f.set(lost, |c| c.set_flag(av2_model::record::F_EXPANDED, true));
        let at = |f: &Fixture, id| lengths(&f.g, id, f.g.len(), &mut Vec::new());
        assert_eq!(at(&f, lost), Some((6, 66)));
        assert_eq!(at(&f, a), None, "the winner is to move");
        f.set(b, |c| c.mate_in = av2_model::record::NO_MATE);
        assert_eq!(at(&f, lost), None, "a reply without a length");
    }

    #[test]
    fn pieces_are_named_with_the_longer_side_first() {
        assert_eq!(pieces("8/5k2/8/8/8/2P5/3q4/4K3 b - - 0 1"), (4, "KQ v KP".into()));
        assert_eq!(pieces("8/5k2/8/3p4/8/2P5/3q4/4K3 w - - 0 1"), (5, "KQP v KP".into()));
    }
}
