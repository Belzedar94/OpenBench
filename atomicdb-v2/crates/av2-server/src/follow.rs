//! The v1 follower's mode (b): v1's ingest jobs land through the real
//! pipeline; v1's edges are checked against what the landings built.
//!
//! Per poll (`ModeB::apply_poll`):
//! 1. v1's trusted accounts that the writer does not trust yet become a
//!    people `TrustAdd` meta op (logged, so a restart rebuilds them);
//! 2. every job not landed yet is prepared outside the writer by a bounded
//!    pool (`threads`, 4 by default: the chess library's lock contention
//!    makes more threads slower) with `av2_landing::v1job::prepare_job`
//!    against a snapshot of its position, then submitted in v1's job order
//!    as `PipelineInput::Search`; a job whose position a landing of the same
//!    poll creates is prepared again after that landing (up to three rounds);
//! 3. one `PipelineInput::Facts` logs the jobs as read (`SearchLanded`, the
//!    payload byte for byte), v1's events, the jobs that could not be
//!    prepared, and the follower's cursor, last;
//! 4. v1's edges are checked: the parent, the child and the edge itself must
//!    be in the graph (a missing one is checked once more at the next poll).
//!
//! **Hybrid** (`ModeB::apply_hybrid`): v1's structure is copied first
//! (`PipelineInput::Mirror`, positions and edges as mode (a), including the
//! ones v1 creates through API seeds, requests and doors), then the jobs land
//! for values.  Where a landing expands a position that already has v1's
//! edges, the two move lists are compared: moves only v2 would create, moves
//! only v1 has, and moves leading to a different child key are counted
//! (`struct_*`) and the first few of each poll logged (`v1.structure_diff`),
//! without blocking anything.
//!
//! Exactly once: a job landed by a frame after the newest cursor is in that
//! frame's `SEARCH_LANDED` fact; on restart the follower collects those
//! tasks (`mirror::last_cursor_and_landed`) and does not land them again.

use crate::Service;
use crate::pipeline::{PipelineInput, PipelineOutput};
use av2_facts::{Fact, Opaque, RawJson, SearchLanded};
use av2_landing::PreparedLanding;
use av2_landing::v1job::{JobError, job_inputs, job_now, prepare_job, snapshot_for};
use av2_model::{Edge, Fingerprint, GraphRead, Move};
use av2_store::Reader;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::sync::Arc;

/// One v1 job as the follower read it.
#[derive(Clone, Debug)]
pub struct Job {
    /// v1's `IngestJob.id`.
    pub id: u64,
    pub fact: SearchLanded,
    /// The `AnalysisTask` columns `apply_job` reads (`None`: no task row).
    pub task_row: Option<Map<String, Value>>,
}

/// One v1 edge to check.
#[derive(Clone, Copy, Debug)]
pub struct EdgeCheck {
    pub id: u64,
    pub parent: Fingerprint,
    pub mv: Move,
    pub child: Fingerprint,
}

#[derive(Clone, Debug, Default)]
pub struct Counts {
    pub landed: u64,
    pub already_closed: u64,
    pub rejected: u64,
    pub skipped_landed: u64,
    pub unknown_position: u64,
    /// Hybrid: jobs whose position was not in v2 yet, handed back to be read
    /// again (the structure copy may still be behind).
    pub deferred: u64,
    pub prepare_failed: u64,
    pub edges_checked: u64,
    pub edges_present: u64,
    /// After their second check.
    pub edges_missing_parent: u64,
    pub edges_missing_child: u64,
    pub edges_missing_edge: u64,
    pub trust_added: u64,
    /// Hybrid: what the structure copies did.
    pub mirror_positions: u64,
    pub mirror_edges_added: u64,
    pub mirror_edges_present: u64,
    /// Hybrid: v2's expansion against v1's edges of the same position.
    pub struct_compared: u64,
    pub struct_v2_only: u64,
    pub struct_v1_only: u64,
    pub struct_key_mismatch: u64,
    /// Where a poll's time goes (milliseconds, summed).
    pub ms_mirror: u64,
    pub ms_prepare: u64,
    pub ms_land: u64,
    pub ms_facts: u64,
    /// Preparation, per job: proof steps spent, budgets exhausted, and the
    /// time of each job (CPU of one preparer thread) by bucket: under 10 ms,
    /// 100 ms, 1 s, and above.
    pub prep_jobs: u64,
    pub prep_steps: u64,
    pub prep_exhausted: u64,
    pub prep_ms_total: u64,
    pub prep_buckets: [u64; 4],
    pub prep_ms_with_steps: u64,
    pub prep_jobs_with_steps: u64,
}

