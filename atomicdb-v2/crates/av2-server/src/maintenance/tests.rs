//! The maintenance jobs against an in-memory host: the real pipeline rules
//! on a `TestGraph`, the facts of every input turned into an event log as
//! the projection does, and a virtual clock (sleeps advance it).

use super::*;
use crate::pipeline::{PipelineInput, PipelineOutput, PreparedLanding};
use av2_model::record::{F_EXPANDED, F_REACHABLE};
use av2_model::{Closure, Core, Ext, Move, Proof, Status};
use av2_rules::testkit::{Fixture, TestGraph};
use std::sync::atomic::AtomicI64;

const START: &str = av2_rules::testkit::START_FEN;
const T0: i64 = 1_800_000_000_000;

/// (id, ts, kind, key, payload), as db_event.
type EventRow = (i64, i64, String, Option<String>, Value);

#[derive(Default)]
struct MemLog {
    rows: Mutex<Vec<EventRow>>,
}

impl MemLog {
    fn push(&self, ts: i64, kind: &str, payload: Value) {
        let mut rows = self.rows.lock().unwrap();
        let id = rows.len() as i64 + 1;
        let key = payload.get("key").and_then(|k| k.as_str()).map(str::to_string);
        rows.push((id, ts, kind.to_string(), key, payload));
    }
    fn of_kind(&self, kind: &str) -> Vec<Value> {
        self.rows.lock().unwrap().iter().filter(|r| r.2 == kind).map(|r| r.4.clone()).collect()
    }
}

impl EventLog for MemLog {
    fn last_with(&self, kind: &str, field: &str) -> Result<Option<LoggedEvent>, String> {
        let rows = self.rows.lock().unwrap();
        Ok(rows.iter().rev().find(|r| r.2 == kind && r.4.get(field).is_some()).map(|r| LoggedEvent {
            id: r.0,
            ts: r.1,
            payload: r.4.clone(),
        }))
    }
    fn since(&self, kind: &str, after: Option<i64>, from_ts: i64, until_ts: i64) -> Result<Vec<LoggedEvent>, String> {
        let rows = self.rows.lock().unwrap();
        Ok(rows
            .iter()
            .filter(|r| r.2 == kind && r.1 >= from_ts && r.1 <= until_ts && after.is_none_or(|a| r.0 > a))
            .map(|r| LoggedEvent { id: r.0, ts: r.1, payload: r.4.clone() })
            .collect())
    }
    fn ts_of(&self, id: i64) -> Result<Option<i64>, String> {
        Ok(self.rows.lock().unwrap().iter().find(|r| r.0 == id).map(|r| r.1))
    }
    fn payloads_for_key(&self, kind: &str, key: &str) -> Result<Vec<Value>, String> {
        Ok(self.rows.lock().unwrap().iter().filter(|r| r.2 == kind && r.3.as_deref() == Some(key)).map(|r| r.4.clone()).collect())
    }
}

struct TestHost {
    state: Mutex<(TestGraph, PipelineRules, u64)>,
    clock: AtomicI64,
    log: Option<MemLog>,
    /// `backup_running` answers true this many more times.
    backup: AtomicU64,
    inputs: Mutex<Vec<String>>,
    /// The keys of the closures logged.
    closed: Mutex<Vec<String>>,
}

impl TestHost {
    fn new(g: TestGraph, with_log: bool) -> TestHost {
        TestHost {
            state: Mutex::new((g, PipelineRules::with_defaults(PosId(0)), 0)),
            clock: AtomicI64::new(T0),
            log: with_log.then(MemLog::default),
            backup: AtomicU64::new(0),
            inputs: Mutex::new(Vec::new()),
            closed: Mutex::new(Vec::new()),
        }
    }
    fn g(&self) -> TestGraph {
        self.state.lock().unwrap().0.clone()
    }
    fn edit(&self, f: impl FnOnce(&mut TestGraph)) {
        f(&mut self.state.lock().unwrap().0)
    }
    fn log(&self) -> &MemLog {
        self.log.as_ref().unwrap()
    }
}

impl Host for TestHost {
    /// Twice, as the store does when a batch lands during the read.
    fn read(&self, f: &mut dyn FnMut(&dyn GraphRead)) {
        let s = self.state.lock().unwrap();
        f(&s.0);
        f(&s.0)
    }
    fn submit(&self, input: MaintInput) -> Result<MaintOutput, String> {
        self.inputs.lock().unwrap().push(format!("{input:?}").split_whitespace().next().unwrap_or_default().to_string());
        let mut s = self.state.lock().unwrap();
        let (g, rules, seq) = &mut *s;
        let mut facts = Vec::new();
        let out = av2_rules::Rules::apply(rules, g, &[PipelineInput::Maint(Box::new(input))], &mut facts).map_err(|e| e.to_string())?;
        *seq += 1;
        av2_rules::Rules::after_commit(rules, &*g, *seq);
        for f in &facts {
            if let Fact::Closure(c) = f {
                self.closed.lock().unwrap().push(c.key.clone());
            }
        }
        if let Some(log) = &self.log {
            for f in &facts {
                if let Fact::Opaque(o) = f
                    && av2_projection::project::is_event_kind(&o.kind)
                {
                    log.push(self.now_ms(), &o.kind, serde_json::from_str(&o.data.0).unwrap_or(Value::Null));
                }
            }
        }
        match out.into_iter().next() {
            Some(PipelineOutput::Maint(o)) => Ok(o),
            other => Err(format!("unexpected output {other:?}")),
        }
    }
    fn backup_running(&self) -> bool {
        let n = self.backup.load(Ordering::SeqCst);
        if n > 0 {
            self.backup.store(n - 1, Ordering::SeqCst);
        }
        n > 0
    }
    fn log(&self) -> Option<&dyn EventLog> {
        self.log.as_ref().map(|l| l as &dyn EventLog)
    }
    fn now_ms(&self) -> i64 {
        self.clock.load(Ordering::SeqCst)
    }
    fn sleep(&self, d: Duration, stop: &AtomicBool) -> bool {
        self.clock.fetch_add(d.as_millis() as i64, Ordering::SeqCst);
        !stop.load(Ordering::Relaxed)
    }
}

fn run(job: &mut Job, host: &TestHost) -> String {
    job.run_once(host, &AtomicBool::new(false)).unwrap()
}

/// The start position expanded with the twenty first moves, each a leaf
/// with an engine eval: the root's backed value stands on the best one.
fn opening() -> (Fixture, PosId, Vec<PosId>) {
    let mut f = Fixture::new();
    let root = f.pos(START);
    let kids = f.expand_opening(root);
    for (i, &k) in kids.iter().enumerate() {
        f.set(k, |c| c.eval_cp = 10 * i as i16 - 60);
        f.set_ext(k, |e| {
            e.nodes_invested = 128_000_000;
            e.visits = 1;
        });
    }
    f.set_ext(root, |e| e.nodes_invested = 128_000_000);
    (f, root, kids)
}

fn at_rest(host: &TestHost, seeds: &[PosId]) {
    for _ in 0..8 {
        let MaintOutput::Ascent { changed, .. } =
            host.submit(MaintInput::Ascent { now: T0, seeds: seeds.to_vec(), open_only: false, generation: 0 }).unwrap()
        else {
            panic!()
        };
        if changed == 0 {
            return;
        }
    }
    panic!("no rest");
}

fn everything(host: &TestHost) -> Vec<PosId> {
    (0..host.g().len()).map(PosId).collect()
}

fn stale(g: &TestGraph, ids: &[PosId]) -> Vec<PosId> {
    av2_rules::ascent::stale_backed_rows(g, ids, &mut av2_rules::loops::V1Loops::default()).into_iter().map(|t| t.0).collect()
}

fn corrupt(host: &TestHost, id: PosId, value: i16) {
    host.edit(|g| {
        let mut c = g.core(id);
        c.backed_eval = value;
        g.put_core(id, c).unwrap();
    });
}

fn sweep_job(cfg: sweep::SweepConfig) -> Job {
    let mut s = sweep::Sweep::new(cfg);
    Job::new("sweep_stale_backed", Cadence::Every { first: Duration::ZERO, every: Duration::from_secs(900) }, move |ctx| s.run(ctx))
}

// ------------------------------------------------------------ sweep

/// test_stale_backed_sweep.py, the scheduled run: the spine feed finds the
/// start position standing on a number none of its replies holds, the
/// second look after the settle confirms it, the repair puts it back; the
/// receipt carries the cursors and the next run finds nothing.
#[test]
fn the_sweep_repairs_a_stale_spine_and_records_its_cursors() {
    let (f, root, _) = opening();
    let host = TestHost::new(f.g, true);
    at_rest(&host, &everything(&host));
    let good = host.g().core(root);
    corrupt(&host, root, 900);
    assert_eq!(stale(&host.g(), &[root]), vec![root]);
    let mut job = sweep_job(sweep::SweepConfig::default());
    let line = run(&mut job, &host);
    assert!(line.contains("stale=1 confirmed=1"), "{line}");
    assert_eq!(host.g().core(root).backed_eval, good.backed_eval);
    assert!(stale(&host.g(), &[root]).is_empty());
    let receipts = host.log().of_kind(sweep::SWEEP_EVENT);
    assert_eq!(receipts.len(), 1);
    let r = &receipts[0];
    assert_eq!(r["cursors"]["rotation_unit"], "id");
    // The root, then the leaf its arrow points at.
    assert_eq!(r["spine"]["plies"], 2);
    assert_eq!(r["kinds"]["value"], 1);
    assert_eq!(r["changed"], 1);
    assert_eq!(r["examples"][0]["key"], av2_chess::root_key().to_hex());
    // The settle was waited (virtual clock), inside the time budget.
    assert!(r["seconds"].as_f64().unwrap() >= 300.0);
    let line = run(&mut job, &host);
    assert!(line.contains("stale=0"), "{line}");
    assert_eq!(host.log().of_kind(sweep::SWEEP_EVENT).len(), 2);
}

/// test_stale_backed_sweep.py::SettleTests: a position whose numbers moved
/// between the two looks is left to the next run, and a dry run writes
/// nothing at all.
#[test]
fn a_dry_run_writes_nothing_and_without_a_log_the_receipt_stays_in_memory() {
    let (f, root, _) = opening();
    let host = TestHost::new(f.g, false);
    at_rest(&host, &everything(&host));
    corrupt(&host, root, 900);
    let mut dry = sweep_job(sweep::SweepConfig { dry_run: true, ..Default::default() });
    let line = run(&mut dry, &host);
    assert!(line.contains("confirmed=1 changed=0"), "{line}");
    assert_eq!(host.g().core(root).backed_eval, 900);
    // Without an event log: the receipt is kept by the job for its next run.
    let mut job = sweep_job(sweep::SweepConfig { units: 1_000, ..Default::default() });
    run(&mut job, &host);
    assert!(stale(&host.g(), &[root]).is_empty());
    let line = run(&mut job, &host);
    assert!(line.contains("stale=0"), "{line}");
}

/// Feed 5: the keys of an operator's file are checked and repaired by the
/// runs that follow, a bounded part each; unknown keys are passed over, a
/// row that is not stale is left alone, and the file goes away at the end.
#[test]
fn the_sweep_rechecks_the_keys_of_a_file() {
    let (f, root, _) = opening();
    let host = TestHost::new(f.g, true);
    at_rest(&host, &everything(&host));
    let good = host.g().core(root).backed_eval;
    corrupt(&host, root, 900);
    let path = std::env::temp_dir().join(format!("av2-recheck-{}.keys", std::process::id()));
    let root_hex = av2_chess::root_key().to_hex();
    let mut lines: Vec<String> = (0..sweep::RECHECK_KEYS).map(|i| format!("{i:064x}")).collect();
    lines.push(root_hex);
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    // `max_changes: 0` holds every repair back; the file lifts it.
    let quiet = sweep::SweepConfig { rotation: false, spine: false, max_changes: 0, recheck: Some(path.clone()), ..Default::default() };
    let mut dry = sweep_job(sweep::SweepConfig { dry_run: true, ..quiet.clone() });
    run(&mut dry, &host);
    assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), sweep::RECHECK_KEYS + 1, "a dry run keeps the file");
    let mut job = sweep_job(quiet);
    run(&mut job, &host);
    let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
    assert_eq!(r["recheck"], json!({"keys": sweep::RECHECK_KEYS, "known": 0, "left": 1}));
    assert_eq!(host.g().core(root).backed_eval, 900, "the root is in the next run's part");
    run(&mut job, &host);
    let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
    assert_eq!((&r["recheck"], &r["confirmed"]), (&json!({"keys": 1, "known": 1, "left": 0}), &json!(1)));
    assert!(r["valve"].is_null());
    assert_eq!(host.g().core(root).backed_eval, good);
    assert!(!path.exists());
    run(&mut job, &host);
    assert!(host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap().get("recheck").is_none());
}

