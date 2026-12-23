//! Adapters from v1 call signatures to the ported rules (`av2-rules`).
//!
//! Each adapter decodes a v1 call (`Args`), runs the Rust rule on the
//! shim graph, and turns what v1 does besides writing positions into the
//! shim's write-back channels: `DBEvent`s as facts, out-parameters as
//! `$out`, side effects owned by other ports as `$calls`.

use crate::registry::{Args, Ctx, EntryError};
use av2_model::{GraphRead, PosId};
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
    if let Some(v) = ctx.setting("ATOMICDB_AUTO_INTERIOR_DEEP_RUNGS").and_then(Value::as_bool) {
        cfg.auto_interior_deep_rungs = v;
    }
    // v1 tests mock `_rows_that_wait` out with `return_value=set()`.
    if ctx.stubbed("ingest", "_rows_that_wait") {
        cfg.waiting = false;
        // Those tests take the wheel's protections away to show it turning
        // (`test_the_wheel_of_the_report_in_miniature`); the hold of value
        // cycles (v2, 1-Dec-2026) is one more of them.
        cfg.hold_oscillations = false;
    }
    cfg.echo_plies = echo_plies(ctx);
    // A test that lifts the echo cut above its value switches the echo rule
    // off (`test_without_the_rule_the_echo_holds_and_never_rests`); the early
    // loop echo is part of that rule (`ascent::loop_echo_child`).
    if cfg.echo_plies > av2_rules::config::BACKED_ECHO_PLIES {
        cfg.early_loop_echo = false;
    }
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
    rules_constants_hold(ctx)?;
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
    rules_constants_hold(ctx)?;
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
    rules_constants_hold(ctx)?;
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
                h: 0,
            };
            let row = av2_proof::Row { h: av2_proof::entropy::code_from_pn(row.pn), ..row };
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
pub(crate) fn queue_of(ctx: &Ctx<'_>) -> av2_queue::QueueState {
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
    cfg.limits = limits_from(ctx);
    // `ingest.arm_rate(arm)` as the caller's settings give it (0 = off).
    if let Some(rates) = ctx.extra.prepared.get("arm_rates").and_then(Value::as_object) {
        for (arm, rate) in rates {
            if let Some(r) = rate.as_u64() {
                cfg.arm_rates.insert(arm.clone(), r as u32);
            }
        }
    }
    let mut st = av2_queue::QueueState::new(cfg);
    let empty = Vec::new();
    // v1's hourly rooms count the rows an arm created in the last hour.
    let hour_ago = now_ms(ctx) - 3_600_000;
    for r in ctx.extra.prepared.get("tasks").and_then(Value::as_array).unwrap_or(&empty) {
        if let Some(t) = task_of(ctx, r) {
            // A solve arm's hour counts its `SolveTask` rows (`queue_with_solves`).
            if !t.arm.is_empty() && t.created >= hour_ago && !SOLVE_ARMS.contains(&t.arm.as_str()) {
                st.import_arm_created(&t.arm, t.created);
            }
            st.import_task(t);
        }
    }
    st
}

/// Hand the deltas and events of a queue input back to v1: task rows to
/// write (`prepare.write_tasks`), events as `DBEvent`s.
pub(crate) fn queue_back(ctx: &mut Ctx<'_>, applied: &av2_queue::Applied) {
    let deltas: Vec<&av2_queue::Delta> = applied.deltas.iter().collect();
    let events: Vec<&av2_queue::Event> = applied.events.iter().collect();
    queue_back_parts(ctx, &deltas, &events);
}

/// `queue_back` on a chosen part of an input's deltas and events.
fn queue_back_parts(ctx: &mut Ctx<'_>, deltas: &[&av2_queue::Delta], events: &[&av2_queue::Event]) {
    let mut tasks = Vec::new();
    let mut dropped = Vec::new();
    let mut tombstones = Vec::new();
    let mut solves = Vec::new();
    for d in deltas {
        match d {
            av2_queue::Delta::Task { task } => tasks.push(task_json(ctx, task)),
            av2_queue::Delta::DropTask { id } => dropped.push(json!(id)),
            av2_queue::Delta::Dead { pos, dead: true, .. } => tombstones.push(json!(ctx.graph.key(PosId(*pos)))),
            av2_queue::Delta::Solve { task } => solves.push(solve_json(ctx, task)),
            _ => {}
        }
    }
    if !tasks.is_empty() || !dropped.is_empty() || !tombstones.is_empty() || !solves.is_empty() {
        ctx.writes.insert("$tasks".into(), json!({"tasks": tasks, "dropped": dropped, "tombstones": tombstones, "solves": solves}));
    }
    for e in events {
        // The queue names positions by id in these payload fields (v1: the key).
        let mut payload = e.payload.clone();
        // `AUTOSOLVE95_ENQUEUED`: `child` is a count (v1: own / child targets) and
        // `keys` the list of targets.
        let autosolve = e.kind.starts_with("AUTOSOLVE");
        if let Some(m) = payload.as_object_mut() {
            if autosolve && let Some(Value::Array(ids)) = m.get_mut("keys") {
                for v in ids.iter_mut() {
                    if let Some(id) = v.as_u64().filter(|&id| id < av2_model::GraphRead::len(&*ctx.graph)) {
                        *v = json!(ctx.graph.key(PosId(id)));
                    }
                }
            }
            for field in ["key", "descent_key", "parent", "child", "position"] {
                if autosolve && field == "child" {
                    continue;
                }
                if let Some(id) = m.get(field).and_then(Value::as_u64)
                    && id < av2_model::GraphRead::len(&*ctx.graph)
                {
                    m.insert(field.into(), json!(ctx.graph.key(PosId(id))));
                }
            }
        }
        ctx.facts.push(av2_facts::Fact::Opaque(av2_facts::Opaque { kind: e.kind.clone(), data: av2_facts::RawJson(payload.to_string()) }));
    }
}

