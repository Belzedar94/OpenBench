//! The graph half of the roots page and `api/roots` (`atomicdb/roots.py`):
//! the headline value of a watched position (`value_of`, `value_text`), the
//! main line from the start position (`walk_main_line`, captured hourly into
//! `MainLineSnapshot`), the first table's positions (`first_table`) and its
//! order (`_first_table_rows`).
//!
//! The rest of that page is the projection's (plan D7): the watch list,
//! best/worst records (`RootExtreme`), the main line's snapshots and daily
//! history, opening-name votes and declared routes.

use crate::source::Pos;
use av2_model::key::Key;
use av2_model::{Edge, GraphRead, PosId, Status};

/// `roots.MAIN_LINE_MAX_PLIES`.
pub const MAIN_LINE_MAX_PLIES: usize = 120;
/// `roots.REPLIES`: the replies the first table lists under a first move.
pub const REPLIES: &[(&str, &[&str])] = &[("g1f3", &["f7f6", "e7e5", "d7d6"])];

/// `roots.value_of(status, backed_eval, eval_cp)`: the headline value from
/// White's side (`ingest.known_eval_of`).
pub fn value_of(status: Status, backed: Option<i32>, eval: Option<i32>) -> Option<i32> {
    match status {
        Status::WhiteWin => Some(10_000),
        Status::BlackWin => Some(-10_000),
        Status::Draw => Some(0),
        Status::Unknown => backed.or(eval),
    }
}

/// The mate length (plies) that goes with [`value_of`]: only a win has one.
pub fn mate_of(status: Status, mate: Option<u16>) -> Option<u16> {
    mate.filter(|_| matches!(status, Status::WhiteWin | Status::BlackWin))
}

/// `roots.value_text(value, status)`: `+12.43` in pawns from White's side,
/// a proven status by its name, `—` without a value.
pub fn value_text(value: Option<i32>, status: Status) -> String {
    match status {
        Status::WhiteWin => return "White win".into(),
        Status::BlackWin => return "Black win".into(),
        Status::Draw => return "Draw".into(),
        Status::Unknown => {}
    }
    match value {
        None => "\u{2014}".into(),
        Some(v) => crate::text::signed_pawns(Some(v)),
    }
}

/// `roots.numbered(tokens)`: `1. Nf3 f6 2. Nc3`.
pub fn numbered(tokens: &[&str]) -> String {
    tokens
        .iter()
        .enumerate()
        .map(|(i, t)| if i % 2 == 0 { format!("{}. {t}", i / 2 + 1) } else { t.to_string() })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `MainLineSnapshot.End`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Proven,
    Limit,
    NoMove,
    NoEdge,
    Repeat,
}

impl End {
    pub fn v1(self) -> &'static str {
        match self {
            End::Proven => "PROVEN",
            End::Limit => "LIMIT",
            End::NoMove => "NO_MOVE",
            End::NoEdge => "NO_EDGE",
            End::Repeat => "REPEAT",
        }
    }
}

/// `roots.walk_main_line()`'s answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MainLine {
    /// The start position's value and status.
    pub value: Option<i32>,
    pub status: Status,
    pub plies: usize,
    pub moves: Vec<String>,
    /// The line in SAN, `""` when it cannot be named whole.
    pub san: String,
    pub end: PosId,
    pub end_key: String,
    pub end_value: Option<i32>,
    pub end_status: Status,
    pub end_reason: End,
}

fn value_at(g: &dyn GraphRead, id: PosId) -> (Option<i32>, Status) {
    let c = g.core(id);
    (value_of(c.status(), c.backed().map(i32::from), c.eval().map(i32::from)), c.status())
}

