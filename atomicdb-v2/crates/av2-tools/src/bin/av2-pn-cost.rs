//! av2-pn-cost: what the exact loop rule of the proof numbers costs the
//! writer, measured on the live tree's own results, beside the writer.
//!
//! ```text
//! av2-pn-cost --db DIR [--minutes 60] [--v1] [--json OUT]
//! ```
//!
//! Builds the table (`av2_proof::exact::rebuild_exact`; with `--v1` today's
//! table too, which reads the whole tree for over an hour), then refreshes
//! it with every frame of the log and times that.  The seeds are all the
//! positions a frame wrote, a superset of what the writer asks for.  At the
//! end the numbers are computed again from nothing and compared with the
//! kept ones.  Never writes the database.

use av2_model::{BlobRef, Claim, Core, Edge, Ext, Fingerprint, GraphRead, Key, PosId, Status};
use av2_projection::LogTail;
use av2_projection::tail::TailError;
use av2_proof::campaign::Campaign;
use av2_proof::exact::{exact_numbers, rebuild_exact};
use av2_proof::gate::GateConfig;
use av2_proof::maintain::Proofs;
use av2_proof::rebuild::{Scope, rebuild};
use av2_proof::refresh::{LoopRule, RefreshConfig};
use av2_store::layout::F_CORE;
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die, emit};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

const CORE_SIZE: u64 = av2_model::record::CORE_SIZE as u64;
type Frame = (u64, Vec<PosId>);

/// The frames of the live log, from the newest segment on (as av2-shown).
fn follow(db: PathBuf) -> Receiver<Frame> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let run = || -> Result<(), TailError> {
            let first = av2_store::log::scan(&db.join("log"))?.last().map_or(1, |s| s.first);
            let (mut tail, mut after) = (LogTail::redo(&db), first.saturating_sub(1));
            loop {
                let from = after;
                let n = tail.read::<TailError>(from, u64::MAX, usize::MAX, |seq, redo| {
                    let mut ids = BTreeSet::new();
                    for r in av2_store::log::redo_records(redo) {
                        let (file, off, bytes) = r.map_err(|e| TailError::Corrupt(e.to_string()))?;
                        if file == F_CORE && !bytes.is_empty() {
                            ids.extend(off / CORE_SIZE..=(off + bytes.len() as u64 - 1) / CORE_SIZE);
                        }
                    }
                    after = seq;
                    tx.send((seq, ids.into_iter().map(PosId).collect())).map_err(|_| TailError::Corrupt("nobody listens".into()))
                })?;
                if n == 0 {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        };
        if let Err(e) = run() {
            die(&format!("the log: {e}"));
        }
    });
    rx
}

/// The positions that existed at the start, whatever the writer adds.
struct Upto<'a>(View<'a>, u64);

impl GraphRead for Upto<'_> {
    fn len(&self) -> u64 {
        self.1
    }
    fn core(&self, id: PosId) -> Core {
        self.0.core(id)
    }
    fn ext(&self, id: PosId) -> Option<Ext> {
        self.0.ext(id)
    }
    fn children(&self, id: PosId, out: &mut Vec<Edge>) {
        let at = out.len();
        self.0.children(id, out);
        let mut i = at;
        while i < out.len() {
            if out[i].child.0 < self.1 { i += 1 } else { out.remove(i); }
        }
    }
    fn parents(&self, id: PosId, out: &mut Vec<PosId>) {
        self.0.parents(id, out);
        out.retain(|p| p.0 < self.1);
    }
    fn lookup(&self, fp: &Fingerprint) -> Option<PosId> {
        self.0.lookup(fp).filter(|p| p.0 < self.1)
    }
    fn fen(&self, id: PosId) -> Option<String> {
        self.0.fen(id)
    }
    fn blob(&self, r: BlobRef) -> Option<Vec<u8>> {
        self.0.blob(r)
    }
    fn claims_on_edges(&self) -> bool {
        self.0.claims_on_edges()
    }
    fn claims(&self, parent: PosId, out: &mut Vec<Claim>) {
        self.0.claims(parent, out)
    }
}

fn open(graph: &Path) -> Maps {
    Maps::open_read_only(graph).unwrap_or_else(|e| die(&e.to_string()))
}

