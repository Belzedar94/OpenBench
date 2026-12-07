//! The cut-over import of v1's live queue (docs/queue.md section 15).
//!
//! At the switch v1's writers are stopped and the follower has drained; what
//! v1 still holds in its queue tables (PENDING and LEASED tasks, waiting USER
//! requests and their backers, CANCELLED rows, the hour of served rows, the
//! proof tasks, the people tables the lease reads, the community backlogs)
//! must become v2's queue, or every pending request vanishes.  This module
//! reads the CSV files `deploy/scripts/v1-queue-export.sql` writes (or the
//! same tables from `sql/export.sql`), maps position keys to v2 ids and
//! builds the `QueueState`; `av2-queue-import` (av2-server) logs it.
//!
//! Files (all optional except `analysistask_queue.csv`; a missing one imports
//! nothing of its kind and says so in the report):
//!
//! | file | rows |
//! |---|---|
//! | `analysistask_queue.csv` | PENDING, LEASED, CANCELLED, and COMPLETED rows completed within the hour |
//! | `analysistask_current.csv` | COMPLETED rows that never searched (absorbed); kept when `generation >= visits` (revivable, slot holders) |
//! | `solvetask.csv` | every SolveTask (the arms exclude by finished rows too) |
//! | `workerping.csv`, `contributorpref.csv`, `workerserving.csv` | people tables the lease reads |
//! | `backlogitem.csv`, `backlogsubscription.csv` | community backlogs |
//! | `arm_searched.csv`, `arm_created.csv`, `state/` | arms' memory: [`crate::queue_seed`] |
//!
//! Times are epoch milliseconds or Postgres timestamps (`2026-11-30
//! 08:20:45.12+00`); booleans `t`/`f`; `also_requested_by` is JSON.
//!
//! LEASED rows are imported as they are, lease token included: a worker
//! holding a v1 lease heartbeats and submits against the same row on v2, and
//! one that went away is recycled by the lease expiry (Q-2.7) like any other.

use crate::queue_seed::{SeedReport, iso_ms, seed_arms};
use av2_queue::{
    BacklogItem, BacklogSub, ItemState, Ms, Ping, Pref, QueueState, ServeOrder, Serving, SolveState, SolveTask, Source, TState, Task,
    WorkerMode,
};
use std::collections::BTreeMap;
use std::path::Path;

/// Counts of one import, by file and by (state, source).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImportReport {
    /// v1 rows read per file (before any filter).
    pub read: BTreeMap<String, u64>,
    /// Rows imported per file.
    pub imported: BTreeMap<String, u64>,
    /// Rows whose position key is not in the store, per file.
    pub unknown_position: BTreeMap<String, u64>,
    /// Rows left out on purpose per file (absorbed rows below the visits).
    pub filtered: BTreeMap<String, u64>,
    /// Files not present.
    pub missing_files: Vec<String>,
    /// v1 task rows read by `STATE/SOURCE` (queue file only) and the same
    /// for the imported tasks.
    pub v1_tasks: BTreeMap<String, u64>,
    pub imported_tasks: BTreeMap<String, u64>,
    /// The arms' memory (`queue_seed`).
    pub seed: SeedReport,
}

impl ImportReport {
    fn add(m: &mut BTreeMap<String, u64>, k: &str) {
        *m.entry(k.to_string()).or_default() += 1;
    }
    /// The queue rows of v1 that did not reach v2 (unknown positions), the
    /// number the cut-over refuses to go on with unless told.
    pub fn lost_live(&self) -> u64 {
        self.v1_tasks.iter().filter(|(k, _)| k.starts_with("PENDING/") || k.starts_with("LEASED/")).map(|(_, v)| v).sum::<u64>()
            - self.imported_tasks.iter().filter(|(k, _)| k.starts_with("PENDING/") || k.starts_with("LEASED/")).map(|(_, v)| v).sum::<u64>()
    }
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "read": self.read, "imported": self.imported, "unknown_position": self.unknown_position,
            "filtered": self.filtered, "missing_files": self.missing_files,
            "v1_tasks": self.v1_tasks, "imported_tasks": self.imported_tasks, "lost_live": self.lost_live(),
            "seed": {
                "arm_searched": self.seed.arm_searched, "arm_searched_missing": self.seed.arm_searched_missing,
                "arm_created": self.seed.arm_created, "sweep_keys": self.seed.sweep_keys, "sweep_missing": self.seed.sweep_missing,
                "sweep_cursor": self.seed.sweep_cursor, "repair_cursor": self.seed.repair_cursor,
                "autosolve_cursor": self.seed.autosolve_cursor,
            },
        })
    }
}

