//! Preparing v1's `IngestJob` rows (the shadow's follower, mode "b").
//!
//! The follower (`av2-follow` in `av2-server`) logs each v1 `IngestJob` it
//! reads as a [`SearchLanded`] fact (the payload byte for byte, the task id,
//! and the task columns it could read).  To build the v2 graph from those
//! landings instead of copying v1's rows, it turns each one into a
//! [`PreparedLanding`] here, then hands it to the writer as
//! `PipelineInput::Search`, exactly as a worker's submit lands.
//!
//! What v1's `apply_job` reads besides the payload, and where it comes from
//! here:
//!
//! | v1 | here |
//! |---|---|
//! | `AnalysisTask` `source`, `requested_by`, `budget_nodes`, `route`, `then_verify`, `delivered_by`, `engine_sha` | `task_row` when the follower reads the task (a join on `task_id`); otherwise the fact's `budget_nodes`, `account`, `engine_sha` and no `source` (closures attributed `NONE`) |
//! | `account_trusted(account)` | the caller (`trusted`), from the trust facts |
//! | `prepare_mate_proofs` (wall clock) | v2's preparer with the D1 step budget: the same verdicts as v1 except where v1 ran out of wall clock (`docs/landing.md` section 7) |
//! | `prepare_tb_closure` / `prepare_server_tb_closure` | the server tables given in `tables` |
//! | `timezone.now()` of the pass history | `now` (the job's `created`, microseconds) |

use crate::payload::{PayloadError, Search, TaskContext};
use crate::prepare::{PrepareCtx, PrepareError, PreparedLanding, ProofBudget, Snapshot, prepare_from};
use av2_facts::SearchLanded;
use av2_model::{GraphRead, Key};
use av2_prepare::tb::ServerTables;
use serde_json::{Map, Value};

/// The search and task context of a v1 job as the follower logged it.
/// `task_row` (any subset of the `AnalysisTask` columns `apply_job` reads)
/// wins over the fact's own fields.
pub fn job_inputs(job: &SearchLanded, task_row: Option<&Map<String, Value>>) -> Result<(Search, TaskContext), PayloadError> {
    let payload: Value = if job.payload.0.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&job.payload.0).map_err(|_| PayloadError::NotAnObject)?
    };
    let search = Search::from_payload(&payload)?;
    let task_id = (job.task != 0).then_some(job.task);
    let task = match task_row {
        Some(r) => TaskContext::from_row(task_id, Some(r)),
        None => TaskContext {
            task: task_id,
            budget_nodes: (job.budget_nodes > 0).then_some(job.budget_nodes as i64),
            delivered_by: job.account.clone(),
            engine_sha: job.engine_sha.clone(),
            ..TaskContext::default()
        },
    };
    Ok((search, task))
}

/// The job's position in the v2 graph, by the fact's key (64 hex): the
/// snapshot [`prepare_job`] reads.  Call it inside a short reader closure.
pub fn snapshot_for(g: &dyn GraphRead, job: &SearchLanded) -> Result<Snapshot, JobError> {
    let key = Key::from_hex(&job.position).map_err(|_| JobError::UnknownPosition(job.position.clone()))?;
    let id = g.lookup(&key.fingerprint()).ok_or_else(|| JobError::UnknownPosition(job.position.clone()))?;
    Snapshot::read(g, id).map_err(JobError::Prepare)
}

/// The landing's clock for a followed job: the server's wall clock when v1
/// received the submit (`received_unix_ms`), in microseconds.  v1's pass
/// history stamps `timezone.now()` at apply time, a few milliseconds later.
pub fn job_now(job: &SearchLanded) -> i64 {
    job.received_unix_ms.saturating_mul(1000)
}

/// Errors of [`prepare_job`].
#[derive(Debug)]
pub enum JobError {
    Payload(PayloadError),
    Prepare(PrepareError),
    /// The job's position is not in the v2 graph (or its key is not 64 hex).
    UnknownPosition(String),
}

