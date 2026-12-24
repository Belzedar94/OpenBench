//! av2-minimax: the evals of the whole tree with plain minimax, computed in
//! memory beside the live writer (read-only), and next to today's (jean and
//! Torom, 23-Dec-2026: "plain minimax, done").
//!
//! ```text
//! av2-minimax --db DIR [--limit N] [--plies 40] [--json OUT]
//! ```
//!
//! **Plain minimax.** A position is worth its best move, among the moves that
//! have a number.  A move's number is the value of the position it leads to,
//! or, when that position has none, what the parent's own search said about
//! the move.  A position with no such move is worth its own search.  A proven
//! position is worth its result.  Going round for ever is a draw.
//!
//! **With the leftover rule** (BKD-4.4): the same, but while Black has a reply
//! without a number, the position is not worth more for White than the last
//! line of its own search.
//!
//! **Three rules** (the proposal to jean, 23-Dec-2026): the same as plain, but
//! with Black to move the best reply counts only when every reply has a
//! number.  Before that the position is worth its own search, or nothing.
//!
//! **Both sides** (jean's proposal, 23-Dec-2026): the same as three rules, with
//! White to move as well: minimax only where every move has a number.
//!
//! **Defaults** (`--defaults`; jean's proposal, 24-Dec-2026): minimax
//! everywhere, and the moves without a number count as the last line of the
//! position's own search, one centipawn worse for the side to move.  A
//! position without a search has no default: it has a value only when every
//! move has a number.  A position none of whose moves has a number is worth
//! its own search.
//!
//! Cycles are solved exactly: the least and the greatest solution of the
//! minimax equations (an endless game counts as lost, then as won, for
//! White); the value is the middle one of the two and 0.
//!
//! Only the open positions with moves in the tree are kept (about 11M of
//! 700M); the moves to any other position are folded into one number.

use av2_model::record::CORE_SIZE;
use av2_model::{GraphRead, Key, PosId};
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::minimax::*;
use av2_tools::{Args, die, emit};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

/// `--sample N`: Black positions near White's best moves whose every reply was
/// searched with 100M nodes or more, or is proven, with those evals: what a
/// search that lists all replies can be measured against.  A walk from the
/// start position, `--walk` positions at most.
/// With `--white`, White positions instead.
fn sample(v: &View, want: usize, walk: usize, white: bool, out: &Option<std::path::PathBuf>) {
    const DEEP: u64 = 100_000_000;
    let root = v.lookup(&Key::of_canonical_fen(av2_rules::testkit::START_FEN).fingerprint()).unwrap_or_else(|| die("no start position"));
    let value = |id: PosId| {
        let c = v.core(id);
        av2_rules::conv::status_eval(c.status()).map(|e| e as i16).or(c.backed()).or(c.eval())
    };
    let nodes = |id: PosId| v.ext(id).map_or(0, |x| x.nodes_invested);
    let (mut seen, mut queue) = (HashSet::from([root.0]), std::collections::VecDeque::from([root]));
    let (mut es, mut found) = (Vec::new(), 0);
    while let Some(id) = queue.pop_front() {
        let c = v.core(id);
        es.clear();
        v.children(id, &mut es);
        let open = |p: PosId| av2_rules::conv::status_eval(v.core(p).status()).is_none();
        let searched = |p: PosId| !open(p) || (nodes(p) >= DEEP && v.core(p).eval().is_some());
        let plain = c.eval().is_some_and(|e| (300..3_000).contains(&e));
        let wanted = c.black_to_move() != white && plain && c.expanded() && es.len() >= 10 && nodes(id) >= DEEP;
        if wanted && es.iter().all(|e| searched(e.child)) {
            found += 1;
            let replies: BTreeMap<String, (i16, u64, bool)> =
                es.iter().map(|e| (e.mv.to_uci(), (own_of(&v.core(e.child)), nodes(e.child), open(e.child)))).collect();
            emit(out, &json!({"fen": v.fen(id), "eval": c.eval(), "nodes": nodes(id), "replies": replies}).to_string());
            if found == want {
                return;
            }
        }
        if !c.black_to_move() {
            let best = es.iter().filter_map(|e| value(e.child).map(|x| (x, e.child))).max_by_key(|x| x.0);
            queue.extend(best.map(|b| b.1).filter(|&p| open(p) && seen.insert(p.0)));
            continue;
        }
        if seen.len() < walk {
            queue.extend(es.iter().map(|e| e.child).filter(|&p| open(p) && seen.insert(p.0)));
        }
    }
}

