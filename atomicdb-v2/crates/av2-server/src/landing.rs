//! Stage (a) in the writer: a submitted search lands end to end.
//!
//! 1. The queue accepts the submit (`av2_queue::Input::Submit` ->
//!    `SubmitOut::Accepted { claim }`, logged in the frame).
//! 2. A preparer, outside the writer, reads the position from the committed
//!    graph (one short read) and prepares the landing ([`prepare_claim`]:
//!    payload, `validate_fen`, movegen, mate proofs with the D1 budget, TB,
//!    the walks of the lines that may close something).
//! 3. The writer applies it ([`PipelineInput::Search`](crate::pipeline::PipelineInput::Search)):
//!    `av2_landing::land` (stage (a)), the climb from the landing's seeds
//!    (stage (b), `av2_rules::climb`), the queue's side (revival of the
//!    children reached, absorption by every closure and by the landing).
//!
//! [`Lander`] does 2 and 3 for a client and waits for the commit.

use crate::Service;
use crate::pipeline::{Ms, PipelineInput, PipelineOutput};
use av2_landing::link::{LinkConfig, Moves};
use av2_landing::prepare::{PrepareCtx, PrepareError, PreparedLanding, ProofBudget, Snapshot, prepare_from};
use av2_landing::{Search, TaskContext};
use av2_model::{Move, PosId};
use av2_prepare::tb::ServerTables;
use av2_store::Reader;
use std::sync::Arc;

/// The time of a landing in microseconds from the queue's milliseconds.
pub fn micros(now: Ms) -> i64 {
    now.saturating_mul(1000)
}

/// What the queue hands over for an accepted search, as the landing reads it.
pub fn search_of(claim: &av2_queue::Claim) -> (Search, TaskContext) {
    let lines = serde_json::from_str::<serde_json::Value>(&claim.lines).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default();
    let search = Search {
        lines,
        nodes: claim.nodes,
        elapsed: claim.elapsed,
        machine: claim.machine.clone(),
        username: claim.username.clone(),
        restricted: claim.restricted,
        tb_wdl: claim.tb_wdl.map(serde_json::Value::from),
        tb_dtz: claim.tb_dtz.map(serde_json::Value::from),
    };
    let task = TaskContext {
        task: Some(claim.task),
        source: Some(claim.source.v1().to_string()),
        requested_by: claim.requested_by.clone(),
        budget_nodes: i64::try_from(claim.budget).ok(),
        route: String::new(),
        then_verify: claim.then_verify,
        improve: claim.improve,
        delivered_by: claim.username.clone(),
        engine_sha: claim.engine_sha.clone(),
    };
    (search, task)
}

/// Who may close on unproven lines (REV-2.1), answered from the trust facts.
pub type Trust = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// The preparers' side of the landing pipeline.
#[derive(Clone)]
pub struct Lander {
    pub reader: Reader,
    pub tables: Option<Arc<ServerTables>>,
    pub trust: Trust,
    /// Accounts believed beyond the server's tables (TB-2.2).
    pub tb_trusted: Trust,
    pub budget: ProofBudget,
    /// Which searches also write the positions of their best line
    /// (`av2_landing::line`).  `None`: no search does.
    pub line_trial: Option<Arc<crate::line_trial::LineTrial>>,
}

/// How many ancestors [`Lander`] looks at to place a search below
/// `LineTrial::below`; a position that needs more is left out.
pub const LINES_BELOW_LIMIT: usize = 512;

impl Lander {
    pub fn new(reader: Reader) -> Lander {
        Lander {
            reader,
            tables: None,
            trust: Arc::new(|_| false),
            tb_trusted: Arc::new(|_| false),
            budget: ProofBudget::Default,
            line_trial: None,
        }
    }

