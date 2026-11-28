//! What a landing case (`ingest_queue.apply_job`) read outside the graph,
//! as the prepared inputs the v2 landing takes (`av2_shim::landing`):
//! the task row, the account's trust, the mate proofs v1 prepared before its
//! transaction, the TB decision, and the clock of the pass history.
//!
//! The clock: v2 carries the time in the input (plan 2.2); the case does
//! not record v1's `timezone.now()` as such, so the time is taken from the
//! `at` v1 wrote in the landed position's newest `analysis_passes` entry
//! (the one value that clock fed).  A case with no such write (a skipped
//! landing) needs no clock.

use serde_json::{Map, Value, json};

fn rows_of<'a>(case: &'a Value, sql_prefix: &str) -> Option<(&'a Value, Vec<String>)> {
    for q in case.get("queries").and_then(Value::as_array)? {
        let sql = q.get("sql").and_then(Value::as_str).unwrap_or("");
        if sql.starts_with(sql_prefix) {
            let cols = q
                .get("cols")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|c| c.as_str().unwrap_or("").to_string()).collect())
                .unwrap_or_default();
            return Some((q, cols));
        }
    }
    None
}

/// The prepared inputs of a `stage_a` case.
pub fn prepared(case: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some((q, cols)) = rows_of(case, "SELECT \"atomicdb_analysistask\".\"source\"")
        && let Some(row) = q.get("rows").and_then(Value::as_array).and_then(|r| r.first()).and_then(Value::as_array)
    {
        let m: Map<String, Value> = cols.iter().cloned().zip(row.iter().cloned()).collect();
        out.insert("task".into(), Value::Object(m));
    }
    // `account_trusted`: an `exists()` on the trust table (no query for an
    // empty account, or with the gate off).
    let gate = case.pointer("/settings/ATOMICDB_CLOSURE_TRUST_GATE").and_then(Value::as_bool).unwrap_or(true);
    let trusted = if !gate {
        true
    } else if let Some((q, _)) = rows_of(case, "SELECT %s AS \"a\" FROM \"atomicdb_trustedaccount\"") {
        q.get("n").and_then(Value::as_u64).unwrap_or(0) > 0
    } else {
        false
    };
    out.insert("trusted".into(), json!(trusted));
    if let Some(mp) = case.pointer("/notes/mate_proofs").filter(|v| !v.is_null()) {
        out.insert("mate_proofs".into(), mp.clone());
    }
    if case.pointer("/notes/tb_rejected").and_then(Value::as_bool) == Some(true) {
        out.insert("tb".into(), json!("rejected"));
    } else if let Some(tb) = case.pointer("/notes/tb_prepared").filter(|v| !v.is_null()) {
        out.insert("tb".into(), tb.clone());
    }
    // MPV-5.4: what the server's tables said of the end of a TB line is a
    // probe the case does not record; its one trace is v1's TB closure of
    // that end (`_close_tb_line_end`: status, closure 'TB', slack 0).
    let mut tb_ends = Map::new();
    for q in case.get("queries").and_then(Value::as_array).into_iter().flatten() {
        let sql = q.get("sql").and_then(Value::as_str).unwrap_or("");
        let p = q.get("params").and_then(Value::as_array);
        if sql.starts_with("UPDATE \"atomicdb_position\" SET \"status\" = %s, \"closure\" = %s, \"clock_slack\" = %s")
            && q.get("n").and_then(Value::as_u64) == Some(1)
            && let Some(p) = p
            && p.get(1).and_then(Value::as_str) == Some("TB")
            && let (Some(status), Some(key)) = (p.first().and_then(Value::as_str), p.get(4).and_then(Value::as_str))
        {
            tb_ends.insert(key.to_string(), json!(status));
        }
    }
    // Diagnostic (`AV2_GOLDEN_RACES=1`): the closures v1 tried and lost to a
    // concurrent closer (a compare-and-swap `UPDATE ... WHERE status =
    // 'UNKNOWN'` that touched no row).  v2 skips them as v1 did; a case clean
    // only this way differs because of the race, not because of a rule.
    if std::env::var("AV2_GOLDEN_RACES").is_ok_and(|v| v == "1") {
        let mut lost = Vec::new();
        for q in case.get("queries").and_then(Value::as_array).into_iter().flatten() {
            let sql = q.get("sql").and_then(Value::as_str).unwrap_or("");
            if sql.starts_with("UPDATE \"atomicdb_position\" SET \"status\" = %s")
                && sql.ends_with("\"atomicdb_position\".\"status\" = %s)")
                && q.get("n").and_then(Value::as_u64) == Some(0)
            {
                let keys = q.get("params").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
                lost.extend(keys.filter(|k| k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit())).map(|k| json!(k)));
            }
        }
        out.insert("lost_cas".into(), Value::Array(lost));
    }
    if !tb_ends.is_empty() {
        out.insert("tb_line_ends".into(), Value::Object(tb_ends));
    }
    if let Some(key) = case.pointer("/inputs/position").and_then(Value::as_str) {
        for c in case.get("commits").and_then(Value::as_array).into_iter().flatten() {
            let passes = c.pointer(&format!("/positions/{key}/analysis_passes"));
            let parsed = match passes {
                Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
                Some(v) => Some(v.clone()),
                None => None,
            };
            if let Some(at) = parsed.as_ref().and_then(|p| p.pointer("/0/at")).and_then(Value::as_str) {
                out.insert("now".into(), json!(at));
            }
        }
    }
    out
}