/// The bounds of the leftover rule, where some reply has no number.
fn bounds(v: &View, t: &mut Tree, inf: &[bool]) -> usize {
    let mut read = 0;
    for i in 0..t.nodes.len() {
        if t.nodes[i].black && t.numbered(i, inf) < usize::from(t.nodes[i].moves) {
            read += 1;
            let b = av2_rules::backed::showcase_from_graph(v, PosId(u64::from(t.nodes[i].id))).bound;
            t.nodes[i].bound = b.map_or(NONE, |b| b.clamp(-10_000, 10_000) as i16);
        }
    }
    read
}

/// `--defaults` (module doc): the start position, its line, what the values
/// rest on, and what the calculation costs.
fn defaults_run(a: &Args, v: &View, n: u64, out: &Option<std::path::PathBuf>) {
    let t0 = Instant::now();
    let ms = || t0.elapsed().as_millis() as u64;
    let (mut t, own) = load(v, n);
    emit(out, &json!({"stage": "load", "positions": n, "with_moves": t.nodes.len(), "edges": t.edges.len(), "ms": ms()}).to_string());
    // A default needs a search, so the same positions have a value as when
    // every move must have a number.
    let first = t.informed(Way::Both);
    let mut kinds = [[0u64; 5]; 2];
    let mut none = [0u64; 2];
    // Searched positions by how many moves have a number, and those whose
    // best number is a pawn or more from the search itself while no more than
    // five moves have one: are the lines of the search all there?
    let (mut few, mut off) = ([[0u64; 6]; 2], [0u64; 2]);
    for i in 0..t.nodes.len() {
        let x = &t.nodes[i];
        if t.numbered(i, &first) == usize::from(x.moves) {
            continue;
        }
        if x.own == NONE {
            none[usize::from(x.black)] += 1;
            continue;
        }
        let (b, kind) = last_line(v, PosId(u64::from(x.id)), x.black, x.own);
        kinds[usize::from(x.black)][kind] += 1;
        let (numbered, side) = (t.numbered(i, &first), usize::from(x.black));
        few[side][numbered.min(5)] += 1;
        let claims = t.edges_of(i).iter().fold(x.leaf, |a, e| better(x.black, a, e.1));
        off[side] += u64::from(numbered <= 5 && kind == 0 && (claims == NONE || (i32::from(claims) - i32::from(x.own)).abs() >= 100));
        t.nodes[i].bound = b;
    }
    emit(
        out,
        &json!({"stage": "defaults", "white_word_text_oneline_mate_notext": kinds[0], "black": kinds[1],
        "numbered_moves_0_1_2_3_4_5plus_white": few[0], "numbered_black": few[1], "best_number_not_the_search_white_black": off,
        "moves_missing_and_no_search_white_black": none, "ms": ms()})
        .to_string(),
    );
    let start = ms();
    let inf = t.informed(Way::Defaults);
    let (val, r) = t.solve(&inf, Way::Defaults);
    let solve_ms = ms() - start;
    let inner: Vec<bool> = (0..t.nodes.len()).map(|i| t.stands(i, &inf, Way::Defaults)).collect();
    emit(
        out,
        &json!({"stage": "solved", "solve_ms": solve_ms, "rounds_low_high": r[..2], "worth_their_best_move": inner.iter().filter(|&&x| x).count(),
            "no_value": inf.iter().filter(|&&x| !x).count(),
            "value_depends_on_endless_play": r[2], "of_them_worth_0": r[3], "worth_more_than_0": r[4],
            "only_a_cycle_would_make_them_more_than_0": r[5], "a_cycle_could_raise_them_by_1_100_500": r[6..],
            "cycles_groups_positions_largest": t.cycles(&inf, &|i| inner[i]), "ms": ms()})
        .to_string(),
    );
    let (both, _) = t.solve(&first, Way::Both);
    let inf_b = t.informed(Way::BlackDefaults);
    let (black_only, _) = t.solve(&inf_b, Way::BlackDefaults);

    let stored = |id: u64| {
        let c = v.core(PosId(id));
        av2_rules::conv::status_eval(c.status()).map(|e| e as i16).or(c.backed()).or(c.eval()).unwrap_or(NONE)
    };
    let shown = |x: i16| (x != NONE).then_some(x);
    // Whether the default is strictly the best a node has.
    let rests = |i: usize| t.defaults(i, &inf, Way::Defaults) && t.best(i, &inf, false, &|c| val[c]) != val[i];
    let mut held = [[0u64; 2]; 2];
    for i in 0..t.nodes.len() {
        let k = &mut held[usize::from(t.nodes[i].black)];
        k[0] += u64::from(t.defaults(i, &inf, Way::Defaults));
        k[1] += u64::from(rests(i));
    }
    let Some(root) = v.lookup(&Key::of_canonical_fen(av2_rules::testkit::START_FEN).fingerprint()).filter(|r| r.0 < n) else {
        die("no start position")
    };
    let by = |of: &[i16], id: u64| t.node(id).map_or_else(|| own[id as usize], |i| of[i]);
    let row = |id: u64| {
        json!({"key": v.fen(PosId(id)).map(|f| Key::of_canonical_fen(&f).to_hex()), "stored": shown(stored(id)), "both": shown(by(&both, id)),
            "defaults": shown(by(&val, id)), "black_defaults": shown(by(&black_only, id)),
            "own": t.node(id).and_then(|i| shown(t.nodes[i].own)), "last_line": t.node(id).and_then(|i| shown(t.nodes[i].bound)),
            "moves": t.node(id).map(|i| t.nodes[i].moves), "with_number": t.node(id).map(|i| t.numbered(i, &inf)),
            "rests_on_default": t.node(id).map(rests)})
    };
    emit(
        out,
        &json!({"stage": "values", "root": row(root.0), "white_with_a_default_rest_on_it": held[0], "black_with_a_default_rest_on_it": held[1]})
            .to_string(),
    );
    for (name, of) in [("defaults", &val), ("black_defaults", &black_only)] {
        let (mut id, mut line, mut seen) = (root.0, Vec::new(), HashSet::from([root.0]));
        for _ in 0..a.n("plies", 40) {
            if of == &val && t.node(id).is_some_and(rests) {
                break; // the best move is one without a number
            }
            let black = v.core(PosId(id)).black_to_move();
            let mut es = Vec::new();
            v.children(PosId(id), &mut es);
            let numbered = es.iter().filter(|e| e.child.0 < n).map(|e| (by(of, e.child.0), e)).filter(|x| x.0 != NONE);
            let Some((_, e)) = (if black { numbered.min_by_key(|x| x.0) } else { numbered.max_by_key(|x| x.0) }) else { break };
            id = e.child.0;
            let mut r = row(id);
            r["move"] = json!(e.mv.to_uci());
            line.push(r);
            if !seen.insert(id) {
                break;
            }
        }
        emit(out, &json!({"stage": "line", "by": name, "line": line}).to_string());
    }

    // White plays its best move, Black anything open: how many values there
    // rest on a default, and how far they are from the ones stored now.
    let start = t.node(root.0).unwrap_or_else(|| die("the start position has no moves"));
    let (mut seen, mut level) = (vec![false; t.nodes.len()], vec![start]);
    let (mut count, mut on, mut apart, mut no_value) = ([0u64; 2], [0u64; 2], [0u64; 4], [0u64; 2]);
    seen[start] = true;
    while let Some(i) = level.pop() {
        let x = &t.nodes[i];
        let b = usize::from(x.black);
        count[b] += 1;
        on[b] += u64::from(rests(i));
        no_value[b] += u64::from(!inf[i]);
        let s = stored(u64::from(x.id));
        if s != NONE && val[i] != NONE {
            let d = (i32::from(val[i]) - i32::from(s)).abs();
            apart[usize::from(d >= 10) + usize::from(d >= 50) + usize::from(d >= 300)] += 1;
        }
        for e in t.edges_of(i) {
            let c = e.0 as usize;
            if (x.black || inf[c] && val[c] == val[i]) && !std::mem::replace(&mut seen[c], true) {
                level.push(c);
            }
        }
    }
    emit(
        out,
        &json!({"stage": "whites_best_moves", "positions_white_black": count, "rest_on_a_default_white_black": on,
        "no_value_white_black": no_value,
        "from_stored_under_10_50_300_more": apart, "ms": ms()})
        .to_string(),
    );

    // What one new eval costs: a recent position changes by a pawn, and the
    // positions above it are worked out again until nothing changes.
    let mut up: Vec<(u32, u32)> = Vec::with_capacity(t.edges.len());
    for i in 0..t.nodes.len() {
        up.extend(t.edges_of(i).iter().map(|e| (e.0, i as u32)));
    }
    up.sort_unstable();
    let parents = |c: usize| {
        let from = up.partition_point(|x| (x.0 as usize) < c);
        up[from..].iter().take_while(move |x| x.0 as usize == c).map(|x| x.1 as usize)
    };
    let (want, len) = (a.n("ripple", 20_000).min(t.nodes.len() as u64) as usize, t.nodes.len());
    let (mut looked, mut changed, mut micros) = (Vec::new(), Vec::new(), Vec::new());
    for k in 0..want {
        // Spread over the newest fifth of the positions.
        let i = len - 1 - k * (len / 5).max(1) / want % len;
        if val[i] == NONE {
            continue;
        }
        let t1 = Instant::now();
        let step = if k % 2 == 0 { 100 } else { -100 };
        let mut new = std::collections::HashMap::from([(i, val[i] + step)]);
        let (mut queue, mut looks) = (std::collections::VecDeque::from([i]), 0u64);
        while let Some(c) = queue.pop_front() {
            for p in parents(c).filter(|&p| p != i && inner[p]) {
                looks += 1;
                let x = t.best(p, &inf, t.defaults(p, &inf, Way::Defaults), &|c| *new.get(&c).unwrap_or(&val[c]));
                if x != *new.get(&p).unwrap_or(&val[p]) {
                    new.insert(p, x);
                    queue.push_back(p);
                }
            }
            if looks > 1_000_000 {
                break;
            }
        }
        looked.push(looks);
        changed.push(new.len() as u64 - 1);
        micros.push(t1.elapsed().as_micros() as u64);
    }
    let spread = |x: &mut Vec<u64>| {
        x.sort_unstable();
        [500, 900, 990, 999, 1000].map(|q| x.get((x.len() * q / 1000).min(x.len().saturating_sub(1))).copied().unwrap_or(0))
    };
    emit(
        out,
        &json!({"stage": "one_new_eval", "samples": looked.len(), "columns": "50 90 99 99.9 100 percent", "positions_worked_out": spread(&mut looked),
            "positions_changed": spread(&mut changed), "microseconds": spread(&mut micros), "ms": ms()})
        .to_string(),
    );
}