/// Feed 5 with keys held back: they come before the file's, and the file
/// stays, empty, until a run holds nothing back.
#[test]
fn a_recheck_that_runs_out_of_time_goes_on_with_what_it_held_back() {
    let (f, root, _) = opening();
    let host = TestHost::new(f.g, true);
    at_rest(&host, &everything(&host));
    let good = host.g().core(root).backed_eval;
    corrupt(&host, root, 900);
    let path = std::env::temp_dir().join(format!("av2-recheck-held-{}.keys", std::process::id()));
    std::fs::write(&path, av2_chess::root_key().to_hex() + "\n").unwrap();
    let quiet = sweep::SweepConfig { rotation: false, spine: false, recheck: Some(path.clone()), ..Default::default() };
    run(&mut sweep_job(sweep::SweepConfig { max_seconds: 100.0, ..quiet.clone() }), &host);
    let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
    assert_eq!((&r["valve"], r["pending"].as_array().unwrap().len()), (&json!("max-seconds"), 1));
    assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "");
    run(&mut sweep_job(quiet), &host);
    let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
    assert_eq!((&r["pending_in"], &r["recheck"]["keys"], &r["confirmed"]), (&json!(1), &json!(0), &json!(1)));
    assert_eq!(host.g().core(root).backed_eval, good);
    assert!(!path.exists());
}

/// Feed 1 (BKD-12.2 with BKD-9.1): a `BACKED_GUARD` frontier is carried on
/// with the next generation, without a check; one at `max_generation` is
/// held back; the event cursor moves past both.
#[test]
fn the_sweep_carries_a_cut_ascent_on() {
    let (f, root, kids) = opening();
    let host = TestHost::new(f.g, true);
    at_rest(&host, &everything(&host));
    let good = host.g().core(root).backed_eval;
    corrupt(&host, root, 900);
    let root_hex = av2_chess::root_key().to_hex();
    let kid_hex = hex_of(&host.g(), kids[3]);
    let old = T0 - 400_000;
    host.log().push(old, sweep::GUARD_EVENT, json!({"reason": "ply-guard", "generation": 0, "keys": [root_hex]}));
    host.log().push(old, sweep::GUARD_EVENT, json!({"reason": "ply-guard", "generation": 2, "keys": [kid_hex]}));
    let last_guard = host.log().rows.lock().unwrap().len() as i64;
    let cfg = sweep::SweepConfig { rotation: false, spine: false, ..Default::default() };
    let mut job = sweep_job(cfg);
    run(&mut job, &host);
    assert_eq!(host.g().core(root).backed_eval, good);
    let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
    assert_eq!(r["guards"]["events"], 2);
    assert_eq!(r["guards"]["held_back"], 1);
    assert_eq!(r["guards"]["keys"]["0"], 1);
    assert_eq!(r["cursors"]["guard_event"], last_guard);
    assert_eq!(r["ascents"], 1);
    // The continuation ran as generation 1 (a cut of it would say so).
    corrupt(&host, root, 900);
    run(&mut job, &host);
    let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
    assert_eq!(r["guards"]["events"], 0, "the cursor does not read them again");
    assert_eq!(host.g().core(root).backed_eval, 900);
}

/// The stale-fraction valve: when more than a fifth of a rotation sample of
/// at least 200 is stale, that is a change of rule: reported, not repaired.
#[test]
fn the_stale_fraction_valve_reports_and_does_not_repair() {
    let mut f = Fixture::new();
    let mut parents = Vec::new();
    for i in 0..250 {
        let p = f.named(&format!("p{i}"), false);
        let c = f.named(&format!("c{i}"), true);
        f.edge(p, "e2e4", c);
        f.set(p, |core| core.set_flag(F_EXPANDED, true));
        f.set(c, |core| core.eval_cp = 50);
        f.set_ext(c, |e| e.nodes_invested = 128_000_000);
        parents.push(p);
    }
    let host = TestHost::new(f.g, true);
    at_rest(&host, &parents);
    for &p in &parents[..100] {
        corrupt(&host, p, 700);
    }
    let mut job = sweep_job(sweep::SweepConfig { units: 10_000, spine: false, ..Default::default() });
    let line = run(&mut job, &host);
    assert!(line.contains("valve=\"stale-fraction\""), "{line}");
    let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
    assert_eq!(r["held"], 100);
    assert_eq!(r["changed"], 0);
    assert_eq!(host.g().core(parents[0]).backed_eval, 700);
}

/// The valves hand what is left to the next run (`pending`), which checks
/// it first.
#[test]
fn a_valve_hands_the_rest_to_the_next_run() {
    let (f, root, _) = opening();
    let host = TestHost::new(f.g, true);
    at_rest(&host, &everything(&host));
    corrupt(&host, root, 900);
    // No time left for the settle: everything stale becomes pending.
    let mut job = sweep_job(sweep::SweepConfig { max_seconds: 100.0, ..Default::default() });
    let line = run(&mut job, &host);
    assert!(line.contains("valve=\"max-seconds\""), "{line}");
    let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
    assert_eq!(r["pending"], json!([av2_chess::root_key().to_hex()]));
    let mut job = sweep_job(sweep::SweepConfig { spine: false, rotation: false, ..Default::default() });
    run(&mut job, &host);
    let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
    assert_eq!(r["pending_in"], 1);
    assert_eq!(r["confirmed"], 1);
    assert!(stale(&host.g(), &[root]).is_empty());
}

/// A continuation a valve holds back keeps the generation of its cut from
/// run to run (`pending_guard`), is not checked and relaunched as generation
/// 1, and `max_generation` still ends it: the cascade cannot climb for ever.
#[test]
fn a_held_back_continuation_keeps_its_generation() {
    let (f, root, _) = opening();
    let host = TestHost::new(f.g, true);
    at_rest(&host, &everything(&host));
    let good = host.g().core(root).backed_eval;
    corrupt(&host, root, 900);
    let root_hex = av2_chess::root_key().to_hex();
    host.log().push(T0 - 400_000, sweep::GUARD_EVENT, json!({"reason": "node-budget", "generation": 1, "keys": [root_hex]}));
    let quiet = sweep::SweepConfig { rotation: false, spine: false, ..Default::default() };
    let cut = sweep::SweepConfig { max_changes: 0, ..quiet.clone() };
    // Two runs out of room: the continuation is carried with generation 1,
    // not handed to the check (which would relaunch it as generation 1).
    for i in 0..2 {
        let line = run(&mut sweep_job(cut.clone()), &host);
        assert!(line.contains("valve=\"max-changes\""), "{line}");
        let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
        assert_eq!(r["pending"], json!([]));
        assert_eq!(r["pending_guard"], json!({"1": [root_hex]}));
        assert_eq!(r["pending_guard_in"], i);
        assert_eq!(r["checked"], 0);
        assert_eq!(host.g().core(root).backed_eval, 900);
    }
    // With max_generation 1 a generation-1 cut is not continued: reported,
    // left to the rotation, and gone from the next receipt.
    let capped = sweep::SweepConfig { max_generation: 1, ..quiet.clone() };
    let over = host.log().rows.lock().unwrap().clone();
    run(&mut sweep_job(capped.clone()), &host);
    let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
    assert_eq!(r["pending_over_generation"], 1);
    assert_eq!(r["pending_guard"], json!({}));
    assert_eq!(r["ascents"], 0);
    assert_eq!(host.g().core(root).backed_eval, 900);
    run(&mut sweep_job(capped), &host);
    let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
    assert_eq!((r["pending_over_generation"].as_u64(), r["pending_guard_in"].as_u64(), r["ascents"].as_u64()), (Some(0), Some(0), Some(0)));
    // With the default (2) the same carried continuation runs as generation 2.
    *host.log().rows.lock().unwrap() = over;
    run(&mut sweep_job(quiet), &host);
    let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
    assert_eq!(r["pending_guard_in"], 1);
    assert_eq!(r["ascents"], 1);
    assert_eq!(r["pending_guard"], json!({}));
    assert_eq!(host.g().core(root).backed_eval, good);
}

/// A receipt from before `pending_guard` (a plain `pending` list, the keys'
/// generation unknown) still parses; its keys are reported, not relaunched.
#[test]
fn an_old_receipt_hands_its_pending_keys_to_the_rotation() {
    let (f, root, _) = opening();
    let host = TestHost::new(f.g, true);
    at_rest(&host, &everything(&host));
    corrupt(&host, root, 900);
    let root_hex = av2_chess::root_key().to_hex();
    host.log().push(T0 - 1_000_000, sweep::SWEEP_EVENT, json!({"cursors": {}, "pending": [root_hex], "pending_dropped": 0}));
    let quiet = sweep::SweepConfig { rotation: false, spine: false, ..Default::default() };
    let mut job = sweep_job(quiet);
    run(&mut job, &host);
    let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
    assert_eq!(r["pending_in"], 0);
    assert_eq!(r["pending_over_generation"], 1);
    assert_eq!(r["checked"], 0);
    assert_eq!(host.g().core(root).backed_eval, 900);
    // The new receipt is the new format: nothing carried, nothing reported.
    run(&mut job, &host);
    let r = host.log().of_kind(sweep::SWEEP_EVENT).pop().unwrap();
    assert_eq!((r["pending_in"].as_u64(), r["pending_over_generation"].as_u64()), (Some(0), Some(0)));
}

/// Why feed 2 (merge points), its closure check and the in-flight hold-off
/// are not ported: v1 needs them because two ingest transactions at READ
/// COMMITTED can each compute a shared ancestor without the other's change
/// (a lost update, or write skew).  In v2 inputs are applied one after the
/// other on what the previous one wrote, whether they share a batch or
/// not: two landings meeting at a parent leave exactly what the sequential
/// application leaves, and the parent stands on the value its children say.
#[test]
fn landings_that_meet_at_a_parent_cannot_lose_an_update() {
    let mut f = Fixture::new();
    let root = f.pos(START);
    let kids = f.expand_opening(root);
    let (a, b) = (kids[0], kids[1]);
    for &k in &kids {
        f.set(k, |c| c.eval_cp = 0);
        f.set_ext(k, |e| e.nodes_invested = 128_000_000);
    }
    let landing = |pos: PosId, eval: i16, now: i64| {
        PipelineInput::Landing(Box::new(PreparedLanding {
            pos,
            children: Vec::new(),
            eval_cp: Some(eval),
            best_move: Move::NONE,
            nodes: 2_000_000_000,
            task: None,
            arbiter: 2_000_000_000,
            now,
            analysis: None,
            fact: None,
        }))
    };
    let apply = |g: &mut TestGraph, batches: &[Vec<PipelineInput>]| {
        let mut rules = PipelineRules::with_defaults(PosId(0));
        for (i, b) in batches.iter().enumerate() {
            let mut facts = Vec::new();
            av2_rules::Rules::apply(&mut rules, g, b, &mut facts).unwrap();
            av2_rules::Rules::after_commit(&mut rules, &*g, i as u64 + 1);
        }
    };
    // v1's 5fc31111 shape: two replies of one parent land close together.
    let (la, lb) = (landing(a, 300, 1), landing(b, 500, 2));
    let mut together = f.g.clone();
    apply(&mut together, &[vec![la.clone(), lb.clone()]]);
    let mut apart = f.g.clone();
    apply(&mut apart, &[vec![la], vec![lb]]);
    let all: Vec<PosId> = (0..together.len()).map(PosId).collect();
    for &id in &all {
        assert_eq!(together.core(id), apart.core(id), "{id}");
    }
    // Neither left the parent on a number from before the other landed,
    // nor a closable parent open.
    assert!(stale(&together, &[root]).is_empty());
    let cfg = av2_rules::config::RulesConfig::default();
    assert!(av2_rules::cascade::closable_rows(&together, &all, &cfg, &mut av2_prepare::FsfZeroing).is_empty());
    assert_ne!(together.core(root).backed(), f.g.core(root).backed(), "the landings reached the parent");
}

// ------------------------------------------------------------ recascade

