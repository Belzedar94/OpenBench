//! The startup rebuild of the proof tables (D5, docs/proofs-perf.md /
//! docs/server.md "Proof tables at start").
//!
//! Proof numbers live in memory (owner decision D5): the writer keeps them
//! current from each batch's proof calls (`Proofs::after_batch`), but after a
//! start the tables are empty, so the root shows PN 1 / DN 1 and the pn
//! selector (`selector.rs`) has nothing to descend until landings have
//! rebuilt them piece by piece.  This module rebuilds each active campaign's
//! table from scratch (`av2_proof::rebuild::rebuild`, scope: the campaign
//! root's open subtree, stored numbers gate-off) **in the background**, so the
//! writer serves at once:
//!
//! 1. before the build reads anything, the slot starts *collecting*: every
//!    batch's proof calls committed from then on are kept (`after_commit`);
//! 2. a thread rebuilds over [`LiveGraph`], the committed graph read one
//!    record at a time (each read consistent; the whole walk is not one
//!    snapshot, which is why step 1 exists);
//! 3. the next commit after the build finishes installs the tables
//!    (`Proofs::set_table`) and replays the collected calls on the committed
//!    graph (`Proofs::after_batch`), so every position written while the build
//!    ran is refreshed with its ancestors, as the incremental path would have.
//!
//! Until the install the tables are the incremental ones (empty after a start,
//! then whatever the landings refreshed): the selector descends those, so it
//! mints less well for a few minutes but does not stop.

use av2_model::{BlobRef, Claim, Core, Edge, Ext, Fingerprint, GraphRead, PosId};
use av2_proof::rebuild::{RebuildReport, Scope};
use av2_proof::{ProofTable, SharedProofs};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// The committed graph through a store reader, one consistent read per call,
/// limited to the positions that existed when it was made (`n`): the build
/// sizes its arrays from `len`, and positions created while it runs are
/// hidden (the batches that created them are among the replayed calls).
pub struct LiveGraph(pub av2_store::Reader, pub u64);

impl LiveGraph {
    pub fn new(reader: av2_store::Reader) -> LiveGraph {
        let n = reader.read(|v| v.len());
        LiveGraph(reader, n)
    }
}

impl GraphRead for LiveGraph {
    fn len(&self) -> u64 {
        self.1
    }
    fn core(&self, id: PosId) -> Core {
        self.0.read(|v| v.core(id))
    }
    fn ext(&self, id: PosId) -> Option<Ext> {
        self.0.read(|v| v.ext(id))
    }
    fn children(&self, id: PosId, out: &mut Vec<Edge>) {
        let got = self.0.read(|v| {
            let mut t = Vec::new();
            v.children(id, &mut t);
            t
        });
        out.extend(got.into_iter().filter(|e| e.child.0 < self.1));
    }
    fn parents(&self, id: PosId, out: &mut Vec<PosId>) {
        let got = self.0.read(|v| {
            let mut t = Vec::new();
            v.parents(id, &mut t);
            t
        });
        out.extend(got.into_iter().filter(|p| p.0 < self.1));
    }
    fn lookup(&self, fp: &Fingerprint) -> Option<PosId> {
        self.0.read(|v| v.lookup(fp)).filter(|p| p.0 < self.1)
    }
    fn fen(&self, id: PosId) -> Option<String> {
        self.0.read(|v| v.fen(id))
    }
    fn blob(&self, r: BlobRef) -> Option<Vec<u8>> {
        self.0.read(|v| v.blob(r))
    }
    fn claims_on_edges(&self) -> bool {
        self.0.read(|v| v.claims_on_edges())
    }
    fn claims(&self, parent: PosId, out: &mut Vec<Claim>) {
        let got = self.0.read(|v| {
            let mut t = Vec::new();
            v.claims(parent, &mut t);
            t
        });
        out.extend(got);
    }
}

/// One finished campaign table.
pub struct Built {
    pub campaign: u32,
    pub table: ProofTable,
    pub report: RebuildReport,
    pub secs: f64,
}

/// One committed batch's proof calls, its sequence number, its time and
/// the positions whose display-only entropy inputs it changed.
pub type CommittedCalls = (Vec<Vec<PosId>>, u64, f64, Vec<PosId>);

/// What the writer and the build thread share.
#[derive(Default)]
pub struct RebuildSlot {
    /// Proof calls of the batches committed since the build started.
    pub collecting: Option<Vec<CommittedCalls>>,
    /// The tables, once built (installed by the next commit).
    pub ready: Option<Vec<Built>>,
    /// Set once installed: (rows per campaign, calls replayed).
    pub installed: Option<(Vec<(u32, u64)>, usize)>,
}