/// Epoch milliseconds of a v1 time field: empty = `None`; an integer is
/// already milliseconds; else a Postgres / ISO timestamp with any offset
/// form (`+00`, `+0000`, `+00:00`, `Z`).
pub fn ms_of(s: &str) -> Result<Option<Ms>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    if let Ok(n) = s.parse::<i64>() {
        return Ok(Some(n));
    }
    let b = s.as_bytes();
    let n = b.len();
    let norm = if n >= 3 && (b[n - 3] == b'+' || b[n - 3] == b'-') && b[n - 2..].iter().all(u8::is_ascii_digit) {
        format!("{s}:00")
    } else if n >= 5 && (b[n - 5] == b'+' || b[n - 5] == b'-') && b[n - 4..].iter().all(u8::is_ascii_digit) && n > 19 {
        format!("{}:{}", &s[..n - 2], &s[n - 2..])
    } else {
        s.to_string()
    };
    iso_ms(&norm).map(Some).ok_or_else(|| format!("time {s:?}"))
}

fn bool_of(s: &str) -> bool {
    matches!(s.trim(), "t" | "true" | "True" | "1")
}

struct Csv {
    rdr: csv::Reader<std::fs::File>,
    cols: BTreeMap<String, usize>,
    name: String,
}

impl Csv {
    fn open(dir: &Path, name: &str, report: &mut ImportReport) -> Result<Option<Csv>, String> {
        let p = dir.join(name);
        if !p.exists() {
            report.missing_files.push(name.to_string());
            return Ok(None);
        }
        let mut rdr = csv::Reader::from_path(&p).map_err(|e| format!("{name}: {e}"))?;
        let cols = rdr.headers().map_err(|e| format!("{name}: {e}"))?.iter().enumerate().map(|(i, c)| (c.to_string(), i)).collect();
        Ok(Some(Csv { rdr, cols, name: name.to_string() }))
    }
    fn rows(&mut self, mut f: impl FnMut(&Row<'_>) -> Result<(), String>) -> Result<u64, String> {
        let mut rec = csv::StringRecord::new();
        let mut n = 0u64;
        while self.rdr.read_record(&mut rec).map_err(|e| format!("{}: {e}", self.name))? {
            n += 1;
            f(&Row { rec: &rec, cols: &self.cols }).map_err(|e| format!("{} row {n}: {e}", self.name))?;
        }
        Ok(n)
    }
}

struct Row<'a> {
    rec: &'a csv::StringRecord,
    cols: &'a BTreeMap<String, usize>,
}

impl Row<'_> {
    fn s(&self, k: &str) -> &str {
        self.cols.get(k).and_then(|&i| self.rec.get(i)).unwrap_or("")
    }
    fn has(&self, k: &str) -> bool {
        self.cols.contains_key(k)
    }
    fn u(&self, k: &str) -> Result<u64, String> {
        let v = self.s(k).trim();
        if v.is_empty() { Ok(0) } else { v.parse().map_err(|e| format!("{k} {v:?}: {e}")) }
    }
    fn opt_u(&self, k: &str) -> Result<Option<u64>, String> {
        let v = self.s(k).trim();
        if v.is_empty() { Ok(None) } else { v.parse().map(Some).map_err(|e| format!("{k} {v:?}: {e}")) }
    }
    fn i(&self, k: &str) -> Result<i64, String> {
        let v = self.s(k).trim();
        if v.is_empty() { Ok(0) } else { v.parse().map_err(|e| format!("{k} {v:?}: {e}")) }
    }
    fn opt_i(&self, k: &str) -> Result<Option<i64>, String> {
        let v = self.s(k).trim();
        if v.is_empty() { Ok(None) } else { v.parse().map(Some).map_err(|e| format!("{k} {v:?}: {e}")) }
    }
    fn f(&self, k: &str) -> Result<f64, String> {
        let v = self.s(k).trim();
        if v.is_empty() { Ok(0.0) } else { v.parse().map_err(|e| format!("{k} {v:?}: {e}")) }
    }
    fn b(&self, k: &str) -> bool {
        bool_of(self.s(k))
    }
    fn t(&self, k: &str) -> Result<Option<Ms>, String> {
        ms_of(self.s(k)).map_err(|e| format!("{k}: {e}"))
    }
}

