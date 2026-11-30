//! The migration import: v1's relational tables, from the CSV files
//! `atomicdb-v2/sql/export.sql` writes on a RESTORED BACKUP (never the live
//! database), into a fresh `meta.sqlite`.
//!
//! Files are Postgres `COPY ... CSV HEADER`: columns are found by name, so
//! extra columns are ignored and a missing optional file is skipped (and
//! reported).  Postgres writes NULL as an empty unquoted field, booleans as
//! `t`/`f`, timestamps as `2026-11-28 09:00:00.123456+00`; an empty field
//! of a nullable column is NULL, of a text column the empty string.
//!
//! After the rows: the per-account totals are computed from the imported
//! tasks (the same GROUP BY the projector then maintains), and
//! `applied_seq` is set to the sequence number the v2 log starts after
//! (`--seq`, the genesis frame), so the projector continues from there.

use crate::schema;
use rusqlite::{Connection, params_from_iter, types::Value};
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

#[derive(Debug)]
pub enum ImportError {
    Io(std::io::Error),
    Csv(String),
    Sql(rusqlite::Error),
    Bad {
        file: String,
        line: u64,
        col: String,
        value: String,
        why: &'static str,
    },
    /// A precondition or a row-count check of the delta failed (nothing was
    /// committed).
    Check(String),
}
impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::Io(e) => write!(f, "I/O: {e}"),
            ImportError::Csv(e) => write!(f, "csv: {e}"),
            ImportError::Sql(e) => write!(f, "sqlite: {e}"),
            ImportError::Bad { file, line, col, value, why } => write!(f, "{file}:{line}: column {col} = {value:?}: {why}"),
            ImportError::Check(e) => write!(f, "check: {e}"),
        }
    }
}
impl std::error::Error for ImportError {}
impl From<std::io::Error> for ImportError {
    fn from(e: std::io::Error) -> Self {
        ImportError::Io(e)
    }
}
impl From<rusqlite::Error> for ImportError {
    fn from(e: rusqlite::Error) -> Self {
        ImportError::Sql(e)
    }
}
impl From<csv::Error> for ImportError {
    fn from(e: csv::Error) -> Self {
        ImportError::Csv(e.to_string())
    }
}

/// How a CSV field becomes a SQLite value.
#[derive(Clone, Copy, Debug)]
enum Conv {
    /// Text; empty stays empty.
    Text,
    /// Text; empty is NULL.
    TextNull,
    Int,
    IntNull,
    Real,
    Bool,
    /// Timestamp -> Unix ms; empty is NULL.
    Ts,
    /// Timestamp -> Unix ms; empty is 0.
    Ts0,
    /// JSON text kept as is; empty is the default given.
    Json(&'static str),
}

/// One column of a target table: (target column, source column, conversion).
type Col = (&'static str, &'static str, Conv);

struct Spec {
    file: &'static str,
    table: &'static str,
    cols: &'static [Col],
    /// Missing source columns allowed (older exports).
    optional_cols: &'static [&'static str],
}

use Conv::*;