/// `ingest.request_analysis(pos, requested_by='', route='', budget_floor=None,
/// only_if_missing=False, one_search=False, only_unexplored=False,
/// background=False) -> status` on `av2-queue` (`Input::Request`).
pub fn request_analysis(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let pos = args.pos(ctx.graph, 0, "pos")?;
    let req = av2_queue::RequestReq {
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
    run_request(ctx, req)
}

/// One `Input::Request` on the call's queue; v1's `RequestOutcome` back.
fn run_request(ctx: &mut Ctx<'_>, mut req: av2_queue::RequestReq) -> Result<Value, EntryError> {
    queue_constants_hold(ctx)?;
    req.now = now_ms(ctx);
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
        av2_queue::Output::Expand { positions } => Ok(expand_answer(ctx, positions)),
        // v1 raises before writing anything (the subtree budget with a flag
        // that asks about the position itself).
        av2_queue::Output::Request(out) if out.status == "refused" => Err(EntryError::Raise(
            "ValueError",
            "the subtree request buys searches below the position; only_if_missing and one_search ask about the position itself".into(),
        )),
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

/// The stored v1 priorities the preparer sent, by position id.
pub(crate) fn stored_priorities(ctx: &Ctx<'_>) -> std::collections::HashMap<u64, f64> {
    ctx.extra
        .prepared
        .get("priority")
        .and_then(Value::as_object)
        .map(|m| m.iter().filter_map(|(k, v)| Some((ctx.graph.id(k)?.0, v.as_f64()?))).collect())
        .unwrap_or_default()
}

/// The queue with v1's tombstones (`priority == DEAD`) imported.
pub(crate) fn queue_with_dead(ctx: &Ctx<'_>, priority: &std::collections::HashMap<u64, f64>) -> av2_queue::QueueState {
    let mut st = queue_of(ctx);
    let dead = av2_queue::consts::DEAD;
    for (&p, &v) in priority {
        if v <= dead {
            st.import_dead(p);
        }
    }
    st
}

pub(crate) fn now_ms(ctx: &Ctx<'_>) -> i64 {
    ctx.extra.prepared.get("now_ms").and_then(Value::as_i64).unwrap_or(0)
}

/// `ingest.next_tasks(n) -> [AnalysisTask]`, the regret path (PRI-4.2) on
/// `av2-queue`: the open positions by the **stored** priority (v1 consumes
/// `priority` as it is; ties by id, D3), tombstones for the unreachable
/// ones, a task minted per position on a free slot, the PENDING tasks
/// returned in window order.  The pn selector and the inline refresh are
/// not ported: those calls fall back to v1.
pub fn next_tasks(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    queue_constants_hold(ctx)?;
    use av2_queue::Refill;
    let n = args.i64_or(0, "n", 1)?.max(0) as usize;
    if ctx.setting("ATOMICDB_SELECTOR").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case("pn")) {
        return Err(EntryError::NotPorted("ingest.next_tasks (pn selector)".into()));
    }
    if ctx.setting("ATOMICDB_INLINE_SELECTOR").and_then(Value::as_bool) == Some(true) {
        return Err(EntryError::NotPorted("ingest.next_tasks (inline refresh_priorities)".into()));
    }
    let priority = stored_priorities(ctx);
    let mut st = queue_with_dead(ctx, &priority);
    let dead = av2_queue::consts::DEAD;
    let mut ranked: Vec<(f64, u64)> = priority.iter().map(|(&id, &p)| (p, id)).collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let _ = dead;
    let mut selector = av2_queue::RegretSelector { ranked };
    let now = now_ms(ctx);
    let applied = {
        let mut env = av2_queue::GraphEnv::new(&*ctx.graph);
        env.priority = Some(&priority);
        let plan = selector.next_tasks(&st, &env, n, now);
        st.apply(&av2_queue::Input::Mint { now, plan }, &env, &mut av2_queue::NoRefill)
    };
    queue_back(ctx, &applied);
    match &applied.output {
        av2_queue::Output::Minted { pending, .. } => Ok(Value::Array(pending.iter().map(|id| json!({"$task": id})).collect())),
        other => Err(EntryError::BadArgs(format!("unexpected queue output {other:?}"))),
    }
}

/// `ingest.enqueue_coverage_completion(cap=COVERAGE_QUEUE_CAP,
/// missing_max=COVERAGE_MISSING_MAX, scan=COVERAGE_SCAN_ROWS) -> made` on
/// `av2-queue` (Q-8.9): the scan half here, in v1's order (`-updated`, sent
/// by the preparer; v2 orders by record version), the enqueue half is
/// `Input::Arm`.
pub fn enqueue_coverage_completion(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    queue_constants_hold(ctx)?;
    let cap = args.i64_or(0, "cap", av2_queue::consts::COVERAGE_QUEUE_CAP as i64)?.max(0) as usize;
    let missing_max = args.i64_or(1, "missing_max", av2_queue::consts::COVERAGE_MISSING_MAX as i64)?.max(0) as usize;
    let scan = args.i64_or(2, "scan", av2_queue::consts::COVERAGE_SCAN_ROWS as i64)?.max(0) as usize;
    let order: Vec<PosId> = ctx
        .extra
        .prepared
        .get("updated_order")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|k| k.as_str().and_then(|k| ctx.graph.id(k))).collect())
        .unwrap_or_default();
    let g = &*ctx.graph;
    let cands: Vec<PosId> = order
        .into_iter()
        .filter(|&id| {
            let c = g.core(id);
            c.status() == av2_model::Status::Unknown && c.expanded()
        })
        .take(scan)
        .collect();
    let mut gaps = Vec::new();
    let mut edges = Vec::new();
    for &id in &cands {
        edges.clear();
        av2_model::GraphRead::children(g, id, &mut edges);
        let rows: Vec<(u64, av2_model::Status, Option<i32>)> = edges
            .iter()
            .map(|e| {
                let cc = g.edge_core(id, e);
                (e.child.0, cc.status(), cc.backed().or(cc.eval()).map(i32::from))
            })
            .collect();
        let white = !g.core(id).black_to_move();
        if let Some(missing) = av2_queue::arms::coverage_gap(white, &rows, missing_max) {
            gaps.push(av2_queue::arms::CoverageGap { pos: id.0, missing });
        }
    }
    let mut st = queue_of(ctx);
    let mut cfg = st.config().clone();
    cfg.coverage_cap = cap;
    let now = now_ms(ctx);
    let applied = {
        let env = av2_queue::GraphEnv::new(&*ctx.graph);
        st.apply(&av2_queue::Input::SetConfig { now, config: Box::new(cfg) }, &env, &mut av2_queue::NoRefill);
        st.apply(
            &av2_queue::Input::Arm { now, step: av2_queue::arms::ArmStep::Coverage { gaps, scanned: cands.len() } },
            &env,
            &mut av2_queue::NoRefill,
        )
    };
    queue_back(ctx, &applied);
    match &applied.output {
        av2_queue::Output::Made { count } => Ok(json!(count)),
        other => Err(EntryError::BadArgs(format!("unexpected queue output {other:?}"))),
    }
}

