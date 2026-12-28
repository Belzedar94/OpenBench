//! av2-line-sweep: what a line sweep would ask for below a position now.
//! Read-only, beside the live writer; it does not know what already waits in
//! the queue.
//!
//! ```text
//! av2-line-sweep --db DIR --line g1f3,f7f6 [--limits none,300,550] [--max N] [--show N]
//! ```

use av2_model::{GraphRead, PosId};
use av2_queue::line_sweep::{Ask, SWEEP_BATCH, SWEEP_MAX_POSITIONS, Walk, step, walk};
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die};
use std::time::Instant;

fn main() {
    let a = Args::parse();
    let maps = Maps::open_read_only(&a.path("db").join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let v = View::new(&maps);
    let start_fen = av2_chess::start_fen();
    let mut at = (0..v.len().min(1_000))
        .map(PosId)
        .find(|&p| v.fen(p).as_deref() == Some(start_fen.as_str()))
        .unwrap_or_else(|| die("no start position"));
    let mut edges = Vec::new();
    for m in a.get("line").unwrap_or("").split(',').filter(|m| !m.is_empty()) {
        edges.clear();
        v.children(at, &mut edges);
        at = edges.iter().find(|e| e.mv.to_uci() == m).unwrap_or_else(|| die(&format!("no {m} in the tree"))).child;
    }
    let (max, show) = (a.n("max", SWEEP_MAX_POSITIONS as u64) as usize, a.n("show", 3) as usize);
    println!("position {} {} {:?}", at.0, v.fen(at).unwrap_or_default(), v.core(at).status());
    for l in a.get("limits").unwrap_or("none,300,550").split(',') {
        let limit = l.parse::<i32>().ok();
        let begin = Instant::now();
        // The slowest single read is what other readers and the writer feel.
        let (mut w, mut worst) = (Walk::new(at.0, max), 0f64);
        loop {
            let batch = w.batch(SWEEP_BATCH);
            if batch.is_empty() {
                break;
            }
            let t = Instant::now();
            let s = step(&v, &batch, limit);
            worst = worst.max(t.elapsed().as_secs_f64());
            w.absorb(s);
        }
        let (n, under, complete, secs) = (w.positions(), w.under(), w.complete(), begin.elapsed().as_secs_f64());
        let asks = w.into_asks();
        // Asked for although somebody searched it: White to move, and its top
        // move is not in the tree (or it has none).
        let again: Vec<String> = asks
            .iter()
            .filter_map(|a| match *a {
                Ask::Position(p) => v.ext(PosId(p)).filter(|x| x.nodes_invested != 0 || x.backed_nodes != 0).map(|_| {
                    let c = v.core(PosId(p));
                    format!("{p} {} {} expanded {} black {}", c.best_move.to_uci(), c.backed_move.to_uci(), c.expanded(), c.black_to_move())
                }),
                Ask::RepliesOf(_) => None,
            })
            .collect();
        println!("  already searched among them: {} {:?}", again.len(), again.iter().take(4).collect::<Vec<_>>());
        let replies = asks.iter().filter(|a| matches!(a, Ask::RepliesOf(_))).count();
        println!(
            "limit {l}: {} searches missing ({replies} of them whole positions of replies), {under} replies below the limit, {n} positions read, complete {complete}, {secs:.2} s, slowest read {:.0} ms",
            asks.len(),
            worst * 1000.0
        );
        for x in asks.iter().take(show) {
            let (what, p) = match *x {
                Ask::Position(p) => ("position", p),
                Ask::RepliesOf(p) => ("replies of", p),
            };
            println!("  {what} {p} {}", v.fen(PosId(p)).unwrap_or_default());
        }
        let twice = walk(&v, at.0, limit, max).into_asks();
        println!("  a second walk: {}", if twice == asks { "the same" } else { "different (the tree moved)" });
    }
}