const SPECS: &[Spec] = &[
    Spec {
        file: "analysistask.csv",
        table: "task",
        cols: &[
            ("id", "id", Int),
            ("key", "position_id", TextNull),
            ("generation", "generation", Int),
            ("state", "state", Text),
            ("source", "source", Text),
            ("arm", "arm", Text),
            ("budget_nodes", "budget_nodes", Int),
            ("multipv", "multipv", Int),
            ("route", "route", Text),
            ("then_verify", "then_verify", Bool),
            ("requested_by", "requested_by", Text),
            ("also_requested_by", "also_requested_by", Json("[]")),
            ("backers", "backers", Int),
            ("lane_account", "lane_account", Text),
            ("queue_seq", "queue_seq", Int),
            ("background", "background", Bool),
            ("machine", "machine", Text),
            ("leased_at", "leased_at", Ts),
            ("lease_heartbeat_at", "lease_heartbeat_at", Ts),
            ("attempts", "attempts", Int),
            ("nodes_searched", "nodes_searched", Int),
            ("elapsed_seconds", "elapsed_seconds", Real),
            ("delivered_by", "delivered_by", Text),
            ("engine_sha", "engine_sha", Text),
            ("net_sha", "net_sha", Text),
            ("created", "created", Ts0),
            ("requested_at", "requested_at", Ts),
            ("completed", "completed", Ts),
        ],
        optional_cols: &[
            "then_verify",
            "also_requested_by",
            "backers",
            "lane_account",
            "queue_seq",
            "background",
            "delivered_by",
            "requested_at",
            "arm",
            "route",
        ],
    },
    Spec {
        file: "solvetask.csv",
        table: "solve_task",
        cols: &[
            ("id", "id", Int),
            ("key", "position_id", TextNull),
            ("campaign_id", "campaign_id", IntNull),
            ("goal", "goal", Text),
            ("budget_stage", "budget_stage", Text),
            ("budget_nodes", "budget_nodes", Int),
            ("state", "state", Text),
            ("machine", "machine", Text),
            ("leased_at", "leased_at", Ts),
            ("lease_heartbeat_at", "lease_heartbeat_at", Ts),
            ("attempts", "attempts", Int),
            ("outcome", "outcome", Text),
            ("verified", "verified", Bool),
            ("reject_reason", "reject_reason", Text),
            ("searched_nodes", "searched_nodes", Int),
            ("elapsed_seconds", "elapsed_seconds", Real),
            ("solver_build", "solver_build", Text),
            ("arm", "arm", Text),
            ("certificate_bytes", "certificate_bytes", Int),
            ("certificate_nodes", "certificate_nodes", Int),
            ("certificate_format", "certificate_format", Text),
            ("created", "created", Ts0),
            ("completed", "completed", Ts),
        ],
        optional_cols: &["certificate_bytes", "certificate_nodes", "certificate_format", "arm", "budget_stage"],
    },
    Spec {
        file: "workerping.csv",
        table: "worker_ping",
        cols: &[
            ("machine", "machine", Text),
            ("user", "user", Text),
            ("threads", "threads", Int),
            ("hash_mb", "hash_mb", Int),
            ("os", "os", Text),
            ("tasks_done", "tasks_done", Int),
            ("current_task_id", "current_task_id", IntNull),
            ("last_nps", "last_nps", Int),
            ("nps_updated", "nps_updated", Ts),
            ("last_seen", "last_seen", Ts0),
            ("last_result_at", "last_result_at", Ts),
            ("worker_build", "worker_build", IntNull),
        ],
        optional_cols: &["last_result_at", "worker_build", "nps_updated", "last_nps", "current_task_id"],
    },
    Spec {
        file: "contributorpref.csv",
        table: "contributor_pref",
        cols: &[
            ("account", "account", Text),
            ("lifo_queue", "lifo_queue", Bool),
            ("notify_ready", "notify_ready", Bool),
            ("serve_others_first", "serve_others_first", Bool),
            ("serve_order", "serve_order", Text),
            ("serve_for", "serve_for", Text),
            ("serve_campaign", "serve_campaign", IntNull),
        ],
        optional_cols: &["serve_others_first", "serve_order", "serve_for", "serve_campaign", "notify_ready"],
    },
    Spec {
        file: "workerserving.csv",
        table: "worker_serving",
        cols: &[
            ("account", "account", Text),
            ("machine", "machine", Text),
            ("mode", "mode", Text),
            ("campaign", "campaign", IntNull),
            ("updated", "updated", Ts0),
        ],
        optional_cols: &[],
    },
    Spec {
        file: "dbevent.csv",
        table: "db_event",
        cols: &[("id", "id", Int), ("ts", "ts", Ts0), ("kind", "kind", Text), ("payload", "payload", Json("{}"))],
        optional_cols: &[],
    },
    Spec {
        file: "closureprovenance.csv",
        table: "closure_provenance",
        cols: &[
            ("key", "key", Text),
            ("closed_at", "closed_at", Ts0),
            ("status", "status", Text),
            ("closure", "closure", Text),
            ("proof", "proof", Text),
            ("source", "source", Text),
            ("task_id", "task_id", IntNull),
            ("account", "account", Text),
            ("engine_sha", "engine_sha", Text),
        ],
        optional_cols: &[],
    },
    Spec {
        file: "trustedaccount.csv",
        table: "trusted_account",
        cols: &[("username", "username", Text), ("note", "note", Text), ("added", "added", Ts0)],
        optional_cols: &[],
    },
    Spec {
        file: "pendingclaim.csv",
        table: "pending_claim",
        cols: &[
            ("id", "id", Int),
            ("position_key", "position_key", Text),
            ("parent_key", "parent_key", Text),
            ("task_id", "task_id", IntNull),
            ("account", "account", Text),
            ("engine_sha", "engine_sha", Text),
            ("kind", "kind", Text),
            ("winner", "winner", Text),
            ("pv", "pv", Text),
            ("created", "created", Ts0),
            ("resolved", "resolved", Ts),
            ("resolution", "resolution", Text),
        ],
        optional_cols: &[],
    },
    Spec {
        file: "campaign.csv",
        table: "campaign",
        cols: &[
            ("id", "id", Int),
            ("name", "name", Text),
            ("root_key", "root_id", Text),
            ("line_san", "line_san", Text),
            ("active", "active", Bool),
            ("state", "state", Text),
            ("votes", "votes", Int),
            ("proposed_by", "proposed_by", Text),
            ("proposed_token", "proposed_token", Text),
            ("proposed_ip", "proposed_ip", Text),
            ("activated_at", "activated_at", Ts),
            ("created", "created", Ts0),
        ],
        optional_cols: &["proposed_token", "proposed_ip", "activated_at", "proposed_by", "votes", "state", "line_san"],
    },
    Spec {
        file: "campaignvote.csv",
        table: "campaign_vote",
        cols: &[
            ("id", "id", Int),
            ("campaign_id", "campaign_id", Int),
            ("token", "token", Text),
            ("name", "name", Text),
            ("created", "created", Ts0),
        ],
        optional_cols: &["name"],
    },
    Spec {
        file: "proofcampaign.csv",
        table: "proof_campaign",
        cols: &[
            ("id", "id", Int),
            ("name", "name", Text),
            ("root_key", "root_id", Text),
            ("goal", "goal", Text),
            ("active", "active", Bool),
            ("algorithm_version", "algorithm_version", Int),
            ("repertoire_policy", "repertoire_policy", Json("{}")),
            ("created", "created", Ts0),
            ("updated", "updated", Ts0),
        ],
        optional_cols: &[],
    },
    Spec {
        file: "requestnotification.csv",
        table: "notification",
        cols: &[
            ("id", "id", Int),
            ("username", "username", Text),
            ("key", "position_id", Text),
            ("task_id", "task_id", IntNull),
            ("route", "route", Text),
            ("created", "created", Ts0),
            ("seen", "seen", Bool),
        ],
        optional_cols: &["route"],
    },
    Spec {
        file: "openingnamesuggestion.csv",
        table: "name_suggestion",
        cols: &[
            ("id", "id", Int),
            ("key", "position_id", Text),
            ("proposed_name", "proposed_name", Text),
            ("kind", "kind", Text),
            ("previous_name", "previous_name", Text),
            ("comment", "comment", Text),
            ("suggested_by", "suggested_by", Text),
            ("ip", "ip", Text),
            ("created", "created", Ts0),
            ("status", "status", Text),
            ("resolved_by", "resolved_by", Text),
            ("resolved_at", "resolved_at", Ts),
            ("line", "line", Text),
        ],
        optional_cols: &["line", "kind", "previous_name", "comment", "suggested_by"],
    },
    Spec {
        file: "openingroute.csv",
        table: "opening_route",
        cols: &[
            ("key", "position_key", Text),
            ("line", "line", Text),
            ("line_san", "line_san", Text),
            ("set_by", "set_by", Text),
            ("set_at", "set_at", Ts0),
        ],
        optional_cols: &[],
    },
    Spec {
        file: "openingnamevote.csv",
        table: "name_vote",
        cols: &[
            ("key", "position_key", Text),
            ("voter", "voter", Text),
            ("name", "name", Text),
            ("value", "value", Int),
            ("ip", "ip", TextNull),
            ("minted", "minted", Bool),
            ("created", "created", Ts0),
            ("updated", "updated", Ts0),
        ],
        optional_cols: &["minted"],
    },
    Spec {
        file: "openingnameflag.csv",
        table: "name_flag",
        cols: &[
            ("id", "id", Int),
            ("key", "position_key", Text),
            ("name", "name", Text),
            ("catalogue_name", "catalogue_name", Text),
            ("named_by", "named_by", Text),
            ("community", "community", Bool),
            ("up", "up", Int),
            ("down", "down", Int),
            ("flagged_at", "flagged_at", Ts0),
            ("discord_message_id", "discord_message_id", Text),
            ("discord_thread_id", "discord_thread_id", Text),
            ("posted_at", "posted_at", Ts),
            ("post_attempts", "post_attempts", Int),
            ("post_error", "post_error", Text),
            ("resolution", "resolution", Text),
            ("resolved_by", "resolved_by", Text),
            ("resolved_at", "resolved_at", Ts),
        ],
        optional_cols: &["discord_thread_id"],
    },
    Spec {
        file: "backlogitem.csv",
        table: "backlog_item",
        cols: &[
            ("id", "id", Int),
            ("backlog", "backlog", Text),
            ("key", "position_key", Text),
            ("state", "state", Text),
            ("reason", "reason", Text),
            ("adopted_by", "adopted_by", Text),
            ("adopted_at", "adopted_at", Ts),
            ("task_id", "task_id", IntNull),
            ("added", "added", Ts0),
        ],
        optional_cols: &["reason"],
    },
    Spec {
        file: "backlogsubscription.csv",
        table: "backlog_subscription",
        cols: &[
            ("id", "id", Int),
            ("username", "username", Text),
            ("backlog", "backlog", Text),
            ("batch_size", "batch_size", Int),
            ("active", "active", Bool),
            ("created", "created", Ts0),
            ("checked_at", "checked_at", Ts),
            ("last_status", "last_status", Text),
            ("adopted_total", "adopted_total", Int),
        ],
        optional_cols: &["checked_at", "last_status", "adopted_total"],
    },
    Spec {
        file: "mainlinesnapshot.csv",
        table: "main_line_snapshot",
        cols: &[
            ("bucket_start", "bucket_start", Ts0),
            ("captured_at", "captured_at", Ts0),
            ("value", "value", IntNull),
            ("status", "status", Text),
            ("plies", "plies", Int),
            ("moves", "moves", Text),
            ("san", "san", Text),
            ("end_key", "end_key", Text),
            ("end_value", "end_value", IntNull),
            ("end_status", "end_status", Text),
            ("end_reason", "end_reason", Text),
        ],
        optional_cols: &[],
    },
    Spec {
        file: "rootextreme.csv",
        table: "root_extreme",
        cols: &[
            ("key", "key", Text),
            ("best_value", "best_value", Int),
            ("best_status", "best_status", Text),
            ("best_at", "best_at", Ts0),
            ("worst_value", "worst_value", Int),
            ("worst_status", "worst_status", Text),
            ("worst_at", "worst_at", Ts0),
            ("last_value", "last_value", Int),
            ("last_status", "last_status", Text),
            ("changed_at", "changed_at", Ts0),
            ("changes", "changes", Int),
            ("since", "since", Ts0),
        ],
        optional_cols: &[],
    },
    Spec {
        file: "rootrecord.csv",
        table: "root_record",
        cols: &[
            ("id", "id", Int),
            ("key", "key", Text),
            ("value", "value", Int),
            ("status", "status", Text),
            ("at", "at", Ts0),
            ("captured_at", "captured_at", Ts0),
        ],
        optional_cols: &["status"],
    },
    Spec { file: "requestfirst.csv", table: "request_first", cols: &[("key", "key", Text), ("first", "first", Ts0)], optional_cols: &[] },
    Spec {
        file: "watchedkey.csv",
        table: "watched_key",
        cols: &[("key", "key", Text), ("source", "source", Text), ("added", "added", Ts0)],
        optional_cols: &[],
    },
    Spec {
        file: "alicegame.csv",
        table: "alice_game",
        cols: &[
            ("id", "id", Int),
            ("white_token", "white_token", Text),
            ("black_token", "black_token", Text),
            ("white_name", "white_name", Text),
            ("black_name", "black_name", Text),
            ("white_joined", "white_joined", Bool),
            ("black_joined", "black_joined", Bool),
            ("state", "state", Text),
            ("afen", "afen", Text),
            ("moves", "moves", Text),
            ("ply", "ply", Int),
            ("seen", "seen", Text),
            ("result", "result", Text),
            ("reason", "reason", Text),
            ("draw_offer", "draw_offer", Text),
            ("version", "version", Int),
            ("creator_ip", "creator_ip", TextNull),
            ("created", "created", Ts0),
            ("updated", "updated", Ts0),
        ],
        optional_cols: &[],
    },
];

