//! av2-line-sweep: what a line sweep would ask for below a position now.
//! Read-only, beside the live writer; it does not know what already waits in
//! the queue.
//!
//! ```text
//! av2-line-sweep --db DIR --line g1f3,f7f6 [--limits none,300,550] [--max N] [--show N]
//! av2-line-sweep --db DIR --line g1f3,f7f6 --simulate CAP [--limits ...] [--seed N]
//! ```
//!
//! `--simulate`: whole sweeps on the real tree, with made-up results that stay
//! in memory.

use av2_model::record::{F_BLACK_TO_MOVE, F_EXPANDED};
use av2_model::{BlobRef, Claim, Closure, Core, Edge, Ext, Fingerprint, GraphRead, Move, PosId, Proof, Status};
use av2_queue::line_sweep::{Ask, Ladder, SWEEP_BATCH, SWEEP_MAX_POSITIONS, Walk, limits_for, next_asks, step, walk};
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

/// The real tree with changes kept in memory.
struct Over<'a> {
    v: View<'a>,
    base: u64,
    cores: HashMap<u64, Core>,
    exts: HashMap<u64, Ext>,
    kids: HashMap<u64, Vec<Edge>>,
    fens: Vec<String>,
    by_key: HashMap<Fingerprint, PosId>,
}

impl GraphRead for Over<'_> {
    fn len(&self) -> u64 {
        self.base + self.fens.len() as u64
    }
    fn core(&self, id: PosId) -> Core {
        self.cores.get(&id.0).copied().unwrap_or_else(|| self.v.core(id))
    }
    fn ext(&self, id: PosId) -> Option<Ext> {
        self.exts.get(&id.0).copied().or_else(|| (id.0 < self.base).then(|| self.v.ext(id)).flatten())
    }
    fn children(&self, id: PosId, out: &mut Vec<Edge>) {
        match self.kids.get(&id.0) {
            Some(k) => out.extend_from_slice(k),
            None if id.0 < self.base => self.v.children(id, out),
            None => {}
        }
    }
    fn parents(&self, id: PosId, out: &mut Vec<PosId>) {
        if id.0 < self.base {
            self.v.parents(id, out)
        }
    }
    fn lookup(&self, fp: &Fingerprint) -> Option<PosId> {
        self.by_key.get(fp).copied().or_else(|| self.v.lookup(fp).filter(|p| p.0 < self.base))
    }
    fn fen(&self, id: PosId) -> Option<String> {
        if id.0 < self.base { self.v.fen(id) } else { self.fens.get((id.0 - self.base) as usize).cloned() }
    }
    fn blob(&self, r: BlobRef) -> Option<Vec<u8>> {
        self.v.blob(r)
    }
    fn claims_on_edges(&self) -> bool {
        self.v.claims_on_edges()
    }
    fn claims(&self, parent: PosId, out: &mut Vec<Claim>) {
        if parent.0 < self.base {
            self.v.claims(parent, out)
        }
    }
}

impl Over<'_> {
    /// Every legal move of the position is in the tree from now on.
    fn expand(&mut self, id: PosId) -> Vec<Edge> {
        let fen = self.fen(id).unwrap_or_default();
        let mut edges = Vec::new();
        self.children(id, &mut edges);
        for uci in av2_chess::legal_moves(&fen).unwrap_or_default() {
            if edges.iter().any(|e| e.mv.to_uci() == uci) {
                continue;
            }
            let (Ok(mv), Ok(next)) = (Move::parse(&uci), av2_chess::apply_move(&fen, &uci)) else { continue };
            let fp = av2_chess::key_of(&next).fingerprint();
            let child = self.lookup(&fp).unwrap_or_else(|| {
                let p = PosId(self.len());
                let mut c = Core::default();
                c.set_flag(F_BLACK_TO_MOVE, next.split(' ').nth(1) == Some("b"));
                if av2_chess::legal_moves(&next).is_ok_and(|m| m.is_empty()) {
                    c.set_status(Status::WhiteWin, Closure::Minimax, Proof::None);
                }
                self.fens.push(next.clone());
                self.cores.insert(p.0, c);
                self.by_key.insert(fp, p);
                p
            });
            edges.push(Edge { child, mv });
        }
        let mut c = self.core(id);
        c.set_flag(F_EXPANDED, true);
        self.cores.insert(id.0, c);
        self.kids.insert(id.0, edges.clone());
        edges
    }

    /// A made-up search result: an eval near `about`, a random top move, and
    /// one position in eight solved.
    fn result(&mut self, id: PosId, about: i32, rng: &mut u64) {
        let mut below = |n: u64| {
            *rng ^= *rng << 13;
            *rng ^= *rng >> 7;
            *rng ^= *rng << 17;
            *rng % n
        };
        let edges = self.expand(id);
        let mut c = self.core(id);
        if below(8) == 0 {
            c.set_status(Status::WhiteWin, Closure::Minimax, Proof::None);
        }
        c.eval_cp = (about + below(300) as i32 - 100).clamp(100, 9_000) as i16;
        if !edges.is_empty() {
            c.best_move = edges[below(edges.len() as u64) as usize].mv;
        }
        self.cores.insert(id.0, c);
        let mut x = self.ext(id).unwrap_or_default();
        x.nodes_invested = 64_000_000;
        self.exts.insert(id.0, x);
    }
}

