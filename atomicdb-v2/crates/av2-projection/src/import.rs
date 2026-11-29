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
    Bad { file: String, line: u64, col: String, value: String, why: &'static str },
}
impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::Io(e) => write!(f, "I/O: {e}"),
            ImportError::Csv(e) => write!(f, "csv: {e}"),
            ImportError::Sql(e) => write!(f, "sqlite: {e}"),
            ImportError::Bad { file, line, col, value, why } => write!(f, "{file}:{line}: column {col} = {value:?}: {why}"),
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
    pub seconds: f64,
}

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
        let n = load_file(conn, spec, &path, &mut progress)?;
        report.loaded.push((spec.file.to_string(), n));
    }
    // ProgressSnapshot: every column into the row JSON.
    let path = dir.join("progresssnapshot.csv");
    if path.exists() {
        let n = load_progress(conn, &path)?;
        report.loaded.push(("progresssnapshot.csv".into(), n));
    } else {
        report.missing.push("progresssnapshot.csv".into());
    }
    let tx = conn.transaction()?;
    // Event keys and sources for the feeds and the attribution counts.
    tx.execute_batch(
        "UPDATE db_event SET key = json_extract(payload, '$.key') WHERE json_valid(payload) AND json_type(payload, '$.key') = 'text';
         UPDATE db_event SET source = json_extract(payload, '$.source') WHERE json_valid(payload) AND json_type(payload, '$.source') = 'text';
         DELETE FROM contrib_total; DELETE FROM contrib_day;
         INSERT INTO contrib_total(machine, delivered_by, nodes, tasks, seconds)
             SELECT machine, delivered_by, SUM(nodes_searched), COUNT(*), SUM(elapsed_seconds) FROM task
             WHERE state = 'COMPLETED' GROUP BY machine, delivered_by;
         INSERT INTO contrib_day(day, machine, delivered_by, nodes, tasks, seconds, first_completed)
             SELECT completed / 86400000, machine, delivered_by, SUM(nodes_searched), COUNT(*), SUM(elapsed_seconds), MIN(completed) FROM task
             WHERE state = 'COMPLETED' AND completed IS NOT NULL GROUP BY completed / 86400000, machine, delivered_by;
         UPDATE task SET backers = json_array_length(also_requested_by) WHERE json_valid(also_requested_by);",
    )?;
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

fn load_file(conn: &mut Connection, spec: &Spec, path: &Path, progress: &mut impl FnMut(&str, u64)) -> Result<u64, ImportError> {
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
    let sql = format!("INSERT OR REPLACE INTO {} ({}) VALUES ({})", spec.table, names.join(", "), marks.join(", "));
    let tx = conn.transaction()?;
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
            st.execute(params_from_iter(vals.iter()))?;
            n += 1;
            if n.is_multiple_of(500_000) {
                progress(spec.file, n);
            }
        }
    }
    tx.commit()?;
    progress(spec.file, n);
    Ok(n)
}

fn load_progress(conn: &mut Connection, path: &Path) -> Result<u64, ImportError> {
    let mut rd = csv::ReaderBuilder::new().has_headers(true).from_path(path)?;
    let headers: Vec<String> = rd.headers()?.iter().map(str::to_string).collect();
    let tx = conn.transaction()?;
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
    tx.commit()?;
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
