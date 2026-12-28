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
use av2_queue::{GraphEnv, Input, Output, QueueEnv, RequestOut, RequestReq, Source, TState};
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
    /// `POST /atomicdb/api/request-children`.
    Children(Box<DoorChildren>),
    /// `POST /atomicdb/request/<key>/` (`site_door.rs`).
    SiteRequest(Box<crate::site_door::SiteRequest>),
    /// `POST /atomicdb/request-unexplored/<key>/`.
    SiteUnexplored(Box<crate::site_door::SiteUnexplored>),
    /// `POST /atomicdb/request-moves/<key>/`.
    SiteMoves(Box<crate::site_door::SiteMoves>),
    /// A line sweep puts an engine line in the tree.
    SiteLine(Box<crate::site_door::SiteLine>),
    /// `POST /atomicdb/pv-verify/<key>/`.
    SiteVerify(Box<crate::site_door::SiteVerify>),
    /// `GET /atomicdb/proven-line-end/<key>/` when the walk has a chain to build.
    SiteProvenLine(Box<crate::site_door::SiteProvenLine>),
    /// `POST /atomicdb/fen/` for a position the tree does not have.
    SiteSeed(Box<crate::site_door::SiteSeed>),
    /// `POST /atomicdb/api/proof`: a provari proof, checked off the writer.
    Proof(Box<DoorProof>),
    /// A line sweep starts: who asks and from where (its requests go straight
    /// to the queue, with no address).
    Asker { account: String, ip: String, now: av2_queue::Ms },
}

impl DoorInput {
    /// Who asks for searches, from which address and when.
    fn asker(&self) -> Option<(&str, &str, av2_queue::Ms)> {
        match self {
            DoorInput::Request(r) => Some((&r.req.account, &r.req.ip, r.req.now)),
            DoorInput::Children(c) => Some((&c.account, &c.ip, c.now)),
            DoorInput::SiteRequest(s) => Some((&s.req.account, &s.req.ip, s.req.now)),
            DoorInput::SiteUnexplored(s) => Some((&s.account, &s.ip, s.now)),
            DoorInput::SiteMoves(s) => Some((&s.account, &s.ip, s.now)),
            DoorInput::Asker { account, ip, now } => Some((account, ip, *now)),
            _ => None,
        }
    }