/// A v1 `AnalysisTask` CSV row (minus its position, already mapped).
fn task_of(r: &Row<'_>, pos: u64) -> Result<Task, String> {
    let mut t = Task::new(r.u("id")?, pos, r.i("generation")? as i32, r.u("budget_nodes")?, r.t("created")?.unwrap_or(0));
    t.state = TState::from_v1(r.s("state")).ok_or_else(|| format!("state {:?}", r.s("state")))?;
    t.source = Source::from_v1(r.s("source")).ok_or_else(|| format!("source {:?}", r.s("source")))?;
    t.arm = r.s("arm").to_string();
    if r.has("multipv") {
        t.multipv = r.u("multipv")? as u32;
    }
    t.route = r.s("route").to_string();
    t.then_verify = r.b("then_verify");
    t.requested_by = r.s("requested_by").to_string();
    let also = r.s("also_requested_by").trim();
    if !also.is_empty() {
        t.also = serde_json::from_str::<Vec<String>>(also).map_err(|e| format!("also_requested_by {also:?}: {e}"))?;
    }
    t.lane_account = r.s("lane_account").to_string();
    t.queue_seq = r.i("queue_seq")?;
    t.background = r.b("background");
    t.machine = r.s("machine").to_string();
    t.leased_at = r.t("leased_at")?;
    t.heartbeat_at = r.t("lease_heartbeat_at")?;
    t.token = r.s("lease_token").to_string();
    t.session = r.s("lease_session").to_string();
    t.attempts = r.u("attempts")? as u32;
    t.nodes_searched = r.u("nodes_searched")?;
    t.elapsed = r.f("elapsed_seconds")?;
    t.delivered_by = r.s("delivered_by").to_string();
    t.engine_sha = r.s("engine_sha").to_string();
    t.net_sha = r.s("net_sha").to_string();
    t.completed = r.t("completed")?;
    t.requested_at = r.t("requested_at")?;
    Ok(t)
}

/// A v1 `SolveTask` CSV row.  The certificate bytes are not imported (the
/// projection keeps v1's history; the queue reads no certificate).
fn solve_of(r: &Row<'_>, pos: u64) -> Result<SolveTask, String> {
    let mut s =
        SolveTask::new(r.u("id")?, pos, r.s("goal"), r.s("budget_stage"), r.u("budget_nodes")?, r.s("arm"), r.t("created")?.unwrap_or(0));
    s.campaign = r.opt_u("campaign_id")?.map(|c| c as u32);
    s.state = match r.s("state") {
        "PENDING" => SolveState::Pending,
        "LEASED" => SolveState::Leased,
        "COMPLETED" => SolveState::Completed,
        "FAILED" => SolveState::Failed,
        o => return Err(format!("solve state {o:?}")),
    };
    s.machine = r.s("machine").to_string();
    s.leased_at = r.t("leased_at")?;
    s.heartbeat_at = r.t("lease_heartbeat_at")?;
    s.token = r.s("lease_token").to_string();
    s.session = r.s("lease_session").to_string();
    s.attempts = r.u("attempts")? as u32;
    s.outcome = r.s("outcome").to_string();
    s.verified = r.b("verified");
    s.reject_reason = r.s("reject_reason").to_string();
    s.searched_nodes = r.u("searched_nodes")?;
    s.elapsed = r.f("elapsed_seconds")?;
    s.solver_build = r.s("solver_build").to_string();
    s.certificate_bytes = r.u("certificate_bytes")?;
    s.certificate_nodes = r.u("certificate_nodes")?;
    s.certificate_format = r.s("certificate_format").to_string();
    s.survival_tau = r.opt_i("survival_tau")?;
    s.survival_states = r.opt_u("survival_states")?;
    s.advisory_pn = r.opt_i("advisory_pn")?;
    s.advisory_dn = r.opt_i("advisory_dn")?;
    let tel = r.s("telemetry").trim();
    if !tel.is_empty() && tel != "null" {
        s.telemetry = serde_json::from_str(tel).ok();
    }
    s.completed = r.t("completed")?;
    Ok(s)
}

