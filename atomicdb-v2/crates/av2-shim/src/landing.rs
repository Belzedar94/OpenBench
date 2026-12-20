//! Adapters of stage (a), the landing (`av2-landing`): `ingest_queue.apply_job`
//! (golden landing cases) and `ingest.ingest_analysis` (v1's tests).
//!
//! What v1 reads from other models (the task row, the trust table, the mate
//! proofs it prepared before its transaction, the clock) comes in
//! `ctx.extra.prepared`:
//!
//! | key | v1 source |
//! |---|---|
//! | `task` | the `AnalysisTask` columns `apply_job` reads |
//! | `trusted` | `ingest.account_trusted(account)` |
//! | `mate_proofs` | `prepare_mate_proofs` as v1 ran it (`{index: [winner_white, pv_rest, verdict, extra]}`); absent: v2's preparer runs (D1 budget) |
//! | `tb` | `"rejected"` (a recorded TB closure is not supported: `not_ported`) |
//! | `tb_line_ends` | `{key: status}`: what the server tables said of the end of a TB line (MPV-5.4) |
//! | `lost_cas` | diagnostic: children whose closure v1 lost to a concurrent closer |
//! | `now` | the landing's clock (ISO 8601), the pass history's `at` |

use crate::registry::{Args, Ctx, EntryError, pos_value};
use av2_closure::{Intent, Out};
use av2_landing::payload::{Search, TaskContext};
use av2_landing::prepare::{PrepareCtx, ProofBudget, TbPlan, prepare, proofs_from_v1};
use av2_landing::{ClaimMode, LandEnv, LandOutcome, PreparedLanding, land};
use av2_model::PosId;
use av2_prepare::tb::ServerTables;
use av2_rules::climb::{ClimbEnv, climb};
use av2_rules::effects::{Attribution, Recorder};
use av2_rules::exact::BoardZeroing;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

fn prepared<'a>(ctx: &'a Ctx<'_>, key: &str) -> Option<&'a Value> {
    ctx.extra.prepared.get(key).filter(|v| !v.is_null())
}

/// `{"$tuple": [...]}` (the bridge's encoding of a Python tuple) as a plain
/// array, at any depth.
fn untuple(v: &Value) -> Value {
    match v {
        Value::Object(m) if m.len() == 1 && m.contains_key("$tuple") => untuple(&m["$tuple"]),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), untuple(x))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(untuple).collect()),
        other => other.clone(),
    }
}

fn prepare_ctx(ctx: &Ctx<'_>, trusted_default: bool, mate_proofs: Option<&Value>) -> Result<PrepareCtx<'static>, EntryError> {
    let trusted = prepared(ctx, "trusted").and_then(Value::as_bool).unwrap_or(trusted_default);
    // A caller's own dict arrives with Python's tuples as `{"$tuple": [...]}`.
    let mate_proofs = mate_proofs.map(untuple);
    let budget = match mate_proofs.as_ref() {
        Some(v) => ProofBudget::Recorded(proofs_from_v1(v)),
        None => ProofBudget::Default,
    };
    let recorded_tb = match prepared(ctx, "tb") {
        None => Some(TbPlan::None),
        Some(Value::String(s)) if s == "rejected" => Some(TbPlan::Rejected),
        // No production landing in the samples carried a prepared TB closure.
        Some(_) => return Err(EntryError::Rules(av2_rules::RulesError::NotImplemented("a recorded TB closure (notes.tb_prepared)"))),
    };
    let now = prepared(ctx, "now").and_then(Value::as_str).and_then(av2_landing::time::parse_isoformat).unwrap_or(0);
    Ok(PrepareCtx { tables: None, trusted, submitter_trusted_beyond_tables: false, budget, recorded_tb, now })
}

/// `prepared.tb_line_ends` (`{key: status}`): the server tables' verdict on
/// the end of a TB line (MPV-5.4), recorded instead of probed (the shim has
/// no tables), as a table that knows only those positions.
fn recorded_tables(ctx: &Ctx<'_>) -> Option<ServerTables> {
    let ends = prepared(ctx, "tb_line_ends").and_then(Value::as_object)?;
    let wdl: BTreeMap<String, av2_model::Status> =
        ends.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str().and_then(av2_model::Status::from_v1)?))).collect();
    Some(ServerTables::new(
        move |fen: &str, _max: usize| {
            let s = wdl.get(&av2_model::Key::of_canonical_fen(fen).to_hex())?;
            let white = fen.split_whitespace().nth(1) == Some("w");
            Some(match (s, white) {
                (av2_model::Status::WhiteWin, true) | (av2_model::Status::BlackWin, false) => 2,
                (av2_model::Status::Draw, _) => 0,
                _ => -2,
            })
        },
        6,
    ))
}

