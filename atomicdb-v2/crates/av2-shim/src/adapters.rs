//! Adapters from v1 call signatures to the ported rules (`av2-rules`).
//!
//! Each adapter decodes a v1 call (`Args`), runs the Rust rule on the
//! shim graph, and turns what v1 does besides writing positions into the
//! shim's write-back channels: `DBEvent`s as facts, out-parameters as
//! `$out`, side effects owned by other ports as `$calls`.

use crate::registry::{Args, Ctx, EntryError};
use av2_model::PosId;
use av2_rules::ascent::{self, AscentEnv, AscentOpts};
use av2_rules::cascade::{self, Env};
use av2_rules::climb::{self, ClimbEnv};
use av2_rules::config::RulesConfig;
use av2_rules::effects::{Attribution, ClosureSource, Recorder};
use av2_rules::exact::BoardZeroing;
use av2_rules::loops::V1Loops;
use av2_rules::purchase::{Purchase, TaskSink};
use serde_json::{Value, json};

/// The positions of a list argument that exist in the graph, in order
/// (v1 reads seeds with a `key__in` filter: an unknown key is no row).
fn known_positions(ctx: &Ctx<'_>, args: &Args, i: usize, name: &str) -> Result<Vec<PosId>, EntryError> {
    let items = crate::registry::items(args.require(i, name)?)?;
    Ok(items.iter().filter_map(|v| crate::registry::pos_of(ctx.graph, v).ok()).collect())
}

/// The closures and events a rule reported, as v1 writes them: a
/// `NODE_CLOSED` closure runs v1's `_emit_closure_events` after the
/// write-back (provenance, pending claims, task absorption and campaigns
/// belong to the stage (a) and queue ports), every other event becomes
/// its `DBEvent`, and the proof-number refresh is a follow-up call of
/// `proof.refresh_proof_numbers` (rules-pn's port).
fn effects_to_v1(ctx: &mut Ctx<'_>, rec: Recorder) -> Vec<Value> {
    let mut calls = Vec::new();
    for c in &rec.closed {
        let mut kwargs = serde_json::Map::new();
        for (k, v) in &c.extra {
            kwargs.insert(k.clone(), v.clone());
        }
        calls.push(json!({"name": "ingest._emit_closure_events", "args": [{"$pos": ctx.graph.key(c.pos)}], "kwargs": kwargs}));
    }
    let key = |id: PosId| ctx.graph.key(id).to_string();
    for e in &rec.events {
        ctx.facts.push(e.to_fact(&key));
    }
    for seeds in &rec.proof_refreshes {
        let keys: Vec<String> = seeds.iter().map(|&s| ctx.graph.key(s).to_string()).collect();
        calls.push(json!({"name": "proof.refresh_proof_numbers", "args": [keys]}));
    }
    calls
}

/// The rules' configuration from v1's constants and settings as the
/// caller had them (defaults where the caller sent none).
pub fn config_from(ctx: &Ctx<'_>) -> RulesConfig {
    let mut cfg = RulesConfig::default();
    let int = |name: &str| ctx.constant("ingest", name).and_then(Value::as_u64);
    if let Some(v) = int("CASCADE_GUARD_LIMIT") {
        cfg.cascade_guard_limit = v;
    }
    if let Some(v) = int("CASCADE_REWRITE_LIMIT") {
        cfg.cascade_rewrite_limit = v as u32;
    }
    if let Some(v) = int("MATE_SUPPORT_HOPS") {
        cfg.mate_support_hops = v as usize;
    }
    if let Some(v) = int("BACKED_MAX_PLIES") {
        cfg.backed_max_plies = v;
    }
    if let Some(v) = int("BACKED_MAX_REVISITS") {
        cfg.backed_max_revisits = v as u32;
    }
    if let Some(v) = int("BACKED_MAX_NODES") {
        cfg.backed_max_nodes = v;
    }
    if let Some(v) = ctx.setting("ATOMICDB_FRESH_CONTEXT").and_then(Value::as_bool) {
        cfg.fresh_context = v;
    }
    // Experiment switches (not v1 settings): `av2-golden --set AV2_NOISE_CUT=false`.
    if let Some(v) = ctx.setting("AV2_NOISE_CUT").and_then(Value::as_bool) {
        cfg.noise_cut = v;
    }
    if let Some(v) = ctx.setting("ATOMICDB_AUTO_INTERIOR_DEEP_RUNGS").and_then(Value::as_bool) {
        cfg.auto_interior_deep_rungs = v;
    }
    // v1 tests mock `_rows_that_wait` out with `return_value=set()`.
    if ctx.stubbed("ingest", "_rows_that_wait") {
        cfg.waiting = false;
    }
    cfg.echo_plies = echo_plies(ctx);
    cfg
}