/// v2's expansion of a position against the edges it already has (v1's).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StructDiff {
    pub v2_only: Vec<String>,
    pub v1_only: Vec<String>,
    pub key_mismatch: Vec<String>,
}

impl StructDiff {
    pub fn is_empty(&self) -> bool {
        self.v2_only.is_empty() && self.v1_only.is_empty() && self.key_mismatch.is_empty()
    }
}

/// Compare a prepared expansion with the edges `pos` has in `g` (nothing to
/// compare when it has none).
pub fn struct_diff(g: &dyn GraphRead, pos: av2_model::PosId, exp: &av2_expand::PreparedExpansion) -> Option<StructDiff> {
    let mut es: Vec<Edge> = Vec::new();
    g.children(pos, &mut es);
    if es.is_empty() {
        return None;
    }
    let mut d = StructDiff::default();
    let have: std::collections::HashMap<String, av2_model::PosId> = es.iter().map(|e| (e.mv.to_uci(), e.child)).collect();
    for c in &exp.children {
        match have.get(&c.uci) {
            None => d.v2_only.push(c.uci.clone()),
            Some(&id) => {
                let fp = c.key.fingerprint();
                if g.lookup(&fp) != Some(id) {
                    d.key_mismatch.push(c.uci.clone());
                }
            }
        }
    }
    let ours: HashSet<&str> = exp.children.iter().map(|c| c.uci.as_str()).collect();
    for e in &es {
        let u = e.mv.to_uci();
        if !ours.contains(u.as_str()) {
            d.v1_only.push(u);
        }
    }
    Some(d)
}

pub struct ModeB {
    pub svc: Arc<Service<PipelineInput, PipelineOutput>>,
    reader: Reader,
    threads: usize,
    trusted: HashSet<String>,
    /// Tasks landed and not yet covered by a committed cursor.
    done: HashSet<u64>,
    recheck: Vec<EdgeCheck>,
    pub counts: Counts,
    /// Each job's preparation time (ms), for percentiles.
    prep_samples: Vec<u32>,
    /// Hybrid: compare each expansion with v1's edges.
    pub hybrid: bool,
}

/// Prepare `jobs` on `threads` threads (each a contiguous slice, results in
/// order).
pub fn prepare_all(
    reader: &Reader,
    jobs: &[&Job],
    trusted: &HashSet<String>,
    threads: usize,
) -> Vec<(Result<PreparedLanding, JobError>, std::time::Duration)> {
    let one = |j: &Job| {
        let t = std::time::Instant::now();
        let r = (|| {
            let snap = reader.read(|g| snapshot_for(g, &j.fact))?;
            let account = job_inputs(&j.fact, j.task_row.as_ref()).map(|(s, t)| t.account(&s)).unwrap_or_default();
            prepare_job(&snap, &j.fact, j.task_row.as_ref(), trusted.contains(&account), None, job_now(&j.fact))
        })();
        (r, t.elapsed())
    };
    if jobs.len() < 2 || threads < 2 {
        return jobs.iter().map(|j| one(j)).collect();
    }
    let per = jobs.len().div_ceil(threads.min(jobs.len()));
    std::thread::scope(|s| {
        let hs: Vec<_> = jobs.chunks(per).map(|c| s.spawn(move || c.iter().map(|j| one(j)).collect::<Vec<_>>())).collect();
        hs.into_iter().flat_map(|h| h.join().expect("preparer thread")).collect()
    })
}

