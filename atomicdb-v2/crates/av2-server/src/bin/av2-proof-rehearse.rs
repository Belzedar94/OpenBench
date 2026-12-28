//! `av2-proof-rehearse --db DIR [--most N] [--part N] [--climbs N] FILE.pvr...`:
//! the job that writes a proof's positions, run on a store opened read-only,
//! every write kept in memory.  Measurement only.

use av2_model::graph::GraphError;
use av2_model::{BlobRef, Core, Edge, Ext, Fingerprint, GraphRead, GraphWrite, PosId, Status};
use av2_server::maintenance::{Ctx, EventLog, Host, JobMetrics, LoggedEvent, MaintInput, MaintOutput, proof_positions as pp};
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_store::mapped::Maps;
use av2_store::view::View;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

struct Overlay {
    maps: Maps,
    base: u64,
    cores: HashMap<u64, Core>,
    exts: HashMap<u64, Ext>,
    kids: HashMap<u64, Vec<Edge>>,
    parents: HashMap<u64, Vec<PosId>>,
    fens: Vec<Option<String>>,
    by_key: HashMap<Fingerprint, PosId>,
    proof: Vec<u8>,
}

impl Overlay {
    fn v(&self) -> View<'_> {
        View::new(&self.maps)
    }
}

const PROOF: BlobRef = BlobRef(u64::MAX - 7);

impl GraphRead for Overlay {
    fn len(&self) -> u64 {
        self.base + self.fens.len() as u64
    }
    fn core(&self, id: PosId) -> Core {
        self.cores.get(&id.0).copied().unwrap_or_else(|| self.v().core(id))
    }
    fn ext(&self, id: PosId) -> Option<Ext> {
        self.exts.get(&id.0).copied().or_else(|| (id.0 < self.base).then(|| self.v().ext(id)).flatten())
    }
    fn children(&self, id: PosId, out: &mut Vec<Edge>) {
        match self.kids.get(&id.0) {
            Some(k) => out.extend_from_slice(k),
            None if id.0 < self.base => self.v().children(id, out),
            None => {}
        }
    }
    fn parents(&self, id: PosId, out: &mut Vec<PosId>) {
        if id.0 < self.base {
            self.v().parents(id, out);
        }
        out.extend(self.parents.get(&id.0).into_iter().flatten());
    }
    fn lookup(&self, fp: &Fingerprint) -> Option<PosId> {
        self.by_key.get(fp).copied().or_else(|| self.v().lookup(fp).filter(|p| p.0 < self.base))
    }
    fn fen(&self, id: PosId) -> Option<String> {
        if id.0 < self.base { self.v().fen(id) } else { self.fens[(id.0 - self.base) as usize].clone() }
    }
    fn blob(&self, r: BlobRef) -> Option<Vec<u8>> {
        if r == PROOF { Some(self.proof.clone()) } else { self.v().blob(r) }
    }
    fn claims_on_edges(&self) -> bool {
        self.v().claims_on_edges()
    }
    fn claims(&self, parent: PosId, out: &mut Vec<av2_model::Claim>) {
        if parent.0 < self.base {
            self.v().claims(parent, out)
        }
    }
}

impl GraphWrite for Overlay {
    fn create(&mut self, fp: Fingerprint, fen: Option<&str>, core: Core) -> Result<PosId, GraphError> {
        let id = PosId(self.len());
        self.fens.push(fen.map(str::to_string));
        self.cores.insert(id.0, core);
        self.by_key.insert(fp, id);
        Ok(id)
    }
    fn put_core(&mut self, id: PosId, core: Core) -> Result<(), GraphError> {
        self.cores.insert(id.0, core);
        Ok(())
    }
    fn put_ext(&mut self, id: PosId, ext: Ext) -> Result<(), GraphError> {
        self.exts.insert(id.0, ext);
        Ok(())
    }
    fn set_children(&mut self, id: PosId, edges: &[Edge]) -> Result<(), GraphError> {
        let mut old = Vec::new();
        self.children(id, &mut old);
        for e in edges.iter().filter(|e| !old.iter().any(|o| o.child == e.child)) {
            self.parents.entry(e.child.0).or_default().push(id);
        }
        self.kids.insert(id.0, edges.to_vec());
        Ok(())
    }
    fn put_blob(&mut self, _: &[u8]) -> Result<BlobRef, GraphError> {
        Ok(BlobRef(u64::MAX - 9))
    }
}