/// A v1 `SolveTask` row as the preparer sends it (times in epoch ms).
pub(crate) fn solve_of(ctx: &Ctx<'_>, r: &Value) -> Option<av2_queue::SolveTask> {
    let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let pos = ctx.graph.id(r.get("position_id")?.as_str()?)?;
    let mut t = av2_queue::SolveTask::new(
        r.get("id")?.as_u64()?,
        pos.0,
        &s("goal"),
        &s("budget_stage"),
        r.get("budget_nodes").and_then(Value::as_u64).unwrap_or(0),
        &s("arm"),
        r.get("created").and_then(Value::as_i64).unwrap_or(0),
    );
    t.campaign = r.get("campaign_id").and_then(Value::as_u64).map(|c| c as u32);
    t.state = match s("state").as_str() {
        "LEASED" => av2_queue::SolveState::Leased,
        "COMPLETED" => av2_queue::SolveState::Completed,
        "FAILED" => av2_queue::SolveState::Failed,
        _ => av2_queue::SolveState::Pending,
    };
    t.machine = s("machine");
    t.leased_at = r.get("leased_at").and_then(Value::as_i64);
    t.heartbeat_at = r.get("lease_heartbeat_at").and_then(Value::as_i64);
    t.token = s("lease_token");
    t.session = s("lease_session");
    t.attempts = r.get("attempts").and_then(Value::as_u64).unwrap_or(0) as u32;
    t.outcome = s("outcome");
    t.verified = r.get("verified").and_then(Value::as_bool).unwrap_or(false);
    t.reject_reason = s("reject_reason");
    t.searched_nodes = r.get("searched_nodes").and_then(Value::as_u64).unwrap_or(0);
    t.elapsed = r.get("elapsed_seconds").and_then(Value::as_f64).unwrap_or(0.0);
    t.solver_build = s("solver_build");
    t.completed = r.get("completed").and_then(Value::as_i64);
    Some(t)
}

pub(crate) fn solve_json(ctx: &Ctx<'_>, t: &av2_queue::SolveTask) -> Value {
    let state = match t.state {
        av2_queue::SolveState::Pending => "PENDING",
        av2_queue::SolveState::Leased => "LEASED",
        av2_queue::SolveState::Completed => "COMPLETED",
        av2_queue::SolveState::Failed => "FAILED",
    };
    json!({
        "id": t.id, "position_id": ctx.graph.key(PosId(t.pos)), "campaign_id": t.campaign, "goal": t.goal,
        "budget_stage": t.stage, "budget_nodes": t.budget, "state": state, "machine": t.machine, "leased_at": t.leased_at,
        "lease_heartbeat_at": t.heartbeat_at, "lease_token": t.token, "lease_session": t.session, "attempts": t.attempts,
        "outcome": t.outcome, "verified": t.verified, "reject_reason": t.reject_reason, "searched_nodes": t.searched_nodes,
        "elapsed_seconds": t.elapsed, "solver_build": t.solver_build, "arm": t.arm, "created": t.created, "completed": t.completed,
    })
}

/// `ingest.enqueue_engine_debt(cap=DEBT_QUEUE_CAP, limit=None) -> made` on
/// `av2-queue` (Q-8.6/Q-8.7): candidates scanned here in v1's key order,
/// the enqueue half is `Input::Arm`; solve tasks written back by
/// `prepare.write_solves`.
pub fn enqueue_engine_debt(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    queue_constants_hold(ctx)?;
    let cap = args.i64_or(0, "cap", av2_queue::consts::DEBT_QUEUE_CAP as i64)?.max(0) as usize;
    let limit = match args.get(1, "limit") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().ok_or_else(|| EntryError::BadArgs(format!("limit: {v}")))? as usize),
    };
    let mut cands = av2_queue::arms::scan_engine_debt(&*ctx.graph);
    cands.sort_by(|a, b| ctx.graph.key(PosId(a.0)).cmp(ctx.graph.key(PosId(b.0))));
    let mut st = queue_of(ctx);
    let empty = Vec::new();
    for r in ctx.extra.prepared.get("solves").and_then(Value::as_array).unwrap_or(&empty) {
        if let Some(t) = solve_of(ctx, r) {
            st.import_solve(t);
        }
    }
    let mut cfg = st.config().clone();
    cfg.debt_cap = cap;
    let now = now_ms(ctx);
    let applied = {
        let env = av2_queue::GraphEnv::new(&*ctx.graph);
        st.apply(&av2_queue::Input::SetConfig { now, config: Box::new(cfg) }, &env, &mut av2_queue::NoRefill);
        st.apply(
            &av2_queue::Input::Arm { now, step: av2_queue::arms::ArmStep::Debt { candidates: cands, limit } },
            &env,
            &mut av2_queue::NoRefill,
        )
    };
    queue_back(ctx, &applied);
    match &applied.output {
        av2_queue::Output::Made { count } => Ok(json!(count)),
        other => Err(EntryError::BadArgs(format!("unexpected queue output {other:?}"))),
    }
}

/// The v1 constants the queue port hard-codes, with v1's name and v2's
/// value.  A test that patches one (`patch.object(ingest,
/// 'SERVER_PICKED_MIN_NODES', 0)`) asks for behaviour v2 cannot be told
/// about: the call falls back to v1 (`EntryError::NotPorted`).
pub(crate) fn queue_constants_hold(ctx: &Ctx<'_>) -> Result<(), EntryError> {
    use av2_queue::consts as q;
    let pinned: &[(&str, i64)] = &[
        ("SERVER_PICKED_MIN_NODES", q::SERVER_PICKED_MIN_NODES as i64),
        ("AUTO_INTERIOR_MAX_NODES", q::AUTO_INTERIOR_MAX_NODES as i64),
        ("DEPTH_BUDGET_THRESHOLD", q::DEPTH_BUDGET_THRESHOLD as i64),
        ("DEPTH_MULTIPV", q::DEPTH_MULTIPV as i64),
        ("MATE_CLAMP_PLIES", q::MATE_CLAMP_PLIES as i64),
        ("MATE_CLAMP_FLOOR", q::MATE_CLAMP_MIN_NODES as i64),
        ("MATE_CLAMP_PER_PLY", q::MATE_CLAMP_NODES_PER_PLY as i64),
        ("MATE_CLAMP_CAP", q::MATE_CLAMP_MAX_NODES as i64),
        ("MATE_CLAMP_MULTIPV", q::MATE_CLAMP_MULTIPV as i64),
        ("VALUE_CASCADE_NODES", q::VALUE_CASCADE_NODES as i64),
        ("VALUE_CASCADE_CAP", q::VALUE_CASCADE_CAP as i64),
        ("DEBT_STAGE_NODES", q::DEBT_STAGE_NODES as i64),
        ("COVERAGE_SEED_NODES", q::COVERAGE_SEED_NODES as i64),
        ("COVERAGE_DECISIVE_CP", q::COVERAGE_DECISIVE_CP as i64),
        ("SUBTREE_REQUEST_NODES", q::SUBTREE_REQUEST_NODES as i64),
        ("REQUEST_QUEUE_MAX", q::REQUEST_QUEUE_MAX as i64),
        ("QUALITY_QUEUE_CAP", q::QUALITY_QUEUE_CAP as i64),
    ];
    for (name, v2) in pinned {
        if let Some(v1) = ctx.constant("ingest", name).and_then(Value::as_i64)
            && v1 != *v2
        {
            return Err(EntryError::NotPorted(format!("ingest.{name} = {v1} (v2 has {v2})")));
        }
    }
    Ok(())
}