/// The races a golden case recorded (`prepared.lost_cas`, a diagnostic of
/// `av2-golden`).
fn races(ctx: &Ctx<'_>) -> std::collections::BTreeSet<av2_model::Key> {
    prepared(ctx, "lost_cas")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).filter_map(|k| av2_model::Key::from_hex(k).ok()).collect())
        .unwrap_or_default()
}

/// What the doors did besides the graph, in the shim's channels:
/// `NODE_CLOSED` as v1's `_emit_closure_events` follow-up calls (as the climb
/// adapters do), events as `DBEvent` facts, intents as facts of their own.
fn effects_to_v1(ctx: &mut Ctx<'_>, rec: &Recorder, out: &Out, prepare_events: &[av2_prepare::Event]) -> Vec<Value> {
    // The intents whose rows are v1's (`PendingClaim`, the reanalysis task)
    // go back as v1's own helpers, in the doors' order, before the closures'
    // events (which resolve the claims on a closed position, CLM-4.1).
    let mut calls = Vec::new();
    for i in &out.intents {
        match i {
            Intent::RecordPendingClaim { child, parent, winner_white, pv, tb_line } => calls.push(json!({
                "name": "ingest._record_pending_claim",
                "args": [ctx.graph.key(*child), ctx.graph.key(*parent), winner_white, pv, tb_line],
            })),
            Intent::RefutePendingClaims { child, pv } => {
                calls.push(json!({"name": "ingest._refute_pending_claims", "args": [ctx.graph.key(*child), pv]}))
            }
            Intent::DisputedReanalysis { pos } => {
                calls.push(json!({"name": "ingest._queue_disputed_reanalysis", "args": [{"$pos": ctx.graph.key(*pos)}]}))
            }
            Intent::Revive { .. } => {}
        }
    }
    for c in &rec.closed {
        let mut kwargs = Map::new();
        for (k, v) in &c.extra {
            kwargs.insert(k.clone(), v.clone());
        }
        calls.push(json!({"name": "ingest._emit_closure_events", "args": [{"$pos": ctx.graph.key(c.pos)}], "kwargs": kwargs}));
    }
    let key = |id: PosId| ctx.graph.key(id).to_string();
    let mut facts = Vec::new();
    for e in prepare_events {
        facts.push((e.kind.to_string(), Value::Object(e.payload.clone())));
    }
    for e in &out.events {
        facts.push((e.kind.to_string(), e.payload.clone()));
    }
    for e in &rec.events {
        facts.push((e.kind().to_string(), e.payload(&key)));
    }
    for i in &out.intents {
        let (kind, data) = match i {
            Intent::DisputedReanalysis { pos } => ("disputed_reanalysis.v1", json!({"position_key": key(*pos)})),
            Intent::RecordPendingClaim { child, parent, winner_white, pv, tb_line } => (
                "pending_claim.v1",
                json!({"position_key": key(*child), "parent_key": key(*parent), "winner": if *winner_white { "WHITE" } else { "BLACK" },
                       "pv": pv.join(" "), "kind": if *tb_line { "TB" } else { "MATE" }}),
            ),
            Intent::RefutePendingClaims { child, pv } => {
                ("pending_claim_refuted.v1", json!({"position_key": key(*child), "pv": pv.join(" ")}))
            }
            Intent::Revive { positions } => ("revive.v1", json!({"positions": positions.iter().map(|p| key(*p)).collect::<Vec<_>>()})),
        };
        facts.push((kind.to_string(), data));
    }
    for (kind, data) in facts {
        ctx.facts.push(av2_facts::Fact::Opaque(av2_facts::Opaque { kind, data: av2_facts::RawJson(data.to_string()) }));
    }
    proof_refresh_calls(ctx, rec, &mut calls);
    calls
}