/// `--shape`: the open positions by expanded, a stored eval and moves in the
/// tree; and of those with moves, whether every legal move is there.
fn shape(v: &View, n: u64, out: &Option<std::path::PathBuf>) {
    let mut count: BTreeMap<String, u64> = BTreeMap::new();
    let mut es = Vec::new();
    let mut legal = [0u64; 3];
    let mut some = Vec::new();
    for i in 0..n {
        let c = v.core(PosId(i));
        if !c.is_open() {
            continue;
        }
        es.clear();
        v.children(PosId(i), &mut es);
        let key = format!("expanded {} stored {} moves {} own {}", c.expanded(), c.backed().is_some(), !es.is_empty(), c.eval().is_some());
        *count.entry(key).or_default() += 1;
        if c.expanded()
            && i % 97 == 0
            && let Some(fen) = v.fen(PosId(i))
            && let Ok(moves) = av2_chess::legal_moves(&fen)
        {
            legal[0] += 1;
            let all = moves.len();
            legal[1] += u64::from(es.len() < all);
            legal[2] += u64::from(es.len() > all);
        }
        if !c.expanded() && !es.is_empty() && some.len() < 12 {
            some.push(json!({"fen": v.fen(PosId(i)), "moves": es.len(), "eval": c.eval(), "stored": c.backed()}));
        }
    }
    emit(
        out,
        &json!({"stage": "shape", "open": count, "expanded_checked_fewer_more_moves_than_legal": legal, "not_expanded_with_moves": some})
            .to_string(),
    );
}