/// Build v1's queue.  `lookup` maps a position key (64 hex) to its v2 id,
/// `visits` gives a position's visits (for `analysistask_current.csv`),
/// `state_dir` holds v1's arm state files (`queue_seed`).
pub fn build(
    dir: &Path,
    state_dir: Option<&Path>,
    lookup: &dyn Fn(&str) -> Option<u64>,
    visits: &dyn Fn(u64) -> i32,
    config: av2_queue::QueueConfig,
) -> Result<(QueueState, ImportReport), String> {
    let mut q = QueueState::new(config);
    let mut rep = ImportReport::default();
    if !dir.join("analysistask_queue.csv").exists() {
        return Err(format!("{}: no analysistask_queue.csv", dir.display()));
    }
    for (name, current_only) in [("analysistask_queue.csv", false), ("analysistask_current.csv", true)] {
        let Some(mut c) = Csv::open(dir, name, &mut rep)? else { continue };
        let mut tasks = Vec::new();
        let n = c.rows(|r| {
            let key = r.s("position_id");
            if !current_only {
                ImportReport::add(&mut rep.v1_tasks, &format!("{}/{}", r.s("state"), r.s("source")));
            }
            let Some(pos) = lookup(key) else {
                ImportReport::add(&mut rep.unknown_position, name);
                return Ok(());
            };
            let t = task_of(r, pos)?;
            if current_only && (t.state != TState::Completed || t.generation < visits(pos)) {
                ImportReport::add(&mut rep.filtered, name);
                return Ok(());
            }
            tasks.push(t);
            Ok(())
        })?;
        rep.read.insert(name.to_string(), n);
        for t in tasks {
            if q.task(t.id).is_some() {
                continue; // the same row in both files
            }
            ImportReport::add(&mut rep.imported, name);
            if !current_only {
                ImportReport::add(&mut rep.imported_tasks, &format!("{}/{}", t.state.v1(), t.source.v1()));
            }
            q.import_task(t);
        }
    }
    if let Some(mut c) = Csv::open(dir, "solvetask.csv", &mut rep)? {
        let mut v = Vec::new();
        let n = c.rows(|r| match lookup(r.s("position_id")) {
            Some(pos) => {
                v.push(solve_of(r, pos)?);
                Ok(())
            }
            None => {
                ImportReport::add(&mut rep.unknown_position, "solvetask.csv");
                Ok(())
            }
        })?;
        rep.read.insert("solvetask.csv".into(), n);
        rep.imported.insert("solvetask.csv".into(), v.len() as u64);
        for s in v {
            q.import_solve(s);
        }
    }
    if let Some(mut c) = Csv::open(dir, "workerping.csv", &mut rep)? {
        let mut v = Vec::new();
        let n = c.rows(|r| {
            let p = Ping {
                threads: r.u("threads")? as u32,
                hash_mb: r.u("hash_mb")?,
                os: r.s("os").to_string(),
                last_seen: r.t("last_seen")?.unwrap_or(0),
                worker_build: r.opt_i("worker_build")?,
                current_task: r.opt_u("current_task_id")?,
                last_nps: r.u("last_nps")?,
                nps_updated: r.t("nps_updated")?,
                tasks_done: r.u("tasks_done")?,
                last_result_at: r.t("last_result_at")?,
            };
            v.push((r.s("machine").to_string(), r.s("user").to_string(), p));
            Ok(())
        })?;
        rep.read.insert("workerping.csv".into(), n);
        rep.imported.insert("workerping.csv".into(), v.len() as u64);
        for (m, u, p) in v {
            q.import_ping(&m, &u, p);
        }
    }
    if let Some(mut c) = Csv::open(dir, "contributorpref.csv", &mut rep)? {
        let mut v = Vec::new();
        let n = c.rows(|r| {
            let serve_order = match r.s("serve_order") {
                "queue" => ServeOrder::Queue,
                "others" => ServeOrder::Others,
                "own" => ServeOrder::Own,
                _ if r.b("serve_others_first") => ServeOrder::Others,
                _ => ServeOrder::Own,
            };
            let pref = Pref {
                lifo_queue: r.b("lifo_queue"),
                serve_order,
                serve_for: av2_queue::parse_serve_for(r.s("serve_for")),
                serve_campaign: r.opt_i("serve_campaign")?,
            };
            v.push((r.s("account").to_string(), pref));
            Ok(())
        })?;
        rep.read.insert("contributorpref.csv".into(), n);
        rep.imported.insert("contributorpref.csv".into(), v.len() as u64);
        for (a, p) in v {
            q.import_pref(&a, p);
        }
    }
    if let Some(mut c) = Csv::open(dir, "workerserving.csv", &mut rep)? {
        let mut v = Vec::new();
        let n = c.rows(|r| {
            let mode = match r.s("mode") {
                "server" => WorkerMode::Server,
                "personal" => WorkerMode::Personal,
                _ => WorkerMode::Account,
            };
            v.push((
                r.s("account").to_string(),
                r.s("machine").to_string(),
                Serving { mode, campaign: r.opt_i("campaign")?, serve_for: None },
            ));
            Ok(())
        })?;
        rep.read.insert("workerserving.csv".into(), n);
        rep.imported.insert("workerserving.csv".into(), v.len() as u64);
        for (a, m, s) in v {
            q.import_serving(&a, &m, s);
        }
    }
    if let Some(mut c) = Csv::open(dir, "backlogitem.csv", &mut rep)? {
        let mut v = Vec::new();
        let n = c.rows(|r| {
            let Some(pos) = lookup(r.s("position_key")) else {
                ImportReport::add(&mut rep.unknown_position, "backlogitem.csv");
                return Ok(());
            };
            let state = match r.s("state").to_ascii_lowercase().as_str() {
                "open" => ItemState::Open,
                "adopted" => ItemState::Adopted,
                "dropped" => ItemState::Dropped,
                "held" => ItemState::Held,
                o => return Err(format!("backlog state {o:?}")),
            };
            v.push(BacklogItem {
                id: r.u("id")?,
                backlog: r.s("backlog").to_string(),
                pos,
                state,
                reason: r.s("reason").to_string(),
                adopted_by: r.s("adopted_by").to_string(),
                adopted_at: r.t("adopted_at")?,
                task: r.opt_u("task_id")?,
                added: r.t("added")?.unwrap_or(0),
            });
            Ok(())
        })?;
        rep.read.insert("backlogitem.csv".into(), n);
        rep.imported.insert("backlogitem.csv".into(), v.len() as u64);
        for item in v {
            q.import_backlog_item(item);
        }
    }
    if let Some(mut c) = Csv::open(dir, "backlogsubscription.csv", &mut rep)? {
        let mut v = Vec::new();
        let n = c.rows(|r| {
            v.push(BacklogSub {
                id: r.u("id")?,
                username: r.s("username").to_string(),
                backlog: r.s("backlog").to_string(),
                batch_size: r.i("batch_size")?,
                active: r.b("active"),
                created: r.t("created")?.unwrap_or(0),
                checked_at: r.t("checked_at")?,
                last_status: r.s("last_status").to_string(),
                adopted_total: r.u("adopted_total")?,
            });
            Ok(())
        })?;
        rep.read.insert("backlogsubscription.csv".into(), n);
        rep.imported.insert("backlogsubscription.csv".into(), v.len() as u64);
        for s in v {
            q.import_backlog_sub(s);
        }
    }
    rep.seed = seed_arms(&mut q, dir, state_dir, lookup)?;
    Ok((q, rep))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(ms_of("").unwrap(), None);
        assert_eq!(ms_of("1795863960000").unwrap(), Some(1_795_863_960_000));
        assert_eq!(ms_of("2026-11-28 11:06:00+00").unwrap(), Some(1_795_863_960_000));
        assert_eq!(ms_of("2026-11-28 11:06:00.25+00").unwrap(), Some(1_795_863_960_250));
        assert_eq!(ms_of("2026-11-28 12:06:00+0100").unwrap(), Some(1_795_863_960_000));
        assert_eq!(ms_of("2026-11-28T11:06:00Z").unwrap(), Some(1_795_863_960_000));
        assert!(ms_of("yesterday").is_err());
    }
}