/// `ingest.refresh_priorities(force=False, top_k=None, delta=None)`, the v1
/// engine (`refresh_priorities_v1`, PRI-2.1 + PRI-3.3) on `av2-proof`: the
/// global regret walk from the start position, then the formula on every
/// open position that is not a tombstone (stored `priority <= DEAD/2`).
/// With `top_k` nothing is written and `{key: priority}` of the K best comes
/// back (v1's `_TopK`, ties on the key like its heap); otherwise the changed
/// priorities go back in `$priorities` and the pass is booked by the
/// write-back (`_priority_refresh_cache`, `_record_pass`) as v1 books it.
/// The bounded engine (`ATOMICDB_SELECTOR_V2`) is not ported: v1 runs.
pub fn refresh_priorities(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    use av2_proof::priority as p;
    if ctx.setting("ATOMICDB_SELECTOR_V2").and_then(Value::as_bool) == Some(true) {
        return Err(EntryError::NotPorted("ingest.refresh_priorities (bounded selector, ATOMICDB_SELECTOR_V2)".into()));
    }
    priority_constants_hold(ctx)?;
    let force = args.get(0, "force").and_then(Value::as_bool).unwrap_or(false);
    let top_k = match args.get(1, "top_k") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_i64().ok_or_else(|| EntryError::BadArgs(format!("top_k: {v}")))?.max(0) as usize),
    };
    let refresh = ctx.constant("ingest", "PRIORITY_REFRESH_SECONDS").and_then(Value::as_f64).unwrap_or(30.0);
    let age = ctx.extra.prepared.get("cache_age").and_then(Value::as_f64);
    if top_k.is_none() && !force && age.is_some_and(|a| a < refresh) {
        return Ok(json!(false));
    }
    let stored = stored_priorities(ctx);
    let votes: p::Votes = ctx
        .extra
        .prepared
        .get("votes")
        .and_then(Value::as_object)
        .map(|m| m.iter().filter_map(|(k, v)| Some((k.parse().ok()?, v.as_i64()?))).collect())
        .unwrap_or_default();
    let root = ctx.extra.prepared.get("root").and_then(Value::as_str).and_then(|k| ctx.graph.id(k)).unwrap_or(PosId(u64::MAX));
    // Rows without a stored priority are not rows v1 has; they are not scored.
    let scored = p::priorities(&*ctx.graph, root, &votes, |id| {
        stored.get(&id.0).is_none_or(|&v| v.partial_cmp(&(p::DEAD / 2.0)) != Some(std::cmp::Ordering::Greater))
    });
    if let Some(k) = top_k {
        // v1's heap holds (priority, key) and replaces only on a strictly
        // greater priority.
        let mut heap: std::collections::BinaryHeap<std::cmp::Reverse<(Ordered, String)>> = Default::default();
        if k > 0 {
            for &(id, prio) in &scored {
                let item = (Ordered(prio), ctx.graph.key(id).to_string());
                if heap.len() < k {
                    heap.push(std::cmp::Reverse(item));
                } else if prio > heap.peek().unwrap().0.0.0 {
                    heap.pop();
                    heap.push(std::cmp::Reverse(item));
                }
            }
        }
        let out: serde_json::Map<String, Value> = heap.into_iter().map(|std::cmp::Reverse((o, key))| (key, json!(o.0))).collect();
        return Ok(Value::Object(out));
    }
    let changed: serde_json::Map<String, Value> = scored
        .iter()
        .filter(|(id, prio)| stored.get(&id.0) != Some(prio))
        .map(|&(id, prio)| (ctx.graph.key(id).to_string(), json!(prio)))
        .collect();
    ctx.writes.insert("$priorities".into(), json!({"changed": changed, "scored": scored.len()}));
    Ok(json!(true))
}

/// An `f64` with a total order (for the top-K heap).
#[derive(PartialEq, Clone, Copy)]
struct Ordered(f64);
impl Eq for Ordered {}
impl PartialOrd for Ordered {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Ordered {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&o.0)
    }
}

/// The selector constants `av2-proof` hard-codes (`priority.rs`), checked
/// against v1's like `queue_constants_hold`.
fn priority_constants_hold(ctx: &Ctx<'_>) -> Result<(), EntryError> {
    use av2_proof::priority as p;
    let pinned: &[(&str, f64)] = &[
        ("DEAD", p::DEAD),
        ("REGRET_WEIGHT", p::REGRET_WEIGHT),
        ("DISCONNECTED_REGRET", p::DISCONNECTED_REGRET),
        ("CAMPAIGN_BONUS", p::CAMPAIGN_BONUS),
        ("EVAL_PROXIMITY_CAP", p::EVAL_PROXIMITY_CAP as f64),
        ("MATE_BAND_BONUS", p::MATE_BAND_BONUS),
        ("UNEXPANDED_BONUS", p::UNEXPANDED_BONUS),
        ("VISIT_WEIGHT", p::VISIT_WEIGHT),
        ("REGRET_CAP", p::REGRET_CAP),
        ("MATE_BAND", p::MATE_BAND as f64),
    ];
    for (name, v2) in pinned {
        if let Some(v1) = ctx.constant("ingest", name).and_then(Value::as_f64)
            && v1 != *v2
        {
            return Err(EntryError::NotPorted(format!("ingest.{name} = {v1} (v2 has {v2})")));
        }
    }
    Ok(())
}