/// BKD-12.3 `recascade_backed`: relics deep in a line and above it are
/// recomputed pass after pass until a pass changes nothing.
#[test]
fn the_recascade_reaches_a_fixed_point() {
    let (mut f, root, kids) = opening();
    // A second level under the first reply, a relic at both levels.
    f.set(kids[0], |c| c.set_flag(F_EXPANDED, true));
    let grand = f.expand_opening(kids[0]);
    for (i, &k) in grand.iter().enumerate() {
        f.set(k, |c| c.eval_cp = 5 * i as i16);
        f.set_ext(k, |e| e.nodes_invested = 128_000_000);
    }
    let host = TestHost::new(f.g, true);
    let all: Vec<PosId> = (0..host.g().len()).map(PosId).collect();
    at_rest(&host, &all);
    let good: Vec<Core> = all.iter().map(|&i| host.g().core(i)).collect();
    corrupt(&host, kids[0], -999);
    corrupt(&host, root, 999);
    let cfg = recascade::RecascadeConfig { chunk: 1, ..Default::default() };
    let mut job = Job::new("recascade_backed", Cadence::Daily { hour: 4, minute: 30 }, move |ctx| recascade::run(&cfg, ctx));
    let line = run(&mut job, &host);
    assert!(line.contains("fixed point in pass 2"), "{line}");
    let after: Vec<Core> = all.iter().map(|&i| host.g().core(i)).collect();
    for (i, (a, b)) in good.iter().zip(&after).enumerate() {
        assert_eq!((a.backed_eval, a.backed_move), (b.backed_eval, b.backed_move), "{i}");
    }
    assert!(stale(&host.g(), &all).is_empty());
}

// ------------------------------------------------------------ reachable

/// POS-5.1 `backfill_reachable` in batches gives the column the library's
/// one-go recomputation gives: stray marks cleared, missing marks set, a
/// closed node marked but nothing inherited through it.
#[test]
fn the_reachable_backfill_matches_the_library() {
    let mut f = Fixture::new();
    let root = f.pos(START);
    let kids = f.expand_opening(root);
    // Closed reply with a child: the child is not reachable through it.
    f.close(kids[0], Status::WhiteWin, Closure::Terminal, Proof::None);
    f.set(kids[0], |c| c.set_flag(F_EXPANDED, true));
    let behind_wall = f.expand_opening(kids[0])[0];
    // An open reply with children, unmarked.
    f.set(kids[1], |c| c.set_flag(F_EXPANDED, true));
    let deep = f.expand_opening(kids[1]);
    // A stray mark on a node nobody reaches.
    let stray = f.named("stray", false);
    f.set(stray, |c| c.set_flag(F_REACHABLE, true));
    f.set(behind_wall, |c| c.set_flag(F_REACHABLE, true));
    let mut expected = f.g.clone();
    let (_, want_marked) = av2_expand::backfill_reachable(&mut expected).unwrap();
    let host = TestHost::new(f.g, false);
    let cfg = reachable::ReachableConfig { batch: 7 };
    let mut job = Job::new("backfill_reachable", Cadence::Daily { hour: 3, minute: 30 }, move |ctx| reachable::run(&cfg, ctx));
    let line = run(&mut job, &host);
    assert!(line.contains(&format!("\"marked\": {want_marked}")), "{line}");
    let g = host.g();
    for i in 0..g.len() {
        assert_eq!(g.core(PosId(i)).flag(F_REACHABLE), expected.core(PosId(i)).flag(F_REACHABLE), "id {i}");
    }
    assert!(!g.core(stray).flag(F_REACHABLE));
    assert!(!g.core(behind_wall).flag(F_REACHABLE));
    assert!(g.core(kids[0]).flag(F_REACHABLE) && g.core(deep[5]).flag(F_REACHABLE));
}

// ------------------------------------------------------------ recertify

fn stub(verdicts: Vec<(String, MateVerdict)>, calls: Arc<AtomicU64>) -> recertify::Prover {
    Arc::new(move |fen, _w, max_plies, budget, hint| {
        calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(max_plies as usize, hint.len() + 2);
        assert_eq!(budget, av2_closure::regrade::RECERTIFY_SHORT_BUDGET);
        verdicts.iter().find(|(f, _)| f == fen).map(|v| v.1).ok_or_else(|| "unknown".to_string())
    })
}

use av2_closure::regrade::MateVerdict;
use serde_json::json;

/// CMD-2: ENGINE witnesses re-proven with the tiered budget; a proof grades
/// ANDOR and logs `MATE_RECERTIFIED`, a refutation revokes the closure; the
/// next run skips what the history already paid for.
#[test]
fn recertify_grades_revokes_and_resumes_from_its_history() {
    let mut f = Fixture::new();
    let root = f.pos(START);
    let kids = f.expand_opening(root);
    let (proved, refuted) = (kids[2], kids[3]);
    for &k in &[proved, refuted] {
        f.closed(k, Status::BlackWin, Closure::MatePv, Proof::Engine, Some(2), None, "e7e5");
        f.set_won_line(k, "e7e5 d1h5");
    }
    let fens: Vec<String> = [proved, refuted].iter().map(|&k| f.g.fen(k).unwrap()).collect();
    let host = TestHost::new(f.g, true);
    // The windowed selection is the library's (CMD-2 order), minus the fleet's debt.
    let library = av2_closure::regrade::regrade_candidates(&host.g(), Proof::Engine);
    assert_eq!(recertify::engine_candidates(&host, &Default::default()), library);
    assert_eq!(library.len(), 2);
    assert_eq!(recertify::engine_candidates(&host, &[library[0].0].into_iter().collect()), vec![library[1]]);
    let calls = Arc::new(AtomicU64::new(0));
    let prover = stub(vec![(fens[0].clone(), MateVerdict::Proven), (fens[1].clone(), MateVerdict::NoMate)], calls.clone());
    let mut r = recertify::Recertify::new(recertify::RecertifyConfig::default(), prover);
    let mut job = Job::new("recertify_mates", Cadence::Daily { hour: 3, minute: 10 }, move |ctx| r.run(ctx));
    let line = run(&mut job, &host);
    assert!(line.contains("ANDOR=1 ENGINE=0 REVOKED=1"), "{line}");
    let g = host.g();
    assert_eq!(g.core(proved).proof(), Proof::AndOr);
    assert_eq!(g.core(refuted).status(), Status::Unknown);
    let rec = host.log().of_kind(recertify::RECERTIFIED_EVENT);
    assert_eq!(rec.len(), 2);
    assert!(rec.iter().all(|p| p["budget"] == json!(2_000_000)));
    assert_eq!(host.log().of_kind("MATE_PROOF_DISPUTED")[0]["source"], "recertify_mates");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    // Nothing ENGINE is left; put one back: the history skips it.
    host.edit(|g| {
        let mut c = g.core(proved);
        c.set_status(Status::BlackWin, Closure::MatePv, Proof::Engine);
        g.put_core(proved, c).unwrap();
    });
    let line = run(&mut job, &host);
    assert!(line.contains("SKIPPED=1"), "{line}");
    assert_eq!(calls.load(Ordering::SeqCst), 2, "no new proof");
}