/// Defaults of the target columns a source file may lack.
fn default_of(conv: Conv) -> Value {
    match conv {
        Text => Value::Text(String::new()),
        TextNull | IntNull | Ts => Value::Null,
        Int | Ts0 => Value::Integer(0),
        Real => Value::Real(0.0),
        Bool => Value::Integer(0),
        Json(d) => Value::Text(d.to_string()),
    }
}

/// What one import did.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// `(file, rows)`, in load order.
    pub loaded: Vec<(String, u64)>,
    /// Files not found (optional tables of an older export).
    pub missing: Vec<String>,
    /// `(file, table, rows in the file, rows in the table)` where the two
    /// differ (a duplicate key in the export): empty on a clean import.
    pub row_diffs: Vec<(String, String, u64, i64)>,
    pub seconds: f64,
}

/// The per-account totals, recomputed from the tasks (the same GROUP BY the
/// projector then maintains).
const RECOMPUTE_CONTRIB: &str = "DELETE FROM contrib_total; DELETE FROM contrib_day;
     INSERT INTO contrib_total(machine, delivered_by, nodes, tasks, seconds)
         SELECT machine, delivered_by, SUM(nodes_searched), COUNT(*), SUM(elapsed_seconds) FROM task
         WHERE state = 'COMPLETED' GROUP BY machine, delivered_by;
     INSERT INTO contrib_day(day, machine, delivered_by, nodes, tasks, seconds, first_completed)
         SELECT completed / 86400000, machine, delivered_by, SUM(nodes_searched), COUNT(*), SUM(elapsed_seconds), MIN(completed) FROM task
         WHERE state = 'COMPLETED' AND completed IS NOT NULL GROUP BY completed / 86400000, machine, delivered_by;";