fn main() {
    let a = Args::parse();
    let db = a.path("db");
    let out = a.get("json").map(std::path::PathBuf::from);
    let maps = Maps::open_read_only(&db.join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let v = View::new(&maps);
    if a.n("sample", 0) > 0 {
        return sample(&v, a.n("sample", 0) as usize, a.n("walk", 200_000) as usize, a.flag("white"), &out);
    }
    let covered = maps.f(av2_store::layout::F_CORE).len() / CORE_SIZE as u64;
    let mut n = v.len().min(covered).min(u64::from(u32::MAX));
    if a.n("limit", 0) > 0 {
        n = n.min(a.n("limit", 0));
    }
    if a.flag("shape") {
        return shape(&v, n, &out);
    }
    if a.flag("defaults") {
        return defaults_run(&a, &v, n, &out);
    }
    let t0 = Instant::now();
    let secs = || t0.elapsed().as_secs();
    let (mut t, own) = load(&v, n);
    emit(&out, &json!({"stage": "load", "positions": n, "with_moves": t.nodes.len(), "edges": t.edges.len(), "secs": secs()}).to_string());
    let inf = t.informed(Way::Plain);
    let inf3 = t.informed(Way::Three);
    let read = bounds(&v, &mut t, &inf);
    emit(&out, &json!({"stage": "bounds", "black_with_a_reply_without_a_number": read, "secs": secs()}).to_string());
    let (plain, r1) = t.solve(&inf, Way::Plain);
    let (capped, r2) = t.solve(&inf, Way::Leftover);
    let (three, r3) = t.solve(&inf3, Way::Three);
    let (both, r4) = t.solve(&t.informed(Way::Both), Way::Both);
    // How common cycles are (jean, 23-Dec-2026): among the positions worth
    // their best move, then among those of them worth more than 0.
    for (name, way, of, r) in [("plain", Way::Plain, &plain, r1), ("both", Way::Both, &both, r4)] {
        let inf = t.informed(way);
        let inner: Vec<bool> = (0..t.nodes.len()).map(|i| t.stands(i, &inf, way)).collect();
        emit(
            &out,
            &json!({"stage": "cycles", "by": name, "worth_their_best_move": inner.iter().filter(|&&x| x).count(),
                "groups_positions_largest": t.cycles(&inf, &|i| inner[i]),
                "above_0_groups_positions_largest": t.cycles(&inf, &|i| inner[i] && of[i] > 0),
                "value_depends_on_endless_play": r[2], "of_them_worth_0": r[3], "worth_more_than_0": r[4],
                "only_a_cycle_would_make_them_more_than_0": r[5],
                "more_than_0_and_a_cycle_could_raise_them_by_1_100_500": r[6..], "secs": secs()})
            .to_string(),
        );
    }
    // What a number for every move would take, by side to move.
    for black in [false, true] {
        let (mut c, mut some) = ([0u64; 6], 0u64);
        for i in (0..t.nodes.len()).filter(|&i| t.nodes[i].black == black) {
            let (x, with) = (&t.nodes[i], t.numbered(i, &inf3) as u64);
            let missing = u64::from(x.moves) - with;
            c[0] += 1;
            c[1] += u64::from(x.own != NONE);
            c[2] += u64::from(v.core(PosId(u64::from(x.id))).expanded());
            c[3] += u64::from(missing > 0);
            c[4] += u64::from(x.moves);
            c[5] += missing;
            some += u64::from(missing > 0 && x.own != NONE);
        }
        emit(
            &out,
            &json!({"stage": "coverage", "to_move": if black { "black" } else { "white" }, "positions_with_moves": c[0], "searched": c[1],
                "expanded": c[2], "with_a_move_without_a_number": c[3], "of_them_searched": some, "moves": c[4], "moves_without_a_number": c[5]})
            .to_string(),
        );
    }
    let missing = |i: usize| usize::from(t.nodes[i].moves) - t.numbered(i, &inf3);
    // Black positions with a search that need one more, for their missing replies.
    let waiting = (0..t.nodes.len()).filter(|&i| t.nodes[i].black && t.nodes[i].own != NONE && missing(i) > 0).count();
    let all_black = t.nodes.iter().filter(|x| x.black && x.own != NONE).count();
    emit(
        &out,
        &json!({"stage": "solved", "rounds_plain": r1, "rounds_leftover": r2, "rounds_three": r3, "rounds_both": r4, "black_with_an_eval": all_black,
            "of_them_with_a_reply_without_a_number": waiting, "secs": secs()})
        .to_string(),
    );

    let stored = |id: u64| {
        let c = v.core(PosId(id));
        av2_rules::conv::status_eval(c.status()).map(|e| e as i16).or(c.backed()).or(c.eval()).unwrap_or(NONE)
    };
    let by = |of: &[i16], id: u64| t.node(id).map_or_else(|| own[id as usize], |i| of[i]);
    let Some(root) = v.lookup(&Key::of_canonical_fen(av2_rules::testkit::START_FEN).fingerprint()).filter(|r| r.0 < n) else {
        die("no start position")
    };
    let shown = |x: i16| (x != NONE).then_some(x);
    let row = |id: u64| {
        json!({"key": v.fen(PosId(id)).map(|f| Key::of_canonical_fen(&f).to_hex()), "stored": shown(stored(id)),
            "leftover": shown(by(&capped, id)), "plain": shown(by(&plain, id)), "three": shown(by(&three, id)), "both": shown(by(&both, id))})
    };
    // The best move of a position by one of the three numberings.
    let best = |id: u64, of: &dyn Fn(u64) -> i16| -> Option<(String, u64)> {
        let black = v.core(PosId(id)).black_to_move();
        let mut es = Vec::new();
        v.children(PosId(id), &mut es);
        let numbered = es.iter().filter(|e| e.child.0 < n).map(|e| (of(e.child.0), e)).filter(|x| x.0 != NONE);
        let pick = if black { numbered.min_by_key(|x| x.0) } else { numbered.max_by_key(|x| x.0) };
        pick.map(|(_, e)| (e.mv.to_uci(), e.child.0))
    };
    let ways: [(&str, Box<dyn Fn(u64) -> i16 + '_>); 5] = [
        ("stored", Box::new(stored)),
        ("leftover", Box::new(|i| by(&capped, i))),
        ("plain", Box::new(|i| by(&plain, i))),
        ("three", Box::new(|i| by(&three, i))),
        ("both", Box::new(|i| by(&both, i))),
    ];
    for (name, of) in &ways {
        let (mut id, mut line, mut seen) = (root.0, Vec::new(), HashSet::from([root.0]));
        for _ in 0..a.n("plies", 40) {
            let Some((mv, child)) = best(id, &**of) else { break };
            id = child;
            let mut r = row(id);
            r["move"] = json!(mv);
            if let Some(i) = t.node(id) {
                r["replies"] = json!(t.nodes[i].moves);
                r["with_number"] = json!(t.numbered(i, &inf3));
            }
            line.push(r);
            if !seen.insert(id) {
                break;
            }
        }
        emit(&out, &json!({"stage": "line", "by": name, "root": row(root.0), "line": line}).to_string());
    }

    // How far apart the numbers are where White plays its best move by plain
    // minimax and Black anything open, and how thin the replies are there.
    let far = |a: i16, b: i16| -> &'static str {
        if a == NONE || b == NONE {
            return "one has none";
        }
        match (i32::from(a) - i32::from(b)).abs() {
            0..=9 => "a: under 0.1",
            10..=49 => "b: 0.1 to 0.5",
            50..=299 => "c: 0.5 to 3",
            _ => "d: 3 or more",
        }
    };
    let start = t.node(root.0).unwrap_or_else(|| die("the start position has no moves"));
    for (name, guide) in [("plain", &plain), ("three", &three)] {
        let mut apart: BTreeMap<&str, [u64; 4]> = BTreeMap::new();
        let mut thin = [0u64; 4];
        let mut wait = [0u64; 3];
        let mut seen = vec![false; t.nodes.len()];
        seen[start] = true;
        let (mut level, mut positions) = (vec![start], 0u64);
        while let Some(i) = level.pop() {
            positions += 1;
            let x = &t.nodes[i];
            let s = stored(u64::from(x.id));
            apart.entry(far(plain[i], capped[i])).or_default()[0] += 1;
            apart.entry(far(plain[i], s)).or_default()[1] += 1;
            apart.entry(far(capped[i], s)).or_default()[2] += 1;
            apart.entry(far(three[i], s)).or_default()[3] += 1;
            let mut push = |j: usize| {
                if !std::mem::replace(&mut seen[j], true) {
                    level.push(j);
                }
            };
            if x.black {
                thin[0] += 1;
                if missing(i) > 0 {
                    wait[0] += 1;
                    wait[1] += u64::from(x.own == NONE);
                    wait[2] += missing(i) as u64;
                }
                if x.bound != NONE && plain[i] > x.bound {
                    thin[1] += 1;
                    thin[2] += u64::from(plain[i] - x.bound >= 100);
                    thin[3] += u64::from(t.numbered(i, &inf) <= 5);
                }
                t.edges_of(i).iter().for_each(|e| push(e.0 as usize));
            } else if let Some(e) = t.edges_of(i).iter().filter(|e| guide[e.0 as usize] != NONE).max_by_key(|e| guide[e.0 as usize]) {
                // Unless the best move leads to a position without moves.
                if guide[e.0 as usize] >= x.leaf {
                    push(e.0 as usize);
                }
            }
        }
        emit(
            &out,
            &json!({"stage": "whites_best_moves", "by": name, "positions": positions,
            "apart_plain_leftover_plain_stored_leftover_stored_three_stored": apart,
            "black_with_a_reply_without_a_number": wait[0], "of_them_never_searched": wait[1], "replies_without_a_number": wait[2],
            "black_positions": thin[0], "plain_above_the_last_line": thin[1], "by_a_pawn_or_more": thin[2],
            "with_5_numbered_replies_or_fewer": thin[3], "secs": secs()})
            .to_string(),
        );
    }
}