/// The rules constants `av2-rules` hard-codes (`config.rs`) rather than
/// takes in `RulesConfig`.  A test that patches one
/// (`BACKED_CYCLE_MAX_NODES = 0`) runs on v1.
fn rules_constants_hold(ctx: &Ctx<'_>) -> Result<(), EntryError> {
    use av2_rules::config as r;
    // A spy on one of v1's loop internals records calls v2 never makes.
    for name in ["_loop_at_best_exit", "_value_on_line", "_rows_that_wait", "_decide_level", "_draw_cycling_children"] {
        if ctx.spied("ingest", name) {
            return Err(EntryError::NotPorted(format!("ingest.{name} replaced by the test")));
        }
    }
    // Inside `carried_cuts()` v1 hands the ply guard's frontiers to the
    // caller (BKD-9.2, not ported).
    if ctx.extra.prepared.get("carrying").and_then(Value::as_bool) == Some(true) {
        return Err(EntryError::NotPorted("ingest.carried_cuts (BKD-9.2)".into()));
    }
    let pinned: &[(&str, i64)] = &[
        ("BACKED_EPSILON_CP", r::BACKED_EPSILON_CP as i64),
        ("BACKED_GUARD_KEYS", r::BACKED_GUARD_KEYS as i64),
        ("CARRY_MAX_KEYS", r::CARRY_MAX_KEYS as i64),
        ("BACKED_CYCLE_MAX_PLIES", av2_rules::repetition::BACKED_CYCLE_MAX_PLIES as i64),
        ("BACKED_CYCLE_MAX_NODES", av2_rules::repetition::BACKED_CYCLE_MAX_NODES),
        ("SERVER_PICKED_MIN_NODES", av2_rules::purchase::SERVER_PICKED_MIN_NODES as i64),
        ("AUTO_INTERIOR_MAX_NODES", av2_rules::purchase::AUTO_INTERIOR_MAX_NODES as i64),
        ("QUALITY_QUEUE_CAP", av2_rules::purchase::QUALITY_QUEUE_CAP as i64),
    ];
    let ladder: Vec<i64> = av2_rules::purchase::BUDGET_LADDER.iter().map(|&b| b as i64).collect();
    if let Some(v1) = ctx.constant("ingest", "BUDGET_LADDER").and_then(Value::as_array)
        && v1.iter().map(Value::as_i64).collect::<Option<Vec<_>>>() != Some(ladder)
    {
        return Err(EntryError::NotPorted("ingest.BUDGET_LADDER differs from v2's".into()));
    }
    for (name, v2) in pinned {
        if let Some(v1) = ctx.constant("ingest", name).and_then(Value::as_i64)
            && v1 != *v2
        {
            return Err(EntryError::NotPorted(format!("ingest.{name} = {v1} (v2 has {v2})")));
        }
    }
    Ok(())
}

/// A walk reached open positions that are not expanded (`Output::Expand`):
/// nothing was changed; the bridge expands them with v1's `expand` and makes
/// the same call again (`bridge._expand_and_retry`).
fn expand_answer(ctx: &mut Ctx<'_>, positions: &[u64]) -> Value {
    ctx.writes.clear();
    ctx.facts.clear();
    json!({"$expand": positions.iter().map(|&p| ctx.graph.key(PosId(p)).to_string()).collect::<Vec<_>>()})
}

/// `frontier::RuleLimits` from v1's constants as the caller has them (tests
/// patch the frontier widths, the subtree bounds, `ADOPT_WAITING_MAX`, the
/// `REQUEST_QUEUE_MAX` the adoption reads).
fn limits_from(ctx: &Ctx<'_>) -> av2_queue::RuleLimits {
    let mut l = av2_queue::RuleLimits::default();
    let int = |m: &str, n: &str| ctx.constant(m, n).and_then(Value::as_i64);
    if let Some(v) = int("ingest", "FRONTIER_OR_WIDTH") {
        l.frontier_or_width = v.max(0) as usize;
    }
    if let Some(v) = int("ingest", "FRONTIER_BLIND_WIDTH") {
        l.frontier_blind_width = v.max(0) as usize;
    }
    if let Some(v) = int("ingest", "FRONTIER_AND_CAP") {
        l.frontier_and_cap = v.max(0) as usize;
    }
    if let Some(v) = int("ingest", "FRONTIER_CLICK_CAP") {
        l.frontier_click_cap = v;
    }
    if let Some(v) = int("ingest", "FRONTIER_DESCENT_MAX_PLIES") {
        l.descent_max_plies = v.max(0) as u32;
    }
    if let Some(v) = int("ingest", "SUBTREE_TASK_CAP") {
        l.subtree_task_cap = v.max(0) as u64;
    }
    if let Some(v) = int("ingest", "SUBTREE_SCAN_CAP") {
        l.subtree_scan_cap = v.max(0) as usize;
    }
    if let Some(v) = int("ingest", "SUBTREE_CHUNK") {
        l.subtree_chunk = v.max(0) as usize;
    }
    if let Some(v) = int("views", "REQUEST_QUEUE_MAX") {
        l.backlog_queue_max = v.max(0) as usize;
    }
    if let Some(v) = ctx.constant("backlog", "ADOPT_WAITING_MAX").and_then(Value::as_f64) {
        l.adopt_waiting_max = v;
    }
    l
}

/// `ingest.request_subtree(pos, requested_by='', route='', background=False)`
/// = `request_analysis(pos, ..., budget_floor=SUBTREE_REQUEST_NODES)` (v1
/// calls it from there): av2-queue's Q-7.10 walk.
pub fn request_subtree(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let subtree =
        ctx.constant("ingest", "SUBTREE_REQUEST_NODES").and_then(Value::as_u64).unwrap_or(av2_queue::consts::SUBTREE_REQUEST_NODES);
    let pos = args.pos(ctx.graph, 0, "pos")?;
    let req = av2_queue::RequestReq {
        account: args.str_or(1, "requested_by", "")?.to_string(),
        pos: pos.0,
        route: args.str_or(2, "route", "")?.to_string(),
        budget_floor: Some(subtree),
        background: args.bool_or(3, "background", false)?,
        ..Default::default()
    };
    run_request(ctx, req)
}

/// The queue with v1's `SolveTask` rows imported (`prepare._solves`), and
/// the solve arms' hourly logs.
fn queue_with_solves(ctx: &Ctx<'_>) -> av2_queue::QueueState {
    let priority = stored_priorities(ctx);
    let mut st = queue_with_dead(ctx, &priority);
    let hour_ago = now_ms(ctx) - 3_600_000;
    let empty = Vec::new();
    for r in ctx.extra.prepared.get("solves").and_then(Value::as_array).unwrap_or(&empty) {
        if let Some(t) = solve_of(ctx, r) {
            if !t.arm.is_empty() && t.created >= hour_ago {
                st.import_arm_created(&t.arm, t.created);
            }
            st.import_solve(t);
        }
    }
    st
}