    /// Answer trust from the writer's people tables (REV-2.1
    /// `account_trusted`: the `TrustedAccount` list and the gate; TB-2.2
    /// `trusted_submitter`: staff and `ATOMICDB_TB_TRUSTED`).  `people` is
    /// the same `Arc` the writer applies `TrustAdd` / `TrustRemove` /
    /// `TrustGate` / `TbTrusted` / `StaffFlag` to, and it is read at every
    /// preparation, so a change is seen by the next landing prepared after
    /// its commit (v1 reads `TrustedAccount` when it applies the job).
    pub fn with_people(mut self, people: crate::people::SharedPeople) -> Lander {
        let p = people.clone();
        self.trust = Arc::new(move |account: &str| {
            let s = p.read().unwrap_or_else(|e| e.into_inner());
            !s.trust_gate || (!account.is_empty() && s.trusted.contains(account))
        });
        self.tb_trusted = Arc::new(move |account: &str| {
            let s = people.read().unwrap_or_else(|e| e.into_inner());
            s.staff.contains(account) || s.tb_trusted.contains(account)
        });
        self
    }

    /// Prepare a search of `pos` at `now` (outside the writer).
    pub fn prepare(&self, pos: PosId, search: &Search, task: &TaskContext, now: Ms) -> Result<PreparedLanding, PrepareError> {
        let snap = self.reader.read(|v| Snapshot::read(v, pos))?;
        let account = task.account(search);
        let ctx = PrepareCtx {
            tables: self.tables.as_deref(),
            trusted: (self.trust)(&account),
            submitter_trusted_beyond_tables: (self.tb_trusted)(&search.username),
            budget: self.budget.clone(),
            recorded_tb: None,
            now: micros(now),
        };
        let mut p = prepare_from(&snap, search, task, &ctx)?;
        if self.writes_line(pos, &p.key) {
            p.line = av2_landing::line::prepare_line(&p).map_err(|e| PrepareError::Chess(e.to_string()))?.map(Box::new);
        }
        Ok(p)
    }

    /// Whether a search of `pos` writes its line ([`Lander::line_trial`]).
    /// One short read per ancestor, none inside another.
    fn writes_line(&self, pos: PosId, key: &av2_model::Key) -> bool {
        use av2_model::GraphRead;
        let Some(trial) = self.line_trial.as_ref().filter(|t| t.takes(key)) else { return false };
        let Some(root) = self.reader.read(|v| v.lookup(&trial.below)) else { return false };
        av2_landing::line::is_below(pos, root, LINES_BELOW_LIMIT, |p| {
            self.reader.read(|v| {
                let mut out = Vec::new();
                v.parents(p, &mut out);
                out
            })
        })
    }

    /// Prepare an accepted claim.
    pub fn prepare_claim(&self, claim: &av2_queue::Claim, now: Ms) -> Result<PreparedLanding, PrepareError> {
        let (search, task) = search_of(claim);
        self.prepare(PosId(claim.pos), &search, &task, now)
    }

    /// Prepare and land, waiting for the commit.
    pub fn land(&self, svc: &Service<PipelineInput, PipelineOutput>, claim: &av2_queue::Claim, now: Ms) -> Result<PipelineOutput, String> {
        let p = self.prepare_claim(claim, now).map_err(|e| e.to_string())?;
        svc.submit_wait(PipelineInput::Search(Box::new(p))).map(|ack| ack.output)
    }

    /// Prepare and land an accepted claim, settling it either way (v1's
    /// `IngestJob` ends DONE or FAILED): a claim that cannot be prepared or
    /// that the rules refuse is logged as failed (`LANDING_FAILED`), because
    /// both are deterministic and a retry would give the same answer.  Only
    /// a writer that stopped (shutdown, failed commit) leaves the claim
    /// pending, for the next start's [`recover`](Self::recover).
    pub fn land_or_fail(
        &self,
        svc: &Service<PipelineInput, PipelineOutput>,
        claim: &av2_queue::Claim,
        now: Ms,
    ) -> Result<PipelineOutput, LandError> {
        let landed = self
            .prepare_claim(claim, now)
            .map_err(|e| e.to_string())
            .and_then(|p| svc.submit_wait(PipelineInput::Search(Box::new(p))).map(|ack| ack.output));
        match landed {
            Ok(o) => Ok(o),
            Err(error) if writer_stopped(svc, &error) => Err(LandError::Pending(error)),
            Err(error) => {
                let failed = PipelineInput::LandingFailed { now, task: claim.task, pos: PosId(claim.pos), error: error.clone() };
                match svc.submit_wait(failed) {
                    Ok(_) => Err(LandError::Failed(error)),
                    Err(e) => Err(LandError::Pending(format!("{error}; logging the failure: {e}"))),
                }
            }
        }
    }

