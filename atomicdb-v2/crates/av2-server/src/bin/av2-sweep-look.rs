//! `av2-sweep-look --db DIR [--limit CP] [--weak CP] [--show N]`: what a line
//! sweep would ask for from every key on standard input, on the real tree,
//! read-only beside the live writer.  The same walk is made a second time in
//! the plainest way and the two are compared.

use av2_model::{Fingerprint, GraphRead, Move, PosId, Status};
use av2_queue::line_sweep::{Ask, Goal, SWEEP_MAX_POSITIONS, Walk, step};
use av2_rules::conv::best_known_eval;
use av2_server::api::line_sweep::end_line;
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

fn searched(g: &dyn GraphRead, p: PosId) -> bool {
    g.ext(p).is_some_and(|x| x.nodes_invested != 0 || x.backed_nodes != 0)
}

/// The rule of the docs page, written again: from White's positions the best
/// move, from Black's the best searched reply on the main line and every
/// searched reply below the limit.
fn plain(g: &dyn GraphRead, root: u64, goal: Goal) -> (HashSet<(u64, Move)>, usize) {
    let mut ends = HashSet::new();
    let mut seen = HashSet::from([root]);
    let mut todo = vec![(root, true)];
    // The main line first, so that a position on it is on it.
    let mut later = Vec::new();
    let mut kids = Vec::new();
    while let Some((p, main)) = todo.pop().or_else(|| later.pop()) {
        let id = PosId(p);
        let c = g.core(id);
        if c.status() != Status::Unknown {
            continue;
        }
        kids.clear();
        g.children(id, &mut kids);
        let own = g.ext(id).is_some_and(|x| x.nodes_invested != 0);
        let weak = own && best_known_eval(&c).zip(goal.weak).is_some_and(|(v, w)| v < w);
        if !c.black_to_move() {
            let mv = if c.backed_move.is_none() { c.best_move } else { c.backed_move };
            if let Some(e) = kids.iter().find(|e| !mv.is_none() && e.mv == mv) {
                if weak && g.core(e.child).status() == Status::Unknown && !searched(g, e.child) {
                    ends.insert((p, mv));
                }
                if seen.insert(e.child.0) {
                    if main { todo.push((e.child.0, true)) } else { later.push((e.child.0, false)) }
                }
            }
            continue;
        }
        let mut open: Vec<(u64, i32)> = Vec::new();
        let mut unseen: Option<(i32, Move)> = None;
        for e in &kids {
            if g.core(e.child).status() != Status::Unknown || open.iter().any(|o| o.0 == e.child.0) {
                continue;
            }
            let Some(v) = best_known_eval(&g.edge_core(id, e)) else { continue };
            if searched(g, e.child) {
                open.push((e.child.0, v));
            } else if unseen.is_none_or(|u| v < u.0) {
                unseen = Some((v, e.mv));
            }
        }
        let Some(&(best, least)) = open.iter().min_by_key(|o| o.1) else {
            if let Some((_, mv)) = unseen.filter(|_| weak) {
                ends.insert((p, mv));
            }
            continue;
        };
        if main && seen.insert(best) {
            todo.push((best, true));
        }
        for (child, v) in open {
            if (goal.limit.is_some_and(|l| v < l) || (main && v == least && child == best)) && seen.insert(child) {
                later.push((child, false));
            }
        }
    }
    (ends, seen.len())
}

fn main() {
    let a = Args::parse();
    let maps = Maps::open_read_only(&a.path("db").join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let v = View::new(&maps);
    let num = |name: &str| a.get(name).map(|s| s.parse::<i32>().unwrap_or_else(|_| die(&format!("--{name}: a number"))));
    let goal = Goal { limit: num("limit"), replies: false, weak: num("weak") };
    let show = num("show").unwrap_or(2) as usize;
    for key in std::io::stdin().lines().map_while(Result::ok) {
        let Some(root) = Fingerprint::from_hex(key.trim()).ok().and_then(|f| v.lookup(&f)) else {
            println!("{key}: not in the tree");
            continue;
        };
        let clock = Instant::now();
        let mut w = Walk::new(root.0, SWEEP_MAX_POSITIONS);
        let mut worst = 0.0f64;
        loop {
            let batch = w.batch(200);
            if batch.is_empty() {
                break;
            }
            let one = Instant::now();
            w.absorb(step(&v, &batch, goal));
            worst = worst.max(one.elapsed().as_secs_f64());
        }
        let took = clock.elapsed().as_secs_f64();
        let ends: Vec<(u64, Move)> =
            w.asks().into_iter().filter_map(|a| if let Ask::LineOf(p, m) = a { Some((p, m)) } else { None }).collect();
        let lines_at = Instant::now();
        let (mut asked, mut lens, mut ghost, mut deep) = (HashSet::new(), HashMap::new(), 0, 0);
        for &(end, first) in &ends {
            let line = end_line(&v, end, first);
            *lens.entry(line.len()).or_insert(0) += 1;
            for x in &line {
                match x.pos {
                    Some(p) if x.ask => {
                        asked.insert(p);
                    }
                    None => ghost += 1,
                    _ => deep += 1,
                }
            }
        }
        let lines_took = lines_at.elapsed().as_secs_f64();
        let (own, own_seen) = plain(&v, root.0, goal);
        let walked: HashSet<(u64, Move)> = ends.iter().copied().collect();
        let mut lens: Vec<_> = lens.into_iter().collect();
        lens.sort_unstable();
        println!(
            "{} walk {took:.2}s (longest read {worst:.3}s) lines {lines_took:.2}s positions {} complete {} ends {} | searches: {} in the tree, {ghost} not in it yet, {deep} not needed | line lengths {lens:?} | plain walk: {} ends, {} positions, {} only there, {} only here",
            &key.trim()[..12.min(key.trim().len())],
            w.positions(),
            w.complete(),
            ends.len(),
            asked.len(),
            own.len(),
            own_seen,
            own.difference(&walked).count(),
            walked.difference(&own).count(),
        );
        for &(end, first) in ends.iter().take(show) {
            let c = v.core(PosId(end));
            let way: Vec<String> = w.line(end).iter().map(|m| m.to_uci()).collect();
            println!(
                "  end after {} plies, eval {:?}, black to move {}: {}",
                way.len(),
                best_known_eval(&c),
                c.black_to_move(),
                way.join(",")
            );
            let line = end_line(&v, end, first);
            println!("    {}", line.iter().map(|x| format!("{}{}", x.uci, if x.ask { "*" } else { "" })).collect::<Vec<_>>().join(" "));
        }
    }
}
