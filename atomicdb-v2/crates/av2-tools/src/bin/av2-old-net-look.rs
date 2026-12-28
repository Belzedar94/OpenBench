//! av2-old-net-look: what the shown evals would be if an eval that only the
//! old net gave counted divided (jean_heibig, 28-Dec-2026).  Read-only, beside
//! the live writer.
//!
//! ```text
//! av2-old-net-look --db DIR --shown FILE --new FILE [--by 120] [--plies 12] [--active FILE]
//!                  [--windows 50:50,100:100] < KEYS
//! ```
//!
//! `--new`: `id budget` of what the new net searched, a line each.  Standard
//! input: `key name`; for each the eval and the main line, today and then.
//! `--active`: keys; how many of these positions change their best move.
//! `--windows W:B,...` (math_god, 28-Dec-2026: a list that searches the main
//! branches with the new net): every open position reached from the first key
//! when White plays moves at most W cp worse than the best and Black replies
//! at most B cp worse, and what the new net has not searched there.

use av2_model::record::F_NEW_NET;
use av2_model::{Core, Fingerprint, GraphRead, Move, PosId};
use av2_store::mapped::Maps;
use av2_store::old_net::OldNet;
use av2_store::shown::{Entry, Shown};
use av2_store::view::View;
use av2_tools::minimax::{Live, load_ready};
use av2_tools::{Args, die};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

#[derive(Default, Debug)]
#[allow(dead_code)] // printed
struct Marked {
    /// Positions that keep the eval of an older, longer search (EXP-2.6).
    longer_old_search: u64,
    /// Unsearched moves whose number is the new net's.
    moves: u64,
    /// Those that keep the number of an older search: open positions with
    /// White and with Black to move that have one, and those where it is the
    /// eval of the position today or better.
    left: [u64; 2],
    leads: [u64; 2],
}

/// The position `id`, searched by the new net with `budget` nodes: its eval is
/// that net's, and so are the numbers of the moves its last search named.
fn mark(v: &View, old: &mut OldNet, id: PosId, budget: u64, m: &mut Marked) {
    let Some(x) = v.ext(id) else { return };
    if x.searched_exact > budget {
        m.longer_old_search += 1;
        return;
    }
    old.mark(id.0);
    let mut lines: Vec<serde_json::Value> = v.blob(x.analysis).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    lines.retain(|l| !l["prior_pass"].as_bool().unwrap_or(false));
    let mut kids = Vec::new();
    v.children(id, &mut kids);
    let c = v.stored(id);
    let black = usize::from(c.black_to_move());
    let (mut any, mut leads) = (false, false);
    for e in kids {
        let k = v.stored(e.child);
        let Some(number) = k.eval().filter(|_| k.is_open() && v.ext(e.child).is_none_or(|x| x.nodes_invested == 0)) else { continue };
        let uci = e.mv.to_uci();
        if lines.iter().any(|l| l["move"].as_str() == Some(&uci) && l["eval_cp"].as_i64() == Some(number.into())) {
            old.mark(e.child.0);
            m.moves += 1;
        } else {
            any = true;
            leads |= c.eval().is_some_and(|own| if black == 1 { number <= own } else { number >= own });
        }
    }
    if c.is_open() {
        m.left[black] += u64::from(any);
        m.leads[black] += u64::from(leads);
    }
}

/// Eval and move of a position: the entry's, else its own search's.
fn at(v: &View, id: PosId, e: Option<Entry>) -> (Option<i32>, Move) {
    let c: Core = v.core(id);
    if let Some(x) = av2_rules::conv::status_eval(c.status()) {
        return (Some(x), c.best_move);
    }
    match e {
        Some(e) if !e.mv.is_none() => (Some(e.eval.into()), e.mv),
        Some(e) => (Some(e.eval.into()), c.best_move),
        None => (c.eval().map(i32::from), c.best_move),
    }
}