/// The proof-number refreshes a climb asked for (v1's `backup_cascade` hook),
/// as follow-up calls of `proof.refresh_proof_numbers` (rules-pn's port), as
/// the climb adapters do.
fn proof_refresh_calls(ctx: &Ctx<'_>, rec: &Recorder, calls: &mut Vec<Value>) {
    for seeds in &rec.proof_refreshes {
        let keys: Vec<String> = seeds.iter().map(|&s| ctx.graph.key(s).to_string()).collect();
        calls.push(json!({"name": "proof.refresh_proof_numbers", "args": [keys]}));
    }
}

fn keys(ctx: &Ctx<'_>, v: &[PosId]) -> Vec<String> {
    v.iter().map(|&k| ctx.graph.key(k).to_string()).collect()
}

/// Stage (a) of a prepared landing on the shim graph, with v1's constants;
/// what it did besides the graph becomes facts and follow-up calls.
fn land_prepared(ctx: &mut Ctx<'_>, p: &PreparedLanding) -> Result<(LandOutcome, Vec<Value>), EntryError> {
    let cfg = crate::adapters::config_from(ctx);
    let tables = recorded_tables(ctx);
    // v1 had no write depth threshold: the shim replays v1, so it is off.
    let mut env =
        LandEnv { claims: ClaimMode::of(&*ctx.graph), min_line_depth: 0, tables: tables.as_ref(), races: races(ctx), own_mate: false };
    let mut rec = Recorder::default();
    let mut zeroing = BoardZeroing;
    let mut tasks = av2_rules::purchase::NoPurchases;
    let mut loops = crate::adapters::loops_from(ctx);
    let attribution: Attribution = p.attribution.clone();
    let o = {
        let mut cenv = ClimbEnv {
            cfg: &cfg,
            effects: &mut rec,
            zeroing: &mut zeroing,
            tasks: &mut tasks,
            loops: &mut loops,
            attribution: &attribution,
        };
        land(ctx.graph, p, &mut env, &mut cenv)?
    };
    let calls = effects_to_v1(ctx, &rec, &o.out, &o.prepare_events);
    Ok((o, calls))
}

fn push_calls(ctx: &mut Ctx<'_>, calls: Vec<Value>) {
    if calls.is_empty() {
        return;
    }
    match ctx.writes.entry("$calls").or_insert_with(|| json!([])) {
        Value::Array(a) => a.extend(calls),
        other => *other = Value::Array(calls),
    }
}

/// `ingest_queue.apply_job(job)` with deferred propagation (production's
/// setting): stage (a) and `time_invested`; the climb is the drainer's.
/// Returns the job summary and the `PropagationSeed` payload v1 would write.
pub fn apply_job(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let job = args.require(0, "job")?.clone();
    // A v1 test passes the `IngestJob` instance (`{"$model": ...}`) and checks the
    // job's lifecycle around the landing (DONE, the absorbed requests, the
    // requester's notice, the deferred verification): v2's writer does those
    // (`av2-server`), not this entry, so the call runs on v1.  Golden cases
    // pass `{position, payload, task}`.
    if job.get("$model").is_some() {
        return Err(EntryError::NotPorted("ingest_queue.apply_job on an IngestJob row (its lifecycle is the writer's)".into()));
    }
    let key = job.get("position").and_then(Value::as_str).ok_or_else(|| EntryError::BadArgs("job.position".into()))?;
    let pos = ctx.graph.id(key).ok_or_else(|| EntryError::BadArgs(format!("unknown position {key}")))?;
    let search = Search::from_payload(job.get("payload").unwrap_or(&Value::Null)).map_err(|e| EntryError::BadArgs(e.to_string()))?;
    let task_id = job.get("task").and_then(Value::as_u64);
    let task = TaskContext::from_row(task_id, prepared(ctx, "task").and_then(Value::as_object));
    let mate_proofs = prepared(ctx, "mate_proofs").cloned();
    let pctx = prepare_ctx(ctx, false, mate_proofs.as_ref())?;
    let p = prepare(&*ctx.graph, pos, &search, &task, &pctx).map_err(|e| EntryError::BadArgs(e.to_string()))?;
    let (o, calls) = land_prepared(ctx, &p)?;
    push_calls(ctx, calls);
    let seed = o.landing.as_ref().map(|l| {
        json!({"cascade": keys(ctx, &l.cascade_seeds()), "backed": keys(ctx, &l.backed_seeds()), "closed": keys(ctx, &l.closed),
               "others": keys(ctx, &l.others), "parents": keys(ctx, &l.parents), "audience": keys(ctx, &l.audience)})
    });
    Ok(json!({"summary": av2_landing::apply::summary(&o, 0), "seed": seed, "position": pos_value(ctx.graph, pos)}))
}