/// `roots.walk_main_line(max_plies)`: follow `backed_move`, else
/// `best_move`, from `root`.  Stops at a proven position (part of the line),
/// at `max_plies`, at a position naming no move, at a move with no edge, or
/// before a position the line already went through.
///
/// v1 tells a `backed_move` of `''` (stop: no move) from `NULL` (fall back
/// to `best_move`); the record has one "no move" value, read as `NULL`.
pub fn walk_main_line(g: &dyn GraphRead, root: PosId, max_plies: usize) -> MainLine {
    let mut node = root;
    let mut seen = vec![root];
    let mut moves: Vec<String> = Vec::new();
    let mut buf: Vec<Edge> = Vec::new();
    let end_reason = loop {
        let c = g.core(node);
        if c.status() != Status::Unknown {
            break End::Proven;
        }
        if moves.len() >= max_plies {
            break End::Limit;
        }
        let mv = if !c.backed_move.is_none() { c.backed_move } else { c.best_move };
        if mv.is_none() {
            break End::NoMove;
        }
        buf.clear();
        g.children(node, &mut buf);
        let Some(child) = buf.iter().find(|e| e.mv == mv).map(|e| e.child) else { break End::NoEdge };
        if seen.contains(&child) {
            break End::Repeat;
        }
        seen.push(child);
        moves.push(mv.to_uci());
        node = child;
    };
    // `pf.get_san_moves` from the start position: the whole line or nothing.
    let mut san = Vec::new();
    let mut fen = g.fen(root).unwrap_or_default();
    for m in &moves {
        let s = crate::san::san(&fen, m, None);
        let Ok(next) = av2_chess::apply_move(&fen, m) else {
            san.clear();
            break;
        };
        san.push(s);
        fen = next;
    }
    let (value, status) = value_at(g, root);
    let (end_value, end_status) = value_at(g, node);
    MainLine {
        value,
        status,
        plies: moves.len(),
        san: if san.len() == moves.len() { san.join(" ") } else { String::new() },
        moves,
        end: node,
        end_key: Pos::load(g, node).key,
        end_value,
        end_status,
        end_reason,
    }
}

/// A row of `roots.first_table()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Watched {
    pub key: String,
    /// `start`, `move` or `reply`.
    pub kind: &'static str,
    pub label: String,
    pub line: Vec<String>,
    pub line_san: String,
    /// For a reply, the first move it answers.
    pub parent: String,
}

/// `roots.first_table()`: the start position, each first move (sorted by
/// UCI) and, right after a move, its replies of [`REPLIES`].
pub fn first_table() -> Vec<Watched> {
    let start = av2_chess::start_fen();
    let key = |fen: &str| Key::of_canonical_fen(&av2_chess::canonical_fen(fen)).to_hex();
    let mut rows = vec![Watched {
        key: key(&start),
        kind: "start",
        label: "Start position".into(),
        line: vec![],
        line_san: String::new(),
        parent: String::new(),
    }];
    let mut legal = av2_chess::legal_moves(&start).unwrap_or_default();
    legal.sort();
    for uci in legal {
        let Ok(fen) = av2_chess::apply_move(&start, &uci) else { continue };
        let san = crate::san::san(&start, &uci, None);
        rows.push(Watched {
            key: key(&fen),
            kind: "move",
            label: format!("1. {san}"),
            line: vec![uci.clone()],
            line_san: format!("1. {san}"),
            parent: String::new(),
        });
        for (first, replies) in REPLIES {
            if *first != uci {
                continue;
            }
            for reply in *replies {
                let Ok(after) = av2_chess::apply_move(&fen, reply) else { continue };
                let rsan = crate::san::san(&fen, reply, None);
                rows.push(Watched {
                    key: key(&after),
                    kind: "reply",
                    label: format!("1... {rsan}"),
                    line: vec![uci.clone(), reply.to_string()],
                    line_san: format!("1. {san} {rsan}"),
                    parent: uci.clone(),
                });
            }
        }
    }
    rows
}

