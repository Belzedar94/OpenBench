//! The API's write doors as writer inputs (`PipelineInput::Api`).
//!
//! A public request has to create the position it names when the tree does
//! not have it yet (v1 `api_public_request`: "a FEN the tree does not have
//! is seeded") and then queue the request on it, in one step: the queue
//! takes a position id, and the id exists only once the writer created it.
//! So the HTTP layer prepares everything that needs the movegen or a clock
//! (`NewPosition` and its legal moves, the validated `moves` line, `now`,
//! the client address) and the writer does the rest here, in order, inside
//! the batch:
//!
//! 1. seed the position if it is missing: `get_or_create_position_linked`
//!    and `settle_linked_children` (the writer's `Door::Create`, which
//!    links its existing children, revives them and climbs from a closed
//!    one), a `SEEDED` fact (v1's `DBEvent`) and the `ApiRequestLog`
//!    receipt;
//! 2. the queue's request (`Input::Request`, `views._queue_request`);
//! 3. what the answer needs from the state right after it: the place in the
//!    queue (`ahead`, `with_place`) and the live USER task of the position
//!    (`views._api_request_task`).

use crate::landing::Door;
use crate::pipeline::{PipelineOutput, PipelineRules};
use av2_expand::NewPosition;
use av2_facts::{Fact, Opaque, RawJson};
use av2_model::{GraphWrite, PosId};
use av2_queue::{GraphEnv, Input, Output, RequestOut, RequestReq, Source, TState};
use av2_rules::RulesError;

/// One door input.
#[derive(Clone, Debug)]
pub enum DoorInput {
    /// `POST /atomicdb/api/request`.
    Request(Box<DoorRequest>),
    /// `POST /atomicdb/api/solve/submit` (SOL-2.1, SOL-2.6), verified off the writer.
    Solve(Box<DoorSolve>),
    /// `POST /atomicdb/api/submit`: the queue's claim plus the `SearchLanded` fact
    /// the rollback replays into v1 (docs/ops.md section 10).
    Submit(Box<DoorSubmit>),
}