struct Rehearsal {
    state: Mutex<(Overlay, PipelineRules)>,
    accepted: Vec<LoggedEvent>,
    took: Mutex<Vec<f64>>,
    receipts: Mutex<Vec<Value>>,
    closed: Mutex<Vec<String>>,
}

impl EventLog for Rehearsal {
    fn last_with(&self, _: &str, _: &str) -> Result<Option<LoggedEvent>, String> {
        Ok(None)
    }
    fn since(&self, kind: &str, _: Option<i64>, _: i64, _: i64) -> Result<Vec<LoggedEvent>, String> {
        Ok(if kind == "PROVARI_ACCEPTED" { self.accepted.clone() } else { Vec::new() })
    }
    fn ts_of(&self, _: i64) -> Result<Option<i64>, String> {
        Ok(None)
    }
    fn payloads_for_key(&self, _: &str, _: &str) -> Result<Vec<Value>, String> {
        Ok(Vec::new())
    }
}

impl Host for Rehearsal {
    fn read(&self, f: &mut dyn FnMut(&dyn GraphRead)) {
        f(&self.state.lock().unwrap().0)
    }
    fn submit(&self, input: MaintInput) -> Result<MaintOutput, String> {
        if let MaintInput::Record { payload, .. } = &input {
            self.receipts.lock().unwrap().push(payload.clone());
            return Ok(MaintOutput::Recorded);
        }
        let mut s = self.state.lock().unwrap();
        let (g, rules) = &mut *s;
        let mut facts = Vec::new();
        let t = Instant::now();
        let out = av2_rules::Rules::apply(rules, g, &[PipelineInput::Maint(Box::new(input))], &mut facts).map_err(|e| e.to_string())?;
        self.took.lock().unwrap().push(t.elapsed().as_secs_f64() * 1e3);
        for f in facts {
            if let av2_facts::Fact::Closure(c) = f {
                self.closed.lock().unwrap().push(format!("{} {} {}", c.key, c.status, c.closure));
            }
        }
        match out.into_iter().next() {
            Some(PipelineOutput::Maint(o)) => Ok(o),
            other => Err(format!("unexpected output {other:?}")),
        }
    }
    fn log(&self) -> Option<&dyn EventLog> {
        Some(self)
    }
    fn now_ms(&self) -> i64 {
        av2_server::maintenance::wall_ms()
    }
    fn sleep(&self, _: Duration, _: &AtomicBool) -> bool {
        true
    }
}