    /// Restart safety: re-prepare and land every claim the queue accepted
    /// that had not landed when the process stopped (`recovery`), in task
    /// order, at `now`, through [`land_or_fail`](Self::land_or_fail).  Run it
    /// before the worker API accepts submits again.  Returns `(task,
    /// outcome)` per claim.
    pub fn recover(
        &self,
        svc: &Service<PipelineInput, PipelineOutput>,
        pending: &crate::recovery::PendingLandings,
        now: Ms,
    ) -> Vec<(u64, Result<PipelineOutput, String>)> {
        pending.claims().into_iter().map(|claim| (claim.task, self.land_or_fail(svc, &claim, now).map_err(|e| e.to_string()))).collect()
    }

    /// The legal moves of `pos` with their child keys (POS-3 doors).
    pub fn moves(&self, pos: PosId) -> Result<Moves, String> {
        let fen = self.reader.read(|v| av2_model::GraphRead::fen(v, pos)).ok_or_else(|| format!("{pos} has no FEN"))?;
        av2_landing::link::prepare_moves(&fen).map_err(|e| e.to_string())
    }
}

/// Why [`Lander::land_or_fail`] did not land a claim.
#[derive(Clone, Debug, PartialEq)]
pub enum LandError {
    /// Logged as `LANDING_FAILED`: settled, never re-landed.
    Failed(String),
    /// The writer stopped before it settled the claim: it stays pending in
    /// the log and the next start re-lands it.
    Pending(String),
}

impl std::fmt::Display for LandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LandError::Failed(e) => write!(f, "{e}"),
            LandError::Pending(e) => write!(f, "{e} (left pending)"),
        }
    }
}

/// An error that says the writer is gone, not that the rules refused the
/// input (`Service::submit_wait` answers "writer stopped ..." once its
/// thread has stopped or a commit failed).
fn writer_stopped(svc: &Service<PipelineInput, PipelineOutput>, error: &str) -> bool {
    svc.failure().is_some() || error.starts_with("writer stopped")
}

/// A click or a page view that writes (POS-3), prepared.
#[derive(Clone, Debug)]
pub enum Door {
    /// `views._materialise_child(parent, mv)`.
    Click { now: Ms, parent: PosId, mv: Move, child: av2_expand::NewPosition, child_moves: Moves, parent_moves: Option<Moves> },
    /// `views._relink_on_view(pos, legal moves)`.
    Relink { now: Ms, pos: PosId, moves: Moves },
    /// `ingest.get_or_create_position_linked(fen, campaign)` + its climb.
    Create { now: Ms, new: av2_expand::NewPosition, campaign: Option<u32>, moves: Moves },
    /// `views._complete_parent(pos)` (EXP-1.2): what the request doors
    /// (`_request_children`, `_request_moves`) send once after their `Click`s
    /// (each with `parent_moves: None`, v1's `complete_parent=False`), also
    /// when no edge was written.  `moves` is the node's whole legal list.
    Complete { now: Ms, pos: PosId, moves: Moves },
    /// MPV-6 `enqueue_pv_verification(pos, requested_by, route, line)`: the
    /// Verify-PV walk, with the movegen prepared outside along the lines it
    /// will most likely walk (`av2_landing::verify::prepare_walk`; whatever
    /// the walk needs beyond that is computed in place).  `one`: only the
    /// first position that is missing.
    VerifyPv {
        now: Ms,
        pos: PosId,
        account: String,
        route: String,
        line: usize,
        one: bool,
        prepared: Box<av2_landing::verify::PreparedWalk>,
    },
}

impl Door {
    pub fn now(&self) -> Ms {
        match self {
            Door::Click { now, .. }
            | Door::Relink { now, .. }
            | Door::Create { now, .. }
            | Door::Complete { now, .. }
            | Door::VerifyPv { now, .. } => *now,
        }
    }
}

/// `ATOMICDB_LINK_CHILDREN_AT_CREATION` as the writer has it.
pub fn link_config() -> LinkConfig {
    LinkConfig::default()
}