/// `ingest.BACKED_ECHO_PLIES` as the caller had it (a test sets it to
/// `10 ** 9` to switch the cut off; stored plies are 16-bit, so anything
/// above saturates).
fn echo_plies(ctx: &Ctx<'_>) -> u16 {
    match ctx.constant("ingest", "BACKED_ECHO_PLIES").and_then(Value::as_u64) {
        Some(v) => v.min(u16::MAX as u64) as u16,
        None => av2_rules::config::BACKED_ECHO_PLIES,
    }
}

/// v1's loop rules with the budgets the caller had (D1: one second of
/// `BACKED_LOOP_MAX_SECONDS` / `BACKED_CYCLE_MAX_SECONDS` is 1,000,000
/// counted units, `repetition::LOOP_COSTS`).  A test that mocks
/// `_loop_at_best_exit` out (v1 before the rule: it returns `None`) gets a
/// zero loop budget, which skips the rule the same way.
pub fn loops_from(ctx: &Ctx<'_>) -> V1Loops {
    let mut costs = av2_rules::repetition::LOOP_COSTS;
    let units = |name: &str| ctx.constant("ingest", name).and_then(Value::as_f64).map(|s| (s.max(0.0) * 1_000_000.0) as u64);
    if let Some(v) = units("BACKED_LOOP_MAX_SECONDS") {
        costs.loop_budget = v;
    }
    if let Some(v) = units("BACKED_CYCLE_MAX_SECONDS") {
        costs.cycle_budget = v;
    }
    if ctx.stubbed("ingest", "_loop_at_best_exit") {
        costs.loop_budget = 0;
    }
    costs.echo_plies = echo_plies(ctx);
    V1Loops::with_costs(costs)
}

/// `ingest.backup_cascade(seed_keys, report=None) -> changed_total`.
pub fn backup_cascade(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let seeds = known_positions(ctx, args, 0, "seed_keys")?;
    let cfg = config_from(ctx);
    let mut rec = Recorder::default();
    let mut zeroing = BoardZeroing;
    let attribution = Attribution::default();
    let report = {
        let mut env = Env { cfg: &cfg, effects: &mut rec, zeroing: &mut zeroing, attribution: &attribution };
        cascade::backup_cascade(ctx.graph, &seeds, &mut env)?
    };
    let changed: Vec<String> = report.changed.iter().map(|&k| ctx.graph.key(k).to_string()).collect();
    let calls = effects_to_v1(ctx, rec);
    out_param(ctx, args, 1, "report", json!({"changed": changed}));
    push_calls(ctx, calls);
    Ok(json!(report.changed.len()))
}