/// `--events FILE`: every accepted proof in turn, read from the store, on one
/// overlay, as the job would write them.  Then every old position it wrote is
/// compared with the store.
fn all(db: &str, events: &str, job: &pp::ProofPositions) {
    let maps = Maps::open_read_only(&std::path::Path::new(db).join("graph")).expect("the store");
    let base = View::new(&maps).len();
    let list = std::fs::read_to_string(events).expect("the events");
    let accepted = list.lines().map(|l| {
        let v: Value = serde_json::from_str(l).expect("an event");
        LoggedEvent { id: v["id"].as_i64().expect("an id"), ts: 0, payload: v["payload"].clone() }
    });
    let g = Overlay {
        maps,
        base,
        cores: HashMap::new(),
        exts: HashMap::new(),
        kids: HashMap::new(),
        parents: HashMap::new(),
        fens: Vec::new(),
        by_key: HashMap::new(),
        proof: Vec::new(),
    };
    let h = Rehearsal {
        state: Mutex::new((g, PipelineRules::with_defaults(PosId(0)))),
        accepted: accepted.collect(),
        took: Mutex::default(),
        receipts: Mutex::default(),
        closed: Mutex::default(),
    };
    let t = Instant::now();
    let r = job.run(&Ctx { host: &h, stop: &AtomicBool::new(false), metrics: &JobMetrics::default() });
    let total = t.elapsed().as_secs_f64();
    let mut ms = h.took.into_inner().unwrap();
    ms.sort_by(f64::total_cmp);
    let at = |q: f64| ms.get(((ms.len() as f64 - 1.0) * q) as usize).copied().unwrap_or(0.0).round();
    let receipts = h.receipts.into_inner().unwrap();
    let done: Vec<&Value> = receipts.iter().filter(|v| v.get("accepted").is_some()).collect();
    let sum = |k: &str| done.iter().filter_map(|v| v[k].as_u64()).sum::<u64>();
    let bad: Vec<&&Value> = done.iter().filter(|v| v.get("error").is_some() || v["conflicts"].as_u64() > Some(0)).take(20).collect();
    let g = h.state.into_inner().unwrap().0;
    // What may never happen to a position that was in the tree.
    let (mut same, mut solved, mut flipped, mut reopened, mut longer, mut shorter) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut odd = Vec::new();
    for (id, new) in g.cores.iter().filter(|(k, _)| **k < base) {
        let old = View::new(&g.maps).core(PosId(*id));
        let was = odd.len();
        if old.is_open() {
            if new.is_open() { same += 1 } else { solved += 1 }
        } else if new.is_open() {
            reopened += 1;
            odd.push(*id);
        } else if new.status() != old.status() {
            flipped += 1;
            odd.push(*id);
        } else {
            match (old.mate(), new.mate()) {
                (Some(a), Some(b)) if b > a => {
                    longer += 1;
                    odd.push(*id);
                }
                (Some(a), Some(b)) if b < a => shorter += 1,
                (None, Some(_)) => shorter += 1,
                _ => same += 1,
            }
        }
        if odd.len() > was && was < 12 {
            println!(
                "ODD {:?} {:?} {:?} -> {:?} {:?}",
                View::new(&g.maps).fen(PosId(*id)),
                old.status(),
                old.mate(),
                new.status(),
                new.mate()
            );
        }
    }
    println!(
        "{}",
        json!({"result": r.as_ref().err(), "events": h.accepted.len(), "receipts": done.len(), "bad": bad, "positions": sum("positions"),
            "created": sum("created"), "closed": sum("closed"), "improved": sum("improved"), "conflicts": sum("conflicts"),
            "total_s": total, "inputs": ms.len(), "writer_s": ms.iter().sum::<f64>() / 1e3, "ms_p50": at(0.5), "ms_p99": at(0.99), "ms_max": at(1.0),
            "old_rows": {"solved": solved, "shorter": shorter, "same": same, "longer": longer, "flipped": flipped, "reopened": reopened},
            "new_rows": g.fens.len(), "fen_bytes": g.fens.iter().flatten().map(String::len).sum::<usize>(), "edges": g.kids.values().map(Vec::len).sum::<usize>()})
    );
}

