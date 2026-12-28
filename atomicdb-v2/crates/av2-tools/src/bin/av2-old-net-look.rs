//! av2-old-net-look: what the shown evals would be if an eval that only the
//! old net gave counted divided (jean_heibig, 28-Dec-2026).  Read-only, beside
//! the live writer.
//!
//! ```text
//! av2-old-net-look --db DIR --shown FILE --new FILE [--by 120] [--plies 12] [--active FILE] < KEYS
//! ```
//!
//! `--new`: `id budget` of what the new net searched, a line each.  Standard
//! input: `key name`; for each the eval and the main line, today and then.
//! `--active`: keys; how many of these positions change their best move.

use av2_model::{Core, Fingerprint, GraphRead, Move, PosId};
use av2_store::mapped::Maps;
use av2_store::old_net::OldNet;
use av2_store::shown::{Entry, Shown};
use av2_store::view::View;
use av2_tools::minimax::{Live, load_ready};
use av2_tools::{Args, die};
use std::collections::HashMap;
use std::time::Instant;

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
    let who = if old.is_old(id.0, &v.stored(id)) { "old" } else { "new" };
    let n = out.len();
    out.truncate(plies);
    format!("{} ({n} plies, {who} net)", out.join(" "))
}

fn main() {
    let a = Args::parse();
    let t = Instant::now();
    let maps = Maps::open_read_only(&a.path("db").join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let plain = View::new(&maps);
    let shown = Shown::open(&a.path("shown")).unwrap_or_else(|e| die(&e.to_string()));
    let mut old = OldNet::new(a.n("by", 120) as i32);
    let (mut kept, mut n) = (0, 0);
    let text = std::fs::read_to_string(a.path("new")).unwrap_or_else(|e| die(&e.to_string()));
    for l in text.lines() {
        let mut f = l.split_whitespace().map(|x| x.parse::<u64>().ok());
        if let (Some(Some(id)), Some(Some(budget))) = (f.next(), f.next()) {
            n += 1;
            kept += u64::from(!old.mark_search(&plain, id, budget));
        }
    }
    println!("new net: {n} positions, {kept} of them keep a longer old search; {}s", t.elapsed().as_secs());
    // Evals of an older search kept on moves that the last one does not name.
    let mut left = [0u64; 5];
    for l in text.lines().step_by(20) {
        let Some(id) = l.split_whitespace().next().and_then(|x| x.parse().ok()).map(PosId) else { continue };
        let c = plain.stored(id);
        if !c.is_open() || !plain.claims_on_edges() {
            continue;
        }
        left[0] += 1;
        let lines: Vec<serde_json::Value> =
            plain.ext(id).and_then(|x| plain.blob(x.analysis)).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let named = |m: Move| lines.iter().any(|l| l["move"].as_str().is_some_and(|s| s == m.to_uci()));
        let (mut claims, mut kids) = (Vec::new(), Vec::new());
        plain.claims(id, &mut claims);
        plain.children(id, &mut kids);
        let black = c.black_to_move();
        let val = shown.get(id.0).map(|e| e.eval);
        let (mut any, mut leads) = (false, false);
        for k in claims.iter().filter(|k| !named(k.mv)) {
            let Some(e) = kids.iter().find(|e| e.mv == k.mv) else { continue };
            if !plain.stored(e.child).is_open() || plain.ext(e.child).is_some_and(|x| x.nodes_invested > 0) {
                continue;
            }
            any = true;
            leads |= val.is_some_and(|v| if black { k.eval_cp <= v } else { k.eval_cp >= v });
        }
        left[1 + usize::from(black)] += u64::from(any);
        left[3 + usize::from(black)] += u64::from(leads);
    }
    println!(
        "of {} open positions the new net searched: evals left from an older search in {} (White) + {} (Black); they give the eval in {} + {}",
        left[0], left[1], left[2], left[3], left[4]
    );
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
    let cp = |x: Option<i32>| x.map_or("-".into(), |x| format!("{:+.2}", f64::from(x) / 100.0));
    for l in std::io::stdin().lines().map_while(Result::ok) {
        let (key, name) = l.split_once(' ').unwrap_or((l.as_str(), ""));
        let Some(id) = Fingerprint::from_hex(key.trim()).ok().and_then(|f| v.lookup(&f)) else { continue };
        let (x, y) = (at(&plain, id, now(id)), at(&v, id, new(id)));
        println!("{} -> {} {}{name}", cp(x.0), cp(y.0), if x.1 == y.1 { "" } else { "* " });
        println!("    today {}\n    then  {}", line(&plain, id, plies, &old, &now), line(&v, id, plies, &old, &new));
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