impl DoorInput {
    pub fn now(&self) -> av2_queue::Ms {
        match self {
            DoorInput::Request(r) => r.req.now,
            DoorInput::Solve(s) => s.req.now,
            DoorInput::Submit(s) => s.req.now,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DoorRequest {
    /// The canonical FEN, its key and terminal status (prepared off the writer).
    pub new: NewPosition,
    /// Its legal moves with their child keys (`av2_landing::link::prepare_moves`).
    pub moves: av2_landing::link::Moves,
    /// The queue request; `pos` is filled in here.
    pub req: RequestReq,
    /// `via` of the `SEEDED` event (`api`).
    pub via: String,
    /// Write the `ApiRequestLog` receipt (`account`, `ip`).
    pub receipt: bool,
}

/// The live USER request of a position (`_api_request_task`, oldest first).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveTask {
    pub id: u64,
    pub budget: u64,
    pub leased: bool,
    pub background: bool,
    /// The caller is one of its backers (`also_requested_by`).
    pub backed: bool,
    pub route: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DoorRequestOut {
    pub pos: u64,
    pub seeded: bool,
    pub out: RequestOut,
    /// `_user_queue_ahead(pos)` for `queued` / `already-queued`.
    pub ahead: Option<usize>,
    pub task: Option<LiveTask>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DoorOutput {
    Request(DoorRequestOut),
    /// The queue's answer, and the tree half's summary for a COMPLETED one.
    Solve(av2_queue::SolveSubmitOut, Option<av2_closure::solve::SolveSummary>),
    Submit(av2_queue::SubmitOut),
}

/// A worker's submit with what the rollback needs (docs/ops.md section 10).
#[derive(Clone, Debug)]
pub struct DoorSubmit {
    pub req: av2_queue::SubmitReq,
    /// The submit's form fields as a JSON object of strings (`task_id`,
    /// `lines`, `nodes`, `elapsed`, `machine`, `engine_sha`, `net_sha`,
    /// `tb_wdl`, `tb_dtz`, `searchmoves`), never `password` or `lease_token`.
    pub form: String,
}

/// The fields of a submit form that the rollback replays, in this order.
pub const SUBMIT_FORM_FIELDS: [&str; 10] =
    ["task_id", "lines", "nodes", "elapsed", "machine", "engine_sha", "net_sha", "tb_wdl", "tb_dtz", "searchmoves"];

/// The `SearchLanded.payload` of a submit: the replayed fields present in
/// the form, as a JSON object of strings (`get` is Django's last value).
pub fn submit_form_json(get: &dyn Fn(&str) -> Option<String>) -> String {
    let fields: Vec<String> = SUBMIT_FORM_FIELDS
        .iter()
        .filter_map(|k| get(k).map(|v| format!("{}:{}", serde_json::Value::from(*k), serde_json::Value::from(v))))
        .collect();
    format!("{{{}}}", fields.join(","))
}

/// A solver submission with its verdict (v2_prepare::verdict::prepare_solve).
#[derive(Clone, Debug)]
pub struct DoorSolve {
    pub req: av2_queue::SolveSubmitReq,
    pub verification: av2_prepare::verdict::Verification,
    pub certificate_bytes: usize,
    pub verify_seconds: f64,
    /// `user.is_staff or username in ATOMICDB_TB_TRUSTED` (SOL-2.6).
    pub trusted_submitter: bool,
    /// The certificate's bytes, stored in the blob arena when verified (`SolveVerdict::certificate`).
    pub certificate: Vec<u8>,
}

fn opaque(kind: &str, data: serde_json::Value) -> Fact {
    Fact::Opaque(Opaque { kind: kind.into(), data: RawJson(data.to_string()) })
}

/// `_api_request_task(pos, username)`: the oldest live USER task of `pos` and
/// whether `account` backs it.
pub fn live_user_task(q: &av2_queue::QueueState, pos: u64, account: &str) -> Option<LiveTask> {
    q.live_tasks_of(pos).into_iter().filter(|t| t.source == Source::User).min_by_key(|t| t.id).map(|t| LiveTask {
        id: t.id,
        budget: t.budget,
        leased: t.state == TState::Leased,
        background: t.background,
        backed: !account.is_empty() && t.also.iter().any(|a| a == account),
        route: t.route.clone(),
    })
}

impl PipelineRules {
    pub(crate) fn api_door(
        &mut self,
        g: &mut dyn GraphWrite,
        d: &DoorInput,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<DoorOutput, RulesError> {
        match d {
            DoorInput::Request(r) => self.api_request(g, r, facts, calls).map(DoorOutput::Request),
            DoorInput::Solve(s) => self.api_solve(g, s, facts, calls),
            DoorInput::Submit(s) => Ok(DoorOutput::Submit(self.api_submit(g, s, facts))),
        }
    }

    fn api_request(
        &mut self,
        g: &mut dyn GraphWrite,
        r: &DoorRequest,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<DoorRequestOut, RulesError> {
        let key = r.new.key.to_hex();
        let found = av2_expand::find(g, &r.new.key).map_err(|e| RulesError::Rejected(format!("seed: {e}")))?;
        let (id, seeded) = match found {
            Some(id) => (id, false),
            None => {
                let create = Door::Create { now: r.req.now, new: r.new.clone(), campaign: None, moves: r.moves.clone() };
                let id = match self.door(g, &create, facts, calls)? {
                    PipelineOutput::Door(s) => s.pos,
                    _ => None,
                };
                let id = id
                    .or_else(|| av2_expand::find(g, &r.new.key).ok().flatten())
                    .ok_or_else(|| RulesError::Rejected(format!("seed: {key} was not created")))?;
                facts.push(opaque("SEEDED", serde_json::json!({"key": key, "fen": r.new.fen, "ip": r.req.ip, "via": r.via})));
                (id, true)
            }
        };
        if r.receipt {
            facts.push(opaque("API_REQUEST", serde_json::json!({"account": r.req.account, "ip": r.req.ip})));
        }
        let mut req = r.req.clone();
        req.pos = id.0;
        let out = match self.queue_apply(g, &Input::Request(req), facts) {
            Output::Request(out) => out,
            other => return Err(RulesError::Rejected(format!("request answered {other:?}"))),
        };
        let ahead = if r.req.with_place && matches!(out.status.as_str(), "queued" | "already-queued") {
            let env = GraphEnv::new(&*g);
            self.queue.user_queue_ahead(id.0, r.req.now, &env)
        } else {
            None
        };
        let task = live_user_task(&self.queue, id.0, &r.req.account);
        Ok(DoorRequestOut { pos: id.0, seeded, out, ahead, task })
    }

    /// The queue's `SolveSubmit` (dup, lease checks, FAILED/COMPLETED), then
    /// for a COMPLETED submission `apply_solve_result` under `SOLVE`
    /// attribution (the tree half: closure by certificate or dispute, and the
    /// climb), with its events, intents and closures handled as a landing's.
    fn api_solve(
        &mut self,
        g: &mut dyn GraphWrite,
        s: &DoorSolve,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<DoorOutput, RulesError> {
        use av2_rules::effects::{Attribution, ClosureSource, Recorder};
        let now = s.req.now;
        let stage = self.queue.solve(s.req.task).map(|t| t.stage.clone()).unwrap_or_default();
        let mut req = s.req.clone();
        if req.verdict.verified && !s.certificate.is_empty() {
            req.verdict.certificate = g.put_blob(&s.certificate)?;
        }
        let o = match self.queue_apply(g, &Input::SolveSubmit(req), facts) {
            Output::SolveSubmit(o) => o,
            other => return Err(RulesError::Rejected(format!("solve submit answered {other:?}"))),
        };
        let av2_queue::SolveSubmitOut::Completed { pos, goal, outcome, .. } = &o else { return Ok(DoorOutput::Solve(o, None)) };
        let goal_status = if goal == "BLACK_WIN" { av2_model::Status::BlackWin } else { av2_model::Status::WhiteWin };
        let result = av2_closure::solve::SolveResult {
            task: s.req.task,
            pos: PosId(*pos),
            goal: goal_status,
            outcome,
            verification: s.verification.clone(),
            trusted_submitter: s.trusted_submitter,
            machine: &s.req.machine,
            certificate_bytes: s.certificate_bytes,
            budget_stage: serde_json::Value::String(stage),
            solver_seconds: s.req.elapsed,
            verify_seconds: s.verify_seconds,
        };
        let attribution = Attribution { source: ClosureSource::Solve, provenance: None };
        let mut rec = Recorder::default();
        let mut out = av2_closure::Out::default();
        let summary = {
            let mut pc = av2_rules::proofs::ProofCalls::new(&mut rec);
            let mut buyer = self.queue.quality_buyer(now);
            let mut z = av2_prepare::FsfZeroing;
            let summary = {
                let mut env = av2_rules::climb::ClimbEnv {
                    cfg: &self.cfg,
                    effects: &mut pc,
                    zeroing: &mut z,
                    tasks: &mut buyer,
                    loops: &mut self.loops,
                    attribution: &attribution,
                };
                av2_closure::solve::apply_solve_result(g, &mut env, &mut out, &result).map_err(|e| match e {
                    av2_closure::DoorError::Graph(ge) => RulesError::Graph(ge),
                    other => RulesError::Rejected(other.to_string()),
                })?
            };
            calls.extend(pc.calls);
            facts.extend(buyer.finish_fact());
            summary
        };
        let key = |id: PosId| g.fen(id).map(|f| av2_model::Key::of_canonical_fen(&f).to_hex()).unwrap_or_default();
        for c in &rec.closed {
            facts.push(opaque("NODE_CLOSED", c.payload(&key)));
        }
        for e in &out.events {
            facts.push(opaque(e.kind, e.payload.clone()));
        }
        facts.extend(rec.events.iter().map(|e| e.to_fact(&key)));
        let mut revive: Vec<u64> = Vec::new();
        for i in &out.intents {
            match i {
                av2_closure::Intent::Revive { positions } => revive.extend(positions.iter().map(|p| p.0)),
                av2_closure::Intent::DisputedReanalysis { pos } => {
                    facts.push(opaque("disputed_reanalysis.v1", serde_json::json!({"position_key": key(*pos)})))
                }
                av2_closure::Intent::RecordPendingClaim { child, .. } | av2_closure::Intent::RefutePendingClaims { child, .. } => {
                    facts.push(opaque("solve_claim_intent.v1", serde_json::json!({"position_key": key(*child)})))
                }
            }
        }
        if !revive.is_empty() {
            revive.sort_unstable();
            revive.dedup();
            self.queue_apply(g, &Input::Revive { now, positions: revive }, facts);
        }
        for c in &rec.closed {
            self.queue_apply(g, &Input::PositionClosed { now, pos: c.pos.0 }, facts);
        }
        Ok(DoorOutput::Solve(o, Some(summary)))
    }

    /// The queue's `Submit`; an accepted one also logs `Fact::SearchLanded`
    /// with the form (the system of record of the search as received).
    fn api_submit(&mut self, g: &mut dyn GraphWrite, s: &DoorSubmit, facts: &mut Vec<Fact>) -> av2_queue::SubmitOut {
        let o = match self.queue_apply(g, &Input::Submit(s.req.clone()), facts) {
            Output::Submit(o) => o,
            _ => return av2_queue::SubmitOut::UnknownTask,
        };
        if let av2_queue::SubmitOut::Accepted { claim } = &o {
            let position = g.fen(PosId(claim.pos)).map(|f| av2_model::Key::of_canonical_fen(&f).to_hex()).unwrap_or_default();
            facts.push(Fact::SearchLanded(av2_facts::SearchLanded {
                task: claim.task,
                position,
                budget_nodes: claim.budget,
                multipv: claim.multipv,
                nodes: claim.nodes,
                time_s: claim.elapsed,
                engine_sha: claim.engine_sha.clone(),
                net_sha: claim.net_sha.clone(),
                account: claim.username.clone(),
                machine: claim.machine.clone(),
                received_unix_ms: s.req.now,
                payload: RawJson(s.form.clone()),
            }));
        }
        o
    }
}