/// `--include-missing`: an unwitnessed `MATE_PV` gets its witness back from
/// its own analysis when that still verifies, and is certified with it.
#[test]
fn recertify_recovers_a_witness_from_the_analysis() {
    let mut f = Fixture::new();
    let root = f.pos(START);
    // Fool's mate in atomic terms is not needed: the stub decides.
    let kid = f.expand_opening(root)[0];
    f.closed(kid, Status::BlackWin, Closure::MatePv, Proof::None, None, None, "");
    f.set_analysis(kid, r#"[{"mate": -1, "pv": ["zz"]}]"#);
    let host = TestHost::new(f.g, true);
    let calls = Arc::new(AtomicU64::new(0));
    let prover = stub(Vec::new(), calls.clone());
    let cfg = recertify::RecertifyConfig { include_missing: true, ..Default::default() };
    let mut r = recertify::Recertify::new(cfg, prover);
    let mut job = Job::new("recertify_mates", Cadence::Daily { hour: 3, minute: 10 }, move |ctx| r.run(ctx));
    // "zz" is not a legal move: nothing verifies, the row is unwitnessed.
    let line = run(&mut job, &host);
    assert!(line.contains("UNWITNESSED=1"), "{line}");
    assert_eq!(host.g().core(kid).closure(), Closure::MatePv, "only reported without --revoke-unwitnessed");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn recertify_leaves_the_fleets_debt_alone() {
    let host = TestHost::new(TestGraph::new(), false);
    assert_eq!(host.submit(MaintInput::FleetOwned { now: T0 }).unwrap(), MaintOutput::Fleet(Vec::new()));
}

// ------------------------------------------------------------ plumbing

#[test]
fn cadences_follow_v1s_timers() {
    let day = 86_400_000;
    let midnight = 1_800_000_000_000 / day * day;
    let c = Cadence::daily("03:10").unwrap();
    assert_eq!(c.wait_ms(midnight, midnight, None), (3 * 3600 + 600) * 1000);
    assert_eq!(c.wait_ms(midnight + 4 * 3_600_000, midnight, None), day - 50 * 60_000);
    // The minute it ran, it does not run again.
    let at = midnight + (3 * 3600 + 600) * 1000;
    assert_eq!(c.wait_ms(at, midnight, Some(at)), day);
    assert!(Cadence::daily("24:00").is_none() && Cadence::daily("3").is_none());
    let e = Cadence::Every { first: Duration::from_secs(600), every: Duration::from_secs(900) };
    assert_eq!(e.wait_ms(midnight, midnight, None), 600_000);
    assert_eq!(e.wait_ms(midnight + 700_000, midnight, Some(midnight + 600_000)), 800_000);
    assert_eq!(e.wait_ms(midnight + 2_000_000, midnight, Some(midnight)), 0);
}

#[test]
fn inputs_wait_for_a_backup_and_rest_between_themselves() {
    let host = TestHost::new(TestGraph::new(), false);
    host.backup.store(3, Ordering::SeqCst);
    let m = JobMetrics::default();
    let stop = AtomicBool::new(false);
    let ctx = Ctx { host: &host, stop: &stop, metrics: &m };
    let t = host.now_ms();
    assert_eq!(ctx.submit(MaintInput::FleetOwned { now: T0 }).unwrap(), MaintOutput::Fleet(Vec::new()));
    assert!(host.now_ms() - t >= 15_000, "three 5 s waits for the backup");
    assert_eq!(m.inputs.get(), 1);
    let text = metrics_text(&[("x", Arc::new(m))]);
    assert!(text.contains("av2_maint_inputs_total{job=\"x\"} 1"), "{text}");
}

#[test]
fn a_record_is_a_db_event() {
    let host = TestHost::new(TestGraph::new(), true);
    host.submit(MaintInput::Record { now: T0, kind: "BACKED_SWEEP".into(), payload: json!({"cursors": {}}) }).unwrap();
    assert_eq!(host.log().of_kind("BACKED_SWEEP").len(), 1);
    let _ = (Ext::default(), F_REACHABLE);
}

#[test]
fn the_boost_deadline_parses_as_utc() {
    assert_eq!(sweep::parse_utc_ms("1970-01-01T00:00Z"), Some(0));
    assert_eq!(sweep::parse_utc_ms("2000-02-29T12:00Z"), Some(951_825_600_000));
    assert_eq!(sweep::parse_utc_ms("2026-11-30T21:08:30Z"), Some(1_796_072_910_000));
    for bad in ["2026-11-30T21:08", "2026-13-01T00:00Z", "2026-11-30 21:08Z", "tomorrow"] {
        assert_eq!(sweep::parse_utc_ms(bad), None, "{bad}");
    }
}

/// The recompute after a change of rule: until the deadline a run reads the
/// table faster, repairs more, and the stale-fraction valve does not hold
/// the rule change back; after it the run is the default one.
#[test]
fn the_boost_ends_by_itself() {
    let base = sweep::SweepConfig::default();
    let cfg = sweep::SweepConfig {
        boost: Some(sweep::SweepBoost { until_ms: T0, rotation_days: 1.0, max_changes: 50_000 }),
        ..Default::default()
    };
    let on = cfg.at(T0 - 1);
    assert_eq!((on.rotation_days, on.max_changes), (1.0, 50_000));
    assert!(on.max_stale_fraction.is_infinite());
    let off = cfg.at(T0);
    assert_eq!(
        (off.rotation_days, off.max_changes, off.max_stale_fraction),
        (base.rotation_days, base.max_changes, base.max_stale_fraction)
    );
    assert_eq!(base.at(T0).rotation_days, base.rotation_days);
}

// ------------------------------------------------------------ catch-up

#[test]
fn a_missed_daily_slot_is_owed_once() {
    let day = 86_400_000;
    let midnight = 1_800_000_000_000 / day * day;
    let slot = midnight + (3 * 3600 + 600) * 1000; // 03:10
    let c = Cadence::daily("03:10").unwrap();
    let runs = |started_ms, finished_ms| Some(JobRuns { started_ms, finished_ms, caught_up_ms: 0 });
    // Never ran under a record: nothing owed (the first deploy waits for its slot).
    assert!(!c.missed(slot + 3_600_000, None));
    // Last finished run yesterday, the process came up after today's slot.
    assert!(c.missed(slot + 3_600_000, runs(slot - day, slot - day)));
    // Today's run started and a restart cut it short (05:15 on 1-Dec).
    assert!(c.missed(slot + 7_500_000, runs(slot, slot - day)));
    // Today's run finished.
    assert!(!c.missed(slot + 7_500_000, runs(slot, slot)));
    // Before today's slot, yesterday's run finished: nothing owed yet.
    assert!(!c.missed(slot - 3_600_000, runs(slot - day, slot - day)));
    // Interval jobs never owe a run.
    let e = Cadence::Every { first: Duration::from_secs(600), every: Duration::from_secs(900) };
    assert!(!e.missed(slot, runs(0, 0)));
}

/// 7-Dec-2026: the recertification takes about 8 hours, so its catch-up
/// was cut short by every deploy and started again 5 minutes after each
/// restart (08:58, 11:24, 13:29), slowing landings each time.  A slot is
/// caught up once; the next slot is owed again.
#[test]
fn a_slot_is_caught_up_once_even_if_the_catch_up_is_cut_short() {
    let day = 86_400_000;
    let midnight = 1_800_000_000_000 / day * day;
    let slot = midnight + (3 * 3600 + 600) * 1000; // 03:10
    let c = Cadence::daily("03:10").unwrap();
    assert_eq!(c.last_slot(slot + 1), Some(slot));
    assert_eq!(c.last_slot(slot - 1), Some(slot - day));
    // Today's run was cut short and its catch-up already started (and was
    // cut short too): a later restart today owes nothing.
    let cut = Some(JobRuns { started_ms: slot + 20_000_000, finished_ms: slot - day, caught_up_ms: slot });
    assert!(!c.missed(slot + 30_000_000, cut));
    // Tomorrow's slot passed without a finished run: owed again, once.
    assert!(c.missed(slot + day + 3_600_000, cut));
    // A run that finished after the catch-up: nothing owed either way.
    let done = Some(JobRuns { started_ms: slot + 20_000_000, finished_ms: slot + 20_000_000, caught_up_ms: slot });
    assert!(!c.missed(slot + 30_000_000, done));
}

/// The catch-up marks its slot in the record before running, so that a
/// restart during the catch-up does not start another one.
#[test]
fn a_restart_during_a_catch_up_does_not_start_another() {
    let host: Arc<dyn Host> = Arc::new(TestHost::new(TestGraph::new(), false));
    let record = Arc::new(RunLog::memory());
    let now = host.now_ms();
    record.started("daily", now - 3_600_000);
    record.finished("daily", now - 2 * 86_400_000);
    let cadence = Cadence::daily("03:10").unwrap();
    assert!(cadence.missed(now, record.get("daily")), "the cut-short run is owed");
    // The catch-up starts and is stopped (the restart) before it finishes.
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let daily = Job::new("daily", Cadence::daily("03:10").unwrap(), move |_| {
        stop2.store(true, Ordering::SeqCst);
        Err("stopped".into())
    });
    let (threads, _) = spawn_with(host.clone(), vec![daily], stop, record.clone()).unwrap();
    for t in threads {
        t.join().unwrap();
    }
    let r = record.get("daily").unwrap();
    assert_eq!(r.caught_up_ms, cadence.last_slot(now).unwrap(), "the slot is marked as caught up");
    // (The test clock jumped ahead while the thread waited for its next
    // slot; a restart later the same day is what matters.)
    assert!(!cadence.missed(now + 3_600_000, Some(r)), "a restart later the same day owes nothing for this slot");
}

#[test]
fn an_old_run_record_reads_without_the_catch_up_mark() {
    let old = r#"{"recertify_mates":{"started_ms":20,"finished_ms":10}}"#;
    let m: std::collections::BTreeMap<String, JobRuns> = serde_json::from_str(old).unwrap();
    assert_eq!(m["recertify_mates"], JobRuns { started_ms: 20, finished_ms: 10, caught_up_ms: 0 });
    // And a record without a mark is written exactly as before.
    assert_eq!(serde_json::to_string(&m["recertify_mates"]).unwrap(), r#"{"started_ms":20,"finished_ms":10}"#);
}

#[test]
fn the_run_record_survives_a_restart() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("maint-runs.json");
    let r = RunLog::open(path.clone());
    r.started("recertify_mates", 10);
    r.finished("recertify_mates", 10);
    r.started("recertify_mates", 20);
    let again = RunLog::open(path);
    assert_eq!(again.get("recertify_mates"), Some(JobRuns { started_ms: 20, finished_ms: 10, caught_up_ms: 0 }));
    assert_eq!(again.get("sweep_stale_backed"), None);
}

/// 1-Dec-2026: the daily recertification was cut short by a restart at
/// 05:15 and nothing ran it again.  With the record it is caught up after
/// the next start, on its own thread, while another job is busy the whole
/// time (a sweep running back to back cannot hold a daily job back).
#[test]
fn a_daily_job_catches_up_on_its_own_thread_while_another_job_is_busy() {
    let host: Arc<dyn Host> = Arc::new(TestHost::new(TestGraph::new(), false));
    let record = Arc::new(RunLog::memory());
    let now = host.now_ms();
    record.started("daily", now - 3_600_000);
    record.finished("daily", now - 2 * 86_400_000);
    let stop = Arc::new(AtomicBool::new(false));
    let daily_ran = Arc::new(AtomicBool::new(false));
    let (flag, flag2) = (daily_ran.clone(), daily_ran.clone());
    let stop2 = stop.clone();
    let busy = Job::new("busy", Cadence::Every { first: Duration::ZERO, every: Duration::from_secs(1) }, move |_| {
        // Holds its thread until the daily job has run (at most 10 s).
        let t = Instant::now();
        while !flag2.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(1));
        }
        stop2.store(true, Ordering::SeqCst);
        Ok("busy".into())
    });
    let daily = Job::new("daily", Cadence::daily("03:10").unwrap(), move |_| {
        flag.store(true, Ordering::SeqCst);
        Ok("daily".into())
    });
    let (threads, _) = spawn_with(host, vec![busy, daily], stop, record.clone()).unwrap();
    for t in threads {
        t.join().unwrap();
    }
    assert!(daily_ran.load(Ordering::SeqCst), "the daily job ran while the other job was busy");
    let r = record.get("daily").unwrap();
    assert_eq!(r.finished_ms, r.started_ms, "the catch-up run is recorded as finished");
}

// ------------------------------------------------------------ own-mate pass