/// `ingest.ingest_analysis(position_key, lines, nodes_budget, machine='',
/// mate_proofs=None, restricted=False, defer_propagation=None, trusted=True,
/// arbiter_budget=None)`: stage (a), then the inline climb unless deferred.
pub fn ingest_analysis(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let pos = args.pos(ctx.graph, 0, "position_key")?;
    let lines = args.get(1, "lines").cloned().unwrap_or(Value::Array(Vec::new()));
    let nodes = args.i64_or(2, "nodes_budget", 0)?.max(0) as u64;
    let payload = json!({"lines": lines, "nodes": nodes, "machine": args.str_or(3, "machine", "")?,
                         "restricted": args.bool_or(5, "restricted", false)?});
    let search = Search::from_payload(&payload).map_err(|e| EntryError::BadArgs(e.to_string()))?;
    let trusted = args.bool_or(7, "trusted", true)?;
    let arbiter = args.get(8, "arbiter_budget").and_then(Value::as_i64);
    // `arbiter_budget` is applied as `max(nodes_budget, arbiter_budget)`;
    // a task budget equal to it gives the same through EXP-5.1 only for a
    // mate stop, so it is passed straight to the landing below.
    let task = TaskContext::default();
    let mate_proofs = args.get(4, "mate_proofs").filter(|v| !v.is_null()).cloned().or_else(|| prepared(ctx, "mate_proofs").cloned());
    let mut pctx = prepare_ctx(ctx, trusted, mate_proofs.as_ref())?;
    pctx.trusted = trusted;
    let mut p = prepare(&*ctx.graph, pos, &search, &task, &pctx).map_err(|e| EntryError::BadArgs(e.to_string()))?;
    if let Some(a) = arbiter {
        p.arbiter = p.nodes.max(a.max(0) as u64);
    }
    let (o, mut calls) = land_prepared(ctx, &p)?;
    let deferred = args.get(6, "defer_propagation").filter(|v| !v.is_null()).cloned();
    let mut summary = av2_landing::apply::summary(&o, 0);
    // Deferred (v1 `propagation_queue.defer`): the climb waits as a
    // `PropagationSeed` row written with the landing; the drainer
    // (`propagation_queue.drain_batch`, also on v2) climbs it.
    if let (Some(extra), Some(l)) = (&deferred, &o.landing) {
        let mut payload = json!({"cascade": keys(ctx, &l.cascade_seeds()), "backed": keys(ctx, &l.backed_seeds()),
                                 "closed": keys(ctx, &l.closed), "others": keys(ctx, &l.others),
                                 "parents": keys(ctx, &l.parents), "audience": keys(ctx, &l.audience)});
        if let (Some(m), Some(x)) = (payload.as_object_mut(), extra.as_object()) {
            for (k, v) in x {
                m.insert(k.clone(), v.clone());
            }
        }
        let now = prepared(ctx, "now").cloned().unwrap_or(Value::Null);
        let row = json!({"position_id": ctx.graph.key(pos), "source": "", "payload": payload, "next_attempt_at": now});
        match ctx.writes.entry("atomicdb_propagationseed").or_insert_with(|| json!([])) {
            Value::Array(a) => a.push(row),
            other => *other = json!([row]),
        }
    }
    if let Some(l) = &o.landing
        && deferred.is_none()
    {
        summary.as_object_mut().map(|m| m.remove("propagation"));
        let cfg = crate::adapters::config_from(ctx);
        let mut rec = Recorder::default();
        let mut zeroing = BoardZeroing;
        let mut tasks = av2_rules::purchase::NoPurchases;
        let mut loops = crate::adapters::loops_from(ctx);
        let attribution = p.attribution.clone();
        // The landed row as stage (a) left it (v1's `propagate_landings`).
        let interior_a = !av2_model::GraphRead::core(&*ctx.graph, pos).backed_move.is_none();
        let report = {
            let mut env = ClimbEnv {
                cfg: &cfg,
                effects: &mut rec,
                zeroing: &mut zeroing,
                tasks: &mut tasks,
                loops: &mut loops,
                attribution: &attribution,
            };
            climb(ctx.graph, &l.cascade_seeds(), &l.backed_seeds(), &mut env)?
        };
        // v1's `propagate_landings` summary: the climb's counts, then the
        // producers riding on the landing (Q-8.23) on the queue.
        let arms = landing_arms(ctx, pos, &l.parents, Some(interior_a))?;
        if let Some(m) = summary.as_object_mut() {
            m.insert("backed_up".into(), json!(report.cascade.changed.len()));
            m.insert("backed_evals".into(), json!(report.ascent.changed));
            m.insert("uncertainty_expanded".into(), json!(arms.0));
            m.insert("witness_refuted".into(), json!(arms.1));
            for (k, v) in [("cascaded", arms.2), ("repaired", arms.3), ("autosolved", arms.4)] {
                if v > 0 {
                    m.insert(k.into(), json!(v));
                }
            }
        }
        for c in &rec.closed {
            calls.push(json!({"name": "ingest._emit_closure_events", "args": [{"$pos": ctx.graph.key(c.pos)}]}));
        }
        proof_refresh_calls(ctx, &rec, &mut calls);
        let key = |id: PosId| ctx.graph.key(id).to_string();
        for e in &rec.events {
            ctx.facts.push(e.to_fact(&key));
        }
    }
    push_calls(ctx, calls);
    Ok(summary)
}

