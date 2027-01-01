//! av2-tree-sizes: how big the proof of a solved position is in the tree,
//! next to the eval the position had (jean_heibig, 27-Dec-2026: calibration
//! of the entropy).  Read-only, beside the live writer.
//!
//! ```text
//! av2-tree-sizes --db DIR [--want N] [--per-band N] [--cap N] [--minutes M] [--seed S]
//! ```
//!
//! Looks at windows of ids in random places.  A line for every position
//! closed by its replies that still has an ordinary eval: its proof is one
//! winning move (the shortest mate) where the winner moves and every reply
//! where the loser does, each position once.  Where a search or the tables
//! closed a position the walk stops: `ends` counts those by mate length in
//! plies (`tb`: from the tables, `?`: no length), so their own size can be
//! added from the length.
//!
//! With `--open` (jean_heibig, 27-Dec-2026: "add data with no confirmed mate
//! ... to avoid too much selection bias") the same windows also give the open
//! positions, taken at the same rate as the solved ones: what the tree holds
//! so far of a proof for the side ahead, its best move and every reply known
//! (`least`: the proof has at least this many).  Then only positions with one
//! search of `--min-nodes` to `--max-nodes`, and only evals for the winner.
//!
//! With `--choices` (Max, 28-Dec-2026: does an entropy formula put the move
//! with the smaller proof first?) a line for every position whose side to move
//! has two or more moves that win and that kept an ordinary eval of their own
//! search, with the size of each.
//!
//! With `--unsearched` (Max, 28-Dec-2026: how many of all unsearched replies
//! are quick mates?) open positions nobody searched, one in 64 of the windows
//! looked at; the last line says how many there are.  With `--keys` the
//! positions of the keys on standard input that are open, `key fen` a line.
//!
//! With `--sisters` (Max, 28-Dec-2026: stop a search early when another reply
//! is clearly better?) for every key on standard input what became of it, and
//! for each open position before it the best eval among the other moves.
//!
//! With `--endings` (jean_heibig and Max, 28-Dec-2026) the whole tree, once:
//! a line for every White win of 7 men or more where White has only pawns and
//! Black pawns and at most two minor pieces, and at the end how many open
//! positions of 7 men there are by material and by the files of the pawns.
//!
//! With `--below` (Max, 28-Dec-2026: fit the entropy to the sums of the tree)
//! the open positions with White ahead that have `--searched` searches below
//! them, each with all that the tree holds below it, up to `--cap` positions.
//! With `--active` too, not at random: the open positions up to `--up` moves
//! before the keys on standard input (what is searched now), so that some are
//! solved soon and tell which formula was right.  Those lines have the key and
//! the moves.
//!
//! With `--window KEY` (math_god, 28-Dec-2026: search again with the new net only
//! where White loses little) every open position reached from KEY when White
//! plays moves at most W cp worse than the best and Black any reply up
//! to B cp worse, for a few W and B: how many there are and how many replies and moves
//! nobody searched.  Standard input: `id key` of what the new net searched.
//!
//! With `--under` (Max, 29-Dec-2026) standard input has `fen;W` (White wins, by
//! our own tables) or `fen;N` (White cannot win): what follows above them, and
//! what the tree holds below them.  `--list FILE` writes those positions, one
//! a line: `w key` follows from the tables, `o key` hangs only below such a
//! position, `b key` hangs below one and is reached another way too.
//!
//! With `--reached KEY` (Max, 29-Dec-2026) standard input has `key tag`, a
//! waiting search a line: for each tag, how many positions are solved, how
//! many an open way leads to from KEY, and how many hang only below solved
//! ones.  `--list FILE` gets the keys of the last, with the tag.
//!
//! With `--pawns` (Max, 29-Dec-2026) every open position of 7 men or more with
//! nothing but kings and pawns, `fen;men` a line, and how many by men.
//!
//! With `--last` (Max, 29-Dec-2026) in random windows the open positions with
//! Black to move that have every reply in the tree, by how many replies are
//! open; those with one or two left and no draw, up to `--want` of each kind,
//! a line each: what the open replies show, and how many positions White wins
//! when one of them, or all, fall (`gain`, `all`: the reply and all that
//! follows from it by the moves alone).
//!
//! With `--never` (Max, 29-Dec-2026) the whole tree, once: every reply that is
//! the only open one of its position, with what a win there would solve, each
//! position once: `key eval searches nodes gain` a line.  Only these can solve
//! more than their own parents.  `--least CP` leaves out the ones the page
//! shows lower (-32000: without a value).  `--from N` goes on where a cut
//! pass said `at N`.
//!
//! With `--claims` (Max, 30-Dec-2026) the whole tree, once: the open
//! positions whose page shows that White wins (a mate or the tables), and of
//! them the ones where that comes from: with White to move no open move shows
//! it, with Black to move some reply does not.  When White wins those, all of
//! them are solved.  A line for each: `id side own shown searches nodes open
//! without fen` (`open` replies, `without` a value).
//!
//! With `--tops KEY` (Max, 30-Dec-2026: "first the ones with no other shown win
//! above them") standard input has the keys that `--claims` gave.  From them up
//! come all the open positions whose page shows that White wins; the tops are
//! the ones an open way leads to from KEY without passing another of them.
//! When White wins the tops, nobody needs the rest.  `--skip FILE`: keys whose
//! win was tried and not found, so the ways go on through them; `--list FILE`
//! gets the tops, `key group fen` a line.  `--won-moves` says for each key on
//! standard input which open replies show the win: `key` and their keys.
//!
//! With `--lone` (Max, 31-Dec-2026: "take the ones first where its the last open
//! reply of the position above") standard input has a key of a shown win a
//! line.  From it the walk goes down while one proof is enough for all above:
//! through a move of White that shows the win to the only open reply there,
//! every legal reply in the tree.  A line for each: `key closed shown men open
//! target fen`: the positions above the target that its proof closes too, and
//! the target's value, pieces and open replies.
//!
//! With `--gains` (Max, 1-Jan-2027: "first the ones that close something above
//! them") standard input has keys of positions that White wins, by proofs not
//! loaded yet.  A line for each open one: `key alone together above`: how many
//! positions above fall with this one alone, whether one right above falls
//! with all of them (1 or 0), and how many right above are open.
//!
//! With `--above` (Max, 31-Dec-2026: "if it says +25 or more, give provari 10 s
//! first") a line for every key on standard input with what the positions
//! above say of it by their own searches: `line`, the value of its move in the
//! last search of a position with White to move; `least`, the own eval of the
//! positions with Black to move, who has a reply at least as good as this one.
//!
//! With `--known DIR` (Max, 30-Dec-2026: "send the solved positions below that
//! position") standard input has `key` or `key b` (Black wins) a line; the
//! file `DIR/key.txt` gets the solved positions below it that its side wins,
//! the nearest first, a FEN a line, from the first `--cap` positions there; a
//! line for each: how many it looked at and whether that was all.
//!
//! With `--any` (Max, 29-Dec-2026) open positions at random, whatever they
//! are, until there are `--want` of each number of men up to `--max-men`,
//! from `--min-men` on: a line each, and how many open positions of each
//! number of men the ids looked at had.
//!
//! With `--parents` (Max, 29-Dec-2026: how many positions does a quick look at
//! the replies solve in total?) `--want` open positions at random with Black to
//! move, no reply that saves Black and one or more replies that nobody
//! searched: a line each with every open reply, whether all the legal moves are
//! in the tree and what White wins when all of them fall (`all`).
//!
//! With `--leaves KEY` (jean_heibig, 29-Dec-2026: what would it take to go on
//! with one opening at home?) the open positions reached from KEY through open
//! ones, by every move and again with only White's best move: how many there
//! are, how many nobody opened yet, how many solved ones hang right below
//! them, and up to `--want` of the unopened ones at random.
//!
//! With `--gain` the same number for the keys on standard input, with the ids
//! of the open replies; `--won` says which ids on standard input White wins.
//!
//! With `--as-of DIR` (jean_heibig, 30-Dec-2026: which entropy tells best what
//! is solved soon?) the tree as it stood at an earlier moment, and what
//! happened since.  DIR has `closed` (sorted, the first eight bytes of the key
//! of every position solved since, little-endian), `searched` (sorted, the id
//! of every search finished since, the same way) and `max` (the last id of
//! that moment).  Standard input: ids searched since; a line for the position
//! up to `--up` moves before each, open at that moment.  With `--solved`: a
//! position of White that was solved since, with two moves or more to choose from;
//! with `--two` one that is open now.  `ids` are the ids of the rows, to put two
//! readings of the same tree together.
//!
//! With `--held KEY` (math_god, 31-Dec-2026: "some old nodes still have
//! leftovers") the positions whose eval waits for replies nobody searched
//! (BKD-4.4, the list "Unsearched replies"): in random windows of the whole
//! tree, and on the ways from KEY where Black plays any reply and White a move
//! at most so many centipawns worse than the best, for each of `--white
//! 0,25,50`.  `best`: the best reply is searched, `replies` are the ones that
//! are missing; `first`: that best reply is not; `never`: no search of its own.
//!//! With `--held-list FILE` all of them, one pass over the whole tree: `drop kind
//! value keys...` a line, from `--least 20` centipawns on that they lose by it.
//!
//! `--choices` takes `--max-men N`: only positions of up to N men.

use av2_model::{Closure, Edge, Fingerprint, GraphRead, Key, PosId, Status};
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

/// Eval bands (centipawns for the winner) that fill up one by one.
const BANDS: [i32; 9] = [-9900, 0, 200, 400, 600, 800, 1000, 1500, 9900];
const WINDOW: u64 = 2_048;

struct Size {
    positions: u64,
    /// The proof goes on: open positions at the end, or the cap.
    least: bool,
    ends: BTreeMap<String, u64>,
}

/// The proof below `root`; `None` over `cap` positions, or where a reply is
/// not won (a record in the middle of a change).
fn size(g: &dyn GraphRead, root: PosId, cap: usize) -> Option<Size> {
    walk(g, root, g.core(root).status(), cap, false)
}

/// [`size`]; with `part`, an open position is an end when the tree has no
/// moves of it, and the cap ends the walk.
fn walk(g: &dyn GraphRead, root: PosId, win: Status, cap: usize, part: bool) -> Option<Size> {
    let n = g.len();
    let mut least = false;
    let (mut seen, mut todo, mut ends) = (HashSet::from([root]), vec![root], BTreeMap::new());
    let mut kids: Vec<Edge> = Vec::new();
    while let Some(id) = todo.pop() {
        let c = g.core(id);
        kids.clear();
        if c.closure() == Closure::Minimax || (part && c.is_open()) {
            g.children(id, &mut kids);
        }
        if kids.iter().any(|e| e.child.0 >= n) {
            return None;
        }
        if part && c.status() != win && (kids.is_empty() || !c.is_open()) {
            least = true;
            *ends.entry("open".into()).or_default() += 1;
            continue;
        }
        if kids.is_empty() {
            let k = if c.closure() == Closure::Tb { "tb".into() } else { c.mate().map_or("?".into(), |m| m.to_string()) };
            *ends.entry(k).or_default() += 1;
            continue;
        }
        if part && c.is_open() {
            least = true;
            if c.black_to_move() != (win == Status::WhiteWin) {
                let sign = if win == Status::WhiteWin { 1 } else { -1 };
                let worth = |e: &Edge| {
                    let k = g.core(e.child);
                    match k.status() {
                        s if s == win => 100_000 - i32::from(k.mate().unwrap_or(u16::MAX).min(9_999)),
                        Status::Unknown => sign * k.backed().or(k.eval()).map_or(-sign * 20_000, i32::from),
                        _ => -100_000,
                    }
                };
                kids = vec![*kids.iter().max_by_key(|e| worth(e))?];
            }
        } else if c.lost_to_move() {
            if kids.iter().any(|e| g.core(e.child).status() != win) {
                return None;
            }
        } else {
            let best =
                kids.iter().filter(|e| g.core(e.child).status() == win).min_by_key(|e| g.core(e.child).mate().unwrap_or(u16::MAX))?;
            kids = vec![*best];
        }
        for e in &kids {
            if seen.insert(e.child) {
                if seen.len() > cap {
                    return part.then_some(Size { positions: seen.len() as u64, least: true, ends });
                }
                todo.push(e.child);
            }
        }
    }
    Some(Size { positions: seen.len() as u64, least, ends })
}