fn simulate(v: View<'_>, base: u64, root: PosId, limit: Option<i32>, cap: usize, max: usize, mut rng: u64) {
    let mut g =
        Over { v, base, cores: HashMap::new(), exts: HashMap::new(), kids: HashMap::new(), fens: Vec::new(), by_key: HashMap::new() };
    let (mut sent, mut waiting): (HashSet<u64>, Vec<u64>) = (HashSet::new(), Vec::new());
    let (mut rounds, mut opened, mut faults, mut most) = (0, 0, 0, 0f64);
    let begin = Instant::now();
    let end = loop {
        if rounds == 5_000 || begin.elapsed().as_secs() > 60 {
            break "no end in sight";
        }
        rounds += 1;
        let t = Instant::now();
        let w = walk(&g, root.0, limit, max);
        most = most.max(t.elapsed().as_secs_f64());
        let (mut missing, mut born) = (Vec::new(), 0);
        for a in w.into_asks() {
            match a {
                Ask::Position(p) => missing.push(p),
                Ask::RepliesOf(p) if born < 200 => {
                    g.expand(PosId(p));
                    born += 1;
                }
                Ask::RepliesOf(_) => {}
            }
        }
        opened += born;
        if born > 0 {
            continue;
        }
        let live: HashSet<u64> = waiting.iter().copied().collect();
        for k in next_asks(&missing, &sent, |k| live.contains(k), cap) {
            let (c, x) = (g.core(PosId(k)), g.ext(PosId(k)).unwrap_or_default());
            // Asked twice, solved, or searched with a top move that is in the tree.
            let mut edges = Vec::new();
            g.children(PosId(k), &mut edges);
            let known = x.nodes_invested > 0 && c.eval().is_some() && edges.iter().any(|e| e.mv == c.best_move);
            faults += usize::from(!sent.insert(k) || !c.is_open() || known);
            waiting.push(k);
        }
        faults += usize::from(sent.len() > cap);
        if missing.iter().any(|k| !sent.contains(k)) && sent.len() < cap {
            faults += 1;
        }
        if waiting.is_empty() {
            break if sent.len() == cap { "every request used" } else { "nothing is missing" };
        }
        // A third of them come back.
        for _ in 0..1 + waiting.len() / 3 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let k = waiting.swap_remove((rng % waiting.len() as u64) as usize);
            g.result(PosId(k), limit.unwrap_or(1_000), &mut rng);
            if waiting.is_empty() {
                break;
            }
        }
    };
    println!(
        "limit {limit:?} cap {cap}: {end}; {} requests in {rounds} turns, {opened} positions opened, {faults} faults, longest walk {most:.2} s, all {:.1} s",
        sent.len(),
        begin.elapsed().as_secs_f64()
    );
}

fn main() {
    let a = Args::parse();
    let maps = Maps::open_read_only(&a.path("db").join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let v = View::new(&maps);
    let mut at = v
        .lookup(&av2_model::Key::of_canonical_fen(av2_rules::testkit::START_FEN).fingerprint())
        .unwrap_or_else(|| die("no start position"));
    let mut edges = Vec::new();
    for m in a.get("line").unwrap_or("").split(',').filter(|m| !m.is_empty()) {
        edges.clear();
        v.children(at, &mut edges);
        at = edges.iter().find(|e| e.mv.to_uci() == m).unwrap_or_else(|| die(&format!("no {m} in the tree"))).child;
    }
    let (max, show) = (a.n("max", SWEEP_MAX_POSITIONS as u64) as usize, a.n("show", 3) as usize);
    println!("position {} {} {:?}", at.0, v.fen(at).unwrap_or_default(), v.core(at).status());
    if a.get("offer").is_some() {
        // The door's own way: at most three seconds, short reads.
        let begin = Instant::now();
        let mut l = Ladder::new(at.0, max);
        while begin.elapsed().as_secs() < 3 {
            let batch = l.batch(200);
            if batch.is_empty() {
                break;
            }
            l.absorb(step(&v, &batch, Ladder::LIMIT));
        }
        let walked = begin.elapsed().as_secs_f64();
        let mut asks: Vec<(i32, Ask)> = l.asks().map(|(a, n)| (n, a)).collect();
        asks.sort_by_key(|a| a.0);
        let (mut found, mut known, closed) = (Vec::new(), l.known_to(), asks.iter().filter(|a| matches!(a.1, Ask::RepliesOf(_))).count());
        for (need, a) in asks {
            match a {
                Ask::Position(_) => found.push((need, 1)),
                Ask::RepliesOf(_) if begin.elapsed().as_secs() >= 6 => {
                    known = Some(known.map_or(need, |k| k.min(need)));
                    break;
                }
                Ask::RepliesOf(p) => {
                    found.push((need, av2_chess::legal_moves(&v.fen(PosId(p)).unwrap_or_default()).map_or(0, |m| m.len())));
                }
            }
        }
        println!(
            "walk {walked:.2} s, all {:.2} s, {closed} positions of replies, known to {known:?}: {:?}",
            begin.elapsed().as_secs_f64(),
            limits_for(found, known, &[50, 500, 5_000, 50_000])
        );
        return;
    }
    for l in a.get("limits").unwrap_or("none,300,550").split(',') {
        let limit = l.parse::<i32>().ok();
        let cap = a.n("simulate", 0) as usize;
        if cap > 0 {
            for n in 0..a.n("runs", 3) {
                simulate(View::new(&maps), v.len(), at, limit, cap, max, a.n("seed", 28) * 0x9e37_79b9 + n + 1);
            }
            continue;
        }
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