/// `test_closure_trust.COOPERATIVE`, as `av2-landing/tests/loser_own_mate.rs`:
/// after 1.Nf3 a6 2.Ng5, Black to move; the stored search says a5 Nxf7
/// explodes the king on e8, and the child after a5 is already closed for
/// White.  Returns (fixture, top, lost, child).
fn own_mate_graph(passes: Option<&str>) -> (Fixture, PosId, PosId, PosId) {
    let mut f = Fixture::new();
    let mut fen = START.to_string();
    for m in ["g1f3", "a7a6"] {
        fen = av2_chess::apply_move(&fen, m).unwrap();
    }
    let top = f.pos(&fen);
    f.expand_with(top, &av2_chess::legal_moves(&fen).unwrap());
    let lost = f.edge_child(top, "f3g5");
    let lost_fen = f.g.fen(lost).unwrap();
    f.expand_with(lost, &av2_chess::legal_moves(&lost_fen).unwrap());
    let into = f.edge_child(lost, "a6a5");
    f.closed(into, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(1), None, "g5f7");
    f.set_won_line(into, "g5f7");
    f.set(lost, |c| c.eval_cp = 9999);
    f.set_analysis(lost, r#"[{"move": "a6a5", "eval_cp": 9999, "mate": 1, "pv": ["a6a5", "g5f7"], "_budget": 128000000}]"#);
    if let Some(p) = passes {
        let r = f.g.put_blob(p.as_bytes()).unwrap();
        f.set_ext(lost, |e| e.passes = r);
    }
    (f, top, lost, into)
}

const FULL_PASS: &str = r#"[{"budget": 128000000, "lines": 1, "restricted": false, "showcase": true}]"#;

fn own_mate_run(host: &TestHost, dry_run: bool) -> Value {
    let cfg = own_mate::OwnMateConfig { dry_run, ..Default::default() };
    let pass = own_mate::OwnMatePass::new(cfg.clone());
    let metrics = JobMetrics::default();
    pass.run(&Ctx { host, stop: &AtomicBool::new(false), metrics: &metrics }, &cfg).unwrap()
}

#[test]
fn the_own_mate_pass_closes_a_stored_own_mate_and_climbs() {
    let (f, top, lost, _) = own_mate_graph(Some(FULL_PASS));
    let host = TestHost::new(f.g, true);
    let rep = own_mate_run(&host, false);
    assert_eq!(rep["lines"]["proven"], json!(1), "{rep}");
    assert_eq!(rep["lines"]["closed"], json!(1), "{rep}");
    let g = host.g();
    let c = g.core(lost);
    assert_eq!((c.status(), c.closure(), c.proof()), (Status::WhiteWin, Closure::MatePv, Proof::Engine));
    assert_eq!(c.mate(), Some(2));
    assert_eq!(c.best_move, Move::parse("a6a5").unwrap());
    assert_eq!((g.core(top).status(), g.core(top).closure()), (Status::WhiteWin, Closure::Minimax), "the closure climbs");
    assert_eq!(host.log().of_kind("OWN_MATE_CLOSED").len(), 1);
    // A second run finds nothing left to close.
    let again = own_mate_run(&host, false);
    assert_eq!(again["looked_at"], json!(0), "{again}");
}

#[test]
fn the_own_mate_dry_run_writes_nothing() {
    let (f, _, lost, _) = own_mate_graph(Some(FULL_PASS));
    let host = TestHost::new(f.g, true);
    let rep = own_mate_run(&host, true);
    assert_eq!(rep["lines"]["would_close"], json!(1), "{rep}");
    assert_eq!(rep["sample"][0]["line"], json!("a6a5 g5f7"));
    assert!(host.g().core(lost).is_open());
    assert!(host.inputs.lock().unwrap().is_empty(), "no writer input");
}

#[test]
fn the_own_mate_pass_leaves_a_restricted_or_unrecorded_search() {
    for (passes, why) in [
        (Some(r#"[{"budget": 128000000, "restricted": true, "showcase": true}]"#), "restricted"),
        (Some(r#"[{"budget": 128000000, "restricted": false, "showcase": false}]"#), "no_pass_record"),
        (None, "no_pass_record"),
    ] {
        let (f, _, lost, _) = own_mate_graph(passes);
        let host = TestHost::new(f.g, true);
        let rep = own_mate_run(&host, false);
        assert_eq!(rep["skipped"][why], json!(1), "{why}: {rep}");
        assert!(host.g().core(lost).is_open(), "{why}");
    }
}

#[test]
fn the_own_mate_pass_needs_the_mate_to_be_the_best_line() {
    let (mut f, _, lost, _) = own_mate_graph(Some(FULL_PASS));
    // A defence the search scored better for Black than the mate.
    f.set_analysis(
        lost,
        r#"[{"move": "a6a5", "eval_cp": 9999, "mate": 1, "pv": ["a6a5", "g5f7"], "_budget": 128000000},
            {"move": "e7e6", "eval_cp": 300, "pv": ["e7e6"]}]"#,
    );
    let host = TestHost::new(f.g, true);
    let rep = own_mate_run(&host, false);
    assert_eq!(rep["skipped"]["best_not_mated"], json!(1), "{rep}");
    assert!(host.g().core(lost).is_open());
}

#[test]
fn the_own_mate_pass_needs_the_child_closed_for_the_winner() {
    let (mut f, _, lost, into) = own_mate_graph(Some(FULL_PASS));
    f.set(into, |c| c.set_status(Status::Unknown, Closure::None, Proof::None));
    let host = TestHost::new(f.g, true);
    let rep = own_mate_run(&host, false);
    assert_eq!(rep["skipped"]["child_not_closed"], json!(1), "{rep}");
    assert!(host.g().core(lost).is_open());
}

/// jean, 30-Dec-2026: the positions of a list close without a proof here;
/// one whose line is another by now, a closed one and an unknown one do not.
#[test]
fn the_own_mate_pass_closes_the_positions_of_a_list() {
    let (f, top, lost, _) = own_mate_graph(Some(FULL_PASS));
    let (key, closed) = (hex_of(&f.g, lost), hex_of(&f.g, top));
    let host = TestHost::new(f.g, true);
    let run = |text: &str, dry_run| {
        let cfg = own_mate::OwnMateConfig { dry_run, file: Some("list".into()), ..Default::default() };
        let rows = own_mate::parse_list(text).unwrap();
        let ctx = Ctx { host: &host, stop: &AtomicBool::new(false), metrics: &JobMetrics::default() };
        own_mate::OwnMatePass::new(cfg.clone()).run_list(&ctx, &cfg, &rows).unwrap()
    };
    let good = format!("{key} a6a5,g5f7\n");
    assert_eq!(run(&format!("{key} a6a5,g5e6\n"), false)["lines"], json!({"another_line": 1}));
    assert_eq!(run(&good, true)["lines"], json!({"would_close": 1}));
    assert!(host.g().core(lost).is_open());
    let rep = run(&format!("{} a6a5\n{good}", "ab".repeat(32)), false);
    assert_eq!(rep["lines"], json!({"unknown": 1, "closed": 1}), "{rep}");
    assert_eq!((host.g().core(lost).status(), host.g().core(lost).mate()), (Status::WhiteWin, Some(2)));
    assert_eq!(run(&format!("{good}{closed} f3g5\n"), false)["lines"], json!({"not_open": 2}));
    assert!(own_mate::parse_list("xyz a6a5").is_err() && own_mate::parse_list(&key).is_err());
}

#[test]
fn the_own_mate_writer_checks_the_row_and_the_rule() {
    let (f, _, lost, into) = own_mate_graph(Some(FULL_PASS));
    let analysis = f.ext(lost).analysis;
    let host = TestHost::new(f.g, true);
    let input = |analysis| MaintInput::OwnMate {
        now: T0,
        pos: lost,
        child: into,
        line: vec!["a6a5".into(), "g5f7".into()],
        winner_white: true,
        analysis,
    };
    // A showcase other than the one the pass read: nothing.
    assert_eq!(host.submit(input(av2_model::BlobRef(analysis.0 + 999))).unwrap(), MaintOutput::OwnMate(false));
    // The rule off: nothing.
    host.state.lock().unwrap().1.own_mate = false;
    assert_eq!(host.submit(input(analysis)).unwrap(), MaintOutput::OwnMate(false));
    assert!(host.g().core(lost).is_open());
    host.state.lock().unwrap().1.own_mate = true;
    assert_eq!(host.submit(input(analysis)).unwrap(), MaintOutput::OwnMate(true));
    assert_eq!(host.g().core(lost).status(), Status::WhiteWin);
}
// ------------------------------------------------- the positions of a proof

/// jean's M<=16 (white to move), and the position before Black's ...Qf6.
const PROVED: &str = "rnb1kbnr/pppp1ppp/5q2/4p3/3P4/5N2/PPP1PPPP/RNBQKB1R w KQkq -";
const BEFORE: &str = "rnbqkbnr/pppp1ppp/8/4p3/3P4/5N2/PPP1PPPP/RNBQKB1R b KQkq -";

/// The proved position closed as its upload left it, in a tree where Black
/// has only that move before it; the upload's event is in the log.
fn proved() -> (TestHost, PosId, PosId) {
    proved_as(json!({"outcome": "closed", "margin_proved": true}))
}

fn proof_file() -> Vec<u8> {
    std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../av2-prepare/tests/fixtures/provari/jean-m16.pvr")).unwrap()
}

/// Puts every position of the proof into the tree, open and without moves.
fn all_there(host: &TestHost) {
    let l = av2_prepare::provari_walk::walk(&proof_file(), None, usize::MAX).unwrap().list(usize::MAX);
    host.edit(|g| {
        for r in &l.rows {
            av2_expand::get_or_create_position(g, &av2_expand::NewPosition::from_fen(&r.fen).unwrap(), None).unwrap();
        }
    });
}

/// The tree that had every position of the proof, after the writing.
fn whole() -> (TestGraph, PosId) {
    let (h, r, _) = proved();
    all_there(&h);
    write_proofs(&h, usize::MAX);
    (h.g(), r)
}

fn proved_as(mut event: Value) -> (TestHost, PosId, PosId) {
    let mut f = Fixture::new();
    f.pos(START);
    let (root, before) = (f.pos(&av2_chess::canonical_fen(PROVED)), f.pos(&av2_chess::canonical_fen(BEFORE)));
    f.edge(before, "d8f6", root);
    f.set(before, |c| c.set_flag(F_EXPANDED, true));
    f.closed(root, Status::WhiteWin, Closure::Solve, Proof::Provari, Some(31), None, "");
    let host = TestHost::new(f.g, true);
    let mut blob = av2_model::BlobRef(0);
    host.edit(|g| blob = g.put_blob(&proof_file()).unwrap());
    (event["key"], event["proof_blob"]) = (json!(hex_of(&host.g(), root)), json!(blob.0));
    host.log().push(T0, "PROVARI_ACCEPTED", event);
    (host, root, before)
}

fn write_proofs(host: &TestHost, most: usize) -> Value {
    let cfg = proof_positions::Config { most, ..Default::default() };
    let job = proof_positions::ProofPositions::new(cfg, None);
    let metrics = JobMetrics::default();
    job.run(&Ctx { host, stop: &AtomicBool::new(false), metrics: &metrics }).unwrap();
    host.log().of_kind(proof_positions::EVENT).pop().unwrap()
}

/// Every position below `root` is a win for White that its moves bear out;
/// how many there are with White to move.
fn check_proof(g: &TestGraph, root: PosId) -> usize {
    let (mut seen, mut stack, mut white) = (std::collections::HashSet::from([root]), vec![root], 0);
    while let Some(p) = stack.pop() {
        let c = g.core(p);
        assert_eq!((c.status(), c.closure(), c.proof()), (Status::WhiteWin, Closure::Solve, Proof::Provari));
        let mut edges = Vec::new();
        g.children(p, &mut edges);
        let kids: Vec<u16> = edges.iter().map(|e| g.core(e.child).mate().unwrap()).collect();
        if c.black_to_move() {
            let legal = av2_chess::legal_moves(&g.fen(p).unwrap()).unwrap();
            assert_eq!(edges.len(), legal.len());
            assert!(c.expanded());
            assert_eq!(c.mate(), kids.iter().max().map(|m| m + 1));
        } else {
            white += 1;
            assert!(edges.iter().all(|e| e.mv == c.best_move) && edges.len() <= 1);
            assert!(!c.best_move.is_none());
            assert!(kids.iter().all(|m| c.mate() == Some(m + 1)));
        }
        assert!(c.clock_slack <= 100, "a margin is known");
        stack.extend(edges.iter().map(|e| e.child).filter(|k| seen.insert(*k)));
    }
    white
}

#[test]
fn an_accepted_proof_writes_the_positions_the_tree_has() {
    let (host, root, _) = proved();
    all_there(&host);
    let n = host.g().len();
    let r = write_proofs(&host, usize::MAX);
    assert_eq!((&r["complete"], &r["accepted"], &r["conflicts"], &r["created"]), (&json!(true), &json!(1), &json!(0), &json!(0)), "{r}");
    assert_eq!(r["positions"], r["listed"]);
    let g = host.g();
    assert_eq!(json!(check_proof(&g, root)), r["winner_positions"]);
    assert_eq!((g.len(), g.core(root).mate()), (n, Some(31)));
}

/// The job reads each event once: a proof that comes after its first run is
/// written by the next one, and one with a receipt is not written again.
#[test]
fn a_later_proof_is_written_by_the_same_job() {
    let (host, _, _) = proved();
    let first = host.log().since("PROVARI_ACCEPTED", None, 0, i64::MAX).unwrap()[0].payload.clone();
    let job = proof_positions::ProofPositions::new(Default::default(), None);
    let metrics = JobMetrics::default();
    let run = || job.run(&Ctx { host: &host, stop: &AtomicBool::new(false), metrics: &metrics }).unwrap();
    let written = || host.log().of_kind(proof_positions::EVENT).len();
    assert!(run().starts_with("1 proofs written"));
    assert_eq!((run().as_str(), written()), ("0 proofs written", 1));
    let mut again = first.clone();
    let mut blob = av2_model::BlobRef(0);
    host.edit(|g| blob = g.put_blob(&proof_file()).unwrap());
    again["proof_blob"] = json!(blob.0);
    assert_ne!(first["proof_blob"], again["proof_blob"]);
    host.log().push(T0, "PROVARI_ACCEPTED", first);
    host.log().push(T0, "PROVARI_ACCEPTED", again);
    assert!(run().starts_with("1 proofs written"));
    assert_eq!((run().as_str(), written()), ("0 proofs written", 2));
}

/// Whoever uploaded a proof looks at the page: the operator's proofs, that
/// come by the ten thousand, wait, also when they came first.
#[test]
fn the_operator_s_proofs_are_written_last() {
    let (host, root, _) = proved_as(json!({"outcome": "closed", "margin_proved": true, "source": "operator"}));
    let key = hex_of(&host.g(), root);
    let push = |source: Option<&str>| {
        let mut blob = av2_model::BlobRef(0);
        host.edit(|g| blob = g.put_blob(&proof_file()).unwrap());
        let mut event = json!({"outcome": "unchanged", "margin_proved": true, "key": key, "proof_blob": blob.0});
        if let Some(s) = source {
            event["source"] = json!(s);
        }
        host.log().push(T0, "PROVARI_ACCEPTED", event);
        json!(blob.0)
    };
    let [operator, worker, upload] = [Some("operator"), Some("worker"), None].map(push);
    write_proofs(&host, usize::MAX);
    let order: Vec<Value> = host.log().of_kind(proof_positions::EVENT).iter().map(|r| r["proof_blob"].clone()).collect();
    assert_eq!((order.len(), &order[..2], &order[3]), (4, &[upload, worker][..], &operator));
}

/// Of the positions the tree lacks, only the longest line to the mate is
/// created.
#[test]
fn an_accepted_proof_creates_its_longest_line() {
    let (host, root, before) = proved();
    assert!(host.g().core(before).is_open());
    let n = host.g().len();
    let r = write_proofs(&host, usize::MAX);
    let (g, mut edges) = (host.g(), Vec::new());
    let (mut p, mut mate) = (root, 31);
    loop {
        let c = g.core(p);
        assert_eq!((c.status(), c.closure(), c.proof(), c.mate()), (Status::WhiteWin, Closure::Solve, Proof::Provari, Some(mate)));
        // A position with Black to move and one written reply is not expanded.
        assert!(!c.expanded());
        edges.clear();
        g.children(p, &mut edges);
        let Some(e) = edges.first() else { break };
        assert!(edges.len() == 1 && (c.black_to_move() || e.mv == c.best_move));
        (p, mate) = (e.child, mate - 1);
    }
    // The proof itself stops there: the move is a check, and every reply loses.
    assert!(mate <= 3 && !g.core(p).best_move.is_none(), "{mate}");
    let line = u64::from(31 - mate);
    assert_eq!((g.len(), &r["created"], &r["positions"]), (n + line, &json!(line), &json!(line + 1)), "{r}");
    assert!(r["listed"].as_u64().unwrap() > 1_000, "{r}");
    // The proof knows the margin its upload did not: the quiet move before
    // it now loses.
    assert_eq!((g.core(before).status(), g.core(before).mate()), (Status::WhiteWin, Some(32)));
    // The new positions are born closed: one receipt, not a closure each.
    assert_eq!(*host.closed.lock().unwrap(), [hex_of(&g, before)]);
    // Nothing is left to do.
    let n = host.inputs.lock().unwrap().len();
    write_proofs(&host, usize::MAX);
    assert_eq!(host.inputs.lock().unwrap().len(), n);
}

/// cz_eclipsia, 1-Jan-2027: the tree had positions of the proof, won by the
/// engine in more moves.  They took the proof's length and kept only the
/// engine's move, so the line on the page said M11 and then M15.
#[test]
fn the_line_on_the_page_follows_the_proof() {
    let (host, root, _) = proved();
    let whole = whole().0;
    let proof: Vec<PosId> = (0..whole.len()).map(PosId).filter(|&p| whole.core(p).proof() == Proof::Provari).collect();
    let keys: std::collections::HashSet<String> = proof.iter().map(|&p| hex_of(&whole, p)).collect();
    let mut there = Vec::new();
    host.edit(|g| {
        for &p in proof.iter().step_by(2) {
            let (fen, c) = (whole.fen(p).unwrap(), whole.core(p));
            let id = av2_expand::get_or_create_position(g, &av2_expand::NewPosition::from_fen(&fen).unwrap(), None).unwrap().0;
            let mate = c.mate().unwrap();
            if c.black_to_move() || mate <= 3 || id == root {
                continue;
            }
            // Another move of the engine, two moves longer.
            let other = av2_chess::legal_moves(&fen).unwrap().into_iter().find_map(|m| {
                let next = av2_chess::canonical_fen(&av2_chess::apply_move(&fen, &m).unwrap());
                let free = av2_chess::terminal_status(&next).unwrap().is_none() && !keys.contains(&av2_chess::key_of(&next).to_hex());
                free.then_some((m, next))
            });
            let (m, next) = other.unwrap();
            let child = av2_expand::get_or_create_position(g, &av2_expand::NewPosition::from_fen(&next).unwrap(), None).unwrap().0;
            let mv = av2_model::Move::parse(&m).unwrap();
            for (q, mate, best) in [(child, mate + 3, av2_model::Move::NONE), (id, mate + 4, mv)] {
                let mut c = g.core(q);
                c.set_status(Status::WhiteWin, Closure::MatePv, Proof::Engine);
                (c.mate_in, c.best_move) = (mate, best);
                g.put_core(q, c).unwrap();
            }
            g.set_children(id, &[av2_model::Edge { child, mv }]).unwrap();
            there.push((id, mate));
        }
    });
    assert!(there.len() > 50, "{}", there.len());
    let r = write_proofs(&host, usize::MAX);
    assert_eq!((&r["error"], &r["conflicts"]), (&Value::Null, &json!(0)), "{r}");
    let (g, mut edges) = (host.g(), Vec::new());
    for (p, mate) in there {
        let c = g.core(p);
        assert_eq!(c.mate(), Some(mate));
        edges.clear();
        g.children(p, &mut edges);
        let best = edges.iter().find(|e| e.mv == c.best_move).expect("its move is in the tree");
        assert_eq!((g.core(best.child).mate(), edges.len()), (Some(mate - 1), 2));
    }
    // From the root to where the proof stops: a check that every reply loses
    // to, or a mate in one.
    let end = proof_positions::stops(&g, root, Status::WhiteWin).unwrap();
    assert!(g.core(end).mate().unwrap() <= 3, "{:?} {r}", g.core(end).mate());
    assert!(r["lines"].as_u64().unwrap() > 0, "{r}");
}

/// The tree knows a shorter mate: the proof's line is not the one shown.
#[test]
fn a_proof_longer_than_the_known_mate_creates_nothing() {
    let (host, root, _) = proved();
    host.edit(|g| {
        let mut c = g.core(root);
        c.mate_in = 29;
        g.put_core(root, c).unwrap();
    });
    let n = host.g().len();
    let r = write_proofs(&host, usize::MAX);
    assert_eq!((host.g().len(), &r["created"], &r["positions"]), (n, &json!(0), &json!(1)), "{r}");
    assert_eq!(host.g().core(root).mate(), Some(29));
}

#[test]
fn a_large_proof_is_written_from_its_root_to_the_maximum() {
    let (host, root, _) = proved();
    all_there(&host);
    let r = write_proofs(&host, 200);
    assert_eq!(r["complete"], json!(false));
    let white = check_proof(&host.g(), root);
    assert!((100..=200).contains(&white), "{white}");
}

#[test]
fn a_proof_meets_the_positions_the_tree_has() {
    let (host, root, _) = proved();
    let whole = whole();
    // White's move and five of Black's replies to it, in the tree already.
    let mut edges = Vec::new();
    whole.0.children(whole.1, &mut edges);
    whole.0.children(edges[0].child, &mut edges);
    let mate = |e: &av2_model::Edge| whole.0.core(e.child).mate().unwrap();
    let long = (4..edges.len()).find(|&i| mate(&edges[i]) >= 3).unwrap();
    edges.swap(4, long);
    let shorter = mate(&edges[4]) - 2;
    let fens: Vec<String> = edges[..5].iter().map(|e| whole.0.fen(e.child).unwrap()).collect();
    let mut ids = Vec::new();
    host.edit(|g| {
        for f in &fens {
            ids.push(av2_expand::get_or_create_position(g, &av2_expand::NewPosition::from_fen(f).unwrap(), None).unwrap().0);
        }
        let mut c = g.core(ids[1]);
        c.set_status(Status::Draw, Closure::Minimax, Proof::Engine);
        g.put_core(ids[1], c).unwrap();
        // An engine's mate, longer than the proof's, with a margin nobody
        // proved, and one that is shorter.
        for (i, mate) in [(3, 401), (4, shorter)] {
            let mut c = g.core(ids[i]);
            c.set_status(Status::WhiteWin, Closure::MatePv, Proof::Engine);
            (c.mate_in, c.clock_slack) = (mate, 100);
            g.put_core(ids[i], c).unwrap();
        }
        let mut c = g.core(ids[2]);
        c.set_status(Status::WhiteWin, Closure::MatePv, Proof::AndOr);
        (c.mate_in, c.clock_slack) = (1, 99);
        g.put_core(ids[2], c).unwrap();
    });
    let r = write_proofs(&host, 1_000_000);
    let g = host.g();
    // An open one closes and says so; a shorter mate stays; a draw stays and
    // is named.
    assert_eq!((g.core(ids[0]).status(), g.core(ids[0]).proof()), (Status::WhiteWin, Proof::Provari));
    assert!(host.closed.lock().unwrap().contains(&hex_of(&g, ids[0])));
    assert_eq!((g.core(ids[1]).status(), g.core(ids[1]).closure()), (Status::Draw, Closure::Minimax));
    assert_eq!(r["conflict_keys"], json!([hex_of(&g, ids[1])]));
    assert_eq!((g.core(ids[2]).closure(), g.core(ids[2]).mate()), (Closure::MatePv, Some(1)));
    let (got, want) = (g.core(ids[3]), whole.0.core(id_of(&whole.0, &hex_of(&g, ids[3])).unwrap()));
    assert_eq!((got.closure(), got.proof(), got.mate(), got.slack()), (Closure::Solve, Proof::Provari, want.mate(), want.slack()));
    assert_eq!(g.core(root).status(), Status::WhiteWin);
    let kept = g.core(ids[4]);
    assert_eq!((kept.closure(), kept.proof(), kept.mate(), kept.slack()), (Closure::MatePv, Proof::Engine, Some(shorter), Some(100)));
    // The replies the tree lacks are not created: White's move has the four
    // and perhaps the longest, and is not expanded.
    edges.clear();
    g.children(ids[0], &mut edges);
    assert!((4..=5).contains(&edges.len()) && !g.core(ids[0]).expanded(), "{}", edges.len());
}

/// A proof too large to read writes the replies the tree has and the longest
/// line that provari names, also one that was left out before; a line that
/// cannot be read is said once.
#[test]
fn a_proof_too_large_to_read_writes_its_line() {
    let said: Value = serde_json::from_str(include_str!("../../../av2-prepare/tests/fixtures/provari/jean-m16.line.json")).unwrap();
    let run = |host: &TestHost, line: Option<Value>| {
        let cfg = proof_positions::Config { walk: 10, ..Default::default() };
        let mut job = proof_positions::ProofPositions::new(cfg, None);
        job.line = line.map(|v| Box::new(move |_: &[u8]| Ok(v.clone())) as proof_positions::LineOf);
        job.run(&Ctx { host, stop: &AtomicBool::new(false), metrics: &JobMetrics::default() }).unwrap();
        host.log().of_kind(proof_positions::EVENT)
    };
    let (host, root, _) = proved();
    let left = run(&host, None);
    assert!(left[0]["error"].as_str().unwrap().starts_with("more than 10 "), "{}", left[0]);
    assert_eq!(run(&host, None).len(), 1);
    // One reply is in the tree: its length comes too.
    let play = |fen: &str, san: &str| {
        let moves = av2_chess::legal_moves(fen).unwrap();
        let m = moves.into_iter().find(|m| av2_chess::san(fen, m).unwrap() == san.trim_end_matches(['+', '#'])).unwrap();
        av2_chess::apply_move(fen, &m).unwrap()
    };
    let last = said["defences"].as_array().unwrap().last().unwrap();
    let there = play(&play(&host.g().fen(root).unwrap(), said["move"].as_str().unwrap()), last[0].as_str().unwrap());
    host.edit(|g| {
        av2_expand::get_or_create_position(g, &av2_expand::NewPosition::from_fen(&there).unwrap(), None).unwrap();
    });
    let r = run(&host, Some(said.clone())).pop().unwrap();
    assert_eq!((&r["error"], &r["conflicts"], &r["complete"]), (&Value::Null, &json!(0), &json!(false)), "{r}");
    let g = host.g();
    let c = g.core(g.lookup(&av2_chess::key_of(&there).fingerprint()).unwrap());
    assert_eq!((c.status(), c.proof(), c.mate()), (Status::WhiteWin, Proof::Provari, Some(2 * last[1].as_u64().unwrap() as u16 - 1)));
    // The longest line, one ply less each time, down to a mate in one.
    let (mut p, mut mate, mut edges) = (root, 31, Vec::new());
    while mate > 1 {
        edges.clear();
        g.children(p, &mut edges);
        p = edges.iter().map(|e| e.child).max_by_key(|&k| g.core(k).mate()).unwrap();
        mate -= 1;
        let c = g.core(p);
        assert_eq!((c.status(), c.closure(), c.proof(), c.mate()), (Status::WhiteWin, Closure::Solve, Proof::Provari, Some(mate)));
        assert_eq!((c.slack(), c.best_move.is_none()), (Some(100 - mate as u8), mate % 2 == 0));
    }
    assert_eq!(run(&host, Some(said.clone())).len(), 2);

    let (host, _, _) = proved();
    let mut bad = said;
    bad["line"] = json!("1. a5");
    let r = run(&host, Some(bad.clone()));
    assert!(r[0]["error"].as_str().unwrap().starts_with("provari's line: a5 is not a move"), "{}", r[0]);
    assert_eq!(run(&host, Some(bad)).len(), 1);
}

/// A receipt from before the last change does not count for the proof of a
/// person, that comes after the new ones; it does for a worker's.
#[test]
fn a_proof_with_an_old_receipt_is_written_again() {
    let (host, root, _) = proved();
    let old = |host: &TestHost| {
        let blob = host.log().of_kind("PROVARI_ACCEPTED")[0]["proof_blob"].clone();
        host.log().push(T0, proof_positions::EVENT, json!({"proof_blob": blob, "created": 1112, "list": 2}));
        blob
    };
    let first = old(&host);
    all_there(&host);
    let mut blob = av2_model::BlobRef(0);
    host.edit(|g| blob = g.put_blob(&proof_file()).unwrap());
    let event = json!({"outcome": "unchanged", "key": hex_of(&host.g(), root), "proof_blob": blob.0, "source": "operator"});
    host.log().push(T0, "PROVARI_ACCEPTED", event);
    let r = write_proofs(&host, usize::MAX);
    assert_eq!((&r["list"], &r["created"], &r["proof_blob"]), (&json!(3), &json!(0), &first), "{r}");
    let order: Vec<Value> = host.log().of_kind(proof_positions::EVENT).iter().map(|r| r["proof_blob"].clone()).collect();
    assert_eq!(order, [first.clone(), json!(blob.0), first]);
    check_proof(&host.g(), root);

    let (host, _, _) = proved_as(json!({"outcome": "closed", "margin_proved": true, "source": "worker"}));
    old(&host);
    write_proofs(&host, usize::MAX);
    assert_eq!(host.log().of_kind(proof_positions::EVENT).len(), 1);
}

/// What the tree has already does not go to the writer again: a second proof
/// of the same position is one row, its own.
#[test]
fn the_writer_gets_only_the_rows_that_change_something() {
    let (host, root, _) = proved();
    all_there(&host);
    let parts = || host.inputs.lock().unwrap().iter().filter(|i| i.starts_with("ProofRows")).count();
    let r = write_proofs(&host, usize::MAX);
    assert_eq!(r["settled"], json!(0), "{r}");
    let (before, first) = (host.g(), parts());
    assert!(first > 1, "{first}");
    let again = |host: &TestHost| {
        let mut event = host.log().of_kind("PROVARI_ACCEPTED")[0].clone();
        let mut blob = av2_model::BlobRef(0);
        host.edit(|g| blob = g.put_blob(&proof_file()).unwrap());
        event["proof_blob"] = json!(blob.0);
        host.log().push(T0, "PROVARI_ACCEPTED", event);
        write_proofs(host, usize::MAX)
    };
    let r = again(&host);
    assert_eq!((r["settled"].as_u64().unwrap() + 1, parts()), (r["positions"].as_u64().unwrap(), first + 1), "{r}");
    assert_eq!((&r["created"], &r["closed"], &r["improved"]), (&json!(0), &json!(0), &json!(0)), "{r}");
    let g = host.g();
    assert!((0..g.len()).all(|p| g.core(PosId(p)) == before.core(PosId(p))));
    // One that opened again is written, and nothing else.
    let mut edges = Vec::new();
    g.children(root, &mut edges);
    let reply = edges[0].child;
    host.edit(|g| {
        let mut c = g.core(reply);
        c.set_status(Status::Unknown, Closure::None, Proof::None);
        g.put_core(reply, c).unwrap();
    });
    let r = again(&host);
    assert_eq!((r["settled"].as_u64().unwrap() + 2, &r["closed"]), (r["positions"].as_u64().unwrap(), &json!(1)), "{r}");
    assert_eq!(host.g().core(reply).status(), Status::WhiteWin);
}

/// Small proofs are written several at a time, large ones too while their
/// positions fit and two threads are left for the small ones; each of them
/// once, also when one cannot be written.
#[test]
fn several_proofs_are_written_at_a_time() {
    let most_at_once = |positions: u64| {
        let (host, root, _) = proved_as(json!({"outcome": "closed", "margin_proved": true, "positions": positions}));
        for _ in 0..5 {
            let mut blob = av2_model::BlobRef(0);
            host.edit(|g| blob = g.put_blob(&proof_file()).unwrap());
            let key = hex_of(&host.g(), root);
            let event = json!({"outcome": "unchanged", "margin_proved": true, "key": key, "proof_blob": blob.0, "positions": positions});
            host.log().push(T0, "PROVARI_ACCEPTED", event);
        }
        // Every proof is too large to walk, and its line takes a while.
        let cfg = proof_positions::Config { walk: 10, at_once: 5, ..Default::default() };
        let mut job = proof_positions::ProofPositions::new(cfg, None);
        let (now, most) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let (n, m) = (now.clone(), most.clone());
        job.line = Some(Box::new(move |_: &[u8]| {
            m.fetch_max(n.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(100));
            n.fetch_sub(1, Ordering::SeqCst);
            Err("no line".into())
        }));
        let said = job.run(&Ctx { host: &host, stop: &AtomicBool::new(false), metrics: &JobMetrics::default() }).unwrap();
        assert!(said.starts_with("6 proofs written"), "{said}");
        let receipts = host.log().of_kind(proof_positions::EVENT);
        let blobs: std::collections::HashSet<u64> = receipts.iter().map(|r| r["proof_blob"].as_u64().unwrap()).collect();
        assert_eq!((receipts.len(), blobs.len()), (6, 6));
        assert_eq!(host.log().of_kind(proof_positions::STARTED).len(), if positions > 100_000 { 12 } else { 0 });
        most.load(Ordering::SeqCst)
    };
    assert_eq!([2_000, 200_000, 2_000_000, 3_000_000].map(most_at_once), [5, 3, 2, 1]);
}

#[test]
fn a_proof_cut_by_a_restart_starts_again() {
    let (host, root, _) = proved();
    all_there(&host);
    let job = proof_positions::ProofPositions::new(Default::default(), None);
    // Stops after a few parts.
    struct Cut<'a>(&'a TestHost, AtomicU64);
    impl Host for Cut<'_> {
        fn read(&self, f: &mut dyn FnMut(&dyn GraphRead)) {
            self.0.read(f)
        }
        fn submit(&self, i: MaintInput) -> Result<MaintOutput, String> {
            self.0.submit(i)
        }
        fn log(&self) -> Option<&dyn EventLog> {
            self.0.log.as_ref().map(|l| l as &dyn EventLog)
        }
        fn now_ms(&self) -> i64 {
            self.0.now_ms()
        }
        fn sleep(&self, _: Duration, stop: &AtomicBool) -> bool {
            if self.1.fetch_add(1, Ordering::SeqCst) == 5 {
                stop.store(true, Ordering::SeqCst);
            }
            !stop.load(Ordering::SeqCst)
        }
    }
    let (cut, metrics) = (Cut(&host, AtomicU64::new(0)), JobMetrics::default());
    assert!(job.run(&Ctx { host: &cut, stop: &AtomicBool::new(false), metrics: &metrics }).is_err());
    assert!(host.log().of_kind(proof_positions::EVENT).is_empty());
    let g = host.g();
    let open = (0..g.len()).filter(|&p| g.core(PosId(p)).is_open()).count() as u64;
    assert!((1_000..g.len() - 10).contains(&open), "{open} of {}", g.len());
    let r = write_proofs(&host, 1_000_000);
    assert_eq!(json!(check_proof(&host.g(), root)), r["winner_positions"]);
}

#[test]
fn a_proof_that_cannot_be_walked_is_not_tried_again() {
    let (host, root, _) = proved();
    host.log().push(T0, "PROVARI_ACCEPTED", json!({"key": hex_of(&host.g(), root), "proof_blob": 999_999}));
    write_proofs(&host, 10);
    let receipts = host.log().of_kind(proof_positions::EVENT);
    assert_eq!(receipts.len(), 2, "{receipts:?}");
    assert!(receipts[1]["error"].is_string(), "{}", receipts[1]);
    write_proofs(&host, 10);
    assert_eq!(host.log().of_kind(proof_positions::EVENT).len(), 2);
}

#[test]
fn a_proof_against_a_proven_result_writes_nothing() {
    let (host, root, _) = proved();
    let mut edges = Vec::new();
    let (whole, r) = whole();
    whole.children(r, &mut edges);
    whole.children(edges[0].child, &mut edges);
    let fen = whole.fen(edges.last().unwrap().child).unwrap();
    let mut id = root;
    host.edit(|g| {
        id = av2_expand::get_or_create_position(g, &av2_expand::NewPosition::from_fen(&fen).unwrap(), None).unwrap().0;
        let mut c = g.core(id);
        c.set_status(Status::BlackWin, Closure::Solve, Proof::AndOr);
        g.put_core(id, c).unwrap();
    });
    let n = host.g().len();
    let r = write_proofs(&host, 1_000_000);
    assert_eq!((&r["conflicts"], &r["conflict_keys"]), (&json!(1), &json!([hex_of(&host.g(), id)])), "{r}");
    assert!(r["error"].is_string());
    assert_eq!(host.g().len(), n);
}

/// A proven result that lands while the proof is written stops it there.
#[test]
fn a_proven_result_against_a_proof_stops_its_writing() {
    struct Lands<'a>(&'a TestHost, AtomicU64, String);
    impl Host for Lands<'_> {
        fn read(&self, f: &mut dyn FnMut(&dyn GraphRead)) {
            self.0.read(f)
        }
        fn submit(&self, i: MaintInput) -> Result<MaintOutput, String> {
            if matches!(i, MaintInput::ProofRows { .. }) && self.1.fetch_add(1, Ordering::SeqCst) == 2 {
                self.0.edit(|g| {
                    let new = av2_expand::NewPosition::from_fen(&self.2).unwrap();
                    let id = av2_expand::get_or_create_position(g, &new, None).unwrap().0;
                    let mut c = g.core(id);
                    c.set_status(Status::BlackWin, Closure::Solve, Proof::AndOr);
                    g.put_core(id, c).unwrap();
                });
            }
            self.0.submit(i)
        }
        fn log(&self) -> Option<&dyn EventLog> {
            self.0.log.as_ref().map(|l| l as &dyn EventLog)
        }
        fn now_ms(&self) -> i64 {
            self.0.now_ms()
        }
        fn sleep(&self, d: Duration, stop: &AtomicBool) -> bool {
            self.0.sleep(d, stop)
        }
    }
    let ((whole, r), mut edges) = (whole(), Vec::new());
    whole.children(r, &mut edges);
    let above = whole.fen(edges[0].child).unwrap();
    whole.children(edges[0].child, &mut edges);
    // The reply with the longest win is written last.
    let longest = edges[1..].iter().map(|e| e.child).max_by_key(|k| whole.core(*k).mate()).unwrap();
    let fen = whole.fen(longest).unwrap();
    let (host, _, _) = proved();
    all_there(&host);
    let job = proof_positions::ProofPositions::new(Default::default(), None);
    let (lands, metrics) = (Lands(&host, AtomicU64::new(0), fen.clone()), JobMetrics::default());
    job.run(&Ctx { host: &lands, stop: &AtomicBool::new(false), metrics: &metrics }).unwrap();
    let (g, r) = (host.g(), host.log().of_kind(proof_positions::EVENT).pop().unwrap());
    let at = |f: &str| g.lookup(&av2_expand::NewPosition::from_fen(f).unwrap().key.fingerprint());
    assert_eq!((&r["conflicts"], &r["conflict_keys"]), (&json!(1), &json!([hex_of(&g, at(&fen).unwrap())])), "{r}");
    assert!(r["error"].is_string() && r["written"].as_u64().unwrap() > 500, "{r}");
    assert_eq!(g.core(at(&fen).unwrap()).status(), Status::BlackWin);
    // White's move, which needs an answer to that reply, is not written.
    assert!(g.core(at(&above).unwrap()).is_open());
}