/// Which arm of `Input::LandingArms` a v1 call stands for.
#[derive(Clone, Copy, PartialEq)]
enum LandingArm {
    Repair,
    Autosolve,
}

/// `Input::LandingArms` runs the idle repair, then autosolve (Q-8.23), as
/// `ingest_analysis` calls them; v1's tests call each alone.  The repair
/// writes analysis tasks and autosolve solve tasks, and neither reads what
/// the other wrote, so a call keeps the deltas and events of its own arm.
fn landing_arm(ctx: &mut Ctx<'_>, pos: PosId, parents: Vec<u64>, arm: LandingArm) -> Result<Value, EntryError> {
    queue_constants_hold(ctx)?;
    let mut st = queue_with_solves(ctx);
    let now = now_ms(ctx);
    let applied = {
        let env = av2_queue::GraphEnv::new(&*ctx.graph);
        st.apply(&av2_queue::Input::LandingArms { now, pos: pos.0, parents, interior: None }, &env, &mut av2_queue::NoRefill)
    };
    // Autosolve's receipts: its own kinds, and the arm-rate receipt of its arm.
    let autosolve_event = |e: &av2_queue::Event| {
        e.kind.starts_with("AUTOSOLVE") || e.payload.get("arm").and_then(Value::as_str) == Some(av2_queue::consts::ARM_AUTOSOLVE95)
    };
    let deltas: Vec<&av2_queue::Delta> = applied
        .deltas
        .iter()
        .filter(|d| match d {
            av2_queue::Delta::Solve { .. } => arm == LandingArm::Autosolve,
            av2_queue::Delta::Task { .. } | av2_queue::Delta::DropTask { .. } | av2_queue::Delta::Dead { .. } => arm == LandingArm::Repair,
            _ => false,
        })
        .collect();
    let events: Vec<&av2_queue::Event> = applied.events.iter().filter(|e| autosolve_event(e) == (arm == LandingArm::Autosolve)).collect();
    queue_back_parts(ctx, &deltas, &events);
    match &applied.output {
        av2_queue::Output::LandingArms { repaired, autosolved } => {
            Ok(json!(if arm == LandingArm::Repair { *repaired } else { *autosolved }))
        }
        other => Err(EntryError::BadArgs(format!("unexpected queue output {other:?}"))),
    }
}

/// `idle_repair.queue_from_landing(pos, parent_keys) -> repaired` (Q-10.26).
pub fn idle_repair_from_landing(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let pos = args.pos(ctx.graph, 0, "pos")?;
    let parents = known_positions(ctx, args, 1, "parent_keys")?.into_iter().map(|p| p.0).collect();
    landing_arm(ctx, pos, parents, LandingArm::Repair)
}

/// `autosolve.queue_from_landing(pos) -> passes` (SOL-4.7).
pub fn autosolve_from_landing(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let pos = args.pos(ctx.graph, 0, "pos")?;
    landing_arm(ctx, pos, Vec::new(), LandingArm::Autosolve)
}

// ------------------------------------------------ pure helpers of the arms

/// `idle_repair.shallow_showcase(last_analysis) -> nodes | None` (Q-10.20).
pub fn shallow_showcase(_ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    Ok(json!(av2_queue::repair::shallow_showcase(args.get(0, "last_analysis"))))
}

/// `idle_repair.repair_budget(searched, interior=False) -> budget | None`
/// (Q-10.21); `ATOMICDB_AUTO_INTERIOR_DEEP_RUNGS` as the caller has it.
pub fn repair_budget(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let searched = args.i64_or(0, "searched", 0)?.max(0) as u64;
    let interior = args.bool_or(1, "interior", false)?;
    let deep = ctx.setting("ATOMICDB_AUTO_INTERIOR_DEEP_RUNGS").and_then(Value::as_bool).unwrap_or(false);
    Ok(json!(av2_queue::repair::repair_budget(searched, interior, deep)))
}

/// `autosolve.mate_goal(line) -> goal | None` (SOL-4.1).
pub fn mate_goal(_ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    Ok(json!(args.get(0, "line").and_then(av2_queue::autosolve::mate_goal_of)))
}

/// `autosolve.claims(last_analysis) -> (own goal, [(move, goal)])` (SOL-4.2).
pub fn claims(_ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let (own, moves) = av2_queue::autosolve::claims(args.get(0, "last_analysis"));
    let moves: Vec<Value> = moves.into_iter().map(|(m, g)| json!({"$tuple": [m, g]})).collect();
    Ok(json!({"$tuple": [own, moves]}))
}

/// `sweep.qualifies(pos) -> bool` (Q-10.1).
/// A pure entry: the position comes whole (`{"$model": ..., "fields": ...}`,
/// it may not be saved, as in v1's `SimpleTestCase`).
pub fn sweep_qualifies(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let Some(f) = args.require(0, "pos")?.get("fields") else {
        let pos = args.pos(ctx.graph, 0, "pos")?;
        let env = av2_queue::GraphEnv::new(&*ctx.graph);
        return Ok(json!(av2_queue::sweep::qualifies(&av2_queue::QueueEnv::pos(&env, pos.0))));
    };
    // v1: `pos.status != 'UNKNOWN'` -> False, whatever the other value is.
    if f.get("status").and_then(Value::as_str) != Some("UNKNOWN") {
        return Ok(json!(false));
    }
    let cp = |k: &str| f.get(k).and_then(Value::as_i64).map(|v| v as i32);
    let info = av2_queue::PosInfo {
        exists: true,
        status: av2_model::Status::Unknown,
        visits: f.get("visits").and_then(Value::as_i64).unwrap_or(0) as i32,
        nodes_invested: f.get("nodes_invested").and_then(Value::as_u64).unwrap_or(0),
        eval_cp: cp("eval_cp"),
        backed_eval: cp("backed_eval"),
        white_to_move: f.get("fen").and_then(Value::as_str).and_then(|s| s.split_whitespace().nth(1)) == Some("w"),
        ..Default::default()
    };
    Ok(json!(av2_queue::sweep::qualifies(&info)))
}

// ------------------------------------------------------------ backlogs

fn item_state(s: &str) -> av2_queue::ItemState {
    match s {
        "adopted" => av2_queue::ItemState::Adopted,
        "dropped" => av2_queue::ItemState::Dropped,
        "held" => av2_queue::ItemState::Held,
        _ => av2_queue::ItemState::Open,
    }
}