fn opaque(kind: &str, data: Value) -> Fact {
    Fact::Opaque(Opaque { kind: kind.into(), data: RawJson(data.to_string()) })
}

impl ModeB {
    /// `landed`: tasks a frame after the newest cursor already landed.
    pub fn new(svc: Arc<Service<PipelineInput, PipelineOutput>>, threads: usize, landed: HashSet<u64>) -> ModeB {
        let reader = svc.reader();
        ModeB {
            svc,
            reader,
            threads: threads.max(1),
            trusted: HashSet::new(),
            done: landed,
            recheck: Vec::new(),
            counts: Counts::default(),
            prep_samples: Vec::new(),
            hybrid: false,
        }
    }

    /// Hybrid mode: copy v1's structure (`mirror`, without its cursor), then
    /// land the jobs and log `facts` (the cursor last) as `apply_poll`.
    pub fn apply_hybrid(
        &mut self,
        mirror: crate::mirror::MirrorInput,
        jobs: &[Job],
        facts: Vec<Fact>,
        cursor: &mut dyn FnMut(&[u64]) -> Fact,
    ) -> Result<Vec<u64>, String> {
        let t = std::time::Instant::now();
        let ack = self.svc.submit_wait(PipelineInput::Mirror(Box::new(mirror)))?;
        if let PipelineOutput::Mirrored(o) = ack.output {
            self.counts.mirror_positions += o.positions_created as u64;
            self.counts.mirror_edges_added += o.edges_added as u64;
            self.counts.mirror_edges_present += o.edges_present as u64;
        }
        self.counts.ms_mirror += t.elapsed().as_millis() as u64;
        self.apply_poll(jobs, facts, Vec::new(), cursor)
    }

    /// A percentile of the jobs' preparation times so far (ms).
    pub fn prep_pct(&self, p: f64) -> u32 {
        if self.prep_samples.is_empty() {
            return 0;
        }
        let mut v = self.prep_samples.clone();
        v.sort_unstable();
        v[(((p / 100.0) * (v.len() - 1) as f64).round() as usize).min(v.len() - 1)]
    }

    /// v1's trusted accounts (the whole list, every poll).
    pub fn sync_trusted(&mut self, names: &[String]) -> Result<(), String> {
        for n in names {
            if !n.is_empty() && !self.trusted.contains(n) {
                let op = av2_facts::meta::MetaOp::TrustAdd { username: n.clone(), note: "v1 TrustedAccount (follower)".into() };
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
                self.svc.submit_wait(PipelineInput::People(Box::new(crate::people::PeopleInput::Meta { now, op })))?;
                self.trusted.insert(n.clone());
                self.counts.trust_added += 1;
            }
        }
        Ok(())
    }