/// `--sample N`: `N` positions of every proof, as many of each size (by powers
/// of two) as there are, with what their own part of the proof holds.  An
/// eval of ours, open or not, goes with them where the tree has one.
fn sample(db: &str, events: &str, tb: Option<av2_tb::Tablebases>, n: usize, cut: usize, sum: bool) {
    use av2_prepare::provari_walk::walk;
    let maps = Maps::open_read_only(&std::path::Path::new(db).join("graph")).expect("the store");
    let g = View::new(&maps);
    let probe = |fen: &str, men: usize| tb.as_ref().and_then(|t| t.probe_wdl_en_passant(fen, men));
    for l in std::fs::read_to_string(events).expect("the events").lines() {
        let v: Value = serde_json::from_str(l).expect("an event");
        let blob = v["payload"]["proof_blob"].as_u64().expect("a blob");
        let Some(bytes) = g.blob(BlobRef(blob)) else { continue };
        let w = match walk(&bytes, tb.is_some().then_some(&probe), 4_000_000) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("{blob}: {e}");
                continue;
            }
        };
        let (white, tables) = (w.attacker_white, w.tablebases > 0);
        let l = w.list(usize::MAX);
        drop(w);
        let Ok(rows) = pp::rows(&l, tables) else { continue };
        drop(l);
        let mut leaves: Vec<f64> = Vec::with_capacity(rows.len());
        for r in &rows {
            leaves.push(if r.next.is_empty() { 1.0 } else { r.next.iter().map(|(_, j)| leaves[*j as usize]).sum() });
        }
        // By the size the recursive rule counts, which is known for every row.
        let mut bands: Vec<Vec<u32>> = Vec::new();
        for (i, x) in leaves.iter().enumerate().filter(|(i, _)| !rows[*i].next.is_empty()) {
            let b = x.log2() as usize;
            if bands.len() <= b {
                bands.resize(b + 1, Vec::new());
            }
            bands[b].push(i as u32);
        }
        // The key orders the rows of a band: the same choice every time, and
        // no part of the proof before another.
        let mut picked = vec![rows.len() as u32 - 1];
        for b in &mut bands {
            b.sort_by_key(|i| rows[*i as usize].new.key.fingerprint());
        }
        for k in 0.. {
            let before = picked.len();
            picked.extend(bands.iter().filter_map(|b| b.get(k)).copied());
            if picked.len() == before || picked.len() >= n {
                break;
            }
        }
        picked.sort_unstable();
        picked.dedup();
        let (mut stamp, mut stack) = (vec![u32::MAX; rows.len()], Vec::new());
        if sum {
            added_up(&rows, &picked, blob, white);
            continue;
        }
        if cut > 0 {
            hidden(&rows, &picked, cut, blob, white);
            continue;
        }
        for i in picked {
            let r = &rows[i as usize];
            let (mut seen, mut ends) = (0u64, 0u64);
            stack.push(i);
            stamp[i as usize] = i;
            while let Some(j) = stack.pop() {
                seen += 1;
                let next = &rows[j as usize].next;
                ends += u64::from(next.is_empty());
                for (_, k) in next {
                    if stamp[*k as usize] != i {
                        stamp[*k as usize] = i;
                        stack.push(*k);
                    }
                }
            }
            // What each reply's own part holds: together more than `seen`,
            // for the positions they share.
            let mut kids: Vec<u64> = Vec::new();
            if r.best.is_none() && r.next.len() > 1 && seen < 400_000 {
                for (n, (_, k)) in r.next.iter().enumerate() {
                    let mark = u32::MAX - 1 - n as u32;
                    let mut held = 0u64;
                    stack.push(*k);
                    stamp[*k as usize] = mark;
                    while let Some(j) = stack.pop() {
                        held += 1;
                        for (_, m) in &rows[j as usize].next {
                            if stamp[*m as usize] != mark {
                                stamp[*m as usize] = mark;
                                stack.push(*m);
                            }
                        }
                    }
                    kids.push(held);
                }
                // The marks are used again by the next position picked.
                stamp.fill(u32::MAX);
            }
            let core = g.lookup(&r.new.key.fingerprint()).map(|p| (g.core(p), g.ext(p).map_or(0, |e| e.visits)));
            println!(
                "{}",
                json!({"kids": kids, "proof": blob, "fen": r.new.fen, "winner": if white { "white" } else { "black" }, "ends": ends, "positions": seen,
                    "tree_leaves": leaves[i as usize], "mate_plies": r.mate, "root": i as usize + 1 == rows.len(),
                    "eval": core.and_then(|c| c.0.eval()), "visits": core.map(|c| c.1), "open": core.map(|c| c.0.is_open())})
            );
        }
    }
}