impl std::fmt::Display for JobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobError::Payload(e) => write!(f, "{e}"),
            JobError::Prepare(e) => write!(f, "{e}"),
            JobError::UnknownPosition(k) => write!(f, "position {k} is not in the graph"),
        }
    }
}
impl std::error::Error for JobError {}

/// Prepare a v1 job against `snap` (the job's position as the v2 graph has
/// it, `Snapshot::read` inside a short reader closure), outside the writer.
/// `now` is the job's time in microseconds since the epoch.
pub fn prepare_job(
    snap: &Snapshot,
    job: &SearchLanded,
    task_row: Option<&Map<String, Value>>,
    trusted: bool,
    tables: Option<&ServerTables>,
    now: i64,
) -> Result<PreparedLanding, JobError> {
    let (search, task) = job_inputs(job, task_row).map_err(JobError::Payload)?;
    let ctx = PrepareCtx { tables, trusted, submitter_trusted_beyond_tables: false, budget: ProofBudget::Default, recorded_tb: None, now };
    prepare_from(snap, &search, &task, &ctx).map_err(JobError::Prepare)
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_facts::RawJson;

    #[test]
    fn a_followed_job_prepares_like_a_submit() {
        let job = SearchLanded {
            task: 42,
            position: String::new(),
            budget_nodes: 128_000_000,
            account: "alice".into(),
            payload: RawJson(
                r#"{"lines":[{"move":"e2e4","eval_cp":35,"pv":["e2e4"]}],"nodes":1000,"elapsed":1.5,"username":"alice"}"#.into(),
            ),
            ..Default::default()
        };
        let (s, t) = job_inputs(&job, None).unwrap();
        assert_eq!((s.nodes, s.elapsed, t.task, t.budget_nodes), (1000, 1.5, Some(42), Some(128_000_000)));
        let fen = av2_chess::start_fen();
        let snap = Snapshot { pos: av2_model::PosId(0), fen, open: true, expanded: false, unmeasured: false, measured: false };
        let p = prepare_job(&snap, &job, None, false, None, 7).unwrap();
        assert_eq!((p.task, p.nodes, p.now), (Some(42), 1000, 7));
        assert!(p.expansion.is_some());
        // A task row wins over the fact's fields.
        let row: Map<String, Value> = serde_json::from_str(r#"{"source":"USER","budget_nodes":512000000,"delivered_by":"bob"}"#).unwrap();
        let (_, t) = job_inputs(&job, Some(&row)).unwrap();
        assert_eq!((t.source.as_deref(), t.budget_nodes, t.delivered_by.as_str()), (Some("USER"), Some(512_000_000), "bob"));
    }

    #[test]
    fn the_snapshot_comes_from_the_facts_key() {
        let mut g = av2_store::mem::MemGraph::new();
        let fen = av2_chess::start_fen();
        let new = av2_expand::NewPosition::from_fen(&fen).unwrap();
        let (id, _) = av2_expand::get_or_create_position(&mut g, &new, None).unwrap();
        let job = SearchLanded {
            task: 1,
            position: Key::of_canonical_fen(&av2_chess::canonical_fen(&fen)).to_hex(),
            received_unix_ms: 1_795_000_000_123,
            payload: RawJson(r#"{"lines":[],"nodes":5}"#.into()),
            ..Default::default()
        };
        let snap = snapshot_for(&g, &job).unwrap();
        assert_eq!(snap.pos, id);
        let p = prepare_job(&snap, &job, None, true, None, job_now(&job)).unwrap();
        assert_eq!((p.pos, p.now, p.trusted), (id, 1_795_000_000_123_000, true));
        let missing = SearchLanded { position: "00".repeat(32), ..job };
        assert!(matches!(snapshot_for(&g, &missing), Err(JobError::UnknownPosition(_))));
    }
}