/// An upload that improved an engine's closure kept its margin (until
/// 23-Dec-2026): the proof's own replaces it.  A margin another proof gave
/// stays.
#[test]
fn the_margin_of_the_proofs_own_position_is_the_proofs() {
    let (host, root, _) = proved();
    write_proofs(&host, 1_000_000);
    let want = host.g().core(root).slack().unwrap();
    assert!(want < 100, "{want}");
    for (event, want) in [(json!({"outcome": "improved"}), want), (json!({"outcome": "improved", "margin_proved": true}), 100)] {
        let (host, root, _) = proved_as(event);
        host.edit(|g| {
            let mut c = g.core(root);
            c.clock_slack = 100;
            g.put_core(root, c).unwrap();
        });
        write_proofs(&host, 1_000_000);
        assert_eq!(host.g().core(root).slack(), Some(want));
    }
}

#[test]
fn a_walk_that_never_ends_is_given_up() {
    let (host, _, _) = proved();
    let blob = host.log().of_kind("PROVARI_ACCEPTED")[0]["proof_blob"].clone();
    for _ in 0..proof_positions::TRIES {
        host.log().push(T0, proof_positions::STARTED, json!({"proof_blob": blob}));
    }
    let r = write_proofs(&host, 1_000_000);
    assert!(r["error"].as_str().unwrap().contains("never ended"), "{r}");
    // Walks that ended do not count, whatever cut the writing after them.
    let (host, _, _) = proved();
    for _ in 0..proof_positions::TRIES {
        host.log().push(T0, proof_positions::STARTED, json!({"proof_blob": blob}));
        host.log().push(T0, proof_positions::STARTED, json!({"proof_blob": blob, "ended": true}));
    }
    let r = write_proofs(&host, 1_000_000);
    assert_eq!(r["complete"], json!(true), "{r}");
}