/// `--leaves`: what is open below `root`; `best`: of White's moves only the one
/// with the best eval.  The walk stops at `end`.
fn leaves(v: &View<'_>, root: PosId, best: bool, want: usize, seed: u64, end: Instant) -> serde_json::Value {
    let n = v.len();
    let mut seen = vec![0u64; (n / 64 + 1) as usize];
    let fresh = |id: PosId, seen: &mut Vec<u64>| {
        let (w, bit) = ((id.0 / 64) as usize, 1u64 << (id.0 % 64));
        let new = seen[w] & bit == 0;
        seen[w] |= bit;
        new
    };
    fresh(root, &mut seen);
    let (mut level, mut plies, mut whole) = (vec![root], 0u32, true);
    // By side to move, White's first: open, never opened, never opened and never searched.
    let (mut open, mut ends, mut raw, mut solved) = ([0u64; 2], [0u64; 2], [0u64; 2], 0u64);
    let mut by_ply: Vec<[u64; 2]> = Vec::new();
    let mut kept: [Vec<(PosId, u32)>; 2] = [Vec::new(), Vec::new()];
    let mut rng = seed | 1;
    let mut kids: Vec<Edge> = Vec::new();
    while !level.is_empty() && whole {
        let mut next = Vec::new();
        by_ply.push([0; 2]);
        for (i, id) in level.iter().enumerate() {
            if i % 1_024 == 0 && Instant::now() >= end {
                whole = false;
                break;
            }
            let b = usize::from(v.core(*id).black_to_move());
            open[b] += 1;
            by_ply[plies as usize][0] += 1;
            kids.clear();
            v.children(*id, &mut kids);
            kids.retain(|e| e.child.0 < n);
            let value = |k: PosId| {
                let c = v.core(k);
                c.backed().or(c.eval())
            };
            let mut go: Vec<PosId> = Vec::new();
            for e in &kids {
                if v.core(e.child).is_open() {
                    go.push(e.child);
                } else if fresh(e.child, &mut seen) {
                    solved += 1;
                }
            }
            if best && b == 0 {
                go = go.iter().filter_map(|k| Some((value(*k)?, *k))).max_by_key(|x| x.0).map(|x| x.1).into_iter().collect();
            }
            if go.is_empty() {
                ends[b] += 1;
                by_ply[plies as usize][1] += 1;
                raw[b] += u64::from(unsearched(v, *id));
                // Each of them is kept with the same chance.
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                if kept[b].len() < want {
                    kept[b].push((*id, plies));
                } else if let Some(slot) = kept[b].get_mut((rng % ends[b]) as usize) {
                    *slot = (*id, plies);
                }
            }
            for k in go {
                if fresh(k, &mut seen) {
                    next.push(k);
                }
            }
        }
        plies += 1;
        level = next;
    }
    let sample = kept.map(|k| k.iter().map(|(id, ply)| json!([v.fen(*id), ply])).collect::<Vec<_>>());
    json!({"best_only": best, "whole": whole, "open_white_black": open, "ends_white_black": ends, "never_searched_white_black": raw,
        "solved_below": solved, "by_ply_open_and_ends": by_ply, "sample_white": sample[0], "sample_black": sample[1]})
}

/// `--unsearched`: open, no eval and no search of its own.
fn unsearched(v: &View<'_>, id: PosId) -> bool {
    let c = v.core(id);
    c.is_open() && c.eval().is_none() && v.ext(id).is_none_or(|x| x.nodes_invested == 0 && x.visits == 0)
}

/// The winning moves of `id` with an ordinary eval of their own search, each
/// with its size; `None`: fewer than two.
fn choices(v: &View<'_>, id: PosId, cap: usize) -> Option<serde_json::Value> {
    let c = v.core(id);
    if matches!(c.status(), Status::Draw) {
        return None;
    }
    let win = if c.black_to_move() { Status::BlackWin } else { Status::WhiteWin };
    let mut kids = Vec::new();
    v.children(id, &mut kids);
    let mut out = Vec::new();
    for e in kids.iter().filter(|e| e.child.0 < v.len()) {
        let k = v.core(e.child);
        let Some(cp) = k.eval().map(|x| if win == Status::WhiteWin { i32::from(x) } else { -i32::from(x) }) else { continue };
        if k.status() != win || !(100..9_000).contains(&cp) || v.ext(e.child).is_none_or(|x| x.nodes_invested == 0) {
            continue;
        }
        let (Some(s), Some(fen)) = (size(v, e.child, cap), v.fen(e.child)) else { continue };
        out.push(json!({"fen": fen, "eval": cp, "mate": k.mate(), "how": format!("{:?}", k.closure()), "positions": s.positions, "ends": s.ends}));
    }
    (out.len() > 1).then(|| json!({"fen": v.fen(id), "moves": out}))
}

/// Men of a packed position by code (`.PNBRQK..pnbrqk.`) and the files of the
/// pawns, White's first; `None`: kept as text.
fn men(fen: &[u8]) -> Option<([u8; 16], [Vec<u8>; 2])> {
    let (mut n, mut files) = ([0u8; 16], [Vec::new(), Vec::new()]);
    if fen[0] != 1 {
        return None;
    }
    for at in 0..64 {
        let c = (fen[4 + at / 2] >> ((at % 2) * 4)) & 15;
        n[usize::from(c)] += 1;
        if c == 1 || c == 9 {
            files[usize::from(c == 9)].push(b'a' + (at % 8) as u8);
        }
    }
    files.iter_mut().for_each(|f| f.sort_unstable());
    Some((n, files))
}

/// `KPPPvKBP`, as the tables are called.
fn material(n: &[u8; 16]) -> String {
    let side = |o: usize| {
        [(6, "K"), (5, "Q"), (4, "R"), (3, "B"), (2, "N"), (1, "P")]
            .iter()
            .map(|(c, l)| l.repeat(usize::from(n[c + o])))
            .collect::<String>()
    };
    format!("{}v{}", side(0), side(8))
}

/// `--sisters`: a line for one position.  Evals from White's side; `best`: the
/// best of the other moves for the side to move before it.
fn sisters(v: &View<'_>, id: PosId) -> serde_json::Value {
    let eval = |id: PosId| {
        let c = v.core(id);
        match c.status() {
            Status::WhiteWin => Some(10_000),
            Status::BlackWin => Some(-10_000),
            Status::Draw => Some(0),
            Status::Unknown => c.backed().or(c.eval()).map(i32::from),
        }
    };
    let (mut up, mut before) = (Vec::new(), Vec::new());
    v.parents(id, &mut up);
    for p in up.iter().filter(|p| p.0 < v.len() && v.core(**p).is_open()) {
        let black = v.core(*p).black_to_move();
        let mut kids = Vec::new();
        v.children(*p, &mut kids);
        let others = kids.iter().filter(|e| e.child != id && e.child.0 < v.len()).filter_map(|e| eval(e.child));
        before.push(json!({"black": black, "moves": kids.len(), "best": if black { others.min() } else { others.max() }}));
    }
    let c = v.core(id);
    json!({"status": c.status().v1(), "how": c.closure().v1(), "own": c.eval(), "now": eval(id), "mate": c.mate(), "before": before})
}

/// The last line of a stored search (White's side), as the entropy reads it
/// for a reply that nobody searched.
fn last_line(v: &View<'_>, id: PosId) -> Option<i32> {
    let blob = v.ext(id).filter(|e| !e.analysis.is_none()).and_then(|e| v.blob(e.analysis))?;
    let lines: serde_json::Value = serde_json::from_slice(&blob).ok()?;
    let line = lines.as_array()?.iter().rev().find(|l| l.is_object() && !l["prior_pass"].as_bool().unwrap_or(false))?;
    line["eval_cp"].as_f64().map(|x| x as i32).or_else(|| {
        let m = line["mate"].as_i64()?;
        let n = m.unsigned_abs().min(9_999) as i32;
        Some(if m > 0 { 10_000 - n } else { n - 10_000 })
    })
}

/// What the tree holds below `root`, nearest first, up to `cap` positions:
/// `[Black to move, 0 open 1 White wins 2 other, own eval, best known eval,
/// pieces, searches, moves missing in the tree, eval of a reply nobody
/// searched, [moves], material (P 1, N B 3, R 5, Q 9), its id]`.  A position at the edge of the cap has no moves here
/// (`null`).  `None`: fewer than `least` searches.
fn below(v: &View<'_>, root: PosId, cap: usize, least: usize) -> Option<serde_json::Value> {
    let (mut ids, mut at) = (vec![root], std::collections::HashMap::from([(root, 0usize)]));
    let (mut out, mut searched, mut kids) = (Vec::new(), 0, Vec::new());
    let mut i = 0;
    while i < ids.len() {
        let id = ids[i];
        i += 1;
        let c = v.core(id);
        let status = match c.status() {
            Status::Unknown => 0,
            Status::WhiteWin => 1,
            _ => 2,
        };
        let known = c.backed().or(c.eval());
        let visits = v.ext(id).map_or(0, |x| x.visits);
        searched += usize::from(visits > 0);
        if status != 0 {
            out.push(json!([u8::from(c.black_to_move()), status, c.eval(), known, null, visits]));
            continue;
        }
        kids.clear();
        v.children(id, &mut kids);
        kids.retain(|e| e.child.0 < v.len());
        let pieces = v.fen(id).map(|f| f.bytes().take_while(|b| *b != b' ').filter(u8::is_ascii_alphabetic).count());
        let material = v.fen(id).map(|f| {
            let worth = |b: u8| match b.to_ascii_lowercase() {
                b'p' => 1,
                b'n' | b'b' => 3,
                b'r' => 5,
                b'q' => 9,
                _ => 0,
            };
            f.bytes().take_while(|b| *b != b' ').map(worth).sum::<u32>()
        });
        if ids.len() + kids.len() > cap && !kids.is_empty() {
            out.push(json!([u8::from(c.black_to_move()), 0, c.eval(), known, pieces, visits, 0, null, null, material, id.0]));
            continue;
        }
        let mut moves = Vec::with_capacity(kids.len());
        for e in &kids {
            let n = ids.len();
            let k = *at.entry(e.child).or_insert(n);
            if k == n {
                ids.push(e.child);
            }
            moves.push(k);
        }
        let missing = if c.expanded() || kids.is_empty() {
            0
        } else {
            v.fen(id).and_then(|f| av2_chess::legal_moves(&f).ok()).map_or(0, |m| m.len().saturating_sub(kids.len()))
        };
        let open = missing > 0 || kids.iter().any(|e| v.core(e.child).is_open() && v.ext(e.child).is_none_or(|x| x.visits == 0));
        let fallback = (c.black_to_move() && open).then(|| last_line(v, id)).flatten();
        out.push(json!([u8::from(c.black_to_move()), 0, c.eval(), known, pieces, visits, missing, fallback, moves, material, id.0]));
    }
    (searched >= least).then(|| json!({"fen": v.fen(root), "nodes": out}))
}

/// What `--as-of` knows of the time since the moment it looks at.
struct Since {
    closed: Vec<u64>,
    searched: Vec<u64>,
    max: u64,
}

impl Since {
    fn read(dir: &std::path::Path) -> Since {
        let words = |f: &str| -> Vec<u64> {
            let b = std::fs::read(dir.join(f)).unwrap_or_else(|e| die(&format!("{f}: {e}")));
            b.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().expect("eight bytes"))).collect()
        };
        let max = std::fs::read_to_string(dir.join("max")).ok().and_then(|s| s.trim().parse().ok()).unwrap_or_else(|| die("no `max`"));
        Since { closed: words("closed"), searched: words("searched"), max }
    }

    /// Whether the position was solved since; for one that is solved now.
    fn solved(&self, v: &View<'_>, id: PosId) -> bool {
        let first = v.fen(id).and_then(|f| u64::from_str_radix(&Key::of_canonical_fen(&f).to_hex()[..16], 16).ok());
        first.is_some_and(|k| self.closed.binary_search(&k).is_ok())
    }

    fn open(&self, v: &View<'_>, id: PosId) -> bool {
        id.0 <= self.max && (v.core(id).is_open() || self.solved(v, id))
    }

    fn searches(&self, id: PosId) -> usize {
        let from = self.searched.partition_point(|x| *x < id.0);
        self.searched[from..].iter().take_while(|x| **x == id.0).count()
    }
}