fn item_state_v1(s: &av2_queue::ItemState) -> &'static str {
    match s {
        av2_queue::ItemState::Open => "open",
        av2_queue::ItemState::Adopted => "adopted",
        av2_queue::ItemState::Dropped => "dropped",
        av2_queue::ItemState::Held => "held",
    }
}

/// The queue with v1's `BacklogItem` and `BacklogSubscription` rows
/// (`prepare._backlog`).  A row on a position v2 does not know cannot be
/// represented (the queue names positions by id): an OPEN or HELD one would
/// be read by the call, so the call runs on v1.
fn queue_with_backlog(ctx: &Ctx<'_>) -> Result<av2_queue::QueueState, EntryError> {
    queue_constants_hold(ctx)?;
    let priority = stored_priorities(ctx);
    let mut st = queue_with_dead(ctx, &priority);
    let empty = Vec::new();
    let s = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    for r in ctx.extra.prepared.get("backlog_items").and_then(Value::as_array).unwrap_or(&empty) {
        let key = s(r, "position_key");
        let state = item_state(&s(r, "state"));
        let Some(pos) = ctx.graph.id(&key) else {
            if matches!(state, av2_queue::ItemState::Open | av2_queue::ItemState::Held) {
                return Err(EntryError::NotPorted(format!("a backlog row on a position v2 does not have ({key})")));
            }
            continue;
        };
        st.import_backlog_item(av2_queue::BacklogItem {
            id: r.get("id").and_then(Value::as_u64).unwrap_or(0),
            backlog: s(r, "backlog"),
            pos: pos.0,
            state,
            reason: s(r, "reason"),
            adopted_by: s(r, "adopted_by"),
            adopted_at: r.get("adopted_at").and_then(Value::as_i64),
            task: r.get("task_id").and_then(Value::as_u64),
            added: r.get("added").and_then(Value::as_i64).unwrap_or(0),
            rank: 0,
        });
    }
    for r in ctx.extra.prepared.get("backlog_subs").and_then(Value::as_array).unwrap_or(&empty) {
        st.import_backlog_sub(av2_queue::BacklogSub {
            id: r.get("id").and_then(Value::as_u64).unwrap_or(0),
            username: s(r, "username"),
            backlog: s(r, "backlog"),
            batch_size: r.get("batch_size").and_then(Value::as_i64).unwrap_or(0),
            active: r.get("active").and_then(Value::as_bool).unwrap_or(false),
            created: r.get("created").and_then(Value::as_i64).unwrap_or(0),
            checked_at: r.get("checked_at").and_then(Value::as_i64),
            last_status: s(r, "last_status"),
            adopted_total: r.get("adopted_total").and_then(Value::as_u64).unwrap_or(0),
        });
    }
    Ok(st)
}

/// `queue_back` plus the backlog rows (`$backlog`, written by
/// `prepare.write_backlog` after the tasks, so a new task id maps).
fn backlog_back(ctx: &mut Ctx<'_>, applied: &av2_queue::Applied) {
    queue_back(ctx, applied);
    let mut items = Vec::new();
    let mut subs = Vec::new();
    for d in &applied.deltas {
        match d {
            av2_queue::Delta::BacklogItem { item } => items.push(json!({
                "id": item.id, "backlog": item.backlog, "position_key": ctx.graph.key(PosId(item.pos)),
                "state": item_state_v1(&item.state), "reason": item.reason, "adopted_by": item.adopted_by,
                "adopted_at": item.adopted_at, "task_id": item.task, "added": item.added,
            })),
            av2_queue::Delta::BacklogSub { sub } => subs.push(json!({
                "id": sub.id, "username": sub.username, "backlog": sub.backlog, "batch_size": sub.batch_size,
                "active": sub.active, "created": sub.created, "checked_at": sub.checked_at,
                "last_status": sub.last_status, "adopted_total": sub.adopted_total,
            })),
            _ => {}
        }
    }
    if !items.is_empty() || !subs.is_empty() {
        ctx.writes.insert("$backlog".into(), json!({"items": items, "subs": subs}));
    }
}

fn run_backlog(ctx: &mut Ctx<'_>, input: av2_queue::Input) -> Result<av2_queue::Applied, EntryError> {
    let mut st = queue_with_backlog(ctx)?;
    let legal = legal_counts(ctx);
    let applied = {
        let env = ShimEnv { inner: av2_queue::GraphEnv::new(&*ctx.graph), legal: &legal };
        st.apply(&input, &env, &mut av2_queue::NoRefill)
    };
    backlog_back(ctx, &applied);
    Ok(applied)
}

fn bad_backlog(name: &str) -> EntryError {
    EntryError::Raise("ValueError", format!("unknown backlog {name:?}"))
}

/// `backlog.load_keys(backlog, keys, chunk=2000) -> (added, already there,
/// invalid)` (Q-6.42).  Keys are checked here as v1 does (stripped, lower
/// case, 64 hex); a valid key v2 has no position for runs the call on v1.
pub fn backlog_load_keys(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let backlog = args.str_or(0, "backlog", "")?.to_string();
    let keys = crate::registry::items(args.require(1, "keys")?)?;
    let mut invalid = 0usize;
    let mut positions = Vec::new();
    for k in keys {
        let Some(k) = k.as_str() else { continue };
        let k = k.trim().to_ascii_lowercase();
        if k.is_empty() {
            continue;
        }
        if k.len() != 64 || !k.bytes().all(|b| b.is_ascii_hexdigit()) {
            invalid += 1;
            continue;
        }
        match ctx.graph.id(&k) {
            Some(id) => positions.push(id.0),
            None => return Err(EntryError::NotPorted(format!("backlog key without a position in v2 ({k})"))),
        }
    }
    let now = now_ms(ctx);
    let applied = run_backlog(ctx, av2_queue::Input::BacklogLoad { now, backlog: backlog.clone(), positions })?;
    match &applied.output {
        av2_queue::Output::Loaded { added, known } => {
            if *added > 0 {
                let mut w = ctx.writes.remove("$backlog").unwrap_or_else(|| json!({}));
                w["clear_counts"] = json!(true);
                ctx.writes.insert("$backlog".into(), w);
            }
            Ok(json!({"$tuple": [added, known, invalid]}))
        }
        av2_queue::Output::Status { .. } => Err(bad_backlog(&backlog)),
        other => Err(EntryError::BadArgs(format!("unexpected queue output {other:?}"))),
    }
}