/// The best line, and who gave the eval at its end.
fn line(v: &View, mut id: PosId, plies: usize, old: &OldNet, entry: &dyn Fn(PosId) -> Option<Entry>) -> String {
    let (mut out, mut kids) = (Vec::new(), Vec::new());
    for _ in 0..200 {
        let (_, mv) = at(v, id, entry(id));
        kids.clear();
        v.children(id, &mut kids);
        let Some(e) = kids.iter().find(|e| !mv.is_none() && e.mv == mv) else { break };
        out.push(mv.to_uci());
        if v.ext(e.child).is_none_or(|x| x.nodes_invested == 0) && v.core(e.child).is_open() {
            break; // the eval is of the search above
        }
        id = e.child;
    }
    let who = if old.is_old(id.0, &v.stored(id), F_NEW_NET) { "old" } else { "new" };
    let n = out.len();
    out.truncate(plies);
    format!("{} ({n} plies, {who} net)", out.join(" "))
}

/// What a walk from `root` with this window meets.
fn window(v: &View, root: PosId, old: &OldNet, entry: &dyn Fn(PosId) -> Option<Entry>, white: i32, black: i32, end: Instant) -> String {
    let searched = |id: PosId| v.ext(id).is_some_and(|x| x.nodes_invested > 0);
    let (mut seen, mut level, mut kids) = (HashSet::from([root]), vec![root], Vec::new());
    // By who is to move: met; last searched by the old net; by nobody.
    let (mut met, mut last_old, mut never) = ([0u64; 2], [0u64; 2], [0u64; 2]);
    let (mut unnamed, mut plies, mut whole) = (0, 0, true);
    while !level.is_empty() && whole {
        let mut next = Vec::new();
        for id in level {
            if Instant::now() >= end {
                whole = false;
                break;
            }
            let c = v.stored(id);
            let b = usize::from(c.black_to_move());
            met[b] += 1;
            if !searched(id) {
                never[b] += 1;
            } else if old.is_old(id.0, &c, F_NEW_NET) {
                last_old[b] += 1;
            }
            kids.clear();
            v.children(id, &mut kids);
            // Replies of Black that nobody searched and that have no number.
            let open: Vec<(i32, PosId)> = kids
                .iter()
                .filter(|e| v.stored(e.child).is_open())
                .filter_map(|e| {
                    let known = at(v, e.child, entry(e.child)).0;
                    unnamed += u64::from(b == 1 && known.is_none());
                    Some((known?, e.child))
                })
                .collect();
            let best = if b == 1 { open.iter().map(|x| x.0).min() } else { open.iter().map(|x| x.0).max() };
            let Some(best) = best else { continue };
            next.extend(open.iter().filter(|x| (x.0 - best).abs() <= [white, black][b] && seen.insert(x.1)).map(|x| x.1));
        }
        plies += 1;
        level = next;
    }
    format!(
        "window {white}:{black}{}: {} positions, {plies} plies; [White, Black] to move: all {met:?}, last searched by the old net {last_old:?}, by nobody {never:?}; replies with no number {unnamed}",
        if whole { "" } else { " (not whole)" },
        met[0] + met[1]
    )
}