// ------------------------------------------------------ mate length tables

/// A queen ending the tables closed without a length, and the position before
/// it: the pass gives both theirs.
#[test]
fn the_length_pass_measures_what_the_tables_closed() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../av2-tb/tests/varibases");
    let t = av2_tb::varibases::Lengths::open(std::path::Path::new(dir)).unwrap();
    let mut f = Fixture::new();
    let top = f.pos("7k/8/8/8/8/8/8/KQ6 b - - 0 1");
    let fen = f.g.fen(top).unwrap();
    f.expand_with(top, &av2_chess::legal_moves(&fen).unwrap());
    let mut kids = Vec::new();
    f.g.children(top, &mut kids);
    let mut longest = 0;
    for k in &kids {
        let fen = f.g.fen(k.child).unwrap();
        longest = longest.max(t.mate(&fen).unwrap());
        f.closed(k.child, Status::WhiteWin, Closure::Tb, Proof::None, None, None, "");
    }
    f.closed(top, Status::WhiteWin, Closure::Minimax, Proof::AndOr, None, None, "");
    assert_eq!(Some(longest + 1), t.mate(&fen), "one ply more than its longest answer");
    let (n, tables) = (kids.len() as u64, std::sync::Arc::new(t));
    let host = TestHost::new(f.g, true);
    let run = |dry: bool| {
        let (stop, metrics) = (AtomicBool::new(false), JobMetrics::default());
        table_lengths::TableLengths::new(tables.clone()).run(&Ctx { host: &host, stop: &stop, metrics: &metrics }, dry).unwrap()
    };
    let r = run(true);
    assert_eq!((&r["to_write"], &r["written"], &r["another_winner"]), (&json!(n), &json!(0), &json!(0)), "{r}");
    assert_eq!(run(false)["written"], json!(n));
    let g = host.g();
    for k in &kids {
        assert_eq!(g.core(k.child).mate(), tables.mate(&g.fen(k.child).unwrap()));
    }
    assert_eq!(g.core(top).mate(), Some(longest + 1), "the length climbs");
    drop(g);
    assert_eq!(run(false)["to_write"], json!(0), "nothing left");
}

