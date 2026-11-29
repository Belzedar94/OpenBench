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
    pub prepare_failed: u64,
    pub edges_checked: u64,
    pub edges_present: u64,
    /// After their second check.
    pub edges_missing_parent: u64,
    pub edges_missing_child: u64,
    pub edges_missing_edge: u64,
    pub trust_added: u64,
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
}

/// Prepare `jobs` on `threads` threads (each a contiguous slice, results in
/// order).
pub fn prepare_all(reader: &Reader, jobs: &[&Job], trusted: &HashSet<String>, threads: usize) -> Vec<Result<PreparedLanding, JobError>> {
    let one = |j: &Job| -> Result<PreparedLanding, JobError> {
        let snap = reader.read(|g| snapshot_for(g, &j.fact))?;
        let account = job_inputs(&j.fact, j.task_row.as_ref()).map(|(s, t)| t.account(&s)).unwrap_or_default();
        prepare_job(&snap, &j.fact, j.task_row.as_ref(), trusted.contains(&account), None, job_now(&j.fact))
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
        }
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
    pub fn apply_poll(&mut self, jobs: &[Job], mut facts: Vec<Fact>, edges: Vec<EdgeCheck>) -> Result<(), String> {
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
            let prepared = prepare_all(&self.reader, &todo, &self.trusted, self.threads);
            let mut again: Vec<&Job> = Vec::new();
            let mut sent = Vec::new();
            for (j, p) in todo.iter().zip(prepared) {
                match p {
                    Ok(p) => sent.push((j.fact.task, self.svc.submit(PipelineInput::Search(Box::new(p))))),
                    Err(JobError::UnknownPosition(_)) if round < 2 => again.push(j),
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
            if !landed_any {
                // Nothing landed this round: nothing new to find the rest on.
                for j in again {
                    self.counts.unknown_position += 1;
                    notes.push(opaque("v1.job_unknown_position", json!({"task": j.fact.task, "position": j.fact.position})));
                }
                break;
            }
            todo = again;
        }
        // The cursor is the last fact: notes first.
        let cursor = facts.pop();
        facts.extend(notes);
        facts.extend(cursor);
        self.svc.submit_wait(PipelineInput::Facts(facts))?;
        // The cursor now covers every job of the poll.
        self.done.clear();
        self.check_edges(edges);
        Ok(())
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
    use av2_store::{Config, Store};

    fn job(task: u64, key: &str, payload: &str) -> Job {
        Job {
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
        m.apply_poll(&jobs, vec![opaque("v1.cursor", json!({"polls": 1}))], edges).unwrap();
        assert_eq!((m.counts.landed, m.counts.trust_added), (1, 1));
        assert_eq!((m.counts.edges_checked, m.counts.edges_present), (2, 1));
        // The missing one is counted at the next poll; the same job again is
        // landed again only because no cursor-protected restart happened.
        m.apply_poll(&[], vec![opaque("v1.cursor", json!({"polls": 2}))], vec![]).unwrap();
        assert_eq!(m.counts.edges_missing_parent, 1);
        // After a restart, a task landed after the cursor is skipped.
        let mut m2 = ModeB::new(svc.clone(), 4, [7u64].into_iter().collect());
        m2.apply_poll(&jobs, vec![opaque("v1.cursor", json!({"polls": 3}))], vec![]).unwrap();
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
}