/// Load every known file of `dir` into the (empty) projection `conn`.
/// `seq`: the sequence number the v2 log continues after.
pub fn import_dir(conn: &mut Connection, dir: &Path, seq: u64, mut progress: impl FnMut(&str, u64)) -> Result<Report, ImportError> {
    let t0 = Instant::now();
    schema::migrate(conn)?;
    let mut report = Report::default();
    for spec in SPECS {
        let path = dir.join(spec.file);
        if !path.exists() {
            report.missing.push(spec.file.to_string());
            continue;
        }
        let tx = conn.transaction()?;
        let n = load_rows(&tx, spec, &path, None, &mut progress)?;
        tx.commit()?;
        report.loaded.push((spec.file.to_string(), n));
        let in_table = table_rows(conn, spec.table)?;
        if in_table != n as i64 {
            report.row_diffs.push((spec.file.to_string(), spec.table.to_string(), n, in_table));
        }
    }
    // ProgressSnapshot: every column into the row JSON.
    let path = dir.join("progresssnapshot.csv");
    if path.exists() {
        let tx = conn.transaction()?;
        let n = load_progress(&tx, &path)?;
        tx.commit()?;
        report.loaded.push(("progresssnapshot.csv".into(), n));
    } else {
        report.missing.push("progresssnapshot.csv".into());
    }
    let tx = conn.transaction()?;
    tx.execute_batch(RECOMPUTE_CONTRIB)?;
    tx.execute_batch("UPDATE task SET backers = json_array_length(also_requested_by) WHERE json_valid(also_requested_by);")?;
    schema::set(&tx, "applied_seq", &seq.to_string())?;
    schema::set(&tx, "import_seq", &seq.to_string())?;
    let clock: Option<i64> = tx.query_row("SELECT MAX(ts) FROM db_event", [], |r| r.get(0))?;
    schema::set(&tx, "clock_ms", &clock.unwrap_or(0).to_string())?;
    for (f, n) in &report.loaded {
        schema::set(&tx, &format!("import:{f}"), &n.to_string())?;
    }
    tx.commit()?;
    report.seconds = t0.elapsed().as_secs_f64();
    Ok(report)
}

// ------------------------------------------------------------------ delta

/// The files of a cut-over delta (`sql/projection_delta.sql`) that carry only
/// the rows changed since the bulk export: upserted by primary key.
pub const DELTA_UPSERT: &[&str] = &["analysistask.csv", "dbevent.csv", "closureprovenance.csv", "requestnotification.csv"];
/// The first request of each position requested since the bulk: kept as the
/// minimum of the two.
pub const DELTA_MIN: &str = "requestfirst.csv";
/// Notifications seen since the previous export.  `seen` only goes from false
/// to true and rows below the notification watermark are never added, so
/// the delta compares v1's unseen counts per (account, block of 65,536 ids)
/// below the watermark with the projection's (`meta_unseen.csv`, written by
/// `projection-import.sh` from the staged file) and lists the blocks that
/// differ (`username,lo,hi`: ids in `[lo, hi)`) ...
pub const DELTA_CHANGED: &str = "notification_changed.csv";
/// ... and the ids still unseen inside those blocks.  Every other row of a
/// listed block that the projection has unseen is marked seen.  Rows above
/// the watermark come whole in `requestnotification.csv`.
pub const DELTA_UNSEEN: &str = "notification_unseen.csv";
/// Every other file of `SPECS` (and `progresssnapshot.csv`) is a small table
/// exported whole by the delta: its table is emptied and reloaded.
pub const DELTA_REQUIRED: &[&str] = &[
    "analysistask.csv",
    "dbevent.csv",
    "closureprovenance.csv",
    "requestnotification.csv",
    "requestfirst.csv",
    "notification_changed.csv",
    "notification_unseen.csv",
];

/// The block size of `notification_changed.csv` (ids per block).
pub const UNSEEN_BLOCK: i64 = 65_536;