/// `--cut D`: what a proof looks like when only its first plies are known.
/// For the root and up to four large positions of each proof, at every depth
/// up to `D`: how many positions are seen, and the positions at the edge with
/// the real size of what hides below each one.
fn hidden(rows: &[av2_closure::proof_rows::ProofRow], picked: &[u32], cut: usize, blob: u64, white: bool) {
    let part = |from: &[u32], stamp: &mut Vec<u32>, mark: u32| {
        let (mut stack, mut held) = (Vec::new(), 0u64);
        for i in from {
            if stamp[*i as usize] != mark {
                stamp[*i as usize] = mark;
                stack.push(*i);
            }
        }
        while let Some(j) = stack.pop() {
            held += 1;
            for (_, k) in &rows[j as usize].next {
                if stamp[*k as usize] != mark {
                    stamp[*k as usize] = mark;
                    stack.push(*k);
                }
            }
        }
        held
    };
    let (mut stamp, mut mark) = (vec![0u32; rows.len()], 0u32);
    let root = rows.len() as u32 - 1;
    let mut starts = vec![root];
    starts.extend(picked.iter().rev().filter(|i| **i != root).take(60));
    let mut told = 0;
    for start in starts {
        mark += 1;
        let size = part(&[start], &mut stamp, mark);
        if size < 1_000 || told == 5 {
            continue;
        }
        told += 1;
        let mut met = std::collections::HashSet::from([start]);
        let (mut edge, mut inside, mut levels) = (vec![start], 0usize, Vec::new());
        for _ in 0..cut {
            let mut next = Vec::new();
            for i in &edge {
                inside += 1;
                next.extend(rows[*i as usize].next.iter().map(|(_, k)| *k).filter(|k| met.insert(*k)));
            }
            edge = next;
            if edge.is_empty() || edge.len() > 150 {
                break;
            }
            let below: Vec<Value> = edge
                .iter()
                .map(|i| {
                    mark += 1;
                    json!([rows[*i as usize].new.fen, part(&[*i], &mut stamp, mark), rows[*i as usize].mate])
                })
                .collect();
            levels.push(json!({"seen": inside, "edge": below}));
        }
        println!(
            "{}",
            json!({"proof": blob, "winner": if white { "white" } else { "black" }, "root": start == root, "fen": rows[start as usize].new.fen,
                "positions": size, "levels": levels})
        );
    }
}

/// `--sum`: the real sizes of the positions `d` plies down, added up level by
/// level to the start, against the real size of the start (Max, 28-Dec-2026).
/// Positions reached by two move orders count twice at every level; each
/// exponent `a` takes `a * log2(real replies)` bits off where the losing side
/// moves.  A real reply is one with 16 positions or more below it.  Each `q`
/// joins the replies as `(sum of size^q)^(1/q)` (celierra, 28-Dec-2026).
/// `once`: the sizes of the positions `d` plies down, each position once.
fn added_up(rows: &[av2_closure::proof_rows::ProofRow], picked: &[u32], blob: u64, white: bool) {
    const OFF: [f64; 6] = [0.0, 0.05, 0.1, 0.15, 0.2, 0.3];
    const NORM: [f64; 8] = [1.05, 1.1, 1.15, 1.2, 1.25, 1.35, 1.5, 2.0];
    const N: usize = OFF.len() + NORM.len();
    struct Sizes<'a> {
        rows: &'a [av2_closure::proof_rows::ProofRow],
        stamp: Vec<u32>,
        mark: u32,
        known: std::collections::HashMap<u32, u64>,
        steps: u64,
    }
    impl Sizes<'_> {
        fn of(&mut self, i: u32) -> u64 {
            if let Some(n) = self.known.get(&i) {
                return *n;
            }
            self.mark += 1;
            let (mut stack, mut held) = (vec![i], 0u64);
            self.stamp[i as usize] = self.mark;
            while let Some(j) = stack.pop() {
                held += 1;
                for (_, k) in &self.rows[j as usize].next {
                    if self.stamp[*k as usize] != self.mark {
                        self.stamp[*k as usize] = self.mark;
                        stack.push(*k);
                    }
                }
            }
            self.steps += held;
            self.known.insert(i, held);
            held
        }
        fn up(&mut self, i: u32, left: usize, memo: &mut std::collections::HashMap<(u32, usize), [f64; N]>) -> [f64; N] {
            if left == 0 || self.rows[i as usize].next.is_empty() {
                return [self.of(i) as f64; N];
            }
            if let Some(v) = memo.get(&(i, left)) {
                return *v;
            }
            let next: Vec<u32> = self.rows[i as usize].next.iter().map(|(_, k)| *k).collect();
            let real = next.iter().filter(|k| self.of(**k) >= 16).count().max(1) as f64;
            let mut v = [0.0; N];
            for k in next {
                let below = self.up(k, left - 1, memo);
                for (j, (x, y)) in v.iter_mut().zip(below).enumerate() {
                    *x += if j < OFF.len() { y } else { y.powf(NORM[j - OFF.len()]) };
                }
            }
            for (x, a) in v.iter_mut().zip(OFF) {
                *x = 1.0 + *x * real.powf(-a);
            }
            for (x, q) in v[OFF.len()..].iter_mut().zip(NORM) {
                *x = 1.0 + x.powf(1.0 / q);
            }
            memo.insert((i, left), v);
            v
        }
    }
    let once = |z: &mut Sizes, start: u32, d: usize| {
        let mut at = std::collections::BTreeSet::from([start]);
        for _ in 0..d {
            at = at
                .iter()
                .flat_map(|i| {
                    let next = &rows[*i as usize].next;
                    if next.is_empty() { vec![*i] } else { next.iter().map(|(_, k)| *k).collect() }
                })
                .collect();
        }
        at.iter().map(|i| z.of(*i)).sum::<u64>()
    };
    let mut z = Sizes { rows, stamp: vec![0; rows.len()], mark: 0, known: Default::default(), steps: 0 };
    let root = rows.len() as u32 - 1;
    let mut starts = vec![root];
    starts.extend(picked.iter().rev().filter(|i| **i != root));
    let mut told = 0;
    for start in starts {
        let size = z.of(start);
        if size < 1_000 || told == 12 || z.steps > 1_500_000_000 {
            continue;
        }
        told += 1;
        let deep: Vec<_> = [2, 4, 6, 8]
            .iter()
            .filter(|_| z.steps < 1_500_000_000)
            .copied()
            .collect::<Vec<usize>>()
            .into_iter()
            .map(|d| json!([d, z.up(start, d, &mut Default::default()).to_vec(), once(&mut z, start, d)]))
            .collect();
        println!(
            "{}",
            json!({"proof": blob, "winner": if white { "white" } else { "black" }, "root": start == root, "fen": rows[start as usize].new.fen,
                "positions": size, "off": OFF, "norm": NORM, "sum": deep})
        );
    }
}