// ------------------------------------------------- our own tables of endings

/// The pass closes the positions on the list that the tables decide, and what
/// follows from them through a capture.  The tables give no margin for the
/// fifty moves, so a quiet move does not carry the win up, as with Syzygy's
/// 6 men: the position before it has as many men and its own line on the list.
#[test]
fn the_own_tables_close_their_open_positions() {
    let t = av2_tb::sure::Sure::new("KQvK", "/").unwrap();
    t.make(&av2_tb::Tablebases::open::<&str>(&[]), 2);
    let dir = std::env::temp_dir().join(format!("av2-own-tables-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    t.write(&mut std::fs::File::create(dir.join("KQvK_-.sure")).unwrap()).unwrap();
    let own = std::sync::Arc::new(av2_tb::sure::SureSet::open(&dir).unwrap());
    // Syzygy "holds" 2 men here, so that 3 are ours.
    let tables = av2_prepare::tb::ServerTables::new(|_: &str, _: usize| None, 2).with_own(Some(own.clone()));
    let mut f = Fixture::new();
    let top = f.pos("7k/8/8/8/8/8/8/KQ6 b - - 0 1");
    let fen = f.g.fen(top).unwrap();
    f.expand_with(top, &av2_chess::legal_moves(&fen).unwrap());
    let before = f.pos("7k/3p4/8/8/3R4/8/8/KQ6 w - - 0 1");
    // The fixture's own moves do not explode.
    assert_eq!(av2_chess::apply_move(&f.g.fen(before).unwrap(), "d4d7").unwrap(), fen);
    f.edge(before, "d4d7", top);
    let other = f.pos("7k/8/8/8/8/8/8/KR6 w - - 0 1");
    let mut kids = Vec::new();
    f.g.children(top, &mut kids);
    let fens: Vec<String> = kids.iter().map(|k| f.g.fen(k.child).unwrap()).collect();
    assert!(fens.len() == 2 && fens.iter().all(|x| own.white_wins(x)), "the queen guards h7: {fens:?}");
    let list = dir.join(own_tables::LIST);
    let absent = "7k/8/8/8/8/8/Q7/K7 w - - 0 1";
    std::fs::write(&list, format!("{};+3\n{}\n{absent}\n", fens.join("\n"), f.g.fen(other).unwrap())).unwrap();
    let host = TestHost::new(f.g, true);
    let job = own_tables::OwnTables::new(std::sync::Arc::new(tables), list.clone());
    let run = |dry: bool| {
        let (stop, metrics) = (AtomicBool::new(false), JobMetrics::default());
        job.run(&Ctx { host: &host, stop: &stop, metrics: &metrics }, dry, std::time::Duration::ZERO).unwrap()
    };
    let r = run(true);
    assert_eq!(
        (&r["to_close"], &r["closed_now"], &r["tables_do_not_know"], &r["not_in_the_tree"]),
        (&json!(2), &json!(0), &json!(1), &json!(1)),
        "{r}"
    );
    assert!(host.g().core(top).is_open(), "a dry run writes nothing");
    assert_eq!(run(false)["closed_now"], json!(2));
    let g = host.g();
    for k in &kids {
        assert_eq!((g.core(k.child).status(), g.core(k.child).closure(), g.core(k.child).mate()), (Status::WhiteWin, Closure::Tb, None));
    }
    assert!(g.core(top).is_open() && g.core(other).is_open());
    drop(g);
    // With its own line it closes, and Rxd7, which leads to it, wins too.
    std::fs::write(&list, format!("{}\n{fen}\n", fens.join("\n"))).unwrap();
    let r = run(false);
    assert_eq!((&r["closed_before"], &r["closed_now"]), (&json!(2), &json!(1)), "{r}");
    let g = host.g();
    assert_eq!((g.core(top).status(), g.core(top).closure()), (Status::WhiteWin, Closure::Tb));
    assert_eq!((g.core(before).status(), g.core(before).closure()), (Status::WhiteWin, Closure::Minimax));
    drop(g);
    drop((job, own));
    std::fs::remove_dir_all(&dir).unwrap();
}

// ------------------------------------------------- the quick looks' mates

/// jean_heibig, 29-Dec-2026: a mate that a quick look saw closes its position
/// once it is proven, without a position for each move of the line, and the
/// position before it closes when all its replies are done.
#[test]
fn the_mates_of_the_quick_looks_close_their_positions() {
    let mut f = Fixture::new();
    // Every reply loses to Qxh7, which explodes next to the king.
    let top = f.pos("7k/p6p/7P/8/8/8/8/KQ6 b - - 0 1");
    f.expand_with(top, &av2_chess::legal_moves(&f.g.fen(top).unwrap()).unwrap());
    let mut kids = Vec::new();
    f.g.children(top, &mut kids);
    assert_eq!(kids.len(), 3, "a6, a5 and Kg8");
    // The same the other way round, with White to move: a mate in 2 plies.
    let lost = f.pos("kq6/8/8/8/8/7p/P6P/7K w - - 0 1");
    let dir = std::env::temp_dir().join(format!("av2-look-mates-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("mates.txt");
    let host = TestHost::new(f.g, true);
    let before = host.g().len();
    let mut job = look_mates::LookMates::open(&dir).unwrap();
    let step = |job: &mut look_mates::LookMates| {
        let (stop, metrics) = (AtomicBool::new(false), JobMetrics::default());
        job.step(&Ctx { host: &host, stop: &stop, metrics: &metrics }, Duration::ZERO).unwrap()
    };
    assert_eq!(step(&mut job), None, "no file yet");
    let [a, b, c] = [kids[0].child.0, kids[1].child.0, kids[2].child.0];
    // A mate, a move that is none, a position that does not exist, and a line
    // that is still being written.
    std::fs::write(&file, format!("{a} b1h7\n{b} b1b2\n999999 b1h7\n{c} b1h")).unwrap();
    assert_eq!(step(&mut job), Some(look_mates::Step { lines: 3, closed: 1, not_open: 1, not_proven: 1 }));
    assert_eq!(step(&mut job), None, "the last line has no end yet");
    let g = host.g();
    let won = g.core(PosId(a));
    assert_eq!((won.status(), won.closure(), won.proof(), won.mate()), (Status::WhiteWin, Closure::MatePv, Proof::AndOr, Some(1)));
    assert_eq!((won.best_move, av2_closure::won_line_text(&g, PosId(a))), (Move::parse("b1h7").unwrap(), "b1h7".to_string()));
    assert!([PosId(b), PosId(c), top].iter().all(|p| g.core(*p).is_open()));
    drop(g);
    std::fs::write(&file, format!("{a} b1h7\n{b} b1b2\n999999 b1h7\n{c} b1h7\n{a} b1h7\n{b} b1h7\n{} a2a3 b8h2\n", lost.0)).unwrap();
    // It goes on where it was, also after a restart.
    let mut job = look_mates::LookMates::open(&dir).unwrap();
    assert_eq!(step(&mut job), Some(look_mates::Step { lines: 4, closed: 3, not_open: 1, not_proven: 0 }));
    assert_eq!(step(&mut job), None);
    let g = host.g();
    assert_eq!((g.core(top).status(), g.core(top).closure(), g.core(top).mate()), (Status::WhiteWin, Closure::Minimax, Some(2)));
    assert_eq!((g.core(lost).status(), g.core(lost).proof(), g.core(lost).mate()), (Status::BlackWin, Proof::AndOr, Some(2)));
    assert_eq!(g.len(), before, "no position for the moves of a line");
    drop(g);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// seaside_cliff, 29-Dec-2026: a provari proof gave this position M52 and an
/// engine later found a mate in 9 below it.  The pass shortens it, and the
/// position before it, whose replies had come in one by one.  Also when the
/// proof gave the reply no length: one pass is enough.
#[test]
fn the_proof_length_pass_shows_the_shorter_mates() {
    for had in [Some(103), None] {
        shows_the_shorter_mates(had);
    }
}

fn shows_the_shorter_mates(had: Option<u16>) {
    let mut f = Fixture::new();
    let above = f.pos("7k/8/8/8/8/8/8/KQ6 b - - 0 1");
    let replies = av2_chess::legal_moves(&f.g.fen(above).unwrap()).unwrap();
    f.expand_with(above, &replies);
    let mut kids = Vec::new();
    f.g.children(above, &mut kids);
    let (m52, others) = (kids[0].child, &kids[1..]);
    for k in others {
        f.closed(k.child, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(13), Some(90), "");
    }
    let first = av2_chess::legal_moves(&f.g.fen(m52).unwrap()).unwrap()[0].clone();
    let m9 = f.child(m52, &first);
    f.closed(m9, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(16), Some(90), "");
    f.closed(m52, Status::WhiteWin, Closure::Solve, Proof::Provari, had, Some(20), "");
    f.closed(above, Status::WhiteWin, Closure::Solve, Proof::Provari, Some(104), Some(20), "");
    let mut c = f.g.core(above);
    c.set_flag(F_EXPANDED, false);
    f.g.put_core(above, c).unwrap();
    let host = TestHost::new(f.g, true);
    let run = |dry: bool| {
        let (stop, metrics) = (AtomicBool::new(false), JobMetrics::default());
        proof_lengths::ProofLengths::run(&Ctx { host: &host, stop: &stop, metrics: &metrics }, dry).unwrap()
    };
    let r = run(true);
    assert_eq!((&r["proofs"], &r["to_shorten"], &r["all_moves_there"]), (&json!(2), &json!(2), &json!(1)), "{r}");
    assert_eq!(host.g().core(m52).mate(), had, "a dry run writes nothing");
    run(false);
    let g = host.g();
    assert_eq!((g.core(m52).mate(), g.core(above).mate(), g.core(above).expanded()), (Some(17), Some(18), true));
    for p in [m52, above] {
        let c = g.core(p);
        assert_eq!((c.status(), c.closure(), c.proof()), (Status::WhiteWin, Closure::Solve, Proof::Provari));
    }
    if had.is_some() {
        assert_eq!(av2_rules::read::proof_length(&g, m52, &g.core(m52)), had, "the proof keeps its own");
    }
    drop(g);
    assert_eq!(run(false)["to_shorten"], json!(0), "nothing left");
}

/// Without all its replies in the tree the loser keeps the proof's length.
#[test]
fn the_proof_length_pass_waits_for_every_reply() {
    let mut f = Fixture::new();
    let above = f.pos("7k/8/8/8/8/8/8/KQ6 b - - 0 1");
    let first = av2_chess::legal_moves(&f.g.fen(above).unwrap()).unwrap()[0].clone();
    let kid = f.child(above, &first);
    f.closed(kid, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(13), Some(90), "");
    f.closed(above, Status::WhiteWin, Closure::Solve, Proof::Provari, Some(104), Some(20), "");
    let host = TestHost::new(f.g, true);
    let (stop, metrics) = (AtomicBool::new(false), JobMetrics::default());
    let r = proof_lengths::ProofLengths::run(&Ctx { host: &host, stop: &stop, metrics: &metrics }, false).unwrap();
    assert_eq!((&r["proofs"], &r["to_shorten"]), (&json!(1), &json!(0)), "{r}");
    assert_eq!(host.g().core(above).mate(), Some(104));
}