/// The projection's unseen notifications below `floor`, per (account,
/// block): what `projection-import.sh` hands the delta as `meta_unseen.csv`.
pub fn meta_unseen_blocks(conn: &Connection, floor: i64) -> Result<Vec<(String, i64, i64)>, ImportError> {
    let mut st = conn.prepare(
        "SELECT username, id / ?2 AS b, COUNT(*) FROM notification WHERE seen = 0 AND id < ?1 GROUP BY username, b ORDER BY username, b",
    )?;
    let rows = st.query_map([floor, UNSEEN_BLOCK], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// v1's row count of one table at the delta (`counts.csv`), against the
/// projection's after the delta.
#[derive(Clone, Debug)]
pub struct CountCheck {
    pub file: String,
    pub table: String,
    pub v1: i64,
    pub meta: i64,
    /// The projection may hold more rows (checked after the switch).
    pub at_least: bool,
}
impl CountCheck {
    pub fn ok(&self) -> bool {
        if self.at_least { self.meta >= self.v1 } else { self.v1 == self.meta }
    }
}

#[derive(Clone, Debug, Default)]
pub struct DeltaOptions {
    /// The v2 log's sequence number the projector continues after (the
    /// follower's last frame at the cut-over).
    pub seq: u64,
    /// `counts.csv` of the delta (`table,rows`, v1's exact counts in the same
    /// snapshot): checked inside the transaction; a mismatch rolls back.
    pub counts: Option<std::path::PathBuf>,
    /// Do everything, check, then roll back (rehearsals; the file is untouched).
    pub dry_run: bool,
}

/// What one delta did.
#[derive(Clone, Debug, Default)]
pub struct DeltaReport {
    /// `(file, rows)`, in load order.
    pub loaded: Vec<(String, u64)>,
    /// Small-table files the delta did not carry (their tables kept the bulk).
    pub missing: Vec<String>,
    /// Open tasks (PENDING/LEASED in the bulk) that v1 deleted since.
    pub deleted_tasks: u64,
    /// Notifications unseen in the bulk and seen since.
    pub seen_marked: u64,
    pub checks: Vec<CountCheck>,
    pub committed: bool,
    pub seconds: f64,
}

/// Apply a cut-over delta (`sql/projection_delta.sql`, v1 quiescent) onto a
/// projection built by [`import_dir`] from the bulk export
/// (`sql/projection_bulk.sql`, taken on the live v1 before the pause).  One
/// transaction: on any error or failed count check nothing is written.
///
/// Idempotent: a second delta (a cut-over attempted again) taken later
/// against the same bulk converges to v1's later state, because every step
/// is an upsert, a whole-table reload or a set computed from v1's current
/// state (open tasks, unseen notifications).
pub fn import_delta(
    conn: &mut Connection,
    dir: &Path,
    opt: &DeltaOptions,
    mut progress: impl FnMut(&str, u64),
) -> Result<DeltaReport, ImportError> {
    let t0 = Instant::now();
    schema::migrate(conn)?;
    if schema::get(conn, "import_seq")?.is_none() {
        return Err(ImportError::Check(
            "no bulk import in this file (meta import_seq unset): run `import` on the bulk export first".into(),
        ));
    }
    let applied = schema::get_u64(conn, "applied_seq")?.unwrap_or(0);
    if opt.seq < applied {
        return Err(ImportError::Check(format!(
            "--seq {} is below the file's applied_seq {applied}: the projector already applied later frames; rebuild from the bulk",
            opt.seq
        )));
    }
    for f in DELTA_REQUIRED {
        if !dir.join(f).exists() {
            return Err(ImportError::Check(format!("{}: missing from the delta", dir.join(f).display())));
        }
    }
    let task_ids = read_ids(&dir.join("analysistask.csv"))?;
    let unseen = read_ids(&dir.join(DELTA_UNSEEN))?;
    let changed = read_changed(&dir.join(DELTA_CHANGED))?;
    let counts = match &opt.counts {
        Some(p) => read_counts(p)?,
        None => Vec::new(),
    };

    let mut report = DeltaReport::default();
    let tx = conn.transaction()?;
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS av2_delta_task(id INTEGER PRIMARY KEY); DELETE FROM av2_delta_task;
         CREATE TEMP TABLE IF NOT EXISTS av2_unseen(id INTEGER PRIMARY KEY); DELETE FROM av2_unseen;",
    )?;
    {
        let mut st = tx.prepare("INSERT OR IGNORE INTO av2_delta_task(id) VALUES (?1)")?;
        for id in &task_ids {
            st.execute([id])?;
        }
        let mut st = tx.prepare("INSERT OR IGNORE INTO av2_unseen(id) VALUES (?1)")?;
        for id in &unseen {
            st.execute([id])?;
        }
    }
    // The per-account totals move by the delta's tasks only (old
    // contribution out, new in, as the projector does), not by a GROUP BY
    // of the whole history inside the pause.
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS av2_contrib(machine TEXT, delivered_by TEXT, nodes INTEGER, tasks INTEGER, seconds REAL, completed INTEGER);
         DELETE FROM av2_contrib;
         INSERT INTO av2_contrib SELECT t.machine, t.delivered_by, -t.nodes_searched, -1, -t.elapsed_seconds, t.completed
             FROM temp.av2_delta_task d CROSS JOIN task t ON t.id = d.id WHERE t.state = 'COMPLETED';",
    )?;
    for spec in SPECS {
        let path = dir.join(spec.file);
        if DELTA_UPSERT.contains(&spec.file) {
            let n = load_rows(&tx, spec, &path, None, &mut progress)?;
            report.loaded.push((spec.file.to_string(), n));
        } else if spec.file == DELTA_MIN {
            let sql =
                "INSERT INTO request_first(key, first) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET first = MIN(first, excluded.first)";
            let n = load_rows(&tx, spec, &path, Some(sql), &mut progress)?;
            report.loaded.push((spec.file.to_string(), n));
        } else if path.exists() {
            tx.execute(&format!("DELETE FROM {}", spec.table), [])?;
            let n = load_rows(&tx, spec, &path, None, &mut progress)?;
            report.loaded.push((spec.file.to_string(), n));
        } else {
            report.missing.push(spec.file.to_string());
        }
    }
    let path = dir.join("progresssnapshot.csv");
    if path.exists() {
        tx.execute("DELETE FROM progress_snapshot", [])?;
        let n = load_progress(&tx, &path)?;
        report.loaded.push(("progresssnapshot.csv".into(), n));
    } else {
        report.missing.push("progresssnapshot.csv".into());
    }
    // Every task open in the bulk is in the delta unless v1 deleted it
    // (`sweep.withdraw_pending`): the delta selects them by id.
    report.deleted_tasks =
        tx.execute("DELETE FROM task WHERE state IN ('PENDING', 'LEASED') AND id NOT IN (SELECT id FROM temp.av2_delta_task)", [])? as u64;
    {
        let mut st = tx.prepare(
            // A rowid range (`+` keeps the planner off the (username, seen)
            // index, which would walk all of a large account's unseen rows).
            "UPDATE notification SET seen = 1 WHERE id >= ?2 AND id < ?3 AND +seen = 0 AND +username = ?1
                 AND id NOT IN (SELECT id FROM temp.av2_unseen)",
        )?;
        for (user, lo, hi) in &changed {
            report.seen_marked += st.execute(rusqlite::params![user, lo, hi])? as u64;
        }
    }
    // Deleted tasks were open: they never contributed.
    tx.execute_batch(
        "INSERT INTO av2_contrib SELECT t.machine, t.delivered_by, t.nodes_searched, 1, t.elapsed_seconds, t.completed
             FROM temp.av2_delta_task d CROSS JOIN task t ON t.id = d.id WHERE t.state = 'COMPLETED';
         INSERT INTO contrib_total(machine, delivered_by, nodes, tasks, seconds)
             SELECT machine, delivered_by, SUM(nodes), SUM(tasks), SUM(seconds) FROM av2_contrib WHERE true GROUP BY machine, delivered_by
             ON CONFLICT(machine, delivered_by) DO UPDATE SET nodes = nodes + excluded.nodes, tasks = tasks + excluded.tasks,
                 seconds = seconds + excluded.seconds;
         INSERT INTO contrib_day(day, machine, delivered_by, nodes, tasks, seconds, first_completed)
             SELECT completed / 86400000, machine, delivered_by, SUM(nodes), SUM(tasks), SUM(seconds), MIN(CASE WHEN tasks > 0 THEN completed END)
             FROM av2_contrib WHERE completed IS NOT NULL GROUP BY completed / 86400000, machine, delivered_by
             ON CONFLICT(day, machine, delivered_by) DO UPDATE SET nodes = nodes + excluded.nodes, tasks = tasks + excluded.tasks,
                 seconds = seconds + excluded.seconds,
                 first_completed = CASE WHEN excluded.first_completed IS NOT NULL
                     THEN MIN(COALESCE(first_completed, excluded.first_completed), excluded.first_completed) ELSE first_completed END;
         DELETE FROM contrib_total WHERE tasks = 0 AND (machine, delivered_by) IN (SELECT machine, delivered_by FROM av2_contrib);
         DELETE FROM contrib_day WHERE tasks = 0 AND (machine, delivered_by) IN (SELECT machine, delivered_by FROM av2_contrib);
         UPDATE task SET backers = json_array_length(also_requested_by)
             WHERE id IN (SELECT id FROM temp.av2_delta_task) AND json_valid(also_requested_by);",
    )?;
    for (stem, v1) in counts {
        let table = table_of(&stem).ok_or_else(|| ImportError::Check(format!("counts.csv: unknown table {stem}")))?;
        let meta = table_rows(&tx, table)?;
        report.checks.push(CountCheck { file: format!("{stem}.csv"), table: table.to_string(), v1, meta, at_least: false });
    }
    let bad: Vec<String> = report.checks.iter().filter(|c| !c.ok()).map(|c| format!("{} v1 {} meta {}", c.table, c.v1, c.meta)).collect();
    if !bad.is_empty() {
        return Err(ImportError::Check(format!("row counts differ from v1: {}", bad.join(", "))));
    }
    schema::set(&tx, "applied_seq", &opt.seq.to_string())?;
    schema::set(&tx, "import_seq", &opt.seq.to_string())?;
    let clock: Option<i64> = tx.query_row("SELECT MAX(ts) FROM db_event", [], |r| r.get(0))?;
    schema::set(&tx, "clock_ms", &clock.unwrap_or(0).to_string())?;
    let n_deltas = schema::get_u64(&tx, "import_deltas")?.unwrap_or(0) + 1;
    schema::set(&tx, "import_deltas", &n_deltas.to_string())?;
    for (f, n) in &report.loaded {
        schema::set(&tx, &format!("import_delta:{f}"), &n.to_string())?;
    }
    if opt.dry_run {
        tx.rollback()?;
    } else {
        tx.commit()?;
        report.committed = true;
    }
    report.seconds = t0.elapsed().as_secs_f64();
    Ok(report)
}