/// `--sizes`: one line per open, searched position of the tree that lies in an
/// accepted proof: its eval and what its own part of the proof holds.
fn sizes(db: &str, events: &str, tb: Option<av2_tb::Tablebases>) {
    use av2_prepare::provari_walk::walk;
    let maps = Maps::open_read_only(&std::path::Path::new(db).join("graph")).expect("the store");
    let g = View::new(&maps);
    let probe = |fen: &str, men: usize| tb.as_ref().and_then(|t| t.probe_wdl_en_passant(fen, men));
    let mut met = std::collections::HashSet::new();
    let mut blobs = std::collections::HashSet::new();
    for l in std::fs::read_to_string(events).expect("the events").lines() {
        let v: Value = serde_json::from_str(l).expect("an event");
        let blob = v["payload"]["proof_blob"].as_u64().expect("a blob");
        if !blobs.insert(blob) {
            continue;
        }
        let Some(bytes) = g.blob(BlobRef(blob)) else { continue };
        let w = match walk(&bytes, tb.is_some().then_some(&probe), 4_000_000) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("{blob}: {e}");
                continue;
            }
        };
        let (white, tables) = (w.attacker_white, w.tablebases > 0);
        let l = w.list(usize::MAX);
        drop(w);
        let Ok(rows) = pp::rows(&l, tables) else { continue };
        drop(l);
        // Leaves as the recursive rule counts them: a position met by two
        // lines counts twice.
        let mut leaves: Vec<f64> = Vec::with_capacity(rows.len());
        for r in &rows {
            leaves.push(if r.next.is_empty() { 1.0 } else { r.next.iter().map(|(_, j)| leaves[*j as usize]).sum() });
        }
        let (mut stamp, mut stack, mut work) = (vec![u32::MAX; rows.len()], Vec::new(), 0u64);
        for (i, r) in rows.iter().enumerate().rev() {
            let Some(p) = g.lookup(&r.new.key.fingerprint()) else { continue };
            let c = g.core(p);
            let visits = g.ext(p).map_or(0, |e| e.visits);
            if !c.is_open() || visits == 0 || work > 300_000_000 || !met.insert(p.0) {
                continue;
            }
            let (mut seen, mut ends) = (0u64, 0u64);
            stack.push(i as u32);
            stamp[i] = i as u32;
            while let Some(j) = stack.pop() {
                seen += 1;
                let next = &rows[j as usize].next;
                ends += u64::from(next.is_empty());
                for (_, k) in next {
                    if stamp[*k as usize] != i as u32 {
                        stamp[*k as usize] = i as u32;
                        stack.push(*k);
                    }
                }
            }
            work += seen;
            println!(
                "{}",
                json!({"blob": blob, "root": i + 1 == rows.len(), "white": white, "winner_moves": c.black_to_move() != white, "eval": c.eval(),
                    "backed": c.backed(), "expanded": c.expanded(), "visits": visits, "positions": seen, "ends": ends,
                    "tree_leaves_log2": leaves[i].log2(), "mate": r.mate, "men": r.new.fen.split(' ').next().unwrap().chars().filter(|c| c.is_ascii_alphabetic()).count()})
            );
        }
    }
}