/// The graph once `frame` is in the files.
fn applied(graph: &Path, frame: &Frame) -> Maps {
    for _ in 0..600 {
        let maps = open(graph);
        let v = View::new(&maps);
        if frame.1.iter().all(|&id| v.core_bytes(id.0).is_some_and(|b| Core::decode(b).version >= frame.0)) {
            return maps;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    die("a frame of the log never reached the graph")
}

#[derive(Default)]
struct Cost {
    micros: Vec<u64>,
    processed: u64,
    written: u64,
    guards: u64,
}

impl Cost {
    fn report(&mut self, rule: &str) -> serde_json::Value {
        self.micros.sort_unstable();
        let n = self.micros.len();
        let at = |q: usize| self.micros.get((n * q / 1000).min(n.saturating_sub(1))).copied().unwrap_or(0) as f64 / 1e3;
        let sum: u64 = self.micros.iter().sum();
        json!({"rule": rule, "frames": n, "mean_ms": sum as f64 / 1e3 / n.max(1) as f64,
            "p50_p90_p99_p999_max_ms": [at(500), at(900), at(990), at(999), at(1000)], "sum_s": sum as f64 / 1e6,
            "over_100ms": self.micros.iter().filter(|&&m| m > 100_000).count(),
            "processed": self.processed, "written": self.written, "guards": self.guards})
    }
}

fn main() {
    let a = Args::parse();
    let db = a.path("db");
    let out = a.get("json").map(PathBuf::from);
    let graph = db.join("graph");
    let live = Duration::from_secs_f64(a.f("minutes", 60.0) * 60.0);
    let gate = GateConfig { enabled: false };
    let rx = follow(db.clone());
    let start = Key::of_canonical_fen("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1").fingerprint();
    let maps = open(&graph);
    let v = View::new(&maps);
    let n = v.len();
    let v = Upto(v, n);
    let root = v
        .lookup(&start)
        .or_else(|| v.lookup(&Fingerprint::from_hex("b1791d7fc9ae3d38966568c2").unwrap()))
        .unwrap_or_else(|| die("no root"));
    let campaign = Campaign::default_for(1, root);
    let mut kept: Vec<(&str, Proofs, Cost)> = Vec::new();
    for (rule, loops) in [("exact", LoopRule::Exact), ("v1", LoopRule::V1)] {
        if rule == "v1" && !a.flag("v1") {
            continue;
        }
        let t = Instant::now();
        let (table, rep) = match loops {
            LoopRule::Exact => rebuild_exact(&v, &campaign, gate, Scope::Below(root), 0),
            LoopRule::V1 => rebuild(&v, &campaign, gate, Scope::Below(root), 0),
        };
        emit(&out, &json!({"stage": "built", "rule": rule, "secs": t.elapsed().as_secs_f64(), "report": format!("{rep:?}")}).to_string());
        let mut p = Proofs::new(vec![campaign.clone()], RefreshConfig { loops, ..RefreshConfig::default() });
        p.set_table(1, table);
        kept.push((rule, p, Cost::default()));
    }
    drop(maps);
    // First what arrived meanwhile: not counted, the graph is ahead of it.
    let (mut counted, mut last, mut late) = (None::<Instant>, Instant::now(), 0u64);
    while counted.is_none_or(|t| t.elapsed() < live) {
        let mut frames: Vec<Frame> = rx.try_iter().collect();
        let quiet = frames.is_empty();
        frames.retain(|f| !f.1.is_empty());
        if quiet && counted.is_none() {
            counted = Some(Instant::now());
            emit(&out, &json!({"stage": "caught up", "frames": late}).to_string());
        }
        let Some(newest) = frames.last() else {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        let maps = applied(&graph, newest);
        let v = View::new(&maps);
        for (seq, ids) in &frames {
            late += u64::from(counted.is_none());
            for (_, p, cost) in kept.iter_mut() {
                let t = Instant::now();
                let r = p.refresh(&v, ids, *seq, 0.0);
                if counted.is_some() {
                    cost.micros.push(t.elapsed().as_micros() as u64);
                    cost.processed += r.processed;
                    cost.written += r.written;
                    cost.guards += u64::from(r.guard.is_some());
                }
            }
        }
        if counted.is_some() && last.elapsed() > Duration::from_secs(600) {
            last = Instant::now();
            for (rule, _, c) in kept.iter_mut() {
                emit(&out, &c.report(rule).to_string());
            }
        }
    }
    for (rule, _, c) in kept.iter_mut() {
        emit(&out, &c.report(rule).to_string());
    }
    // Do the kept numbers stay the exact ones?  (The tree moves on while
    // this reads it: a few rows differ for that.)
    let maps = open(&graph);
    let v = View::new(&maps);
    let n = v.len();
    let v = Upto(v, n);
    let t = Instant::now();
    let x = exact_numbers(&v, &campaign, gate, Scope::Below(root));
    for (rule, p, _) in &kept {
        let table = p.table(1).unwrap();
        let (mut open_rows, mut missing, mut differ, mut far) = (0u64, 0u64, [0u64; 2], [0u64; 2]);
        for (i, &id) in x.rows.iter().enumerate() {
            if v.core(id).status() != Status::Unknown {
                continue;
            }
            open_rows += 1;
            let Some(r) = table.get(id) else {
                missing += 1;
                continue;
            };
            for (k, (have, want)) in [(r.pn, x.pn[i]), (r.dn, x.dn[i])].into_iter().enumerate() {
                differ[k] += u64::from(have != want);
                far[k] += u64::from(have.max(want) > 10 * have.min(want).max(1));
            }
        }
        emit(&out, &json!({"stage": "compared", "rule": rule, "secs": t.elapsed().as_secs_f64(), "open_rows": open_rows,
            "missing": missing, "differ_pn_dn": differ, "over_10x_pn_dn": far}).to_string());
    }
}