/// The projection table of a CSV stem (`analysistask` -> `task`).
pub fn table_of(stem: &str) -> Option<&'static str> {
    if stem == "progresssnapshot" {
        return Some("progress_snapshot");
    }
    SPECS.iter().find(|s| s.file.strip_suffix(".csv") == Some(stem)).map(|s| s.table)
}

/// An event payload's `key` and `source` when they are JSON strings, as
/// `json_extract` with `json_type = 'text'` gives them; NULL otherwise.
fn event_key_source(payload: &str) -> (Value, Value) {
    #[derive(serde::Deserialize)]
    struct KeySource {
        key: Option<serde_json::Value>,
        source: Option<serde_json::Value>,
    }
    let text = |v: Option<serde_json::Value>| match v {
        Some(serde_json::Value::String(s)) => Value::Text(s),
        _ => Value::Null,
    };
    match serde_json::from_str::<KeySource>(payload) {
        Ok(ks) => (text(ks.key), text(ks.source)),
        Err(_) => (Value::Null, Value::Null),
    }
}

/// `counts.csv`: `table,rows` (the table is the CSV stem).
pub fn read_counts(path: &Path) -> Result<Vec<(String, i64)>, ImportError> {
    let mut rd = csv::ReaderBuilder::new().has_headers(true).from_path(path)?;
    let mut out = Vec::new();
    for rec in rd.records() {
        let rec = rec?;
        let (Some(t), Some(n)) = (rec.get(0), rec.get(1)) else { continue };
        let n: i64 = n.trim().parse().map_err(|_| ImportError::Check(format!("{}: {t}: not a count: {n:?}", path.display())))?;
        out.push((t.trim().to_string(), n));
    }
    Ok(out)
}