fn main() {
    let a = Args::parse();
    let t = Instant::now();
    let maps = Maps::open_read_only(&a.path("db").join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let plain = View::new(&maps);
    let shown = Shown::open(&a.path("shown")).unwrap_or_else(|e| die(&e.to_string()));
    let mut old = OldNet::new(a.n("by", 120) as i32);
    let (mut c, mut n) = (Marked::default(), 0);
    let text = std::fs::read_to_string(a.path("new")).unwrap_or_else(|e| die(&e.to_string()));
    for l in text.lines() {
        let mut f = l.split_whitespace().map(|x| x.parse::<u64>().ok());
        if let (Some(Some(id)), Some(Some(budget))) = (f.next(), f.next()) {
            n += 1;
            mark(&plain, &mut old, PosId(id), budget, &mut c);
        }
    }
    println!("new net: {n} positions, {c:?}; {}s", t.elapsed().as_secs());
    let v = View { old: Some(&old), ..View::new(&maps) };
    let mut live = Live::new(load_ready(&v));
    let mut then: HashMap<u32, Entry> = HashMap::with_capacity(live.val.len());
    live.place_all(&v, |id, e| {
        if let Some(e) = e {
            then.insert(id as u32, e);
        }
    });
    drop(live);
    println!("{} positions with moves; {}s", then.len(), t.elapsed().as_secs());
    let (now, new) = (|id: PosId| shown.get(id.0), |id: PosId| then.get(&(id.0 as u32)).copied());
    let plies = a.n("plies", 12) as usize;
    let mut first = None;
    let cp = |x: Option<i32>| x.map_or("-".into(), |x| format!("{:+.2}", f64::from(x) / 100.0));
    for l in std::io::stdin().lines().map_while(Result::ok) {
        let (key, name) = l.split_once(' ').unwrap_or((l.as_str(), ""));
        let Some(id) = Fingerprint::from_hex(key.trim()).ok().and_then(|f| v.lookup(&f)) else { continue };
        first.get_or_insert(id);
        let (x, y) = (at(&plain, id, now(id)), at(&v, id, new(id)));
        println!("{} -> {} {}{name}", cp(x.0), cp(y.0), if x.1 == y.1 { "" } else { "* " });
        println!("    today {}\n    then  {}", line(&plain, id, plies, &old, &now), line(&v, id, plies, &old, &new));
    }
    let windows = a.get("windows").unwrap_or_default().to_string();
    for w in windows.split(',').filter_map(|w| w.split_once(':')) {
        let (Some(root), Ok(white), Ok(black)) = (first, w.0.parse(), w.1.parse()) else { continue };
        let end = || Instant::now() + Duration::from_secs(a.n("seconds", 60));
        println!("today {}", window(&plain, root, &old, &now, white, black, end()));
        println!("then  {}; {}s", window(&v, root, &old, &new, white, black, end()), t.elapsed().as_secs());
    }
    // Every open position with moves, by who is to move and by the eval today:
    // how many, how many with another best move, the mean change.
    let mut all: HashMap<(bool, i32), [f64; 3]> = HashMap::new();
    for (&id, e) in &then {
        let (id, c) = (PosId(id.into()), plain.stored(PosId(id.into())));
        let Some(was) = now(id).filter(|w| c.is_open() && !w.mv.is_none()) else { continue };
        let x = all.entry((c.black_to_move(), (i32::from(was.eval) / 400).clamp(-1, 6))).or_default();
        x[0] += 1.0;
        x[1] += f64::from(u8::from(was.mv != e.mv));
        x[2] += f64::from(e.eval) - f64::from(was.eval);
    }
    let mut all: Vec<_> = all.into_iter().collect();
    all.sort_unstable_by_key(|x| x.0);
    for ((black, band), x) in all {
        println!(
            "{} to move, eval from {:+}: {} positions, {:.1}% another best move, change {:+.2}",
            if black { "Black" } else { "White" },
            band * 4,
            x[0],
            100.0 * x[1] / x[0],
            x[2] / x[0] / 100.0
        );
    }
    let Some(active) = a.get("active") else { return };
    let mut act: HashMap<bool, [f64; 4]> = HashMap::new();
    for l in std::fs::read_to_string(active).unwrap_or_default().lines() {
        let Some(id) = l.split_whitespace().next().and_then(|k| Fingerprint::from_hex(k).ok()).and_then(|f| v.lookup(&f)) else { continue };
        let (Some(was), Some(e)) = (now(id), new(id)) else { continue };
        let c = plain.stored(id);
        if !c.is_open() || was.mv.is_none() {
            continue;
        }
        let x = act.entry(c.black_to_move()).or_default();
        let d = f64::from(e.eval) - f64::from(was.eval);
        x[0] += 1.0;
        x[1] += f64::from(u8::from(was.mv != e.mv));
        x[2] += d;
        x[3] += f64::from(u8::from(d <= -100.0));
    }
    for (black, x) in act {
        println!(
            "searched lately, {} to move: {} positions, {:.1}% another best move, change {:+.2}, {:.1}% fall by 1 or more",
            if black { "Black" } else { "White" },
            x[0],
            100.0 * x[1] / x[0],
            x[2] / x[0] / 100.0,
            100.0 * x[3] / x[0]
        );
    }
}