    /// Land `jobs`, log `facts` (the cursor last), then check `edges`.  `Err`
    /// leaves the cursor where it was: the poll is read again, and the jobs
    /// that did land are not landed twice.
    /// Returns the ids of the jobs deferred (hybrid mode: position not in v2
    /// yet; the caller reads them again later).
    /// `cursor` makes the cursor fact from the deferred jobs (logged last).
    pub fn apply_poll(
        &mut self,
        jobs: &[Job],
        mut facts: Vec<Fact>,
        edges: Vec<EdgeCheck>,
        cursor: &mut dyn FnMut(&[u64]) -> Fact,
    ) -> Result<Vec<u64>, String> {
        let mut deferred: Vec<u64> = Vec::new();
        let mut todo: Vec<&Job> = Vec::new();
        for j in jobs {
            if j.fact.task != 0 && self.done.contains(&j.fact.task) {
                self.counts.skipped_landed += 1;
            } else {
                todo.push(j);
            }
        }
        let mut notes: Vec<Fact> = Vec::new();
        for round in 0..3 {
            if todo.is_empty() {
                break;
            }
            let tp = std::time::Instant::now();
            let prepared = prepare_all(&self.reader, &todo, &self.trusted, self.threads);
            self.counts.ms_prepare += tp.elapsed().as_millis() as u64;
            let tl = std::time::Instant::now();
            let mut again: Vec<&Job> = Vec::new();
            let mut sent = Vec::new();
            for (j, (p, took)) in todo.iter().zip(prepared) {
                let ms = took.as_millis() as u64;
                self.counts.prep_jobs += 1;
                self.counts.prep_ms_total += ms;
                // Percentiles over the jobs that prepared (not the cheap misses).
                if p.is_ok() && self.prep_samples.len() < 1_000_000 {
                    self.prep_samples.push(ms.min(u32::MAX as u64) as u32);
                }
                self.counts.prep_buckets[match ms {
                    0..10 => 0,
                    10..100 => 1,
                    100..1000 => 2,
                    _ => 3,
                }] += 1;
                if let Ok(p) = &p {
                    self.counts.prep_steps += p.proof_steps;
                    self.counts.prep_exhausted += p.proof_budget_exhausted as u64;
                    if p.proof_steps > 0 {
                        self.counts.prep_jobs_with_steps += 1;
                        self.counts.prep_ms_with_steps += ms;
                    }
                }
                match p {
                    Ok(p) => {
                        if self.hybrid
                            && let Some(exp) = &p.expansion
                            && let Some(d) = self.reader.read(|g| struct_diff(g, p.pos, exp))
                        {
                            self.counts.struct_compared += 1;
                            self.counts.struct_v2_only += d.v2_only.len() as u64;
                            self.counts.struct_v1_only += d.v1_only.len() as u64;
                            self.counts.struct_key_mismatch += d.key_mismatch.len() as u64;
                            if !d.is_empty() && notes.len() < 20 {
                                notes.push(opaque(
                                    "v1.structure_diff",
                                    json!({"position": j.fact.position, "v2_only": d.v2_only, "v1_only": d.v1_only, "key_mismatch": d.key_mismatch}),
                                ));
                            }
                        }
                        sent.push((j.fact.task, self.svc.submit(PipelineInput::Search(Box::new(p)))))
                    }
                    Err(JobError::UnknownPosition(_)) if round < 2 => again.push(j),
                    Err(JobError::UnknownPosition(_)) if self.hybrid => {
                        self.counts.deferred += 1;
                        deferred.push(j.id);
                    }
                    Err(JobError::UnknownPosition(k)) => {
                        self.counts.unknown_position += 1;
                        notes.push(opaque("v1.job_unknown_position", json!({"task": j.fact.task, "position": k})));
                    }
                    Err(e) => {
                        self.counts.prepare_failed += 1;
                        notes.push(opaque(
                            "v1.job_not_prepared",
                            json!({"task": j.fact.task, "position": j.fact.position, "error": e.to_string()}),
                        ));
                    }
                }
            }
            let landed_any = !sent.is_empty();
            for (task, rx) in sent {
                match rx.recv().unwrap_or_else(|_| Err("writer stopped".into())) {
                    Ok(ack) => {
                        match ack.output {
                            PipelineOutput::AlreadyClosed => self.counts.already_closed += 1,
                            _ => self.counts.landed += 1,
                        }
                        if task != 0 {
                            self.done.insert(task);
                        }
                    }
                    Err(e) => {
                        if self.svc.failure().is_some() {
                            return Err(e);
                        }
                        self.counts.rejected += 1;
                        notes.push(opaque("v1.job_rejected", json!({"task": task, "error": e})));
                    }
                }
            }
            self.counts.ms_land += tl.elapsed().as_millis() as u64;
            if !landed_any {
                // Nothing landed this round: nothing new to find the rest on.
                for j in again {
                    if self.hybrid {
                        self.counts.deferred += 1;
                        deferred.push(j.id);
                    } else {
                        self.counts.unknown_position += 1;
                        notes.push(opaque("v1.job_unknown_position", json!({"task": j.fact.task, "position": j.fact.position})));
                    }
                }
                break;
            }
            todo = again;
        }
        // The cursor is the last fact: notes first.
        facts.extend(notes);
        facts.push(cursor(&deferred));
        let tf = std::time::Instant::now();
        self.svc.submit_wait(PipelineInput::Facts(facts))?;
        self.counts.ms_facts += tf.elapsed().as_millis() as u64;
        // The cursor now covers every job of the poll.
        self.done.clear();
        self.check_edges(edges);
        Ok(deferred)
    }