/// `notification_changed.csv`: `username,lo,hi`.
fn read_changed(path: &Path) -> Result<Vec<(String, i64, i64)>, ImportError> {
    let mut rd = csv::ReaderBuilder::new().has_headers(true).from_path(path)?;
    let mut out = Vec::new();
    for rec in rd.records() {
        let rec = rec?;
        let num = |i: usize| -> Result<i64, ImportError> {
            rec.get(i).and_then(|v| v.parse().ok()).ok_or_else(|| ImportError::Check(format!("{}: bad row {:?}", path.display(), rec)))
        };
        out.push((rec.get(0).unwrap_or("").to_string(), num(1)?, num(2)?));
    }
    Ok(out)
}

/// The `id` column of a CSV file.
fn read_ids(path: &Path) -> Result<Vec<i64>, ImportError> {
    let mut rd = csv::ReaderBuilder::new().has_headers(true).from_path(path)?;
    let i = rd.headers()?.iter().position(|h| h == "id").ok_or_else(|| ImportError::Csv(format!("{}: no column id", path.display())))?;
    let mut out = Vec::new();
    let mut rec = csv::StringRecord::new();
    while rd.read_record(&mut rec)? {
        let raw = rec.get(i).unwrap_or("");
        out.push(raw.parse().map_err(|_| ImportError::Bad {
            file: path.display().to_string(),
            line: rec.position().map(|p| p.line()).unwrap_or(0),
            col: "id".into(),
            value: raw.chars().take(80).collect(),
            why: "not an integer",
        })?);
    }
    Ok(out)
}

fn table_rows(conn: &Connection, table: &str) -> Result<i64, ImportError> {
    Ok(conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?)
}

/// Compare v1's counts (`counts.csv`: `table,rows[,max_id]`) with the
/// projection.  With `max_id` only the rows with `id <= max_id` are counted
/// (events after the switch: the projector's own rows lie above v1's ids).
/// With `at_least` the projection may hold more rows than v1 (after the
/// switch, for tables the projector keeps adding to by key).
pub fn verify_counts(conn: &Connection, counts: &Path, at_least: bool) -> Result<Vec<CountCheck>, ImportError> {
    let mut rd = csv::ReaderBuilder::new().has_headers(true).flexible(true).from_path(counts)?;
    let mut out = Vec::new();
    for rec in rd.records() {
        let rec = rec?;
        let stem = rec.get(0).unwrap_or("").trim().to_string();
        let num = |i: usize| rec.get(i).map(str::trim).filter(|s| !s.is_empty()).map(|s| s.parse::<i64>());
        let v1 = match num(1) {
            Some(Ok(n)) => n,
            _ => return Err(ImportError::Check(format!("{}: {stem}: not a count", counts.display()))),
        };
        let table = table_of(&stem).ok_or_else(|| ImportError::Check(format!("counts.csv: unknown table {stem}")))?;
        let meta = match num(2) {
            Some(Ok(max)) => conn.query_row(&format!("SELECT COUNT(*) FROM {table} WHERE id <= ?1"), [max], |r| r.get(0))?,
            Some(Err(_)) => return Err(ImportError::Check(format!("{}: {stem}: bad max_id", counts.display()))),
            None => table_rows(conn, table)?,
        };
        out.push(CountCheck { file: format!("{stem}.csv"), table: table.to_string(), v1, meta, at_least });
    }
    Ok(out)
}

/// Load the rows of one file into `spec.table` inside the caller's
/// transaction: `INSERT OR REPLACE`, or `insert` (with the same `?N` order).
fn load_rows(
    tx: &Connection,
    spec: &Spec,
    path: &Path,
    insert: Option<&str>,
    progress: &mut impl FnMut(&str, u64),
) -> Result<u64, ImportError> {
    let mut rd = csv::ReaderBuilder::new().has_headers(true).flexible(false).from_path(path)?;
    let headers: HashMap<String, usize> = rd.headers()?.iter().enumerate().map(|(i, h)| (h.to_string(), i)).collect();
    let mut idx: Vec<Option<usize>> = Vec::new();
    for (dst, src, _) in spec.cols {
        match headers.get(*src) {
            Some(&i) => idx.push(Some(i)),
            None if spec.optional_cols.contains(src) => idx.push(None),
            None => return Err(ImportError::Csv(format!("{}: no column {src} (for {}.{dst})", spec.file, spec.table))),
        }
    }
    let names: Vec<&str> = spec.cols.iter().map(|c| c.0).collect();
    let marks: Vec<String> = (1..=names.len()).map(|i| format!("?{i}")).collect();
    // Events: `key` and `source` copied out of the payload while loading
    // (the feeds and the attribution counts read them), rather than an
    // UPDATE of every row afterwards.
    let event_keys = spec.table == "db_event" && insert.is_none();
    let payload_at = spec.cols.iter().position(|c| c.0 == "payload");
    let sql = match insert {
        Some(s) => s.to_string(),
        None if event_keys => format!(
            "INSERT OR REPLACE INTO {} ({}, key, source) VALUES ({}, ?{}, ?{})",
            spec.table,
            names.join(", "),
            marks.join(", "),
            names.len() + 1,
            names.len() + 2
        ),
        None => format!("INSERT OR REPLACE INTO {} ({}) VALUES ({})", spec.table, names.join(", "), marks.join(", ")),
    };
    let mut n = 0u64;
    {
        let mut st = tx.prepare(&sql)?;
        let mut rec = csv::StringRecord::new();
        let mut vals: Vec<Value> = Vec::with_capacity(names.len());
        while rd.read_record(&mut rec)? {
            vals.clear();
            for ((dst, _, conv), i) in spec.cols.iter().zip(&idx) {
                let v = match i {
                    None => default_of(*conv),
                    Some(i) => {
                        let raw = rec.get(*i).unwrap_or("");
                        convert(raw, *conv).map_err(|why| ImportError::Bad {
                            file: spec.file.into(),
                            line: rec.position().map(|p| p.line()).unwrap_or(0),
                            col: dst.to_string(),
                            value: raw.chars().take(80).collect(),
                            why,
                        })?
                    }
                };
                vals.push(v);
            }
            if event_keys {
                let (key, source) = match payload_at.map(|i| &vals[i]) {
                    Some(Value::Text(p)) => event_key_source(p),
                    _ => (Value::Null, Value::Null),
                };
                vals.push(key);
                vals.push(source);
            }
            st.execute(params_from_iter(vals.iter()))?;
            n += 1;
            if n.is_multiple_of(500_000) {
                progress(spec.file, n);
            }
        }
    }
    progress(spec.file, n);
    Ok(n)
}