/// `_first_table_rows`' order over `(row, value, label)`: the start
/// position, then White's first moves best first (no value last, ties by
/// label), each followed by its replies, Black's best (lowest) first.
pub fn order_first_table<'a>(rows: &'a [Watched], value: &dyn Fn(&str) -> Option<i32>) -> Vec<&'a Watched> {
    let start = rows.iter().find(|r| r.kind == "start");
    let mut moves: Vec<&Watched> = rows.iter().filter(|r| r.kind == "move").collect();
    moves.sort_by(|a, b| {
        let (va, vb) = (value(&a.key), value(&b.key));
        (va.is_none(), -(va.unwrap_or(0) as i64), &a.label).cmp(&(vb.is_none(), -(vb.unwrap_or(0) as i64), &b.label))
    });
    let mut out: Vec<&Watched> = start.into_iter().collect();
    for m in moves {
        out.push(m);
        let mut replies: Vec<&Watched> = rows.iter().filter(|r| r.kind == "reply" && r.parent == m.line[0]).collect();
        // `_by_value(..., descending=False)`: known values ascending (stable),
        // then the rows with no value.
        let mut known: Vec<&Watched> = replies.iter().copied().filter(|r| value(&r.key).is_some()).collect();
        known.sort_by_key(|r| value(&r.key));
        let unknown: Vec<&Watched> = replies.drain(..).filter(|r| value(&r.key).is_none()).collect();
        out.extend(known);
        out.extend(unknown);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_value_is_the_one_the_explorer_headlines() {
        let cases = [
            (Status::WhiteWin, Some(-50), Some(30)),
            (Status::BlackWin, Some(50), Some(30)),
            (Status::Draw, Some(50), Some(30)),
            (Status::Unknown, Some(1243), Some(545)),
            (Status::Unknown, None, Some(545)),
            (Status::Unknown, None, None),
            (Status::Unknown, Some(0), Some(545)),
        ];
        let got: Vec<Option<i32>> = cases.iter().map(|&(s, b, e)| value_of(s, b, e)).collect();
        assert_eq!(got, [Some(10_000), Some(-10_000), Some(0), Some(1243), Some(545), None, Some(0)]);
    }

    #[test]
    fn values_read_in_pawns_from_whites_side() {
        assert_eq!(value_text(Some(1243), Status::Unknown), "+12.43");
        assert_eq!(value_text(Some(-5), Status::Unknown), "\u{2212}0.05");
        assert_eq!(value_text(Some(0), Status::Unknown), "0.00");
        assert_eq!(value_text(None, Status::Unknown), "\u{2014}");
        assert_eq!(value_text(Some(10_000), Status::WhiteWin), "White win");
        assert_eq!(value_text(Some(-10_000), Status::BlackWin), "Black win");
        assert_eq!(value_text(Some(0), Status::Draw), "Draw");
    }

    #[test]
    fn the_line_is_numbered_from_the_start_position() {
        assert_eq!(numbered(&["Nf3", "f6", "Nc3"]), "1. Nf3 f6 2. Nc3");
    }

    #[test]
    fn the_first_table_has_the_start_twenty_moves_and_three_replies() {
        let t = first_table();
        assert_eq!(t.len(), 24);
        assert_eq!(t[0].kind, "start");
        let nf3 = t.iter().position(|r| r.line == ["g1f3"]).unwrap();
        assert_eq!(t[nf3].label, "1. Nf3");
        assert_eq!(t[nf3 + 1].label, "1... f6");
        assert_eq!(t[nf3 + 1].line_san, "1. Nf3 f6");
        // Ordered: Nf3 at +5, e3 at +3, the rest unvalued; replies lowest first.
        let vals = |k: &str| -> Option<i32> {
            let r = t.iter().find(|r| r.key == k).unwrap();
            match r.line.as_slice() {
                [m] if m == "g1f3" => Some(5),
                [m] if m == "e2e3" => Some(3),
                [_, r] if r == "e7e5" => Some(-2),
                [_, r] if r == "d7d6" => Some(4),
                _ => None,
            }
        };
        let o = order_first_table(&t, &vals);
        let labels: Vec<&str> = o.iter().take(6).map(|r| r.label.as_str()).collect();
        assert_eq!(labels, ["Start position", "1. Nf3", "1... e5", "1... d6", "1... f6", "1. e3"]);
    }
}