/// Fill an out-parameter dict the caller passed, by position or keyword.
fn out_param(ctx: &mut Ctx<'_>, args: &Args, index: usize, name: &str, value: Value) {
    let slot = if args.args.get(index).is_some_and(|v| !v.is_null()) {
        index.to_string()
    } else if args.kwargs.get(name).is_some_and(|v| !v.is_null()) {
        name.to_string()
    } else {
        return;
    };
    let out = ctx.writes.entry("$out").or_insert_with(|| json!({}));
    out[slot] = value;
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

/// The quality arm as the ascent's purchases see it (BKD-11, v1
/// `_queue_quality_convergence` / `_queue_cycle_disambiguation`): the room
/// and the existing tasks come from v1 (`prepare.py`, the exported
/// `atomicdb_analysistask` rows), every purchase that counts becomes a
/// follow-up `apply_purchase` that writes the task as v1 does, and a full
/// arm leaves v1's receipt.
struct ShimTasks {
    keys: Vec<String>,
    rate: i64,
    made: i64,
    pending: i64,
    cap: i64,
    arm: String,
    /// (position key, generation) -> (budget, PENDING, arm is quality).
    tasks: std::collections::HashMap<(String, i64), (u64, bool, bool)>,
    calls: Vec<Value>,
    receipt: bool,
}

impl ShimTasks {
    fn new(ctx: &Ctx<'_>) -> ShimTasks {
        let q = ctx.extra.prepared.get("quality").cloned().unwrap_or(Value::Null);
        let int = |k: &str| q.get(k).and_then(Value::as_i64).unwrap_or(0);
        let arm = q.get("arm").and_then(Value::as_str).unwrap_or("quality").to_string();
        let mut tasks = std::collections::HashMap::new();
        if let Some(rows) = ctx.extra.tables.get("atomicdb_analysistask").and_then(Value::as_array) {
            for r in rows {
                let (Some(pos), Some(gen_)) = (r.get("position_id").and_then(Value::as_str), r.get("generation").and_then(Value::as_i64))
                else {
                    continue;
                };
                let budget = r.get("budget_nodes").and_then(Value::as_u64).unwrap_or(0);
                let pending = r.get("state").and_then(Value::as_str) == Some("PENDING");
                let quality = r.get("arm").and_then(Value::as_str) == Some(arm.as_str());
                tasks.insert((pos.to_string(), gen_), (budget, pending, quality));
            }
        }
        let keys = (0..av2_model::GraphRead::len(&*ctx.graph)).map(|i| ctx.graph.key(PosId(i)).to_string()).collect();
        ShimTasks {
            keys,
            rate: int("rate"),
            made: int("made"),
            pending: int("pending"),
            cap: int("cap"),
            arm,
            tasks,
            calls: Vec::new(),
            receipt: false,
        }
    }
}

impl TaskSink for ShimTasks {
    fn quality_room(&mut self) -> u64 {
        if self.rate <= 0 {
            return 0;
        }
        let hourly = self.rate - self.made;
        if hourly <= 0 {
            if !self.receipt {
                self.receipt = true;
                self.calls.push(json!({"name": "v2shim.prepare.arm_rate_receipt", "args": [self.arm, self.rate, self.made]}));
            }
            return 0;
        }
        hourly.min((self.cap - self.pending).max(0)).max(0) as u64
    }

    fn buy(&mut self, p: &Purchase) -> bool {
        let key = self.keys[p.child.index()].clone();
        let k = (key.clone(), p.generation as i64);
        let counts = match self.tasks.get_mut(&k) {
            None => {
                self.tasks.insert(k, (p.budget, true, true));
                self.made += 1;
                self.pending += 1;
                true
            }
            Some((budget, true, quality)) if *budget < p.budget => {
                *budget = p.budget;
                if !*quality {
                    *quality = true;
                    self.pending += 1;
                }
                true
            }
            Some(_) => false,
        };
        if counts {
            self.calls.push(json!({"name": "v2shim.prepare.apply_purchase", "args": [key, p.generation, p.budget]}));
        }
        counts
    }
}

/// `ingest.backup_backed_evals(seed_keys, max_plies=BACKED_MAX_PLIES,
/// open_only=False, generation=0, report=None) -> changed_total`.
pub fn backup_backed_evals(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let seeds = known_positions(ctx, args, 0, "seed_keys")?;
    let cfg = config_from(ctx);
    let max_plies = match args.get(1, "max_plies") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().ok_or_else(|| EntryError::BadArgs(format!("max_plies: {v}")))?),
    };
    let opts = AscentOpts {
        max_plies,
        open_only: args.bool_or(2, "open_only", false)?,
        generation: args.i64_or(3, "generation", 0)?.max(0) as u32,
    };
    let mut rec = Recorder::default();
    let mut tasks = ShimTasks::new(ctx);
    let mut loops = loops_from(ctx);
    let report = {
        let mut env = AscentEnv { cfg: &cfg, effects: &mut rec, tasks: &mut tasks, loops: &mut loops };
        ascent::backup_backed_evals(ctx.graph, &seeds, opts, &mut env)?
    };
    let keys = |v: &[PosId]| v.iter().map(|&k| ctx.graph.key(k).to_string()).collect::<Vec<_>>();
    let out = json!({
        "levels": report.levels,
        "processed": report.processed,
        "changed": report.changed,
        "guard": report.guard.map(|g| g.v1()),
        "left": report.left,
        "rested_keys": keys(&report.rested_keys),
        "written_keys": keys(&report.written_keys),
    });
    out_param(ctx, args, 4, "report", out);
    let mut calls = std::mem::take(&mut tasks.calls);
    calls.extend(effects_to_v1(ctx, rec));
    push_calls(ctx, calls);
    Ok(json!(report.changed))
}