fn load_progress(tx: &Connection, path: &Path) -> Result<u64, ImportError> {
    let mut rd = csv::ReaderBuilder::new().has_headers(true).from_path(path)?;
    let headers: Vec<String> = rd.headers()?.iter().map(str::to_string).collect();
    let mut n = 0;
    {
        let mut st = tx.prepare("INSERT OR REPLACE INTO progress_snapshot(bucket_start, row) VALUES (?1, ?2)")?;
        for rec in rd.records() {
            let rec = rec?;
            let mut row = serde_json::Map::new();
            let mut bucket = None;
            for (h, raw) in headers.iter().zip(rec.iter()) {
                if h == "id" {
                    continue;
                }
                let v = if raw.is_empty() {
                    serde_json::Value::Null
                } else if h == "bucket_start" || h == "captured_at" {
                    let ms = parse_ts(raw).ok_or(ImportError::Bad {
                        file: "progresssnapshot.csv".into(),
                        line: n + 2,
                        col: h.clone(),
                        value: raw.into(),
                        why: "not a timestamp",
                    })?;
                    if h == "bucket_start" {
                        bucket = Some(ms);
                    }
                    serde_json::Value::from(ms)
                } else if let Ok(i) = raw.parse::<i64>() {
                    serde_json::Value::from(i)
                } else if let Ok(f) = raw.parse::<f64>() {
                    serde_json::Value::from(f)
                } else {
                    serde_json::Value::from(raw)
                };
                row.insert(h.clone(), v);
            }
            let Some(bucket) = bucket else { continue };
            st.execute(rusqlite::params![bucket, serde_json::Value::Object(row).to_string()])?;
            n += 1;
        }
    }
    Ok(n)
}

fn convert(raw: &str, conv: Conv) -> Result<Value, &'static str> {
    Ok(match conv {
        Text => Value::Text(raw.to_string()),
        TextNull => {
            if raw.is_empty() {
                Value::Null
            } else {
                Value::Text(raw.to_string())
            }
        }
        Int => Value::Integer(if raw.is_empty() { 0 } else { raw.parse().map_err(|_| "not an integer")? }),
        IntNull => {
            if raw.is_empty() {
                Value::Null
            } else {
                Value::Integer(raw.parse().map_err(|_| "not an integer")?)
            }
        }
        Real => Value::Real(if raw.is_empty() { 0.0 } else { raw.parse().map_err(|_| "not a number")? }),
        Bool => Value::Integer(match raw {
            "t" | "true" | "True" | "1" => 1,
            "f" | "false" | "False" | "0" | "" => 0,
            _ => return Err("not a boolean"),
        }),
        Ts => {
            if raw.is_empty() {
                Value::Null
            } else {
                Value::Integer(parse_ts(raw).ok_or("not a timestamp")?)
            }
        }
        Ts0 => Value::Integer(if raw.is_empty() { 0 } else { parse_ts(raw).ok_or("not a timestamp")? }),
        Json(d) => Value::Text(if raw.is_empty() { d.to_string() } else { raw.to_string() }),
    })
}

/// Postgres `timestamptz` text (ISO DateStyle) -> Unix milliseconds:
/// `2026-11-28 09:00:00[.ffffff][+HH[:MM[:SS]]]` (also `T` and `Z`).  A
/// bare number is taken as Unix milliseconds already.
pub fn parse_ts(s: &str) -> Option<i64> {
    let s = s.trim();
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse().ok();
    }
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> { std::str::from_utf8(&b[r]).ok()?.parse().ok() };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if b[4] != b'-' || b[7] != b'-' || !(b[10] == b' ' || b[10] == b'T') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut i = 19;
    let mut micros = 0i64;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let frac = std::str::from_utf8(&b[start..i]).ok()?;
        let mut f = frac.chars().take(6).collect::<String>();
        while f.len() < 6 {
            f.push('0');
        }
        micros = f.parse().ok()?;
    }
    let mut offset_s = 0i64;
    if i < b.len() {
        match b[i] {
            b'Z' => {}
            b'+' | b'-' => {
                let sign = if b[i] == b'-' { -1 } else { 1 };
                let rest = std::str::from_utf8(&b[i + 1..]).ok()?;
                let parts: Vec<&str> = rest.split(':').collect();
                let hh: i64 = parts.first()?.parse().ok()?;
                let mm: i64 = parts.get(1).map(|x| x.parse().ok()).unwrap_or(Some(0))?;
                let ss: i64 = parts.get(2).map(|x| x.parse().ok()).unwrap_or(Some(0))?;
                offset_s = sign * (hh * 3600 + mm * 60 + ss);
            }
            _ => return None,
        }
    }
    let days = days_from_civil(y, mo, d);
    let secs = days * 86_400 + h * 3600 + mi * 60 + se - offset_s;
    Some(secs * 1000 + micros / 1000)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps() {
        assert_eq!(parse_ts("1970-01-01 00:00:00+00"), Some(0));
        assert_eq!(parse_ts("1970-01-01 00:00:01.5+00"), Some(1500));
        assert_eq!(parse_ts("2026-11-28 09:00:00.123456+00"), Some(1_795_856_400_123));
        assert_eq!(parse_ts("2026-11-28 10:00:00.123456+01"), Some(1_795_856_400_123));
        assert_eq!(parse_ts("2026-11-28T09:00:00Z"), Some(1_795_856_400_000));
        assert_eq!(parse_ts("2026-11-28 03:30:00-05:30"), Some(1_795_856_400_000));
        assert_eq!(parse_ts("1795856400123"), Some(1_795_856_400_123));
        assert_eq!(parse_ts("garbage"), None);
        assert_eq!(days_from_civil(2000, 3, 1), 11017);
    }
}