    fn check_edges(&mut self, edges: Vec<EdgeCheck>) {
        let again = std::mem::take(&mut self.recheck);
        let mut es: Vec<Edge> = Vec::new();
        let mut verdict = |e: &EdgeCheck| -> Option<u8> {
            self.reader.read(|g| {
                let Some(p) = g.lookup(&e.parent) else { return Some(0) };
                let Some(c) = g.lookup(&e.child) else { return Some(1) };
                es.clear();
                g.children(p, &mut es);
                if es.iter().any(|x| x.mv == e.mv && x.child == c) { None } else { Some(2) }
            })
        };
        for e in &again {
            match verdict(e) {
                None => self.counts.edges_present += 1,
                Some(0) => self.counts.edges_missing_parent += 1,
                Some(1) => self.counts.edges_missing_child += 1,
                Some(_) => self.counts.edges_missing_edge += 1,
            }
        }
        let mut later = Vec::new();
        for e in edges {
            self.counts.edges_checked += 1;
            match verdict(&e) {
                None => self.counts.edges_present += 1,
                Some(_) => later.push(e),
            }
        }
        self.recheck = later;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServiceConfig;
    use crate::pipeline::PipelineRules;
    use av2_model::GraphWrite;
    use av2_store::{Config, Store};

    fn job(task: u64, key: &str, payload: &str) -> Job {
        Job {
            id: task,
            fact: SearchLanded {
                task,
                position: key.into(),
                received_unix_ms: 1_795_000_000_000 + task as i64,
                payload: RawJson(payload.into()),
                ..Default::default()
            },
            task_row: Some(serde_json::from_str(r#"{"source":"AUTO","budget_nodes":1000000,"delivered_by":"alice"}"#).unwrap()),
        }
    }

    #[test]
    fn jobs_land_once_and_edges_are_checked() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config {
            durable: false,
            background_checkpoint: false,
            prealloc: false,
            shard_bits: 2,
            initial_positions: 1024,
            ..Config::default()
        };
        let mut store = Store::create(d.path(), cfg).unwrap();
        let fen = av2_chess::start_fen();
        let new = av2_expand::NewPosition::from_fen(&fen).unwrap();
        let mut b = store.batch();
        av2_expand::get_or_create_position(&mut b, &new, None).unwrap();
        store.commit(b, &[]).unwrap();
        let root_key = av2_model::Key::of_canonical_fen(&av2_chess::canonical_fen(&fen));
        let svc: Arc<Service<PipelineInput, PipelineOutput>> =
            Service::start(store, PipelineRules::with_defaults(av2_model::PosId(0)), ServiceConfig::default()).unwrap();
        let mut m = ModeB::new(svc.clone(), 4, HashSet::new());
        m.sync_trusted(&["alice".to_string()]).unwrap();
        let p = r#"{"lines":[{"move":"e2e4","eval_cp":30,"pv":["e2e4","e7e5"]}],"nodes":1000000,"elapsed":1.0}"#;
        let jobs = vec![job(7, &root_key.to_hex(), p)];
        // The expansion's e2e4 edge, and one that v2 cannot have.
        let e4 = av2_chess::apply_move(&fen, "e2e4").unwrap();
        let child = av2_model::Key::of_canonical_fen(&av2_chess::canonical_fen(&e4)).fingerprint();
        let edges = vec![
            EdgeCheck { id: 1, parent: root_key.fingerprint(), mv: Move::parse("e2e4").unwrap(), child },
            EdgeCheck { id: 2, parent: Fingerprint([9; 12]), mv: Move::parse("a2a3").unwrap(), child },
        ];
        m.apply_poll(&jobs, vec![], edges, &mut |_| opaque("v1.cursor", json!({"polls": 1}))).unwrap();
        assert_eq!((m.counts.landed, m.counts.trust_added), (1, 1));
        assert_eq!((m.counts.edges_checked, m.counts.edges_present), (2, 1));
        // The missing one is counted at the next poll; the same job again is
        // landed again only because no cursor-protected restart happened.
        m.apply_poll(&[], vec![], vec![], &mut |_| opaque("v1.cursor", json!({"polls": 2}))).unwrap();
        assert_eq!(m.counts.edges_missing_parent, 1);
        // After a restart, a task landed after the cursor is skipped.
        let mut m2 = ModeB::new(svc.clone(), 4, [7u64].into_iter().collect());
        m2.apply_poll(&jobs, vec![], vec![], &mut |_| opaque("v1.cursor", json!({"polls": 3}))).unwrap();
        assert_eq!((m2.counts.landed, m2.counts.skipped_landed), (0, 1));
        drop(m);
        drop(m2);
        let store = svc.shutdown().unwrap();
        drop(store);
        // The cursor is the frame's last fact; the landing is logged.
        let mut kinds = Vec::new();
        crate::recovery::for_each_fact_frame(d.path(), 0, |_, fs| {
            for f in fs {
                if let Fact::Opaque(o) = f {
                    kinds.push(o.kind.clone());
                }
            }
        })
        .unwrap();
        assert!(kinds.iter().any(|k| k == "SEARCH_LANDED"));
        assert_eq!(kinds.last().map(String::as_str), Some("v1.cursor"));
    }

    #[test]
    fn struct_diff_compares_an_expansion_with_the_edges_there() {
        let mut g = av2_store::mem::MemGraph::new();
        let fen = av2_chess::start_fen();
        let new = av2_expand::NewPosition::from_fen(&fen).unwrap();
        let (root, _) = av2_expand::get_or_create_position(&mut g, &new, None).unwrap();
        let exp = av2_expand::prepare(&fen).unwrap();
        assert!(struct_diff(&g, root, &exp).is_none(), "nothing to compare before any edge");
        av2_expand::expand(&mut g, root, &exp).unwrap();
        let d = struct_diff(&g, root, &exp).unwrap();
        assert!(d.is_empty(), "{d:?}");
        // v1 has one more move (a made-up one) and lacks the others; one move
        // leads to another child.
        let e4 = av2_chess::apply_move(&fen, "e2e4").unwrap();
        let (x, _) = av2_expand::get_or_create_position(&mut g, &av2_expand::NewPosition::from_fen(&e4).unwrap(), None).unwrap();
        let d4 = av2_chess::apply_move(&fen, "d2d4").unwrap();
        let (y, _) = av2_expand::get_or_create_position(&mut g, &av2_expand::NewPosition::from_fen(&d4).unwrap(), None).unwrap();
        g.set_children(x, &[Edge { child: y, mv: Move::parse("e7e5").unwrap() }, Edge { child: y, mv: Move::parse("a1a8").unwrap() }])
            .unwrap();
        let d = struct_diff(&g, x, &av2_expand::prepare(&e4).unwrap()).unwrap();
        assert_eq!(d.v1_only, vec!["a1a8".to_string()]);
        assert_eq!(d.key_mismatch, vec!["e7e5".to_string()]);
        assert_eq!(d.v2_only.len(), 19);
    }
}