fn main() {
    let (mut db, mut cfg, mut tb, mut files, mut events) = (String::new(), pp::Config::default(), None, Vec::new(), String::new());
    let mut args = std::env::args().skip(1);
    let (mut only_sizes, mut per_proof, mut cut, mut sum) = (false, 0, 0, false);
    while let Some(a) = args.next() {
        let mut v = || args.next().expect("a value");
        match a.as_str() {
            "--db" => db = v(),
            "--events" => events = v(),
            "--sizes" => only_sizes = true,
            "--sample" => per_proof = v().parse().expect("--sample N"),
            "--cut" => cut = v().parse().expect("--cut D"),
            "--sum" => sum = true,
            "--tb" => tb = Some(av2_tb::Tablebases::open_list_with(&v(), av2_tb::Access::Mmap)),
            "--most" => cfg.most = v().parse().expect("--most N"),
            "--part" => cfg.part = v().parse().expect("--part N"),
            "--climbs" => cfg.climbs = v().parse().expect("--climbs N"),
            _ => files.push(a),
        }
    }
    if per_proof > 0 {
        return sample(&db, &events, tb, per_proof, cut, sum);
    }
    if only_sizes {
        return sizes(&db, &events, tb);
    }
    let job = pp::ProofPositions::new(cfg, tb);
    if !events.is_empty() {
        return all(&db, &events, &job);
    }
    for f in files {
        let maps = Maps::open_read_only(&std::path::Path::new(&db).join("graph")).expect("the store");
        let base = View::new(&maps).len();
        let proof = std::fs::read(&f).expect("the proof");
        let g = Overlay {
            maps,
            base,
            cores: HashMap::new(),
            exts: HashMap::new(),
            kids: HashMap::new(),
            parents: HashMap::new(),
            fens: Vec::new(),
            by_key: HashMap::new(),
            proof,
        };
        let h = Rehearsal {
            state: Mutex::new((g, PipelineRules::with_defaults(PosId(0)))),
            accepted: vec![LoggedEvent { id: 1, ts: 0, payload: json!({"key": "", "proof_blob": PROOF.0}) }],
            took: Mutex::default(),
            receipts: Mutex::default(),
            closed: Mutex::default(),
        };
        let t = Instant::now();
        let r = job.run(&Ctx { host: &h, stop: &AtomicBool::new(false), metrics: &JobMetrics::default() });
        let total = t.elapsed().as_secs_f64();
        let mut ms = h.took.into_inner().unwrap();
        ms.sort_by(f64::total_cmp);
        let at = |q: f64| ms.get(((ms.len() as f64 - 1.0) * q) as usize).copied().unwrap_or(0.0).round();
        let s = h.state.into_inner().unwrap();
        let old: Vec<(&u64, &Core)> = s.0.cores.iter().filter(|(k, _)| **k < base).collect();
        let decided = old.iter().filter(|(k, c)| c.status() != Status::Unknown && View::new(&s.0.maps).core(PosId(**k)).is_open()).count();
        println!(
            "{}",
            json!({"file": f, "result": r.err(), "receipt": h.receipts.into_inner().unwrap().pop(), "total_s": total, "inputs": ms.len(),
                "writer_s": ms.iter().sum::<f64>() / 1e3, "ms_p50": at(0.5), "ms_p95": at(0.95), "ms_p99": at(0.99), "ms_max": at(1.0),
                "tree_rows_written": old.len(), "tree_rows_solved": decided, "closures": h.closed.into_inner().unwrap().into_iter().take(30).collect::<Vec<_>>()})
        );
    }
}