/// Q-8.23 for one landing, on the queue as the preparer exported it (tasks,
/// solves, stored priorities): `_uncertainty_expand`, `_witness_refuted_revisit`,
/// `_queue_value_cascade`, idle repair, autosolve, in v1's order.  Rows go
/// back through `prepare.write_landing`.  Returns the five counts.
fn landing_arms(
    ctx: &mut Ctx<'_>,
    pos: PosId,
    parents: &[PosId],
    interior: Option<bool>,
) -> Result<(usize, usize, usize, usize, usize), EntryError> {
    use av2_queue::{Input, Output};
    if ctx.extra.prepared.get("tasks").is_none() {
        // A caller with no queue export (golden cases): the arms are not
        // replayed.
        return Ok((0, 0, 0, 0, 0));
    }
    crate::adapters::queue_constants_hold(ctx)?;
    let priority = crate::adapters::stored_priorities(ctx);
    let mut st = crate::adapters::queue_with_dead(ctx, &priority);
    let empty = Vec::new();
    let solves: Vec<Value> = ctx.extra.prepared.get("solves").and_then(Value::as_array).unwrap_or(&empty).clone();
    for r in &solves {
        if let Some(t) = crate::adapters::solve_of(ctx, r) {
            st.import_solve(t);
        }
    }
    let now = crate::adapters::now_ms(ctx);
    let p: Vec<u64> = parents.iter().map(|q| q.0).collect();
    let mut keys = vec![pos.0];
    keys.extend(&p);
    let open_before = true;
    let inputs = [
        Input::UncertaintyExpand { now, keys },
        Input::WitnessRefuted { now, pos: pos.0, parents: p.clone() },
        Input::Cascade { now, pos: pos.0, open_before },
        Input::LandingArms { now, pos: pos.0, parents: p, interior },
    ];
    let mut all = av2_queue::Applied { output: Output::Ok, deltas: Vec::new(), events: Vec::new(), ladder: Vec::new() };
    let mut counts = [0usize; 5];
    {
        let mut env = av2_queue::GraphEnv::new(&*ctx.graph);
        env.priority = Some(&priority);
        for (i, input) in inputs.iter().enumerate() {
            let a = st.apply(input, &env, &mut av2_queue::NoRefill);
            match &a.output {
                Output::Made { count } if i < 3 => counts[i] = *count,
                Output::LandingArms { repaired, autosolved } => {
                    counts[3] = *repaired;
                    counts[4] = *autosolved;
                }
                _ => {}
            }
            all.deltas.extend(a.deltas);
            all.events.extend(a.events);
        }
    }
    crate::adapters::queue_back(ctx, &all);
    let solves: Vec<Value> = all
        .deltas
        .iter()
        .filter_map(|d| if let av2_queue::Delta::Solve { task } = d { Some(crate::adapters::solve_json(ctx, task)) } else { None })
        .collect();
    if !solves.is_empty() {
        let mut w = ctx.writes.remove("$tasks").unwrap_or_else(|| json!({}));
        w["solves"] = Value::Array(solves);
        ctx.writes.insert("$tasks".into(), w);
    }
    Ok((counts[0], counts[1], counts[2], counts[3], counts[4]))
}