/// Everything below `root`, through what was solved since: a row each,
/// `[Black to move, state, own eval, pieces, searches, of them since, moves
/// missing in the tree, eval of the last line, [moves]]`.  State: 0 open, 1 White
/// wins, 2 other, as it is now; +3 when it was solved at the moment already;
/// +6 when it was not in the tree yet.  `None` over `cap` positions.
fn as_of(v: &View<'_>, s: &Since, root: PosId, cap: usize) -> Option<serde_json::Value> {
    let (mut ids, mut at) = (vec![root], std::collections::HashMap::from([(root, 0usize)]));
    let (mut out, mut kids) = (Vec::new(), Vec::new());
    let mut i = 0;
    while i < ids.len() {
        let id = ids[i];
        i += 1;
        let c = v.core(id);
        let now = match c.status() {
            Status::Unknown => 0,
            Status::WhiteWin => 1,
            _ => 2,
        };
        let (new, then) = (id.0 > s.max, now == 0 || s.solved(v, id));
        let state = now
            + if new {
                6
            } else if then {
                0
            } else {
                3
            };
        if !then {
            out.push(json!([u8::from(c.black_to_move()), state]));
            continue;
        }
        kids.clear();
        v.children(id, &mut kids);
        kids.retain(|e| e.child.0 < v.len());
        let mut moves = Vec::with_capacity(kids.len());
        for e in &kids {
            let n = ids.len();
            let k = *at.entry(e.child).or_insert(n);
            if k == n {
                ids.push(e.child);
            }
            moves.push(k);
        }
        if ids.len() > cap {
            return None;
        }
        let fen = v.fen(id);
        let pieces = fen.as_ref().map(|f| f.bytes().take_while(|b| *b != b' ').filter(u8::is_ascii_alphabetic).count());
        let missing = if c.expanded() || kids.is_empty() {
            0
        } else {
            fen.as_ref().and_then(|f| av2_chess::legal_moves(f).ok()).map_or(0, |m| m.len().saturating_sub(kids.len()))
        };
        let visits = v.ext(id).map_or(0, |x| x.visits);
        let last = c.black_to_move().then(|| last_line(v, id)).flatten();
        out.push(json!([u8::from(c.black_to_move()), state, c.eval(), pieces, visits, s.searches(id), missing, last, moves]));
    }
    let all: Vec<u64> = ids.iter().map(|x| x.0).collect();
    Some(json!({"id": root.0, "fen": v.fen(root), "nodes": out, "ids": all}))
}