pub type SharedRebuild = Arc<Mutex<RebuildSlot>>;

/// Called by the writer after each commit (`PipelineRules::after_commit`),
/// after the batch's own incremental refresh: keep the batch's calls while
/// collecting, and install the tables if they are ready.
pub fn on_commit(
    slot: &SharedRebuild,
    proofs: &SharedProofs,
    committed: &dyn GraphRead,
    calls: &[Vec<PosId>],
    touched: &[PosId],
    seq: u64,
    now: f64,
) {
    let mut s = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = s.collecting.as_mut()
        && (!calls.is_empty() || !touched.is_empty())
    {
        c.push((calls.to_vec(), seq, now, touched.to_vec()));
    }
    let Some(built) = s.ready.take() else { return };
    let collected = s.collecting.take().unwrap_or_default();
    let t = Instant::now();
    let mut p = proofs.write().unwrap_or_else(|e| e.into_inner());
    let mut rows = Vec::new();
    for b in built {
        rows.push((b.campaign, b.report.rows));
        p.set_table(b.campaign, b.table);
    }
    for (calls, seq, now, touched) in &collected {
        p.after_batch(committed, calls, *seq, *now);
        p.touch_entropy(committed, touched);
    }
    eprintln!(
        "av2-server: proof tables installed ({rows:?} rows), {} batches of proof calls replayed in {:.2} s",
        collected.len(),
        t.elapsed().as_secs_f64()
    );
    s.installed = Some((rows, collected.len()));
}

/// Start collecting and spawn the build of every active campaign's table.
pub fn spawn(reader: av2_store::Reader, proofs: SharedProofs, slot: SharedRebuild) -> std::thread::JoinHandle<()> {
    slot.lock().unwrap().collecting = Some(Vec::new());
    let campaigns: Vec<av2_proof::Campaign> = proofs.read().unwrap().campaigns.iter().filter(|c| c.active).cloned().collect();
    let exact = proofs.read().unwrap().cfg.loops == av2_proof::refresh::LoopRule::Exact;
    std::thread::Builder::new()
        .name("av2-proof-rebuild".into())
        .spawn(move || {
            let g = LiveGraph::new(reader);
            let seq = g.0.applied_seq();
            let mut out = Vec::new();
            for c in &campaigns {
                let t = Instant::now();
                let gate = av2_proof::gate::GateConfig { enabled: false };
                let (table, report) = if exact {
                    av2_proof::exact::rebuild_exact(&g, c, gate, Scope::Below(c.root), seq)
                } else {
                    av2_proof::rebuild::rebuild(&g, c, gate, Scope::Below(c.root), seq)
                };
                let secs = t.elapsed().as_secs_f64();
                eprintln!("av2-server: proof table of campaign {} rebuilt: {report:?} in {secs:.1} s", c.id);
                out.push(Built { campaign: c.id, table, report, secs });
            }
            slot.lock().unwrap_or_else(|e| e.into_inner()).ready = Some(out);
        })
        .expect("proof rebuild thread")
}

/// Largest chunk of `POST /admin/entropy-recompute` (the writer waits on the
/// proofs lock for one chunk).
pub const ENTROPY_RECOMPUTE_MAX_CHUNK: u64 = 200_000;

/// `POST /admin/entropy-recompute?from=ID&count=N`: display only, a one-off
/// for a live table.  Recomputes the stored entropy of up to `count`
/// (default 50,000, at most [`ENTROPY_RECOMPUTE_MAX_CHUNK`]) rows from id
/// `from` (default 0) of every active campaign on the committed graph read
/// one record at a time ([`LiveGraph`]), carries the changes up, and
/// answers `next` (the `from` of the next call; `null` at the end).  Writes
/// nothing but `h`: no row is created, no number changes.
pub fn admin_entropy_recompute(reader: &av2_store::Reader, proofs: &SharedProofs, query: &str) -> Result<serde_json::Value, (u16, String)> {
    let (mut from, mut count) = (0u64, 50_000u64);
    for kv in query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        match k {
            "from" => from = v.parse().map_err(|_| (400, format!("from {v:?}")))?,
            "count" => count = v.parse::<u64>().map_err(|_| (400, format!("count {v:?}")))?.clamp(1, ENTROPY_RECOMPUTE_MAX_CHUNK),
            _ => return Err((400, format!("unknown parameter {k:?}"))),
        }
    }
    let g = LiveGraph::new(reader.clone());
    let t = Instant::now();
    let (next, recomputed) = proofs.write().unwrap_or_else(|e| e.into_inner()).recompute_entropy(&g, from, count);
    Ok(serde_json::json!({"from": from, "count": count, "next": next, "recomputed": recomputed, "secs": t.elapsed().as_secs_f64()}))
}