/// The landings of a batch of `PropagationSeed` rows (`_merge`): one per
/// position in arrival order, seed lists merged without duplicates.
struct Landing {
    key: String,
    source: String,
    closed: Vec<String>,
    others: Vec<String>,
    parents: Vec<String>,
    audience: Vec<String>,
}

impl Landing {
    fn cascade_seeds(&self) -> Vec<String> {
        std::iter::once(self.key.clone()).chain(self.closed.iter().cloned()).chain(self.others.iter().cloned()).collect()
    }
    fn backed_seeds(&self) -> Vec<String> {
        std::iter::once(self.key.clone())
            .chain(self.parents.iter().cloned())
            .chain(self.others.iter().cloned())
            .chain(self.audience.iter().cloned())
            .collect()
    }
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// `propagation_queue.drain_batch(limit=BATCH_SIZE)`: the deferred climb of
/// a batch of seed rows (`ingest.propagate_landings`): per closure source,
/// one cascade from the merged cascade seeds and one ascent from the merged
/// backed seeds (one landing keeps its lists in order; several are merged
/// and sorted by key, as v1 does).  The seed rows are the `seed_rows`
/// keyword (golden cases) or the exported `atomicdb_propagationseed` rows.
///
/// Not ported here (they are the queue model's): the arms that run after
/// the climb (`_uncertainty_expand`, `_witness_refuted_revisit`, the value
/// cascade, idle repair, autosolve), the job summaries, the deletion of the
/// seed rows and what `_after_commit` does.
pub fn drain_batch(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let limit = match args.get(0, "limit") {
        Some(Value::Object(o)) => o.get("limit").and_then(Value::as_u64).unwrap_or(u64::MAX),
        Some(v) => v.as_u64().unwrap_or(u64::MAX),
        None => u64::MAX,
    } as usize;
    let rows: Vec<Value> = match args.kwargs.get("seed_rows").and_then(Value::as_array) {
        Some(r) => r.clone(),
        None => ctx.extra.tables.get("atomicdb_propagationseed").and_then(Value::as_array).cloned().unwrap_or_default(),
    };
    let mut landings: Vec<Landing> = Vec::new();
    for row in rows.iter().take(limit) {
        let Some(key) = row.get("position_id").and_then(Value::as_str) else { continue };
        let payload = match row.get("payload") {
            Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
            Some(v) => v.clone(),
            None => Value::Null,
        };
        let source = row.get("source").and_then(Value::as_str).unwrap_or("").to_string();
        let incoming = Landing {
            key: key.to_string(),
            source,
            closed: str_list(payload.get("closed")),
            others: str_list(payload.get("others")),
            parents: str_list(payload.get("parents")),
            audience: str_list(payload.get("audience")),
        };
        match landings.iter_mut().find(|l| l.key == incoming.key) {
            None => landings.push(incoming),
            Some(l) => {
                for (into, from) in [
                    (&mut l.closed, &incoming.closed),
                    (&mut l.others, &incoming.others),
                    (&mut l.parents, &incoming.parents),
                    (&mut l.audience, &incoming.audience),
                ] {
                    for k in from {
                        if !into.contains(k) {
                            into.push(k.clone());
                        }
                    }
                }
            }
        }
    }
    // `_merge` drops a landing whose position is gone.
    landings.retain(|l| ctx.graph.id(&l.key).is_some());
    let cfg = config_from(ctx);
    let mut groups: Vec<(String, Vec<&Landing>)> = Vec::new();
    for l in &landings {
        match groups.iter_mut().find(|(s, _)| *s == l.source) {
            Some((_, g)) => g.push(l),
            None => groups.push((l.source.clone(), vec![l])),
        }
    }
    let ids = |g: &crate::ShimGraph, keys: Vec<String>| -> Vec<PosId> { keys.iter().filter_map(|k| g.id(k)).collect() };
    let mut calls = Vec::new();
    let mut changed = 0u64;
    for (source, group) in groups {
        let (cascade_keys, backed_keys) = if group.len() == 1 {
            (group[0].cascade_seeds(), group[0].backed_seeds())
        } else {
            let set = |f: &dyn Fn(&Landing) -> Vec<String>| {
                group
                    .iter()
                    .flat_map(|l| f(l))
                    .filter(|k| !k.is_empty())
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
            };
            (set(&Landing::cascade_seeds), set(&Landing::backed_seeds))
        };
        let cascade_seeds = ids(ctx.graph, cascade_keys);
        let backed_seeds = ids(ctx.graph, backed_keys);
        let mut rec = Recorder::default();
        let mut zeroing = BoardZeroing;
        let mut tasks = ShimTasks::new(ctx);
        let mut loops = loops_from(ctx);
        let attribution = Attribution { source: ClosureSource::parse(&source), provenance: None };
        let report = {
            let mut env = ClimbEnv {
                cfg: &cfg,
                effects: &mut rec,
                zeroing: &mut zeroing,
                tasks: &mut tasks,
                loops: &mut loops,
                attribution: &attribution,
            };
            climb::climb(ctx.graph, &cascade_seeds, &backed_seeds, &mut env)?
        };
        changed += report.cascade.changed.len() as u64 + report.ascent.changed;
        calls.extend(std::mem::take(&mut tasks.calls));
        calls.extend(effects_to_v1(ctx, rec));
    }
    push_calls(ctx, calls);
    Ok(json!({"settled": rows.len().min(limit), "landings": landings.len(), "changed": changed}))
}

/// `proof.refresh_proof_numbers(seed_keys, campaigns=None,
/// max_plies=PROOF_MAX_PLIES) -> written` on `av2-proof`
/// (`Proofs::refresh`, the level loop of PN-4.2): the campaigns and their
/// `ProofNode` rows come from the exported tables, rows are ordered like
/// v1's database (`KeyOrdered`, the key), the solve gate follows
/// `ATOMICDB_SOLVE_GATE` (off by default), and every row created or changed
/// is written back by `(campaign, position)` (`prepare.write_proof_nodes`).
pub fn refresh_proof_numbers(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    use av2_proof::graph::{KeyOrdered, fingerprint_order};
    use av2_proof::{Campaign, Goal, ProofTable, Proofs, RefreshConfig};
    let seeds = known_positions(ctx, args, 0, "seed_keys")?;
    let empty = Vec::new();
    let rows = |t: &str| ctx.extra.tables.get(t).and_then(Value::as_array).unwrap_or(&empty).clone();
    // `campaigns=` (a list of ProofCampaign) refreshes exactly those; without
    // it, the active ones (v1 `active_campaigns`).
    let only: Option<Vec<u64>> = match args.get(1, "campaigns") {
        None | Some(Value::Null) => None,
        Some(v) => Some(crate::registry::items(v)?.iter().filter_map(|c| c.get("pk").and_then(Value::as_u64)).collect()),
    };
    let mut campaigns = Vec::new();
    for r in rows("atomicdb_proofcampaign") {
        let id = r.get("id").and_then(Value::as_u64).unwrap_or(0);
        let Some(root) = r.get("root_id").and_then(Value::as_str).and_then(|k| ctx.graph.id(k)) else { continue };
        let active = match &only {
            Some(ids) => ids.contains(&id),
            None => r.get("active").and_then(Value::as_bool).unwrap_or(false),
        };
        campaigns.push(Campaign {
            id: id as u32,
            name: r.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
            root,
            goal: if r.get("goal").and_then(Value::as_str) == Some("BLACK_WIN") { Goal::BlackWin } else { Goal::WhiteWin },
            active,
            algorithm_version: r.get("algorithm_version").and_then(Value::as_i64).unwrap_or(1) as i32,
            policy: r.get("repertoire_policy").cloned().unwrap_or(Value::Null),
        });
    }
    campaigns.sort_by_key(|c| c.id);
    let mut cfg = RefreshConfig::default();
    let pint = |n: &str| ctx.constant("proof", n).and_then(Value::as_u64);
    if let Some(v) = pint("PROOF_MAX_PLIES") {
        cfg.max_plies = v as u32;
    }
    if let Some(v) = pint("PROOF_MAX_REVISITS") {
        cfg.max_revisits = v as u8;
    }
    if let Some(v) = pint("PROOF_MAX_NODES") {
        cfg.max_nodes = v;
    }
    if let Some(v) = pint("PROOF_CYCLE_MAX_PLIES") {
        cfg.cycle_max_plies = v as u32;
    }
    if let Some(v) = args.get(2, "max_plies").and_then(Value::as_u64) {
        cfg.max_plies = v as u32;
    }
    cfg.gate.enabled = ctx.setting("ATOMICDB_SOLVE_GATE").and_then(Value::as_bool).unwrap_or(false);
    let mut proofs = Proofs::new(campaigns.clone(), cfg);
    let mut before: std::collections::HashMap<(u32, PosId), av2_proof::Row> = std::collections::HashMap::new();
    for c in &campaigns {
        let mut t = ProofTable::new();
        for r in rows("atomicdb_proofnode") {
            if r.get("campaign_id").and_then(Value::as_u64) != Some(c.id as u64) {
                continue;
            }
            let Some(id) = r.get("position_id").and_then(Value::as_str).and_then(|k| ctx.graph.id(k)) else { continue };
            let row = av2_proof::Row {
                pn: r.get("pn").and_then(Value::as_u64).unwrap_or(1),
                dn: r.get("dn").and_then(Value::as_u64).unwrap_or(1),
                expanded: r.get("expanded_in_proof").and_then(Value::as_bool).unwrap_or(false),
                selected: r
                    .get("selected_child")
                    .and_then(Value::as_str)
                    .and_then(|m| av2_model::Move::parse(m).ok())
                    .unwrap_or(av2_model::Move::NONE),
                born: 0,
            };
            t.put(id, row);
            before.insert((c.id, id), row);
        }
        proofs.set_table(c.id, t);
    }
    let keys: Vec<u128> = (0..av2_model::GraphRead::len(&*ctx.graph))
        .map(|i| fingerprint_order(&crate::graph::fingerprint_of(ctx.graph.key(PosId(i)))))
        .collect();
    let report = {
        let g = KeyOrdered { graph: &*ctx.graph, keys: &keys };
        proofs.refresh(&g, &seeds, 1, 0.0)
    };
    let mut out = Vec::new();
    for c in &campaigns {
        let Some(t) = proofs.table(c.id) else { continue };
        let mut ids: Vec<PosId> = t.ids().collect();
        ids.sort();
        for id in ids {
            let Some(row) = t.get(id) else { continue };
            if before.get(&(c.id, id)).is_some_and(|b| b.same_values(&row)) {
                continue;
            }
            out.push(json!({
                "campaign_id": c.id, "position_id": ctx.graph.key(id), "pn": row.pn, "dn": row.dn,
                "expanded_in_proof": row.expanded,
                "selected_child": if row.selected.is_none() { Value::Null } else { Value::String(row.selected.to_uci()) },
            }));
        }
    }
    if !out.is_empty() {
        ctx.writes.insert("atomicdb_proofnode".into(), Value::Array(out));
    }
    for e in &report.events {
        let (kind, payload) = match e {
            av2_proof::ProofEvent::Guard { campaign, reason, processed, plies, seed_count } => (
                "PROOF_GUARD",
                json!({"campaign": campaign, "reason": reason.v1(), "processed": processed, "plies": plies, "seed_count": seed_count}),
            ),
            av2_proof::ProofEvent::SolveGateDisagree { position, eval_cp, annoyance, factor } => (
                "SOLVE_GATE_DISAGREE",
                json!({"key": ctx.graph.key(*position), "eval_cp": eval_cp, "annoyance": annoyance, "factor": factor}),
            ),
        };
        ctx.facts.push(av2_facts::Fact::Opaque(av2_facts::Opaque { kind: kind.into(), data: av2_facts::RawJson(payload.to_string()) }));
    }
    Ok(json!(report.written))
}

/// A v1 `AnalysisTask` row as the preparer sends it (times in epoch ms).
fn task_of(ctx: &Ctx<'_>, r: &Value) -> Option<av2_queue::Task> {
    use av2_queue::{Source, TState};
    let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let ms = |k: &str| r.get(k).and_then(Value::as_i64);
    let pos = ctx.graph.id(r.get("position_id")?.as_str()?)?;
    let mut t = av2_queue::Task::new(
        r.get("id")?.as_u64()?,
        pos.0,
        r.get("generation").and_then(Value::as_i64).unwrap_or(0) as i32,
        r.get("budget_nodes").and_then(Value::as_u64).unwrap_or(0),
        ms("created").unwrap_or(0),
    );
    t.state = TState::from_v1(&s("state")).unwrap_or(TState::Pending);
    t.source = Source::from_v1(&s("source")).unwrap_or(Source::Auto);
    t.arm = s("arm");
    t.multipv = r.get("multipv").and_then(Value::as_u64).unwrap_or(5) as u32;
    t.route = s("route");
    t.then_verify = r.get("then_verify").and_then(Value::as_bool).unwrap_or(false);
    t.requested_by = s("requested_by");
    t.also = r
        .get("also_requested_by")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    t.lane_account = s("lane_account");
    t.queue_seq = r.get("queue_seq").and_then(Value::as_i64).unwrap_or(0);
    t.background = r.get("background").and_then(Value::as_bool).unwrap_or(false);
    t.machine = s("machine");
    t.leased_at = ms("leased_at");
    t.heartbeat_at = ms("lease_heartbeat_at");
    t.token = s("lease_token");
    t.session = s("lease_session");
    t.attempts = r.get("attempts").and_then(Value::as_u64).unwrap_or(0) as u32;
    t.nodes_searched = r.get("nodes_searched").and_then(Value::as_u64).unwrap_or(0);
    t.elapsed = r.get("elapsed_seconds").and_then(Value::as_f64).unwrap_or(0.0);
    t.delivered_by = s("delivered_by");
    t.engine_sha = s("engine_sha");
    t.net_sha = s("net_sha");
    t.completed = ms("completed");
    t.requested_at = ms("requested_at");
    Some(t)
}

fn task_json(ctx: &Ctx<'_>, t: &av2_queue::Task) -> Value {
    json!({
        "id": t.id, "position_id": ctx.graph.key(PosId(t.pos)), "generation": t.generation, "state": t.state.v1(),
        "source": t.source.v1(), "arm": t.arm, "budget_nodes": t.budget, "multipv": t.multipv, "route": t.route,
        "then_verify": t.then_verify, "requested_by": t.requested_by, "also_requested_by": t.also, "backers": t.backers(),
        "lane_account": t.lane_account, "queue_seq": t.queue_seq, "background": t.background, "machine": t.machine,
        "leased_at": t.leased_at, "lease_heartbeat_at": t.heartbeat_at, "lease_token": t.token, "lease_session": t.session,
        "attempts": t.attempts, "nodes_searched": t.nodes_searched, "elapsed_seconds": t.elapsed, "delivered_by": t.delivered_by,
        "engine_sha": t.engine_sha, "net_sha": t.net_sha, "completed": t.completed, "created": t.created, "requested_at": t.requested_at,
    })
}

/// The queue state of a call: v1's tasks (from the preparer) in a fresh
/// `QueueState`, its configuration from v1's settings.
fn queue_of(ctx: &Ctx<'_>) -> av2_queue::QueueState {
    let mut cfg = av2_queue::QueueConfig::default();
    let flag = |n: &str, d: bool| ctx.setting(n).and_then(Value::as_bool).unwrap_or(d);
    cfg.breadth_swap = flag("ATOMICDB_BREADTH_SWAP", cfg.breadth_swap);
    cfg.interior_deep_rungs = flag("ATOMICDB_AUTO_INTERIOR_DEEP_RUNGS", cfg.interior_deep_rungs);
    cfg.adversarial = flag("ATOMICDB_ADVERSARIAL", cfg.adversarial);
    cfg.campaign_descent = flag("ATOMICDB_CAMPAIGN_DESCENT", cfg.campaign_descent);
    cfg.or_clamp = flag("ATOMICDB_OR_CLAMP", cfg.or_clamp);
    if let Some(v) = ctx.setting("ATOMICDB_SELECTOR").and_then(Value::as_str) {
        cfg.selector = if v.eq_ignore_ascii_case("pn") { av2_queue::SelectorMode::Pn } else { av2_queue::SelectorMode::Regret };
    }
    let mut st = av2_queue::QueueState::new(cfg);
    let empty = Vec::new();
    for r in ctx.extra.prepared.get("tasks").and_then(Value::as_array).unwrap_or(&empty) {
        if let Some(t) = task_of(ctx, r) {
            st.import_task(t);
        }
    }
    st
}

/// Hand the deltas and events of a queue input back to v1: task rows to
/// write (`prepare.write_tasks`), events as `DBEvent`s.
fn queue_back(ctx: &mut Ctx<'_>, applied: &av2_queue::Applied) {
    let mut tasks = Vec::new();
    let mut dropped = Vec::new();
    for d in &applied.deltas {
        match d {
            av2_queue::Delta::Task { task } => tasks.push(task_json(ctx, task)),
            av2_queue::Delta::DropTask { id } => dropped.push(json!(id)),
            _ => {}
        }
    }
    if !tasks.is_empty() || !dropped.is_empty() {
        ctx.writes.insert("$tasks".into(), json!({"tasks": tasks, "dropped": dropped}));
    }
    for e in &applied.events {
        ctx.facts
            .push(av2_facts::Fact::Opaque(av2_facts::Opaque { kind: e.kind.clone(), data: av2_facts::RawJson(e.payload.to_string()) }));
    }
}

/// `ingest.request_analysis(pos, requested_by='', route='', budget_floor=None,
/// only_if_missing=False, one_search=False, only_unexplored=False,
/// background=False) -> status` on `av2-queue` (`Input::Request`).
pub fn request_analysis(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let pos = args.pos(ctx.graph, 0, "pos")?;
    let subtree = ctx.constant("ingest", "SUBTREE_REQUEST_NODES").and_then(Value::as_u64);
    if args.bool_or(4, "only_if_missing", false)? && subtree.is_some() && args.get(3, "budget_floor").and_then(Value::as_u64) == subtree {
        // v1: "asking for both at once is a caller's bug".
        return Err(EntryError::Raise("ValueError", "only_if_missing asks about this node, a subtree budget about the ones below".into()));
    }
    let now = ctx.extra.prepared.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
    let req = av2_queue::RequestReq {
        now,
        account: args.str_or(1, "requested_by", "")?.to_string(),
        pos: pos.0,
        route: args.str_or(2, "route", "")?.to_string(),
        budget_floor: args.get(3, "budget_floor").and_then(Value::as_u64),
        only_if_missing: args.bool_or(4, "only_if_missing", false)?,
        one_search: args.bool_or(5, "one_search", false)?,
        only_unexplored: args.bool_or(6, "only_unexplored", false)?,
        background: args.bool_or(7, "background", false)?,
        ..Default::default()
    };
    let mut st = queue_of(ctx);
    let priority: std::collections::HashMap<u64, f64> = ctx
        .extra
        .prepared
        .get("priority")
        .and_then(Value::as_object)
        .map(|m| m.iter().filter_map(|(k, v)| Some((ctx.graph.id(k)?.0, v.as_f64()?))).collect())
        .unwrap_or_default();
    let applied = {
        let mut env = av2_queue::GraphEnv::new(&*ctx.graph);
        env.priority = Some(&priority);
        st.apply(&av2_queue::Input::Request(req), &env, &mut av2_queue::NoRefill)
    };
    queue_back(ctx, &applied);
    match &applied.output {
        // v1 returns a `RequestOutcome` (a str with a `detail` mapping).
        // The queue's detail also carries the keys the view adds (`task`,
        // `priority`...) as nulls; `request_analysis` only attaches the ones
        // that say something.
        av2_queue::Output::Request(out) => {
            const VIEW_KEYS: &[&str] = &["backed", "budget_nodes", "priority", "task", "task_state", "ahead", "retry_after"];
            let detail: serde_json::Map<String, Value> = out
                .detail
                .iter()
                .filter(|(k, v)| !v.is_null() && !VIEW_KEYS.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            Ok(json!({"$outcome": out.status, "detail": detail}))
        }
        other => Err(EntryError::BadArgs(format!("unexpected queue output {other:?}"))),
    }
}