/// `--as-of`: see the top of the file.
fn then(v: &View<'_>, a: &Args) {
    let s = Since::read(&a.path("as-of"));
    let (want, cap, up) = (a.n("want", 1_000), a.n("cap", 12_000) as usize, a.n("up", 8));
    // Only White's positions with two or more moves to choose from: those that were solved since, or with `--two` those that are open now.
    let two = a.get("two").is_some();
    let solved = two || a.get("solved").is_some();
    let fits = |id: PosId| {
        let c = v.core(id);
        if c.black_to_move() || if two { !c.is_open() } else { c.status() != Status::WhiteWin || !s.solved(v, id) } {
            return false;
        }
        let mut kids = Vec::new();
        v.children(id, &mut kids);
        kids.iter().filter(|e| e.child.0 < v.len() && v.core(e.child).eval().is_some() && s.open(v, e.child)).count() >= 2
    };
    let end = Instant::now() + Duration::from_secs(60 * a.n("minutes", 6));
    let (mut seen, mut got, mut over, mut none) = (HashSet::new(), 0u64, 0u64, 0u64);
    for (n, id) in std::io::stdin().lines().map_while(Result::ok).filter_map(|l| l.trim().parse::<u64>().ok()).enumerate() {
        if got >= want || Instant::now() >= end {
            break;
        }
        let (mut at, mut z) = (PosId(id), (n as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut best = (id < v.len() && s.open(v, at)).then_some(at);
        let mut fit: Vec<PosId> = best.filter(|r| solved && fits(*r)).into_iter().collect();
        for _ in 0..if solved { up } else { (z >> 32) % (up + 1) } {
            let mut parents = Vec::new();
            v.parents(at, &mut parents);
            parents.retain(|p| p.0 < v.len() && s.open(v, *p));
            if parents.is_empty() {
                break;
            }
            z = (z ^ (z >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            at = parents[(z >> 33) as usize % parents.len()];
            best = Some(at);
            if solved && fits(at) {
                fit.push(at);
            }
        }
        if solved {
            best = (!fit.is_empty()).then(|| fit[(z >> 17) as usize % fit.len()]);
        }
        let Some(root) = best.filter(|r| seen.insert(*r)) else {
            none += 1;
            continue;
        };
        match as_of(v, &s, root, cap) {
            Some(line) => {
                got += 1;
                println!("{line}");
            }
            None => over += 1,
        }
    }
    eprintln!("{}", json!({"positions": got, "over_the_cap": over, "none_or_twice": none}));
}

/// What a walk with these windows meets, and what it would send.
fn window(v: &View<'_>, root: PosId, new: &HashSet<PosId>, white: i32, black: i32, cap: usize, end: Instant) -> serde_json::Value {
    let known = |id: PosId| {
        let c = v.core(id);
        c.backed().or(c.eval()).map(i32::from)
    };
    let searched = |id: PosId| v.ext(id).is_some_and(|x| x.visits > 0);
    let (mut seen, mut level) = (HashSet::from([root]), vec![root]);
    let (mut sides, mut old, mut replies, mut gray, mut leaves) = ([0u64; 2], [0u64; 2], 0u64, HashSet::new(), 0u64);
    let (mut plies, mut kids, mut whole) = (0, Vec::new(), true);
    // Replies the old net searched, up to 1, 2 and 3 pawns worse, followed or not.
    let mut again = [HashSet::new(), HashSet::new(), HashSet::new()];
    while !level.is_empty() {
        let mut next = Vec::new();
        for id in level {
            if seen.len() >= cap || Instant::now() >= end {
                whole = false;
                break;
            }
            let c = v.core(id);
            let b = usize::from(c.black_to_move());
            sides[b] += 1;
            let was_old = searched(id) && !new.contains(&id);
            old[b] += u64::from(was_old);
            kids.clear();
            v.children(id, &mut kids);
            kids.retain(|e| e.child.0 < v.len());
            if b == 1 && was_old {
                let missing = if c.expanded() || kids.is_empty() {
                    0
                } else {
                    v.fen(id).and_then(|f| av2_chess::legal_moves(&f).ok()).map_or(0, |m| m.len().saturating_sub(kids.len()))
                };
                replies += (missing + kids.iter().filter(|e| v.core(e.child).is_open() && !searched(e.child)).count()) as u64;
            }
            let open: Vec<(i32, PosId)> =
                kids.iter().filter(|e| v.core(e.child).is_open()).filter_map(|e| Some((known(e.child)?, e.child))).collect();
            let best = if b == 1 { open.iter().map(|x| x.0).min() } else { open.iter().map(|x| x.0).max() };
            let Some(best) = best else {
                leaves += 1;
                continue;
            };
            for (e, k) in open {
                if b == 1 && searched(k) && !new.contains(&k) {
                    for (i, set) in again.iter_mut().enumerate() {
                        if e - best <= 100 * (i as i32 + 1) {
                            set.insert(k);
                        }
                    }
                }
                if (e - best).abs() > if b == 1 { black } else { white } {
                    continue;
                }
                if b == 0 && !searched(k) {
                    gray.insert(k);
                }
                if seen.insert(k) {
                    next.push(k);
                }
            }
        }
        if !whole {
            break;
        }
        plies += 1;
        level = next;
    }
    json!({"white": white, "black": black, "whole": whole, "plies": plies, "white_to_move": sides[0], "black_to_move": sides[1], "old_net_white": old[0],
        "old_net_black": old[1], "replies_to_send": replies, "gray_moves_to_send": gray.len(), "ends": leaves, "old_replies_within_100_200_300": again.map(|s| s.len())})
}

/// The open positions up to `up` moves before `from`, each once, in an order
/// that depends on nothing but the ids.
fn before(v: &View<'_>, from: Vec<PosId>, up: u64) -> Vec<PosId> {
    let mut seen: HashSet<PosId> = from.iter().copied().collect();
    let (mut level, mut out, mut parents) = (from, Vec::new(), Vec::new());
    for _ in 0..up {
        let mut next = Vec::new();
        for id in level {
            parents.clear();
            v.parents(id, &mut parents);
            for p in parents.iter().filter(|p| p.0 < v.len() && v.core(**p).is_open()) {
                if seen.insert(*p) {
                    next.push(*p);
                }
            }
        }
        out.extend_from_slice(&next);
        level = next;
    }
    out.sort_by_key(|id| id.0.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    out
}

fn endings(v: &View<'_>) {
    let (mut by, mut shape, mut open, mut won, mut text) =
        (BTreeMap::<String, u64>::new(), BTreeMap::<String, u64>::new(), 0u64, 0u64, 0u64);
    for i in 0..v.len() {
        let id = PosId(i);
        let Some((n, files)) = men(&v.packed_fen(i).0) else {
            text += 1;
            continue;
        };
        let all: u8 = n[1..].iter().sum();
        let minor = n[10] + n[11];
        let ours = all >= 7 && n[1] > 0 && n[2] + n[3] + n[4] + n[5] == 0 && n[12] + n[13] == 0 && minor <= 2;
        if !ours && all != 7 {
            continue;
        }
        let c = v.core(id);
        if all == 7 && c.is_open() {
            let m = material(&n);
            *shape.entry(format!("{m} {}/{}", String::from_utf8_lossy(&files[0]), String::from_utf8_lossy(&files[1]))).or_default() += 1;
            *by.entry(m).or_default() += 1;
        }
        if ours && c.is_open() {
            open += 1;
        }
        if ours && c.status() == Status::WhiteWin {
            let Some(fen) = v.fen(id) else { continue };
            let mut kids = Vec::new();
            if !c.black_to_move() {
                v.children(id, &mut kids);
            }
            let best = kids
                .iter()
                .filter(|e| e.child.0 < v.len() && v.core(e.child).status() == Status::WhiteWin)
                .min_by_key(|e| v.core(e.child).mate().unwrap_or(u16::MAX));
            won += 1;
            println!("{fen};{};{}", best.map_or(String::new(), |e| e.mv.to_uci()), c.mate().map_or(String::new(), |m| m.to_string()));
        }
    }
    let top = |m: BTreeMap<String, u64>, n: usize| {
        let mut l: Vec<_> = m.into_iter().collect();
        l.sort_by_key(|(k, c)| (std::cmp::Reverse(*c), k.clone()));
        let (kinds, sum) = (l.len(), l.iter().map(|x| x.1).sum::<u64>());
        l.truncate(n);
        json!({"kinds": kinds, "positions": sum, "most": l})
    };
    eprintln!(
        "{}",
        json!({"won": won, "open_of_this_kind": open, "kept_as_text": text, "open_7_men": top(by, 60), "open_7_men_by_pawn_files": top(shape, 5_000)})
    );
}

/// `--seven` (Max, 29-Dec-2026): every open position of 7 men (`--men N`: of N),
/// and the solved ones with three white pawns against a bishop and a pawn:
/// `fen;who`.
fn seven(v: &View<'_>, many: u8) {
    use std::io::Write;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for i in 0..v.len() {
        let Some((n, _)) = men(&v.packed_fen(i).0) else { continue };
        if n[1..].iter().sum::<u8>() != many {
            continue;
        }
        let c = v.core(PosId(i));
        let ours = many == 7 && n[1] == 3 && n[2..=5].iter().sum::<u8>() == 0 && material(&n) == "KPPPvKBP";
        if !c.is_open() && !ours {
            continue;
        }
        let who = match c.status() {
            Status::WhiteWin => "W",
            Status::Draw => "D",
            Status::BlackWin => "B",
            _ => "?",
        };
        if let Some(fen) = v.fen(PosId(i)) {
            let _ = writeln!(out, "{fen};{who}");
        }
    }
}

/// `--reach` (Max, 29-Dec-2026): every open position of 8 to 10 men that
/// still has what three white pawns on a, g and h against a bishop and a b
/// pawn need, or its mirror image: `fen;eval`.
fn reach(v: &View<'_>) {
    use std::io::Write;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for i in 0..v.len() {
        let c = v.core(PosId(i));
        if !c.is_open() {
            continue;
        }
        let Some((n, _)) = men(&v.packed_fen(i).0) else { continue };
        if !(8..=10).contains(&n[1..].iter().sum::<u8>()) {
            continue;
        }
        let Some(fen) = v.fen(PosId(i)) else { continue };
        let (mut white, mut black, mut bishop) = ([0u8; 8], [0u8; 8], false);
        for row in fen.split(' ').next().unwrap_or_default().split('/') {
            let mut file = 0;
            for ch in row.chars() {
                match ch {
                    '1'..='8' => file += ch as usize - '0' as usize,
                    _ => {
                        match ch {
                            'P' => white[file] += 1,
                            'p' => black[file] += 1,
                            'b' => bishop = true,
                            _ => {}
                        }
                        file += 1;
                    }
                }
            }
        }
        let this = white[0] > 0 && white[6] > 0 && white[7] > 0 && black[1] > 0;
        let mirror = white[7] > 0 && white[1] > 0 && white[0] > 0 && black[6] > 0;
        if bishop && (this || mirror) {
            let _ = writeln!(out, "{fen};{}", c.eval_cp);
        }
    }
}

/// The replies in the tree.
fn replies(v: &View<'_>, id: PosId) -> Vec<Edge> {
    let mut k = Vec::new();
    v.children(id, &mut k);
    k.retain(|e| e.child.0 < v.len());
    k
}

/// All the legal moves are in the tree and each satisfies `good`.
fn every(v: &View<'_>, id: PosId, good: &dyn Fn(PosId) -> bool) -> bool {
    let k = replies(v, id);
    !k.is_empty()
        && k.iter().all(|e| good(e.child))
        && v.fen(id).and_then(|f| av2_chess::legal_moves(&f).ok()).is_some_and(|m| m.len() == k.len())
}

/// White wins `set` (or cannot win it): adds what follows above it by the
/// moves alone, and says how many a ply.
fn climb(v: &View<'_>, set: &mut HashSet<PosId>, white: bool) -> Vec<usize> {
    let (mut level, mut plies) = (set.iter().copied().collect::<Vec<_>>(), Vec::new());
    while !level.is_empty() {
        let mut next = Vec::new();
        for id in level {
            let mut up = Vec::new();
            v.parents(id, &mut up);
            for p in up {
                if p.0 >= v.len() || set.contains(&p) || !v.core(p).is_open() {
                    continue;
                }
                let mover_wants = v.core(p).black_to_move() != white;
                let follows = mover_wants
                    || every(v, p, &|c| {
                        let s = v.core(c).status();
                        set.contains(&c) || if white { s == Status::WhiteWin } else { matches!(s, Status::Draw | Status::BlackWin) }
                    });
                if follows {
                    set.insert(p);
                    next.push(p);
                }
            }
        }
        plies.push(next.len());
        level = next;
    }
    plies
}

/// How many positions White wins when it wins these.
fn gain(v: &View<'_>, ids: &[PosId]) -> usize {
    let mut set: HashSet<PosId> = ids.iter().copied().collect();
    climb(v, &mut set, true);
    set.len()
}

/// `--pawns`.
fn pawns(v: &View<'_>) {
    use std::io::Write;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let mut by = BTreeMap::<u8, [u64; 2]>::new();
    for i in 0..v.len() {
        let Some((n, _)) = men(&v.packed_fen(i).0) else { continue };
        let all: u8 = n[1..].iter().sum();
        if all < 7 || n[2..=5].iter().sum::<u8>() + n[10..=13].iter().sum::<u8>() > 0 {
            continue;
        }
        let open = v.core(PosId(i)).is_open();
        by.entry(all).or_default()[usize::from(open)] += 1;
        if open && let Some(fen) = v.fen(PosId(i)) {
            let _ = writeln!(out, "{fen};{all}");
        }
    }
    eprintln!("{}", json!({"by_men_solved_and_open": by}));
}

/// The value the pages would show, or none.
fn shown(v: &View<'_>, id: PosId) -> Option<i32> {
    let c = v.core(id);
    c.backed().or(c.eval()).map(i32::from)
}

/// `--last`.
fn last(v: &View<'_>, a: &Args) {
    const FROM: [i32; 5] = [-30_000, 300, 500, 700, 1_000];
    let end = Instant::now() + Duration::from_secs(60 * a.n("minutes", 6));
    let want = a.n("want", 250);
    let (mut x, mut looked, mut full, mut held) = (a.n("seed", 1), 0u64, BTreeMap::<usize, u64>::new(), 0u64);
    let (mut by, mut seen) = (BTreeMap::<String, u64>::new(), HashSet::new());
    while Instant::now() < end {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let window = (z ^ (z >> 31)) % v.len().div_ceil(WINDOW);
        if !seen.insert(window) {
            continue;
        }
        for i in window * WINDOW..((window + 1) * WINDOW).min(v.len()) {
            looked += 1;
            let c = v.core(PosId(i));
            if !c.is_open() || !c.black_to_move() || !c.expanded() {
                continue;
            }
            let kids = replies(v, PosId(i));
            if kids.iter().any(|e| matches!(v.core(e.child).status(), Status::Draw | Status::BlackWin)) {
                held += 1;
                continue;
            }
            let left: std::collections::BTreeSet<PosId> = kids.iter().map(|e| e.child).filter(|k| v.core(*k).is_open()).collect();
            *full.entry(left.len().min(10)).or_default() += 1;
            if left.is_empty() || left.len() > 2 {
                continue;
            }
            let evals: Vec<_> = left.iter().map(|k| shown(v, *k)).collect();
            let kind = match evals.iter().copied().collect::<Option<Vec<i32>>>().and_then(|e| e.into_iter().min()) {
                None => format!("{} left, one without eval", left.len()),
                Some(e) => format!("{} left, {}", left.len(), FROM.iter().rposition(|&lo| e >= lo).unwrap_or(0)),
            };
            let n = by.entry(kind.clone()).or_default();
            *n += 1;
            if *n > want {
                continue;
            }
            let of = |k: &PosId| {
                let x = v.ext(*k);
                json!({"fen": v.fen(*k), "eval": shown(v, *k), "visits": x.as_ref().map_or(0, |x| x.visits), "nodes": x.as_ref().map_or(0, |x| x.nodes_invested),
                    "gain": gain(v, &[*k])})
            };
            let ids: Vec<PosId> = left.iter().copied().collect();
            println!(
                "{}",
                json!({"kind": kind, "fen": v.fen(PosId(i)), "eval": shown(v, PosId(i)), "left": ids.iter().map(of).collect::<Vec<_>>(), "all": gain(v, &ids)})
            );
        }
    }
    eprintln!(
        "{}",
        json!({"tree": v.len(), "looked": looked, "with_a_draw_or_loss": held, "by_open_replies": full, "one_or_two_left": by, "bands_from": FROM})
    );
}

/// `--held`: what the list "Unsearched replies" says of a position with Black
/// to move (av2-queue `held::held_rows`): the kind and how many searches.
fn waits(v: &View<'_>, id: PosId, c: &av2_model::Core) -> Option<(usize, i32, Vec<PosId>)> {
    let value = c.backed().map(i32::from)?;
    let show = av2_rules::backed::showcase_from_graph(v, id);
    let hold = av2_rules::backed::held_value(c, &show, av2_rules::config::three_rules()).or(c.eval().map(i32::from));
    if hold != Some(value) {
        return None;
    }
    let kids = av2_rules::backed::children_of(v, id, &mut Vec::new());
    let missing: Vec<PosId> = kids.iter().filter(|k| k.value.is_none()).map(|k| k.id).collect();
    let best = kids.iter().filter_map(|k| k.value).min().filter(|best| *best > value)?;
    if c.expanded() && missing.is_empty() {
        return None;
    }
    let drop = i32::try_from(best - value).unwrap_or(i32::MAX);
    if v.ext(id).is_none_or(|x| x.visits == 0) {
        return Some((2, drop, vec![id]));
    }
    Some(match kids.iter().find(|k| k.mv == c.best_move) {
        Some(k) if k.value.is_none() => (1, drop, vec![k.id]),
        _ => (0, drop, missing),
    })
}

/// What holds back how much: positions and searches by the drop in centipawns.
const DROPS: [i32; 7] = [1, 20, 50, 100, 200, 400, 1_000];

/// `--held-list FILE`: every position of the tree that waits, once, `drop kind
/// value key of each reply ...` a line, from a drop of `--least` on.
fn held_list(v: &View<'_>, least: i32, from: u64, file: &str) {
    use std::io::Write;
    let mut out = std::io::BufWriter::new(std::fs::File::create(file).unwrap_or_else(|e| die(&e.to_string())));
    let mut n = [[0u64; 2]; DROPS.len()];
    for i in from..v.len() {
        if i % (1 << 24) == 0 {
            let _ = out.flush();
            eprintln!("at {i}");
        }
        let c = v.core(PosId(i));
        if !c.is_open() || !c.black_to_move() || !c.flag(av2_model::record::F_REACHABLE) {
            continue;
        }
        let Some((kind, drop, ids)) = waits(v, PosId(i), &c) else { continue };
        let band = DROPS.iter().rposition(|&d| drop >= d).unwrap_or(0);
        n[band][0] += 1;
        n[band][1] += ids.len() as u64;
        if drop >= least {
            let _ = write!(out, "{drop} {kind} {}", c.backed().map_or(0, i32::from));
            for fen in ids.iter().filter_map(|id| v.fen(*id)) {
                let _ = write!(out, " {}", Key::of_canonical_fen(&fen).to_hex());
            }
            let _ = writeln!(out);
        }
    }
    let _ = out.flush();
    eprintln!("{}", json!({"tree": v.len(), "from_a_drop_of": DROPS, "positions_and_searches": n}));
}
/// Positions and searches of each kind.
fn kinds(n: &[[u64; 2]; 3]) -> serde_json::Value {
    let of = |k: usize| json!({"positions": n[k][0], "replies": n[k][1]});
    json!({"best": of(0), "first": of(1), "never": of(2)})
}

/// `--held`.
fn held(v: &View<'_>, root: PosId, white: &[i32], cap: usize, seconds: u64) {
    let end = Instant::now() + Duration::from_secs(seconds);
    let (mut x, mut looked, mut black, mut n) = (1u64, 0u64, 0u64, [[0u64; 2]; 3]);
    let mut drops = [[0u64; 2]; DROPS.len()];
    while Instant::now() < end {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let window = (z ^ (z >> 31)) % v.len().div_ceil(WINDOW);
        for i in window * WINDOW..((window + 1) * WINDOW).min(v.len()) {
            looked += 1;
            let c = v.core(PosId(i));
            if !c.is_open() || !c.black_to_move() || !c.flag(av2_model::record::F_REACHABLE) {
                continue;
            }
            black += 1;
            if let Some((kind, drop, ids)) = waits(v, PosId(i), &c) {
                n[kind][0] += 1;
                n[kind][1] += ids.len() as u64;
                let band = DROPS.iter().rposition(|&d| drop >= d).unwrap_or(0);
                drops[band][0] += 1;
                drops[band][1] += ids.len() as u64;
            }
        }
    }
    println!(
        "{}",
        json!({"tree": v.len(), "looked": looked, "open_black_to_move": black, "waiting": kinds(&n), "from_a_drop_of": DROPS, "positions_and_searches": drops})
    );
    for &by in white {
        let end = Instant::now() + Duration::from_secs(seconds);
        let (mut seen, mut level, mut n, mut plies) = (HashSet::from([root]), vec![root], [[0u64; 2]; 3], 0);
        let mut near = [[0u64; 2]; 3];
        while !level.is_empty() && seen.len() < cap && Instant::now() < end {
            let mut next = Vec::new();
            for id in level {
                let c = v.core(id);
                if c.black_to_move()
                    && let Some((kind, _, ids)) = waits(v, id, &c)
                {
                    for n in [Some(&mut n), (plies <= 30).then_some(&mut near)].into_iter().flatten() {
                        n[kind][0] += 1;
                        n[kind][1] += ids.len() as u64;
                    }
                }
                let mut kids = Vec::new();
                v.children(id, &mut kids);
                let open: Vec<(i32, PosId)> = kids
                    .iter()
                    .filter(|e| e.child.0 < v.len() && v.core(e.child).is_open())
                    .filter_map(|e| Some((av2_rules::conv::best_known_eval(&v.edge_core(id, e))?.into(), e.child)))
                    .collect();
                let best = open.iter().map(|k| k.0).max().unwrap_or(0);
                next.extend(open.iter().filter(|k| c.black_to_move() || best - k.0 <= by).map(|k| k.1).filter(|k| seen.insert(*k)));
            }
            plies += 1;
            level = next;
        }
        println!(
            "{}",
            json!({"white": by, "whole": level.is_empty(), "plies": plies, "positions": seen.len(), "waiting": kinds(&n), "in_30_plies": kinds(&near)})
        );
    }
}
/// `--main KEY` (math_god, 31-Dec-2026): from KEY down, by the evals the pages
/// show, in the order of what both sides together gave away.  What would be
/// searched when only the ends of the lines count: under a position whose
/// search is the old net's, the moves nobody searched; a black reply without
/// an eval counts as the last line of that search plus 1.
fn main_lines(v: &View<'_>, root: PosId, most: usize, seconds: u64) {
    let end = Instant::now() + Duration::from_secs(seconds);
    let mut queue: Vec<Vec<PosId>> = vec![Vec::new(); most + 1];
    queue[0].push(root);
    let mut seen = HashSet::new();
    // By what was given away: positions, of the old net, open replies without
    // an eval below them, those that fit; White's best, White's others, Black's.
    let mut n = vec![[0u64; 7]; most + 1];
    let mut first: std::collections::HashMap<PosId, (usize, usize)> = std::collections::HashMap::new();
    let (mut ends, mut no_bound, mut done) = (0u64, 0u64, most + 1);
    'walk: for lost in 0..=most {
        while let Some(id) = queue[lost].pop() {
            if !seen.insert(id) {
                continue;
            }
            if Instant::now() >= end {
                done = lost;
                break 'walk;
            }
            let c = v.core(id);
            let old = !c.flag(av2_model::record::F_NEW_NET);
            let black = c.black_to_move();
            n[lost][0] += 1;
            n[lost][1] += u64::from(old);
            let mut edges = Vec::new();
            v.children(id, &mut edges);
            edges.retain(|e| e.child.0 < v.len());
            let (mut known, mut bare) = (Vec::new(), 0u64);
            for e in &edges {
                let k = v.edge_core(id, e);
                match av2_rules::conv::best_known_eval(&k) {
                    Some(x) => known.push((i32::from(x), e.child, k.is_open())),
                    None => bare += u64::from(k.is_open()),
                }
            }
            if black && !c.expanded() {
                let legal = v.fen(id).and_then(|f| av2_chess::legal_moves(&f).ok()).map_or(0, |m| m.len());
                bare += legal.saturating_sub(edges.len()) as u64;
            }
            let bound = if black && bare > 0 {
                av2_rules::backed::showcase_from_graph(v, id)
                    .bound
                    .and_then(|b| i16::try_from(b).ok())
                    .map(|b| i32::from(v.of_search(id, b)) + 1)
            } else {
                None
            };
            let evals = known.iter().map(|k| k.0).chain(bound);
            let Some(best) = (if black { evals.min() } else { evals.max() }) else {
                ends += u64::from(old);
                continue;
            };
            let total = |x: i32| lost + x.abs_diff(best) as usize;
            if black && old && bare > 0 {
                n[lost][2] += bare;
                match bound.map(total) {
                    Some(t) if t <= most => n[t][3] += bare,
                    Some(_) => {}
                    None => no_bound += bare,
                }
            }
            for (x, child, open) in known {
                let t = total(x);
                if !open || t > most {
                    continue;
                }
                if v.ext(child).is_some_and(|x| x.visits > 0) || v.core(child).expanded() {
                    queue[t].push(child);
                } else if old {
                    let kind = if black { 6 } else { 4 + usize::from(t > lost) };
                    let now = first.entry(child).or_insert((t, kind));
                    if t < now.0 {
                        *now = (t, kind);
                    }
                }
            }
        }
    }
    for (t, kind) in first.into_values() {
        n[t][kind] += 1;
    }
    println!("whole up to {}; {} old ends without moves, {} replies under a search with one line", done as i64 - 1, ends, no_bound);
    println!(
        "given away  positions  of the old net  replies without an eval  of them within  White's best  White's others  Black's with an eval"
    );
    let mut sum = [0u64; 7];
    for (t, row) in n.iter().enumerate().take(done) {
        sum.iter_mut().zip(row).for_each(|(s, x)| *s += x);
        if t % 25 == 0 {
            println!("{t} {sum:?}");
        }
    }
}

/// `--main KEY --rows`: the list itself, by the server's own code
/// (`av2_queue::main_lines`): how many moves up to each step, the first ones,
/// and whether any of them has been searched, is closed or comes twice.
fn main_rows(v: &View<'_>, root: PosId, most: i64, seconds: u64) {
    let (start, end) = (Instant::now(), Instant::now() + Duration::from_secs(seconds));
    let mut walk = av2_queue::held::HeldWalk::new(root.0, av2_queue::held::HELD_MAX_POSITIONS);
    let (mut old, mut absent, mut whole) = (0usize, 0usize, true);
    loop {
        let batch = walk.batch(av2_queue::held::HELD_BATCH);
        if batch.is_empty() {
            break;
        }
        if Instant::now() >= end {
            whole = false;
            break;
        }
        let (step, n) = av2_queue::main_lines::main_step(v, &batch, most);
        (old, absent) = (old + n.old, absent + n.absent);
        walk.absorb(step);
    }
    let positions = walk.positions();
    let rows = walk.into_rows();
    let wrong = rows.iter().filter(|r| !v.core(PosId(r.pos)).is_open() || v.ext(PosId(r.pos)).is_some_and(|x| x.visits > 0)).count();
    let twice = rows.len() - rows.iter().map(|r| r.pos).collect::<HashSet<_>>().len();
    let bare = rows.iter().filter(|r| av2_rules::conv::best_known_eval(&v.core(PosId(r.pos))).is_none()).count();
    println!(
        "{}",
        json!({"limit": most, "whole": whole, "seconds": start.elapsed().as_secs(), "positions": positions, "old": old,
            "absent": absent, "rows": rows.len(), "without_an_eval": bare, "wrong": wrong, "twice": twice})
    );
    for step in (0..=most / 10).step_by(5) {
        println!("up to {:.2}: {}", step as f64 / 10.0, rows.iter().filter(|r| i64::from(r.rank) <= step).count());
    }
    for r in rows.iter().take(8) {
        println!("{} {:?}", r.rank, v.fen(PosId(r.pos)));
    }
}
/// `--any`.
fn any(v: &View<'_>, a: &Args) {
    let end = Instant::now() + Duration::from_secs(60 * a.n("minutes", 3));
    let (lo, hi, want) = (a.n("min-men", 9) as u8, a.n("max-men", 12) as u8, a.n("want", 250));
    let (mut x, mut looked, mut by, mut got) = (a.n("seed", 1), 0u64, BTreeMap::<u8, u64>::new(), BTreeMap::<u8, u64>::new());
    while Instant::now() < end && (lo..=hi).any(|n| got.get(&n).is_none_or(|&g| g < want)) {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let id = PosId((z ^ (z >> 31)) % v.len());
        looked += 1;
        let c = v.core(id);
        let Some(all) = men(&v.packed_fen(id.0).0).filter(|_| c.is_open()).map(|(n, _)| n[1..].iter().sum::<u8>()) else { continue };
        *by.entry(all).or_default() += 1;
        if !(lo..=hi).contains(&all) || got.get(&all).is_some_and(|&g| g >= want) {
            continue;
        }
        *got.entry(all).or_default() += 1;
        let x = v.ext(id);
        println!(
            "{}",
            json!({"fen": v.fen(id), "men": all, "eval": shown(v, id), "own": c.eval(), "black": c.black_to_move(),
                "visits": x.as_ref().map_or(0, |x| x.visits), "nodes": x.as_ref().map_or(0, |x| x.nodes_invested)})
        );
    }
    eprintln!("{}", json!({"tree": v.len(), "looked": looked, "open_by_men": by}));
}

/// `--parents`.
fn parents_of_new(v: &View<'_>, a: &Args) {
    let end = Instant::now() + Duration::from_secs(60 * a.n("minutes", 3));
    let want = a.n("want", 3_000);
    let (mut x, mut looked, mut held, mut got, mut searched) = (a.n("seed", 1), 0u64, 0u64, 0u64, 0u64);
    while Instant::now() < end && got < want {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let id = PosId((z ^ (z >> 31)) % v.len());
        looked += 1;
        let c = v.core(id);
        if !c.is_open() || !c.black_to_move() || !c.expanded() {
            continue;
        }
        let kids = replies(v, id);
        if kids.iter().any(|e| matches!(v.core(e.child).status(), Status::Draw | Status::BlackWin)) {
            held += 1;
            continue;
        }
        let left: Vec<PosId> =
            kids.iter().map(|e| e.child).filter(|k| v.core(*k).is_open()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        let visits = |k: PosId| v.ext(k).map_or(0, |x| x.visits);
        if left.is_empty() || left.iter().all(|k| visits(*k) > 0) {
            searched += 1;
            continue;
        }
        got += 1;
        let men = men(&v.packed_fen(id.0).0).map(|(n, _)| n[1..].iter().sum::<u8>());
        let whole = v.fen(id).and_then(|f| av2_chess::legal_moves(&f).ok()).is_some_and(|m| m.len() == kids.len());
        let of = |k: &PosId| json!({"id": k.0, "fen": v.fen(*k), "visits": visits(*k), "eval": shown(v, *k)});
        println!(
            "{}",
            json!({"id": id.0, "fen": v.fen(id), "men": men, "eval": shown(v, id), "visits": visits(id), "whole": whole, "replies": kids.len(),
                "left": left.iter().map(of).collect::<Vec<_>>(), "all": gain(v, &left)})
        );
    }
    eprintln!(
        "{}",
        json!({"tree": v.len(), "looked": looked, "saved_by_a_reply": held, "all_open_replies_searched": searched, "taken": got})
    );
}

/// The only reply of `id` that is still open, when no other one saves Black.
fn last_open(v: &dyn GraphRead, id: PosId) -> Option<PosId> {
    let c = v.core(id);
    if !c.is_open() || !c.black_to_move() || !c.expanded() {
        return None;
    }
    let mut kids = Vec::new();
    v.children(id, &mut kids);
    let mut left = None;
    for k in kids.iter().map(|e| e.child).filter(|k| k.0 < v.len()) {
        match v.core(k).status() {
            Status::WhiteWin => {}
            Status::Unknown if left.is_none_or(|l| l == k) => left = Some(k),
            _ => return None,
        }
    }
    left
}

/// `--never`.
fn never(v: &View<'_>, least: i32, from: u64) {
    use std::io::Write;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let (mut seen, mut never, mut sizes) = (HashSet::new(), 0u64, [0u64; 5]);
    for i in from..v.len() {
        if i % (1 << 24) == 0 {
            // Where to go on (`--from`) if it is cut.
            let _ = out.flush();
            eprintln!("at {i}");
        }
        let Some(k) = last_open(v, PosId(i)) else { continue };
        let e = shown(v, k).unwrap_or(-32_000);
        if e < least || !seen.insert(k) {
            continue;
        }
        let (visits, nodes) = v.ext(k).map_or((0, 0), |x| (x.visits, x.nodes_invested));
        let n = gain(v, &[k]);
        never += u64::from(visits == 0);
        sizes[(n.ilog10() as usize).min(4)] += 1;
        if let Some(fen) = v.fen(k) {
            let _ = writeln!(out, "{} {e} {visits} {nodes} {n}", Key::of_canonical_fen(&fen).to_hex());
        }
    }
    let _ = out.flush();
    eprintln!("{}", json!({"tree": v.len(), "last_open": seen.len(), "never_searched": never, "solve_1_10_100_1000_10000": sizes}));
}

/// `--claims`.
fn claims(v: &View<'_>, from: u64) {
    use std::io::Write;
    const WIN: i32 = 9_000;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let (mut all, mut sources, mut lost) = (BTreeMap::<String, u64>::new(), BTreeMap::<String, u64>::new(), 0u64);
    let band = |e: i32| if e > av2_rules::bands::TB_TOP { "mate" } else { "tables" };
    for i in from..v.len() {
        if i % (1 << 24) == 0 {
            let _ = out.flush();
            eprintln!("at {i}");
        }
        let id = PosId(i);
        let c = v.core(id);
        if !c.is_open() {
            continue;
        }
        let Some(e) = shown(v, id) else { continue };
        lost += u64::from(e <= -WIN);
        if e < WIN {
            continue;
        }
        let side = if c.black_to_move() { "b" } else { "w" };
        *all.entry(format!("{side} {}", band(e))).or_default() += 1;
        let open: Vec<Option<i32>> = replies(v, id).iter().filter(|k| v.core(k.child).is_open()).map(|k| shown(v, k.child)).collect();
        let wins = open.iter().filter(|e| e.is_some_and(|e| e >= WIN)).count();
        let without = open.iter().filter(|e| e.is_none()).count();
        if if c.black_to_move() { !open.is_empty() && wins == open.len() } else { wins > 0 } {
            continue;
        }
        let own = c.eval().map(i32::from);
        let (visits, nodes) = v.ext(id).map_or((0, 0), |x| (x.visits, x.nodes_invested));
        let why = match own {
            Some(o) if o >= WIN => "own",
            _ if c.black_to_move() && wins + without == open.len() => "unsearched",
            _ => "other",
        };
        *sources.entry(format!("{side} {} {why} {}", band(e), visits.min(3))).or_default() += 1;
        if let Some(fen) = v.fen(id) {
            let own = own.unwrap_or(-32_000);
            let _ = writeln!(out, "{i} {side} {own} {e} {visits} {nodes} {} {without} {fen}", open.len());
        }
    }
    let _ = out.flush();
    eprintln!("{}", json!({"tree": v.len(), "show_a_win": all, "from": sources, "show_a_loss": lost}));
}

/// `--under`: from the open positions that the tables decide, up while the
/// answer follows by the moves alone, then all that hangs below.
fn under(v: &View<'_>, list: Option<&str>) {
    use std::io::Write;
    let mut list = list.map(|f| std::io::BufWriter::new(std::fs::File::create(f).unwrap_or_else(|e| die(&e.to_string()))));
    let (mut won, mut held, mut lines, mut found) = (HashSet::new(), HashSet::new(), 0u64, 0u64);
    for l in std::io::stdin().lines().map_while(Result::ok) {
        let Some((fen, who)) = l.rsplit_once(';') else { continue };
        lines += 1;
        let Some(id) = v.lookup(&av2_chess::key_of(fen).fingerprint()) else { continue };
        found += 1;
        if v.core(id).is_open() {
            let set = if who == "W" { &mut won } else { &mut held };
            set.insert(id);
        }
    }
    let kids = |id: PosId| replies(v, id);
    let sum = |set: &HashSet<PosId>| {
        let searches: u64 = set.iter().map(|id| v.ext(*id).map_or(0, |x| x.visits.max(0) as u64)).sum();
        let mut by = BTreeMap::new();
        for id in set {
            let n = men(&v.packed_fen(id.0).0).map_or(0, |(n, _)| n[1..].iter().map(|x| u32::from(*x)).sum::<u32>());
            *by.entry(n).or_insert(0u64) += 1;
        }
        json!({"positions": set.len(), "searched": set.iter().filter(|id| v.ext(**id).is_some_and(|x| x.visits > 0)).count(), "searches": searches, "by_men": by})
    };
    let mut out = serde_json::Map::new();
    out.insert("read".into(), json!({"lines": lines, "found": found}));
    for (name, mut set, white) in [("white_wins", won, true), ("white_cannot_win", held, false)] {
        let from = sum(&set);
        let plies = climb(v, &mut set, white);
        let after = sum(&set);
        // Open positions below, and those that no other open position leads to.
        let (mut below, mut todo) = (HashSet::new(), set.iter().copied().collect::<Vec<_>>());
        while let Some(id) = todo.pop() {
            for e in kids(id) {
                if v.core(e.child).is_open() && !set.contains(&e.child) && below.insert(e.child) {
                    todo.push(e.child);
                }
            }
        }
        let mut other: Vec<PosId> = below
            .iter()
            .copied()
            .filter(|id| {
                let mut up = Vec::new();
                v.parents(*id, &mut up);
                up.iter().any(|p| p.0 < v.len() && v.core(*p).is_open() && !set.contains(p) && !below.contains(p))
            })
            .collect();
        let mut only = below.clone();
        while let Some(id) = other.pop() {
            if only.remove(&id) {
                other.extend(kids(id).iter().map(|e| e.child).filter(|c| only.contains(c)));
            }
        }
        if let Some(f) = list.as_mut().filter(|_| white) {
            for (mark, ids) in [("w", &set), ("b", &below)] {
                for id in ids {
                    if let Some(fen) = v.fen(*id) {
                        let mark = if only.contains(id) { "o" } else { mark };
                        let _ = writeln!(f, "{mark} {}", av2_chess::key_of(&fen).to_hex());
                    }
                }
            }
        }
        out.insert(
            name.into(),
            json!({"tables": from, "plies_up": plies, "with_what_follows": after, "open_below": sum(&below), "only_below": sum(&only)}),
        );
    }
    println!("{}", serde_json::Value::Object(out));
}

/// `--reached`: up from each position through the open ones to `root`.
fn reached(v: &View<'_>, root: PosId, list: Option<&str>) {
    use std::io::Write;
    let mut list = list.map(|f| std::io::BufWriter::new(std::fs::File::create(f).unwrap_or_else(|e| die(&e.to_string()))));
    let mut known = std::collections::HashMap::from([(root, "reached")]);
    let mut by: BTreeMap<String, BTreeMap<&str, u64>> = BTreeMap::new();
    let mut looked = 0u64;
    for l in std::io::stdin().lines().map_while(Result::ok) {
        let (key, tag) = l.split_once(' ').unwrap_or((&l, "all"));
        let count = by.entry(tag.to_string()).or_default();
        *count.entry("all").or_default() += 1;
        let Some(id) = Fingerprint::from_hex(key).ok().and_then(|f| v.lookup(&f)) else {
            *count.entry("not there").or_default() += 1;
            continue;
        };
        let what = if !v.core(id).is_open() {
            "solved"
        } else if let Some(w) = known.get(&id) {
            w
        } else {
            // Depth first, so that a way up is found soon; `from` keeps it.
            let (mut from, mut todo, mut hit, mut solved) = (std::collections::HashMap::from([(id, id)]), vec![id], None, false);
            'up: while let Some(p) = todo.pop() {
                let mut up = Vec::new();
                v.parents(p, &mut up);
                looked += 1;
                for q in up {
                    if q.0 >= v.len() || from.contains_key(&q) {
                        continue;
                    }
                    if !v.core(q).is_open() {
                        solved = true;
                        continue;
                    }
                    from.insert(q, p);
                    match known.get(&q) {
                        Some(&"reached") => {
                            hit = Some(q);
                            break 'up;
                        }
                        Some(w) => solved |= *w == "below a solved one",
                        None => todo.push(q),
                    }
                }
            }
            if let Some(mut q) = hit {
                while q != id {
                    known.insert(q, "reached");
                    q = from[&q];
                }
                known.insert(id, "reached");
                "reached"
            } else {
                let w = if solved { "below a solved one" } else { "not from there" };
                from.keys().for_each(|q| {
                    known.insert(*q, w);
                });
                w
            }
        };
        *count.entry(what).or_default() += 1;
        if what == "below a solved one"
            && let Some(f) = list.as_mut()
        {
            let _ = writeln!(f, "{key} {tag}");
        }
    }
    println!("{}", json!({"by": by, "looked": looked}));
}

/// `--tops`.
fn tops(v: &View<'_>, root: PosId, skip: Option<&str>, list: Option<&str>) {
    use std::io::Write;
    const WIN: i32 = 9_000;
    let find = |key: &str| Fingerprint::from_hex(key).ok().and_then(|f| v.lookup(&f)).filter(|id| v.core(*id).is_open());
    let skip: HashSet<PosId> = skip.map_or_else(HashSet::new, |f| {
        std::fs::read_to_string(f).unwrap_or_else(|e| die(&e.to_string())).lines().filter_map(|l| find(l.split(' ').next()?)).collect()
    });
    let (mut wins, mut todo, mut lines) = (HashSet::new(), Vec::new(), 0u64);
    for l in std::io::stdin().lines().map_while(Result::ok) {
        lines += 1;
        if let Some(id) = find(l.split(' ').next().unwrap_or(&l)).filter(|id| shown(v, *id).is_some_and(|e| e >= WIN))
            && wins.insert(id)
        {
            todo.push(id);
        }
    }
    let sources: HashSet<PosId> = wins.clone();
    while let Some(id) = todo.pop() {
        let mut up = Vec::new();
        v.parents(id, &mut up);
        for q in up {
            if q.0 < v.len() && v.core(q).is_open() && !wins.contains(&q) && shown(v, q).is_some_and(|e| e >= WIN) && wins.insert(q) {
                todo.push(q);
            }
        }
    }
    eprintln!("{lines} lines, {} sources, {} show a win", sources.len(), wins.len());
    let mut list = list.map(|f| std::io::BufWriter::new(std::fs::File::create(f).unwrap_or_else(|e| die(&e.to_string()))));
    // An open position without a win: true when an open way leads to it.
    let mut known = std::collections::HashMap::from([(root, true)]);
    let (mut by, mut rest) = (BTreeMap::<String, u64>::new(), BTreeMap::<String, u64>::new());
    for &id in &wins {
        let c = v.core(id);
        let e = shown(v, id).unwrap_or_default();
        let group = format!(
            "{}-{}-{}",
            if c.black_to_move() { "b" } else { "w" },
            if e > av2_rules::bands::TB_TOP { "mate" } else { "tables" },
            if sources.contains(&id) { "own" } else { "below" },
        );
        let (mut from, mut todo, mut hit) = (std::collections::HashMap::from([(id, id)]), vec![id], None);
        'up: while let Some(p) = todo.pop() {
            let mut up = Vec::new();
            v.parents(p, &mut up);
            for q in up {
                if q.0 >= v.len() || from.contains_key(&q) || !v.core(q).is_open() || (wins.contains(&q) && !skip.contains(&q)) {
                    continue;
                }
                from.insert(q, p);
                match known.get(&q) {
                    Some(true) => {
                        hit = Some(q);
                        break 'up;
                    }
                    Some(false) => {}
                    None => todo.push(q),
                }
            }
        }
        // `id` itself stays out of `known`: a way stops at it.
        let top = hit.is_some();
        if let Some(mut q) = hit {
            while q != id {
                known.insert(q, true);
                q = from[&q];
            }
        } else {
            from.keys().filter(|q| **q != id).for_each(|q| {
                known.insert(*q, false);
            });
        }
        if skip.contains(&id) {
            *by.entry("tried before".into()).or_default() += 1;
        } else if top {
            *by.entry(group.clone()).or_default() += 1;
            if let (Some(f), Some(fen)) = (list.as_mut(), v.fen(id)) {
                let _ = writeln!(f, "{} {group} {fen}", Key::of_canonical_fen(&fen).to_hex());
            }
        } else {
            *rest.entry(group).or_default() += 1;
        }
    }
    println!("{}", json!({"lines": lines, "sources": sources.len(), "show_a_win": wins.len(), "tops": by, "the_rest": rest}));
}

/// `--lone`.
fn lone(v: &View<'_>) {
    use std::io::Write;
    const WIN: i32 = 9_000;
    let win = |id: PosId| v.core(id).is_open() && shown(v, id).is_some_and(|e| e >= WIN);
    let open = |id: PosId| replies(v, id).iter().filter(|k| v.core(k.child).is_open()).map(|k| k.child).collect::<Vec<_>>();
    // The only open reply, when every legal move is in the tree.
    let only = |id: PosId| match open(id)[..] {
        [one] if v.fen(id).and_then(|f| av2_chess::legal_moves(&f).ok()).is_some_and(|m| m.len() == replies(v, id).len()) => Some(one),
        _ => None,
    };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for l in std::io::stdin().lines().map_while(Result::ok) {
        let key = l.split(' ').next().unwrap_or(&l);
        let Some(id) = Fingerprint::from_hex(key).ok().and_then(|f| v.lookup(&f)).filter(|id| win(*id)) else { continue };
        let (mut at, mut closed, mut seen) = (id, 0, HashSet::from([id]));
        loop {
            let next = if v.core(at).black_to_move() {
                only(at).map(|n| (n, 1))
            } else {
                let moves = open(at).into_iter().filter(|c| win(*c));
                moves.filter_map(only).max_by_key(|n| shown(v, *n)).map(|n| (n, 2))
            };
            let Some((n, k)) = next.filter(|(n, _)| win(*n) && seen.insert(*n)) else { break };
            (at, closed) = (n, closed + k);
        }
        if let Some(fen) = v.fen(at) {
            let men = fen.split(' ').next().unwrap_or_default().chars().filter(char::is_ascii_alphabetic).count();
            let target = Key::of_canonical_fen(&fen).to_hex();
            let _ = writeln!(out, "{key} {closed} {} {men} {} {target} {fen}", shown(v, at).unwrap_or_default(), open(at).len());
        }
    }
}

/// `--gains`.
fn gains(v: &View<'_>) {
    use std::io::Write;
    let mut ids = Vec::new();
    let (mut missing, mut solved) = (0u64, 0u64);
    for l in std::io::stdin().lines().map_while(Result::ok) {
        match Fingerprint::from_hex(l.trim()).ok().and_then(|f| v.lookup(&f)) {
            None => missing += 1,
            Some(id) if !v.core(id).is_open() => solved += 1,
            Some(id) => ids.push((l.trim().to_string(), id)),
        }
    }
    let mut all: HashSet<PosId> = ids.iter().map(|x| x.1).collect();
    let plies = climb(v, &mut all, true);
    let (mut alone, mut together, mut nothing_open) = (0u64, 0u64, 0u64);
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for (key, id) in &ids {
        let n = gain(v, &[*id]) - 1;
        let mut up = Vec::new();
        v.parents(*id, &mut up);
        up.retain(|p| p.0 < v.len() && v.core(*p).is_open());
        let falls = up.iter().any(|p| all.contains(p));
        alone += u64::from(n > 0);
        together += u64::from(n == 0 && falls);
        nothing_open += u64::from(up.is_empty());
        let _ = writeln!(out, "{key} {n} {} {}", u8::from(falls), up.len());
    }
    eprintln!(
        "{}",
        json!({"open": ids.len(), "solved": solved, "missing": missing, "close_alone": alone, "close_only_together": together,
            "nothing_open_above": nothing_open, "closed_above_by_all": all.len() - ids.len(), "plies": plies})
    );
}

/// The value of `mv` in the last search of `id`, from White's side.
fn line_of(v: &View<'_>, id: PosId, mv: &str) -> Option<i32> {
    let blob = v.ext(id).filter(|e| !e.analysis.is_none()).and_then(|e| v.blob(e.analysis))?;
    let lines: serde_json::Value = serde_json::from_slice(&blob).ok()?;
    let line = lines.as_array()?.iter().find(|l| l["move"].as_str() == Some(mv) && !l["prior_pass"].as_bool().unwrap_or(false))?;
    line["eval_cp"].as_f64().map(|x| x as i32).or_else(|| line["mate"].as_i64().map(|m| if m > 0 { 10_000 } else { -10_000 }))
}

/// `--above`: a line for one position.
fn above(v: &View<'_>, id: PosId) -> serde_json::Value {
    let (mut up, mut line, mut least) = (Vec::new(), None::<i32>, None::<i32>);
    v.parents(id, &mut up);
    for p in up.iter().filter(|p| p.0 < v.len() && v.ext(**p).is_some_and(|x| x.visits > 0)) {
        if v.core(*p).black_to_move() {
            least = least.max(v.core(*p).eval().map(i32::from));
        } else {
            for e in replies(v, *p).iter().filter(|e| e.child == id) {
                line = line.max(line_of(v, *p, &e.mv.to_uci()));
            }
        }
    }
    let (c, x) = (v.core(id), v.ext(id));
    json!({"id": id.0, "black": c.black_to_move(), "status": c.status().v1(), "how": c.closure().v1(), "own": c.eval(), "mate": c.mate(),
        "visits": x.as_ref().map_or(0, |x| x.visits), "nodes": x.as_ref().map_or(0, |x| x.nodes_invested), "line": line, "least": least,
        "fen": v.fen(id)})
}

/// `--unanalysed`: for the positions one move above the keys, the open moves
/// with no search at all, and the ones with a search only somewhere below.
fn unanalysed(v: &View<'_>) {
    let (mut up, mut seen) = (Vec::new(), HashSet::new());
    for key in std::io::stdin().lines().map_while(Result::ok) {
        let Some(id) = Fingerprint::from_hex(key.trim()).ok().and_then(|f| v.lookup(&f)) else { continue };
        up.clear();
        v.parents(id, &mut up);
        for p in up.iter().filter(|p| p.0 < v.len()).copied().collect::<Vec<_>>() {
            if !v.core(p).is_open() || !seen.insert(p) {
                continue;
            }
            let (mut open, mut none, mut below, mut met) = (0, 0, 0, HashSet::new());
            for e in replies(v, p).iter().filter(|e| met.insert(e.child) && v.core(e.child).is_open()) {
                open += 1;
                match v.ext(e.child).map_or((0, 0), |x| (x.nodes_invested, x.backed_nodes)) {
                    (0, 0) => none += 1,
                    (0, _) => below += 1,
                    _ => {}
                }
            }
            let c = v.core(p);
            println!(
                "{}",
                json!({"black": c.black_to_move(), "expanded": c.expanded(), "searched": v.ext(p).is_some_and(|x| x.nodes_invested != 0), "open": open, "none": none, "below": below})
            );
        }
    }
}

/// `--known`.
fn known(v: &View<'_>, dir: &std::path::Path, cap: usize) {
    use std::io::Write;
    for l in std::io::stdin().lines().map_while(Result::ok) {
        let (key, side) = l.trim().split_once(' ').unwrap_or((l.trim(), "w"));
        let Some(root) = Fingerprint::from_hex(key).ok().and_then(|f| v.lookup(&f)) else { continue };
        let win = if side.starts_with('b') { Status::BlackWin } else { Status::WhiteWin };
        let mut out =
            std::io::BufWriter::new(std::fs::File::create(dir.join(format!("{key}.txt"))).unwrap_or_else(|e| die(&e.to_string())));
        let (mut seen, mut line, mut at, mut won) = (HashSet::from([root]), vec![root], 0, 0u64);
        while at < line.len() {
            let id = line[at];
            at += 1;
            if at > 1
                && v.core(id).status() == win
                && let Some(fen) = v.fen(id)
            {
                won += 1;
                let _ = writeln!(out, "{fen}");
            }
            for e in replies(v, id) {
                if line.len() < cap && seen.insert(e.child) {
                    line.push(e.child);
                }
            }
        }
        println!("{}", json!({"key": key, "open": v.core(root).is_open(), "looked": line.len(), "won": won, "all": line.len() < cap}));
    }
}

fn main() {
    let a = Args::parse();
    let maps = Maps::open_read_only(&a.path("db").join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let v = View::new(&maps);
    if a.flag("keys") {
        // `key fen` for every open position of the keys on standard input.
        for key in std::io::stdin().lines().map_while(Result::ok) {
            let id = Fingerprint::from_hex(key.trim()).ok().and_then(|f| v.lookup(&f)).filter(|id| v.core(*id).is_open());
            if let Some(fen) = id.and_then(|id| v.fen(id)) {
                println!("{} {fen}", key.trim());
            }
        }
        return;
    }
    if a.flag("sisters") {
        for key in std::io::stdin().lines().map_while(Result::ok) {
            if let Some(id) = Fingerprint::from_hex(key.trim()).ok().and_then(|f| v.lookup(&f)) {
                println!("{} {}", key.trim(), sisters(&v, id));
            }
        }
        return;
    }
    if a.flag("unanalysed") {
        return unanalysed(&v);
    }
    if a.flag("gains") {
        gains(&v);
        return;
    }
    if a.flag("above") {
        for key in std::io::stdin().lines().map_while(Result::ok) {
            if let Some(id) = Fingerprint::from_hex(key.trim()).ok().and_then(|f| v.lookup(&f)) {
                println!("{} {}", key.trim(), above(&v, id));
            }
        }
        return;
    }
    if a.flag("gain") {
        for key in std::io::stdin().lines().map_while(Result::ok) {
            let Some(id) = Fingerprint::from_hex(key.trim()).ok().and_then(|f| v.lookup(&f)) else { continue };
            let c = v.core(id);
            let open: Vec<u64> = replies(&v, id).iter().filter(|e| v.core(e.child).is_open()).map(|e| e.child.0).collect();
            let gain = if c.is_open() { gain(&v, &[id]) } else { 0 };
            let mut up = Vec::new();
            v.parents(id, &mut up);
            let up = up.iter().filter(|p| p.0 < v.len() && v.core(**p).is_open()).count();
            println!(
                "{}",
                json!({"key": key.trim(), "id": id.0, "black": c.black_to_move(), "status": c.status().v1(), "gain": gain, "up": up, "open": open})
            );
        }
        return;
    }
    if a.flag("won") {
        for id in std::io::stdin().lines().map_while(Result::ok).filter_map(|l| l.trim().parse::<u64>().ok()) {
            if id < v.len() && v.core(PosId(id)).status() == Status::WhiteWin {
                println!("{id}");
            }
        }
        return;
    }
    if a.get("as-of").is_some() {
        return then(&v, &a);
    }
    if a.flag("pawns") {
        return pawns(&v);
    }
    if let Some(dir) = a.get("known") {
        return known(&v, std::path::Path::new(dir), a.n("cap", 20_000) as usize);
    }
    if let Some(file) = a.get("held-list") {
        return held_list(&v, a.n("least", 20) as i32, a.n("from", 0), file);
    }
    if let Some(key) = a.get("held") {
        let root = Fingerprint::from_hex(key).ok().and_then(|f| v.lookup(&f)).unwrap_or_else(|| die("no such position"));
        let white: Vec<i32> = a.get("white").unwrap_or("0,25,50").split(',').filter_map(|n| n.parse().ok()).collect();
        return held(&v, root, &white, a.n("cap", 20_000_000) as usize, a.n("seconds", 60));
    }
    if let Some(key) = a.get("main") {
        let shown = av2_store::shown::Shown::open(&a.path("values")).unwrap_or_else(|e| die(&e.to_string()));
        let mut v = View::new(&maps);
        v.shown = Some(&shown);
        let root = Fingerprint::from_hex(key).ok().and_then(|f| v.lookup(&f)).unwrap_or_else(|| die("no such position"));
        if a.flag("rows") {
            return main_rows(&v, root, a.n("cap", 200) as i64, a.n("seconds", 300));
        }
        return main_lines(&v, root, a.n("cap", 250) as usize, a.n("seconds", 300));
    }
    if a.flag("any") {
        return any(&v, &a);
    }
    if a.flag("parents") {
        return parents_of_new(&v, &a);
    }
    if a.flag("claims") {
        return claims(&v, a.n("from", 0));
    }
    if a.flag("never") {
        let num = |k: &str| a.get(k).and_then(|n| n.parse::<u64>().ok());
        return never(&v, num("least").map_or(700, |n| n as i32), num("from").unwrap_or(0));
    }
    if a.flag("last") {
        return last(&v, &a);
    }
    if a.flag("endings") {
        return endings(&v);
    }
    if a.flag("under") {
        return under(&v, a.get("list"));
    }
    if let Some(key) = a.get("reached") {
        let root = Fingerprint::from_hex(key).ok().and_then(|f| v.lookup(&f)).unwrap_or_else(|| die("no such position"));
        return reached(&v, root, a.get("list"));
    }
    if a.flag("won-moves") {
        for l in std::io::stdin().lines().map_while(Result::ok) {
            let key = l.split(' ').next().unwrap_or(&l);
            let Some(id) = Fingerprint::from_hex(key).ok().and_then(|f| v.lookup(&f)).filter(|id| v.core(*id).is_open()) else { continue };
            let wins = replies(&v, id).into_iter().filter(|e| v.core(e.child).is_open() && shown(&v, e.child).is_some_and(|e| e >= 9_000));
            let keys: Vec<String> = wins.filter_map(|e| v.fen(e.child)).map(|f| Key::of_canonical_fen(&f).to_hex()).collect();
            println!("{key} {}", keys.join(" "));
        }
        return;
    }
    if a.flag("lone") {
        return lone(&v);
    }
    if let Some(key) = a.get("tops") {
        let root = Fingerprint::from_hex(key).ok().and_then(|f| v.lookup(&f)).unwrap_or_else(|| die("no such position"));
        return tops(&v, root, a.get("skip"), a.get("list"));
    }
    if let Some(key) = a.get("leaves") {
        let root = Fingerprint::from_hex(key).ok().and_then(|f| v.lookup(&f)).unwrap_or_else(|| die("no such position"));
        for best in [true, false] {
            let end = Instant::now() + Duration::from_secs(60 * a.n("minutes", 5));
            println!("{}", leaves(&v, root, best, a.n("want", 300) as usize, a.n("seed", 1), end));
        }
        return;
    }
    if a.flag("seven") {
        return seven(&v, a.get("men").and_then(|n| n.parse().ok()).unwrap_or(7));
    }
    if a.flag("reach") {
        return reach(&v);
    }
    if let Some(key) = a.get("window") {
        let root = Fingerprint::from_hex(key).ok().and_then(|f| v.lookup(&f)).unwrap_or_else(|| die("no such position"));
        let (mut new, mut wrong, mut lines) = (HashSet::new(), 0, 0u64);
        for l in std::io::stdin().lines().map_while(Result::ok) {
            let Some((id, key)) = l.split_once(' ') else { continue };
            let Ok(id) = id.parse::<u64>() else { continue };
            lines += 1;
            if lines <= 200 {
                wrong += u64::from(Fingerprint::from_hex(key.trim()).ok().and_then(|f| v.lookup(&f)) != Some(PosId(id)));
            }
            new.insert(PosId(id));
        }
        eprintln!("{}", json!({"searched_by_the_new_net": new.len(), "ids_wrong_in_200": wrong}));
        for (w, b) in [(50, 50), (25, 50), (0, 200), (0, 300), (10, 200), (10, 300), (25, 300)] {
            let end = Instant::now() + Duration::from_secs(a.n("seconds", 75));
            println!("{}", window(&v, root, &new, w, b, a.n("cap", 4_000_000) as usize, end));
        }
        return;
    }
    if a.flag("active") {
        let (want, cap, least) = (a.n("want", 1_000), a.n("cap", 20_000) as usize, a.n("searched", 20) as usize);
        let end = Instant::now() + Duration::from_secs(60 * a.n("minutes", 6));
        let from =
            std::io::stdin().lines().map_while(Result::ok).filter_map(|k| v.lookup(&Fingerprint::from_hex(k.trim()).ok()?)).collect();
        let roots = before(&v, from, a.n("up", 4));
        let (mut got, mut looked) = (0u64, 0u64);
        for id in &roots {
            if got >= want || Instant::now() >= end {
                break;
            }
            looked += 1;
            let c = v.core(*id);
            if !c.backed().or(c.eval()).is_some_and(|e| (100..9_900).contains(&e)) {
                continue;
            }
            let Some(mut line) = below(&v, *id, cap, least) else { continue };
            let mut kids = Vec::new();
            v.children(*id, &mut kids);
            line["key"] = json!(v.fen(*id).map(|f| Key::of_canonical_fen(&f).to_hex()));
            line["uci"] = json!(kids.iter().filter(|e| e.child.0 < v.len()).map(|e| e.mv.to_uci()).collect::<Vec<_>>());
            got += 1;
            println!("{line}");
        }
        eprintln!("{}", json!({"positions": got, "looked": looked, "before": roots.len()}));
        return;
    }
    let max_men = a.n("max-men", 32) as usize;
    let (want, per_band, cap) = (a.n("want", 20_000), a.n("per-band", 4_000), a.n("cap", 300_000) as usize);
    let open = a.flag("open");
    let nodes = a.n("min-nodes", 100_000_000)..=a.n("max-nodes", 160_000_000);
    let end = Instant::now() + Duration::from_secs(60 * a.n("minutes", 20));
    let (mut x, mut got, mut over, mut windows) = (a.n("seed", 1), 0u64, 0u64, 0u64);
    let mut band = [0u64; BANDS.len()];
    let mut looked = 0u64;
    while got < want && Instant::now() < end {
        // splitmix64: windows in random places, the same for the same seed.
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let from = (z ^ (z >> 31)) % v.len().saturating_sub(WINDOW).max(1);
        windows += 1;
        for i in from..(from + WINDOW).min(v.len()) {
            let id = PosId(i);
            if a.flag("unsearched") {
                looked += 1;
                if unsearched(&v, id) {
                    band[usize::from(v.core(id).black_to_move())] += 1;
                    if i % 64 == 0
                        && got < want
                        && let Some(fen) = v.fen(id)
                    {
                        got += 1;
                        let mut up = Vec::new();
                        v.parents(id, &mut up);
                        let open = up.iter().filter(|p| p.0 < v.len() && v.core(**p).is_open()).count();
                        println!("{}", json!({"fen": fen, "open_parents": open}));
                    }
                }
                continue;
            }
            if a.flag("choices") {
                if got < want
                    && (max_men >= 32
                        || v.fen(id)
                            .is_some_and(|f| f.bytes().take_while(|b| *b != b' ').filter(u8::is_ascii_alphabetic).count() <= max_men))
                    && let Some(line) = choices(&v, id, cap)
                {
                    got += 1;
                    println!("{line}");
                }
                continue;
            }
            if a.flag("below") {
                let c = v.core(id);
                if got < want
                    && c.is_open()
                    && c.backed().or(c.eval()).is_some_and(|e| (100..9_900).contains(&e))
                    && v.ext(id).is_some_and(|x| x.visits > 0)
                    && let Some(line) = below(&v, id, cap, a.n("searched", 20) as usize)
                {
                    got += 1;
                    println!("{line}");
                }
                if Instant::now() >= end {
                    break;
                }
                continue;
            }
            let c = v.core(id);
            let solved = c.closure() == Closure::Minimax && matches!(c.status(), Status::WhiteWin | Status::BlackWin);
            if !solved && !(open && c.is_open()) {
                continue;
            }
            let Some(e) = c.eval().map(i32::from).filter(|e| e.abs() < 9_900) else { continue };
            let win = match c.status() {
                Status::Unknown if e > 0 => Status::WhiteWin,
                Status::Unknown => Status::BlackWin,
                s => s,
            };
            let e = if win == Status::WhiteWin { e } else { -e };
            if open && e <= 0 {
                continue;
            }
            let b = BANDS.iter().rposition(|&lo| e >= lo).unwrap_or(0);
            if band[b] >= per_band {
                continue;
            }
            // Its own search, not a parent's claim.
            let Some(ext) = v.ext(id).filter(|x| x.nodes_invested > 0) else { continue };
            if open && (ext.visits != 1 || !nodes.contains(&ext.nodes_invested)) {
                continue;
            }
            let Some(s) = (if open { walk(&v, id, win, cap, true) } else { size(&v, id, cap) }) else {
                over += 1;
                continue;
            };
            let Some(fen) = v.fen(id) else { continue };
            band[b] += 1;
            got += 1;
            println!(
                "{}",
                json!({"fen": fen, "winner": if win == Status::WhiteWin { "white" } else { "black" }, "solved": solved, "least": s.least, "eval": e,
                    "nodes": ext.nodes_invested, "visits": ext.visits, "mate": c.mate(), "positions": s.positions, "ends": s.ends})
            );
            if Instant::now() >= end {
                break;
            }
        }
    }
    if a.flag("unsearched") {
        eprintln!(
            "{}",
            json!({"positions": got, "looked": looked, "tree": v.len(), "unsearched_white_to_move": band[0], "unsearched_black_to_move": band[1]})
        );
        return;
    }
    eprintln!("{}", json!({"positions": got, "left_out": over, "windows": windows, "bands_from": BANDS, "by_band": band}));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn men_by_code_and_the_files_of_the_pawns() {
        let p = av2_model::fen::PackedFen::pack("1nk2B2/pp5p/3p2p1/8/1PPP2b1/8/P4PPP/2K5 w - - 0 1").unwrap();
        let (n, f) = men(&p.0).unwrap();
        assert_eq!(material(&n), "KBPPPPPPPvKBNPPPPP");
        assert_eq!(f, [b"abcdfgh".to_vec(), b"abdgh".to_vec()]);
    }
    use av2_model::Proof;
    use av2_model::record::F_EXPANDED;
    use av2_rules::testkit::Fixture;

    #[test]
    fn one_winning_move_and_every_reply_each_position_once() {
        let mut f = Fixture::new();
        // The winner moves in `top`; the loser in `a` and `b`.
        let top = f.named("top", false);
        let (a, b) = (f.named("a", true), f.named("b", true));
        let (c, d) = (f.named("c", false), f.named("d", false));
        for (id, how, mate) in [
            (top, Closure::Minimax, 7),
            (a, Closure::Minimax, 6),
            (b, Closure::Minimax, 8),
            (c, Closure::MatePv, 5),
            (d, Closure::MatePv, 3),
        ] {
            f.closed(id, Status::WhiteWin, how, Proof::Engine, Some(mate), None, "");
        }
        for (p, m, k) in [(top, "a2a3", a), (top, "b2b3", b), (a, "a7a6", c), (a, "b7b6", d), (a, "c7c6", d), (b, "a7a6", c)] {
            f.edge(p, m, k);
            f.set(p, |r| r.set_flag(F_EXPANDED, true));
        }
        let s = size(&f.g, top, 100).unwrap();
        assert_eq!(s.positions, 4, "top, a, c, d: b is the longer win");
        assert_eq!(s.ends, BTreeMap::from([("3".into(), 1), ("5".into(), 1)]));
        assert!(size(&f.g, top, 3).is_none(), "over the cap");
        let open = f.named("open", false);
        f.edge(a, "d7d6", open);
        assert!(size(&f.g, top, 100).is_none(), "a reply that is not won");
    }

    #[test]
    fn the_last_reply_that_is_open() {
        let mut f = Fixture::new();
        let top = f.named("top", true);
        let (a, b, c) = (f.named("a", false), f.named("b", false), f.named("c", false));
        f.closed(a, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(3), None, "");
        for (m, k) in [("a7a6", a), ("b7b6", b), ("c7c6", b)] {
            f.edge(top, m, k);
        }
        assert_eq!(last_open(&f.g, top), None, "not expanded yet");
        f.set(top, |r| r.set_flag(F_EXPANDED, true));
        assert_eq!(last_open(&f.g, top), Some(b), "two moves to the same position are one reply");
        f.edge(top, "d7d6", c);
        assert_eq!(last_open(&f.g, top), None, "two are open");
        f.closed(c, Status::Draw, Closure::Terminal, Proof::None, None, None, "");
        assert_eq!(last_open(&f.g, top), None, "a draw saves Black");
    }

    #[test]
    fn an_open_position_counts_its_best_move_and_every_reply_known() {
        let mut f = Fixture::new();
        let top = f.named("top", false);
        let (a, b) = (f.named("a", true), f.named("b", true));
        let (c, d) = (f.named("c", false), f.named("d", false));
        f.closed(d, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(3), None, "");
        for (id, e) in [(top, 300), (a, 900), (b, 100), (c, 800)] {
            f.set(id, |r| r.eval_cp = e);
        }
        for (p, m, k) in [(top, "a2a3", a), (top, "b2b3", b), (a, "a7a6", c), (a, "b7b6", d)] {
            f.edge(p, m, k);
            f.set(p, |r| r.set_flag(F_EXPANDED, true));
        }
        let s = walk(&f.g, top, Status::WhiteWin, 100, true).unwrap();
        assert_eq!((s.positions, s.least), (4, true), "top, a, c, d");
        assert_eq!(s.ends, BTreeMap::from([("3".into(), 1), ("open".into(), 1)]));
        assert!(walk(&f.g, top, Status::WhiteWin, 2, true).unwrap().least, "the cap is a lower bound too");
    }
}