/// `backlog.adopt(username, backlog, size) -> Adoption` (Q-6.42).
pub fn backlog_adopt(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let account = args.str_or(0, "username", "")?.to_string();
    let backlog = args.str_or(1, "backlog", "")?.to_string();
    let size = args.i64_or(2, "size", 0)?;
    let now = now_ms(ctx);
    let applied = run_backlog(ctx, av2_queue::Input::BacklogAdopt { now, account, backlog, size })?;
    match &applied.output {
        av2_queue::Output::Adoption(a) => Ok(json!({"$new": "backlog.Adoption", "kwargs": {
            "status": a.status, "adopted": a.adopted, "dropped": a.dropped,
            "task_ids": a.task_ids.iter().map(|id| json!({"$task_id": id})).collect::<Vec<_>>(),
            "held": a.held, "places": a.places,
        }})),
        other => Err(EntryError::BadArgs(format!("unexpected queue output {other:?}"))),
    }
}

/// `backlog.subscribe(username, backlog, size) -> status` (Q-6.45).
pub fn backlog_subscribe(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let account = args.str_or(0, "username", "")?.to_string();
    let backlog = args.str_or(1, "backlog", "")?.to_string();
    let size = args.i64_or(2, "size", 0)?;
    let now = now_ms(ctx);
    let applied = run_backlog(ctx, av2_queue::Input::BacklogSubscribe { now, account, backlog, size })?;
    status_of(&applied)
}

/// `backlog.unsubscribe(username, backlog) -> status` (Q-6.45).
pub fn backlog_unsubscribe(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let account = args.str_or(0, "username", "")?.to_string();
    let backlog = args.str_or(1, "backlog", "")?.to_string();
    let now = now_ms(ctx);
    let applied = run_backlog(ctx, av2_queue::Input::BacklogUnsubscribe { now, account, backlog })?;
    status_of(&applied)
}

fn status_of(applied: &av2_queue::Applied) -> Result<Value, EntryError> {
    match &applied.output {
        av2_queue::Output::Status { status } => Ok(json!(status)),
        other => Err(EntryError::BadArgs(format!("unexpected queue output {other:?}"))),
    }
}

/// `backlog.top_up(max_subscriptions=None, seconds=None) -> summary`
/// (Q-6.45).  `seconds` (v1's wall-clock cut) has no meaning on v2 (D1: a
/// step budget); a call that passes one runs on v1.
pub fn backlog_top_up(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    if !matches!(args.get(1, "seconds"), None | Some(Value::Null)) {
        return Err(EntryError::NotPorted("backlog.top_up(seconds=...) (D1)".into()));
    }
    // A test that wraps `adopt` acts between two steps of the pass (an untick
    // in flight): a second writer, which v2 does not have.
    if ctx.spied("backlog", "adopt") {
        return Err(EntryError::NotPorted("backlog.adopt replaced by the test (a write inside the pass)".into()));
    }
    let max_subscriptions = match args.get(0, "max_subscriptions") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().ok_or_else(|| EntryError::BadArgs(format!("max_subscriptions: {v}")))? as usize),
    };
    let active_accounts: Vec<String> = ctx
        .extra
        .prepared
        .get("active_accounts")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let now = now_ms(ctx);
    let applied = run_backlog(ctx, av2_queue::Input::BacklogTopUp { now, active_accounts, max_subscriptions, step_budget: None })?;
    match &applied.output {
        av2_queue::Output::TopUp(s) => Ok(serde_json::to_value(s).unwrap_or(Value::Null)),
        other => Err(EntryError::BadArgs(format!("unexpected queue output {other:?}"))),
    }
}

/// `len(logic.legal_moves(fen))` per position, as the preparer read it
/// (`legal_counts`): v1 counts the moves of the FEN, `GraphEnv` counts the
/// edges and knows nothing of a position that is not expanded.
fn legal_counts(ctx: &Ctx<'_>) -> std::collections::HashMap<u64, usize> {
    ctx.extra
        .prepared
        .get("legal_counts")
        .and_then(Value::as_object)
        .map(|m| m.iter().filter_map(|(k, v)| Some((ctx.graph.id(k)?.0, v.as_u64()? as usize))).collect())
        .unwrap_or_default()
}

/// `GraphEnv` with v1's legal-move counts.
struct ShimEnv<'a, G: av2_model::GraphRead + ?Sized> {
    inner: av2_queue::GraphEnv<'a, G>,
    legal: &'a std::collections::HashMap<u64, usize>,
}

impl<G: av2_model::GraphRead + ?Sized> av2_queue::QueueEnv for ShimEnv<'_, G> {
    fn pos(&self, pos: u64) -> av2_queue::PosInfo {
        self.inner.pos(pos)
    }
    fn status(&self, pos: u64) -> av2_model::Status {
        self.inner.status(pos)
    }
    fn visits(&self, pos: u64) -> i32 {
        self.inner.visits(pos)
    }
    fn campaign(&self, pos: u64) -> u32 {
        self.inner.campaign(pos)
    }
    fn tb_applicable(&self, pos: u64) -> bool {
        self.inner.tb_applicable(pos)
    }
    fn children(&self, pos: u64) -> Vec<(String, u64)> {
        self.inner.children(pos)
    }
    fn parents(&self, pos: u64) -> Vec<u64> {
        self.inner.parents(pos)
    }
    fn server_tables_cover(&self, pos: u64) -> bool {
        self.inner.server_tables_cover(pos)
    }
    fn queue_rank(&self, pos: u64) -> f64 {
        self.inner.queue_rank(pos)
    }
    fn computed_priority(&self, pos: u64) -> Option<f64> {
        self.inner.computed_priority(pos)
    }
    fn ladder(&self, pos: u64) -> av2_queue::Ladder {
        self.inner.ladder(pos)
    }
    fn analysis(&self, pos: u64) -> Option<Value> {
        self.inner.analysis(pos)
    }
    fn analysis_passes(&self, pos: u64) -> Option<Value> {
        self.inner.analysis_passes(pos)
    }
    fn best_move(&self, pos: u64) -> Option<String> {
        self.inner.best_move(pos)
    }
    fn legal_move_count(&self, pos: u64) -> Option<usize> {
        self.legal.get(&pos).copied().or_else(|| self.inner.legal_move_count(pos))
    }
}
/// The arms whose rows are `SolveTask`s.
const SOLVE_ARMS: &[&str] = &[av2_queue::consts::ARM_AUTOSOLVE95, av2_queue::consts::ARM_DEBT, av2_queue::consts::ARM_FRAGILE];