    pub fn now(&self) -> av2_queue::Ms {
        match self {
            DoorInput::Request(r) => r.req.now,
            DoorInput::Solve(s) => s.req.now,
            DoorInput::Submit(s) => s.req.now,
            DoorInput::Children(c) => c.now,
            DoorInput::SiteRequest(s) => s.req.now,
            DoorInput::SiteUnexplored(s) => s.now,
            DoorInput::SiteMoves(s) => s.now,
            DoorInput::SiteLine(s) => s.now,
            DoorInput::SiteVerify(s) => s.now,
            DoorInput::SiteProvenLine(s) => s.now,
            DoorInput::SiteSeed(s) => s.now,
            DoorInput::Proof(p) => p.now,
            DoorInput::Asker { now, .. } => *now,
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
    /// The caller sent a usable line (`moves`): a live request with no line
    /// yet takes it (`_api_moves_outcome`, `Input::LabelRoute`).
    pub label: bool,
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
    /// `_user_queue_ahead(pos)` for `queued` / `already-queued` / `moved-to-front`.
    pub ahead: Option<usize>,
    pub task: Option<LiveTask>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DoorOutput {
    /// `DoorInput::Asker`, `DoorInput::SiteLine`.
    Noted,
    Request(DoorRequestOut),
    /// The queue's answer, and the tree half's summary for a COMPLETED one.
    Solve(av2_queue::SolveSubmitOut, Option<av2_closure::solve::SolveSummary>),
    Submit(av2_queue::SubmitOut),
    Children(DoorChildrenOut),
    SiteRequest(DoorRequestOut),
    SiteUnexplored(crate::site_door::UnexploredOut),
    SiteMoves(crate::site_door::MovesOut),
    /// `None`: the account's queue is full.
    SiteVerify(Option<av2_landing::verify::VerifyOutcome>),
    SiteProvenLine(crate::site_door::JumpOut),
    SiteSeed(PosId),
    Proof(DoorProofOut),
}

/// A provari proof with the preparer's verdict (`av2_prepare::provari_check`;
/// docs/specs/provari-certificates.md, phase 1).
#[derive(Clone, Debug)]
pub struct DoorProof {
    pub now: av2_queue::Ms,
    pub account: String,
    pub ip: String,
    /// The position the proof is for, and its legal moves (to seed it).
    pub new: NewPosition,
    pub moves: av2_landing::link::Moves,
    pub verdict: av2_prepare::provari_check::Verdict,
    /// The pinned sha256 of the provari that ran (for a rejection's event).
    pub sha256: String,
    /// The `.pvr` bytes, stored in the blob arena when accepted.
    pub blob: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DoorProofOut {
    pub pos: Option<u64>,
    pub seeded: bool,
    pub summary: av2_closure::provari::ProvariSummary,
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
        if let Some((account, ip, now)) = d.asker() {
            self.note_asker(account, ip, now);
        }
        match d {
            DoorInput::Request(r) => self.api_request(g, r, facts, calls).map(DoorOutput::Request),
            DoorInput::Solve(s) => self.api_solve(g, s, facts, calls),
            DoorInput::Submit(s) => Ok(DoorOutput::Submit(self.api_submit(g, s, facts))),
            DoorInput::Children(c) => self.api_children(g, c, facts, calls).map(DoorOutput::Children),
            DoorInput::SiteRequest(s) => self.site_request(g, s, facts).map(DoorOutput::SiteRequest),
            DoorInput::SiteUnexplored(s) => self.site_unexplored(g, s, facts, calls).map(DoorOutput::SiteUnexplored),
            DoorInput::SiteMoves(s) => self.site_moves(g, s, facts, calls).map(DoorOutput::SiteMoves),
            DoorInput::SiteLine(s) => self.site_line(g, s, facts, calls).map(|()| DoorOutput::Noted),
            DoorInput::SiteVerify(s) => self.site_verify(g, s, facts, calls).map(DoorOutput::SiteVerify),
            DoorInput::SiteProvenLine(s) => Ok(DoorOutput::SiteProvenLine(self.site_proven_line(g, s, facts, calls))),
            DoorInput::SiteSeed(s) => self.site_seed(g, s, facts, calls).map(DoorOutput::SiteSeed),
            DoorInput::Proof(p) => self.api_proof(g, p, facts, calls).map(DoorOutput::Proof),
            DoorInput::Asker { .. } => Ok(DoorOutput::Noted),
        }
    }

    /// `account` asked for searches from `ip` (`connections.rs`).
    pub(crate) fn note_asker(&mut self, account: &str, ip: &str, now: av2_queue::Ms) {
        if let Some(shared) = self.connections.as_mut().and_then(|c| c.note(account, ip, now)) {
            self.queue.set_connections(shared);
        }
    }

    /// A checked provari proof: a rejection is logged (`PROVARI_REJECTED`);
    /// an accepted proof seeds its position when the tree does not have it
    /// (as `api/request` does), stores the `.pvr` bytes and applies the proof
    /// under `SOLVE` attribution (`av2_closure::provari`), with its closures
    /// handled as a solver's.
    fn api_proof(
        &mut self,
        g: &mut dyn GraphWrite,
        p: &DoorProof,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<DoorProofOut, RulesError> {
        use av2_prepare::provari_check::{PROVARI_COMMIT, PROVARI_VERSION, Verdict};
        use av2_rules::effects::{Attribution, ClosureSource, Recorder};
        let key = p.new.key.to_hex();
        let report = match &p.verdict {
            Verdict::Accepted(r) => r,
            Verdict::Rejected(reason) => {
                let reason: String = reason.chars().take(500).collect();
                facts.push(opaque(
                    "PROVARI_REJECTED",
                    serde_json::json!({"key": key, "account": p.account, "reason": reason, "stage": "check",
                                       "provari_version": PROVARI_VERSION, "provari_commit": PROVARI_COMMIT,
                                       "provari_sha256": p.sha256, "bytes": p.blob.len()}),
                ));
                let summary = av2_closure::provari::ProvariSummary { rejected: Some(reason), ..Default::default() };
                return Ok(DoorProofOut { pos: None, seeded: false, summary });
            }
        };
        let found = av2_expand::find(g, &p.new.key).map_err(|e| RulesError::Rejected(format!("seed: {e}")))?;
        let (pos, seeded) = match found {
            Some(id) => (id, false),
            None => {
                let create = Door::Create { now: p.now, new: p.new.clone(), campaign: None, moves: p.moves.clone() };
                let id = match self.door(g, &create, facts, calls)? {
                    PipelineOutput::Door(s) => s.pos,
                    _ => None,
                };
                let id = id
                    .or_else(|| av2_expand::find(g, &p.new.key).ok().flatten())
                    .ok_or_else(|| RulesError::Rejected(format!("seed: {key} was not created")))?;
                facts.push(opaque("SEEDED", serde_json::json!({"key": key, "fen": p.new.fen, "ip": p.ip, "via": "proof"})));
                (id, true)
            }
        };
        let blob = g.put_blob(&p.blob)?;
        let proof = av2_closure::provari::ProvariProof { pos, report, blob, account: &p.account };
        let attribution = Attribution { source: ClosureSource::Solve, provenance: None };
        let mut rec = Recorder::default();
        let mut out = av2_closure::Out::default();
        let summary = {
            let mut pc = av2_rules::proofs::ProofCalls::new(&mut rec);
            let mut buyer = self.queue.quality_buyer(p.now);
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
                av2_closure::provari::apply_provari(g, &mut env, &mut out, &proof).map_err(|e| match e {
                    av2_closure::DoorError::Graph(ge) => RulesError::Graph(ge),
                    other => RulesError::Rejected(other.to_string()),
                })?
            };
            calls.extend(pc.calls);
            facts.extend(buyer.finish_fact());
            summary
        };
        let key_of = |id: PosId| g.fen(id).map(|f| av2_model::Key::of_canonical_fen(&f).to_hex()).unwrap_or_default();
        for c in &rec.closed {
            facts.push(opaque("NODE_CLOSED", c.payload(&key_of)));
        }
        for e in &out.events {
            facts.push(opaque(e.kind, e.payload.clone()));
        }
        facts.extend(rec.events.iter().map(|e| e.to_fact(&key_of)));
        for c in &rec.closed {
            self.queue_apply(g, &Input::PositionClosed { now: p.now, pos: c.pos.0 }, facts);
        }
        Ok(DoorProofOut { pos: Some(pos.0), seeded, summary })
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
        let out = self.request_expanding(g, &req, facts)?;
        let ahead = if r.req.with_place && matches!(out.status.as_str(), "queued" | "already-queued" | "moved-to-front") {
            let env = GraphEnv::new(&*g);
            self.queue.user_queue_ahead(id.0, r.req.now, &env)
        } else {
            None
        };
        let mut task = live_user_task(&self.queue, id.0, &r.req.account);
        if r.label {
            self.label_live(g, r.req.now, &out.status, task.as_mut().map(|t| (t.id, &mut t.route)), &r.req.route, facts);
        }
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
    /// with the form (the system of record of the search as received) and
    /// the landing's `landing_accepted.v1` fact.  Without the latter (until
    /// 4-Dec-2026) a restart between this frame and the landing's left the
    /// task COMPLETED with nothing landed: `PendingLandings` never saw the
    /// claim, so `Lander::recover` had nothing to re-land.
    fn api_submit(&mut self, g: &mut dyn GraphWrite, s: &DoorSubmit, facts: &mut Vec<Fact>) -> av2_queue::SubmitOut {
        let o = match self.queue_apply(g, &Input::Submit(s.req.clone()), facts) {
            Output::Submit(o) => o,
            _ => return av2_queue::SubmitOut::UnknownTask,
        };
        if let av2_queue::SubmitOut::Accepted { claim } = &o {
            facts.push(crate::pipeline::landing_accepted_fact(claim, s.req.now));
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

// ------------------------------------------------------------ api/request-children

/// One legal move of the requested position, prepared off the writer.
#[derive(Clone, Debug)]
pub struct PreparedMove {
    pub uci: String,
    pub mv: av2_model::Move,
    /// The child as following the move makes it, and its own legal moves.
    pub child: NewPosition,
    pub child_moves: av2_landing::link::Moves,
}

/// `POST /atomicdb/api/request-children` (`views._request_children`).
#[derive(Clone, Debug)]
pub struct DoorChildren {
    pub now: av2_queue::Ms,
    pub account: String,
    pub ip: String,
    pub new: NewPosition,
    pub moves: av2_landing::link::Moves,
    /// Every legal move of the position, in movegen order.
    pub legal: Vec<PreparedMove>,
    /// `select`: the legal moves named, in the order given (deduplicated).
    pub selected: Option<Vec<String>>,
    /// `select` tokens that are not legal moves (cut to 8 characters).
    pub illegal: Vec<String>,
    /// Every `select` token as echoed (the order of `skipped`).
    pub given: Vec<String>,
    /// The validated line (`moves`/`route`), `""` when none is usable.
    pub route: String,
    /// The keys of the line the request is on (`_route_prefix_keys`), the
    /// position's own key included.
    pub on_line: Vec<av2_model::Key>,
    pub chosen: Option<u64>,
    pub only_if_missing: bool,
    pub background: bool,
    /// `false` (`search=0`): put the moves in the tree and request nothing
    /// (jean_heibig, 22-Dec-2026), as `SiteMoves::search`.
    pub search: bool,
}

/// The task fields of a child request (`task`, `budget_nodes`, `task_state`, `priority`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildTask {
    pub id: u64,
    pub budget: u64,
    pub leased: bool,
    pub background: bool,
    pub backed: bool,
    pub route: String,
}

/// One row of `queued` or `skipped`.
#[derive(Clone, Debug, PartialEq)]
pub struct ChildEntry {
    pub uci: String,
    pub key: Option<String>,
    /// `None` for a `queued` row.
    pub reason: Option<String>,
    pub completed_budget: Option<u64>,
    /// The task fields, when the row shows them.
    pub task: Option<Option<ChildTask>>,
    pub backed: Option<bool>,
    /// The line of the row's request (`child_route`) and whether its live task
    /// shows it, when the row has both (`_api_moves_outcome`).
    pub route: Option<(String, bool)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DoorChildrenOut {
    pub key: String,
    pub fen: String,
    pub seeded: bool,
    /// `done`, `partial`, `nothing-to-do`, `already-solved`, `queue-full-account`.
    pub status: String,
    pub queued: Vec<ChildEntry>,
    /// `(move, key)` of the moves a `search=0` call put in the tree.
    pub added: Vec<(String, String)>,
    pub skipped: Vec<ChildEntry>,
    /// In v1's order: `queued`, then each reason as it first appears.
    pub counts: Vec<(String, usize)>,
}

/// `_api_request_task(pos, username, newest)`.
fn child_task(q: &av2_queue::QueueState, pos: u64, account: &str, newest: bool) -> Option<ChildTask> {
    let live = q.live_tasks_of(pos).into_iter().filter(|t| t.source == Source::User);
    let t = if newest { live.max_by_key(|t| (t.generation, t.id)) } else { live.min_by_key(|t| t.id) }?;
    Some(ChildTask {
        id: t.id,
        budget: t.budget,
        leased: t.state == TState::Leased,
        background: t.background,
        backed: !account.is_empty() && t.also.iter().any(|a| a == account),
        route: t.route.clone(),
    })
}

/// `views.CHILDREN_REQUEST_CAP` (`UNEXPLORED_CLICK_CAP`), and the echo cap of
/// `select` (`MULTI_REQUEST_CAP`).
const CHILDREN_CAP: usize = av2_queue::consts::UNEXPLORED_CLICK_CAP;

impl PipelineRules {
    /// `views._request_children`: seed, then for each move the button's (or
    /// the caller's) choice; the moves that are not nodes yet are made by
    /// `Door::Click` without completing the parent, then one
    /// `Door::Complete` (EXP-1.2) marks the parent expanded when every legal
    /// move has an edge; each candidate is requested as `_queue_request`
    /// with `one_search`.
    fn api_children(
        &mut self,
        g: &mut dyn GraphWrite,
        c: &DoorChildren,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<DoorChildrenOut, RulesError> {
        let key = c.new.key.to_hex();
        let found = av2_expand::find(g, &c.new.key).map_err(|e| RulesError::Rejected(format!("seed: {e}")))?;
        let (pos, seeded) = match found {
            Some(id) => (id, false),
            None => {
                let create = Door::Create { now: c.now, new: c.new.clone(), campaign: None, moves: c.moves.clone() };
                let id = match self.door(g, &create, facts, calls)? {
                    PipelineOutput::Door(s) => s.pos,
                    _ => None,
                };
                let id = id
                    .or_else(|| av2_expand::find(g, &c.new.key).ok().flatten())
                    .ok_or_else(|| RulesError::Rejected(format!("seed: {key} was not created")))?;
                facts.push(opaque("SEEDED", serde_json::json!({"key": key, "fen": c.new.fen, "ip": c.ip, "via": "api"})));
                (id, true)
            }
        };
        facts.push(opaque("API_REQUEST", serde_json::json!({"account": c.account, "ip": c.ip})));
        let mut out = DoorChildrenOut {
            key: key.clone(),
            fen: c.new.fen.clone(),
            seeded,
            status: String::new(),
            queued: Vec::new(),
            added: Vec::new(),
            skipped: Vec::new(),
            counts: Vec::new(),
        };
        if !g.core(pos).user_servable() {
            out.status = "already-solved".into();
            return Ok(out);
        }
        // The cap counts waiting requests, and `search=0` makes none.
        if c.search && self.cap_reached(g, c.now, &c.account, facts) {
            out.status = "queue-full-account".into();
            return Ok(out);
        }
        let named = c.selected.is_some();
        let on_line: std::collections::HashSet<&av2_model::Key> = c.on_line.iter().collect();
        let by_uci: std::collections::HashMap<&str, &PreparedMove> = c.legal.iter().map(|m| (m.uci.as_str(), m)).collect();
        let mut edges: std::collections::HashMap<String, PosId> = std::collections::HashMap::new();
        {
            let mut es = Vec::new();
            g.children(pos, &mut es);
            for e in es {
                edges.insert(e.mv.to_uci(), e.child);
            }
        }
        let child_route_fits = !c.route.is_empty();
        let mut skipped: Vec<ChildEntry> = c
            .illegal
            .iter()
            .take(CHILDREN_CAP)
            .map(|t| ChildEntry {
                uci: t.clone(),
                key: None,
                reason: Some("illegal".into()),
                completed_budget: None,
                task: None,
                backed: None,
                route: None,
            })
            .collect();
        let skip = |uci: &str, key: String, reason: &str| ChildEntry {
            uci: uci.to_string(),
            key: Some(key),
            reason: Some(reason.into()),
            completed_budget: None,
            task: None,
            backed: None,
            route: None,
        };
        let order: Vec<String> = match &c.selected {
            Some(s) => s.clone(),
            None => c.legal.iter().map(|m| m.uci.clone()).collect(),
        };
        let mut candidates: Vec<String> = Vec::new();
        for uci in &order {
            let Some(m) = by_uci.get(uci.as_str()) else { continue };
            let child_key = m.child.key;
            if !c.search {
                // A repetition too: the position is complete only with every move.
                if edges.contains_key(uci) {
                    skipped.push(skip(uci, child_key.to_hex(), "in-tree"));
                } else {
                    let id = self.click(g, c.now, pos, m, facts, calls)?;
                    edges.insert(uci.clone(), id);
                    out.added.push((uci.clone(), child_key.to_hex()));
                }
                continue;
            }
            if on_line.contains(&child_key) {
                skipped.push(skip(uci, child_key.to_hex(), "blocked"));
                continue;
            }
            if named {
                candidates.push(uci.clone());
                continue;
            }
            let mut child = edges.get(uci).copied().or_else(|| av2_expand::find(g, &child_key).ok().flatten());
            if let Some(id) = child
                && !edges.contains_key(uci)
            {
                let info = GraphEnv::new(&*g).pos(id.0);
                if info.status != av2_model::Status::Unknown || !av2_queue::request::is_unexplored(&info) {
                    child = Some(self.click(g, c.now, pos, m, facts, calls)?);
                    edges.insert(uci.clone(), child.unwrap());
                }
            }
            match child {
                Some(id) => {
                    let info = GraphEnv::new(&*g).pos(id.0);
                    if info.status != av2_model::Status::Unknown {
                        skipped.push(skip(uci, child_key.to_hex(), "closed"));
                    } else if !av2_queue::request::is_unexplored(&info) {
                        skipped.push(skip(uci, child_key.to_hex(), "already-analyzed"));
                    } else {
                        candidates.push(uci.clone());
                    }
                }
                None => candidates.push(uci.clone()),
            }
        }
        let mut queued: Vec<ChildEntry> = Vec::new();
        let mut left_out = false;
        for (index, uci) in candidates.iter().enumerate() {
            let m = by_uci[uci.as_str()];
            let child_key = m.child.key.to_hex();
            if queued.len() >= CHILDREN_CAP {
                skipped.extend(candidates[index..].iter().map(|rest| skip(rest, by_uci[rest.as_str()].child.key.to_hex(), "batch-cap")));
                break;
            }
            let child = match edges.get(uci).copied() {
                Some(id) => id,
                None => {
                    let id = self.click(g, c.now, pos, m, facts, calls)?;
                    edges.insert(uci.clone(), id);
                    id
                }
            };
            if g.core(child).status() != av2_model::Status::Unknown {
                skipped.push(skip(uci, child_key, "closed"));
                continue;
            }
            let child_route = if child_route_fits { format!("{},{uci}", c.route) } else { String::new() };
            let req = RequestReq {
                now: c.now,
                account: c.account.clone(),
                pos: child.0,
                ip: c.ip.clone(),
                route: child_route.clone(),
                budget_floor: c.chosen,
                only_if_missing: c.only_if_missing || c.chosen.is_some(),
                one_search: true,
                only_unexplored: !named,
                background: c.background,
                then_verify: false,
                improve: false,
                with_place: false,
            };
            let ro = self.request_expanding(g, &req, facts)?;
            let mut status = ro.status.clone();
            if status == "already-solved" {
                status = "closed".into();
            }
            if status == "queue-full-account" {
                skipped.extend(
                    candidates[index..].iter().map(|rest| skip(rest, by_uci[rest.as_str()].child.key.to_hex(), "queue-full-account")),
                );
                left_out = true;
                break;
            }
            let mut task = child_task(&self.queue, child.0, &c.account, status == "queued");
            if !child_route.is_empty() {
                self.label_live(g, c.now, &ro.status, task.as_mut().map(|t| (t.id, &mut t.route)), &child_route, facts);
            }
            let route = task.as_ref().filter(|_| !child_route.is_empty()).map(|t| (child_route.clone(), t.route == child_route));
            if status == "queued" {
                queued.push(ChildEntry {
                    uci: uci.clone(),
                    key: Some(child_key),
                    reason: None,
                    completed_budget: None,
                    task: Some(task),
                    backed: None,
                    route,
                });
            } else {
                let shows_task = matches!(status.as_str(), "already-queued" | "moved-to-front" | "already-requested");
                let backed = matches!(status.as_str(), "already-queued" | "moved-to-front")
                    .then(|| task.as_ref().map(|t| t.backed).unwrap_or(false));
                skipped.push(ChildEntry {
                    uci: uci.clone(),
                    key: Some(child_key),
                    completed_budget: ro.detail.get("completed_budget").and_then(|v| v.as_u64()),
                    task: shows_task.then_some(task),
                    backed,
                    route,
                    reason: Some(status),
                });
            }
        }
        // EXP-1.2: one completion of the parent after the batch's clicks
        // (`_complete_parent`), also when no edge was written.
        self.door(g, &Door::Complete { now: c.now, pos, moves: c.moves.clone() }, facts, calls)?;
        let position: std::collections::HashMap<&str, usize> =
            (if named { &c.given } else { &order }).iter().enumerate().map(|(i, m)| (m.as_str(), i)).collect();
        let n = position.len();
        skipped.sort_by_key(|e| position.get(e.uci.as_str()).copied().unwrap_or(n));
        let mut counts: Vec<(String, usize)> = vec![("queued".into(), queued.len())];
        if !c.search {
            counts.push(("added".into(), out.added.len()));
        }
        for e in &skipped {
            let r = e.reason.clone().unwrap_or_default();
            match counts.iter_mut().find(|(k, _)| *k == r) {
                Some(c) => c.1 += 1,
                None => counts.push((r, 1)),
            }
        }
        if named && c.illegal.len() > CHILDREN_CAP {
            match counts.iter_mut().find(|(k, _)| k == "illegal") {
                Some(e) => e.1 = c.illegal.len(),
                None => counts.push(("illegal".into(), c.illegal.len())),
            }
        }
        facts.push(opaque(
            "BULK_REQUEST",
            serde_json::json!({"ip": c.ip, "key": key, "via": match (c.search, named) {
                                   (false, _) => "api-children-add",
                                   (true, true) => "api-children-select",
                                   (true, false) => "api-children",
                               },
                               "queued": queued.len(), "candidates": candidates.len() + out.added.len()}),
        ));
        out.status = if left_out {
            "partial".into()
        } else if candidates.is_empty() && out.added.is_empty() {
            "nothing-to-do".into()
        } else {
            "done".into()
        };
        out.queued = queued;
        out.skipped = skipped;
        out.counts = counts;
        Ok(out)
    }

    /// `_api_moves_outcome`'s write: a live request with no line yet takes
    /// `route` when the call was `queued`, `already-queued`, `moved-to-front` or
    /// `already-requested`; `task` is the reply's copy, updated too.
    fn label_live(
        &mut self,
        g: &mut dyn GraphWrite,
        now: av2_queue::Ms,
        status: &str,
        task: Option<(u64, &mut String)>,
        route: &str,
        facts: &mut Vec<Fact>,
    ) {
        let Some((id, shown)) = task else { return };
        if route.is_empty() || !shown.is_empty() || !matches!(status, "queued" | "already-queued" | "moved-to-front" | "already-requested")
        {
            return;
        }
        let label = Input::LabelRoute { now, task: id, route: route.to_string() };
        if matches!(self.queue_apply(g, &label, facts), Output::Status { status } if status == "labelled") {
            *shown = route.to_string();
        }
    }

    /// `_materialise_child(pos, uci)` without completing the parent.
    fn click(
        &mut self,
        g: &mut dyn GraphWrite,
        now: av2_queue::Ms,
        parent: PosId,
        m: &PreparedMove,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<PosId, RulesError> {
        let click = Door::Click { now, parent, mv: m.mv, child: m.child.clone(), child_moves: m.child_moves.clone(), parent_moves: None };
        let id = match self.door(g, &click, facts, calls)? {
            PipelineOutput::Door(s) => s.pos,
            _ => None,
        };
        id.or_else(|| av2_expand::find(g, &m.child.key).ok().flatten())
            .ok_or_else(|| RulesError::Rejected(format!("click: {} was not made", m.uci)))
    }
}
