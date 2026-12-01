//! What a landing starts from: the worker's submit (v1 `IngestJob.payload`,
//! v2 `av2_queue::Claim`) and the task it answers (the `AnalysisTask` columns
//! `apply_job` reads), parsed the way `ingest_queue.apply_job` parses them.

use av2_rules::effects::{ClosureSource, Provenance};
use serde_json::{Map, Value};

/// Python's `int(x or 0)` for a JSON value (`None` where `int()` raises).
pub fn py_int_or0(v: Option<&Value>) -> Option<i64> {
    match v {
        None | Some(Value::Null) => Some(0),
        Some(Value::Bool(b)) => Some(*b as i64),
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_u64().map(|u| u.min(i64::MAX as u64) as i64)).or_else(|| {
            let f = n.as_f64()?;
            f.is_finite().then(|| f.trunc() as i64)
        }),
        Some(Value::String(s)) if s.is_empty() => Some(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Python's `float(x or 0.0)`.
pub fn py_float_or0(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => Some(0.0),
        Some(Value::Bool(b)) => Some(*b as u8 as f64),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) if s.is_empty() => Some(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// A worker's search result as `apply_job` reads it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Search {
    /// `payload.get('lines') or []`: the MultiPV lines, White's view, as sent.
    pub lines: Vec<Value>,
    /// `int(payload.get('nodes') or 0)`: the nodes the worker searched.
    pub nodes: u64,
    /// `float(payload.get('elapsed') or 0.0)`.
    pub elapsed: f64,
    pub machine: String,
    pub username: String,
    /// `bool(payload.get('restricted'))`: searched with `searchmoves`.
    pub restricted: bool,
    /// A worker tablebase result (`tb_wdl`, `tb_dtz`), as sent.
    pub tb_wdl: Option<Value>,
    pub tb_dtz: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PayloadError {
    NotAnObject,
    BadNumber(&'static str),
}

impl std::fmt::Display for PayloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PayloadError::NotAnObject => write!(f, "the payload is not a JSON object"),
            PayloadError::BadNumber(k) => write!(f, "payload field {k} is not a number"),
        }
    }
}
impl std::error::Error for PayloadError {}

impl Search {
    /// Parse a v1 `IngestJob.payload` (`{"lines": [...], "nodes": N,
    /// "elapsed": s, "machine", "username", "restricted", "tb_wdl", "tb_dtz"}`).
    pub fn from_payload(payload: &Value) -> Result<Search, PayloadError> {
        let empty = Map::new();
        let p = match payload {
            Value::Object(m) => m,
            Value::Null => &empty,
            _ => return Err(PayloadError::NotAnObject),
        };
        let lines = match p.get("lines") {
            Some(Value::Array(a)) => a.clone(),
            // `payload.get('lines') or []`: any falsy value is no lines; a
            // truthy non-list would make v1 fail later, keep it out.
            _ => Vec::new(),
        };
        let nodes = py_int_or0(p.get("nodes")).ok_or(PayloadError::BadNumber("nodes"))?.max(0) as u64;
        let elapsed = py_float_or0(p.get("elapsed")).ok_or(PayloadError::BadNumber("elapsed"))?;
        let s = |k: &str| match p.get(k) {
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        let opt = |k: &str| p.get(k).filter(|v| !v.is_null()).cloned();
        Ok(Search {
            lines,
            nodes,
            elapsed,
            machine: s("machine"),
            username: s("username"),
            restricted: crate::showcase::truthy(p.get("restricted")),
            tb_wdl: opt("tb_wdl"),
            tb_dtz: opt("tb_dtz"),
        })
    }
}

/// The task a search answers, as `apply_job` reads it (`AnalysisTask`
/// `source`, `requested_by`, `budget_nodes`, `route`, `then_verify`,
/// `delivered_by`, `engine_sha`).  `None` fields: a deleted task (v1's
/// `.first()` returned None).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskContext {
    pub task: Option<u64>,
    pub source: Option<String>,
    pub requested_by: String,
    pub budget_nodes: Option<i64>,
    pub route: String,
    pub then_verify: bool,
    /// The task's `improve` (the "improve distance" request).
    pub improve: bool,
    pub delivered_by: String,
    pub engine_sha: String,
}

impl TaskContext {
    /// From an `AnalysisTask` row (any subset of its columns).
    pub fn from_row(task: Option<u64>, row: Option<&Map<String, Value>>) -> TaskContext {
        let Some(r) = row else { return TaskContext { task, ..TaskContext::default() } };
        let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        TaskContext {
            task,
            source: r.get("source").and_then(Value::as_str).map(str::to_string),
            requested_by: s("requested_by"),
            budget_nodes: r.get("budget_nodes").and_then(Value::as_i64),
            route: s("route"),
            then_verify: crate::showcase::truthy(r.get("then_verify")),
            improve: crate::showcase::truthy(r.get("improve")),
            delivered_by: s("delivered_by"),
            engine_sha: s("engine_sha"),
        }
    }

    /// `delivered_by or payload username or ''`: the account every closure of
    /// the landing is attributed to and whose trust is asked (REV-2).
    pub fn account(&self, search: &Search) -> String {
        if !self.delivered_by.is_empty() { self.delivered_by.clone() } else { search.username.clone() }
    }

    /// CAS-4.1 / CAS-4.2: the closure attribution of the landing.
    pub fn attribution(&self, search: &Search) -> av2_rules::effects::Attribution {
        av2_rules::effects::Attribution {
            source: self.source.as_deref().map(ClosureSource::parse).unwrap_or(ClosureSource::None),
            provenance: Some(Provenance::clean(self.task, &self.account(search), &self.engine_sha)),
        }
    }
}

/// EXP-5.1 `ingest_queue.arbiter_budget(lines, searched, budget)`: the
/// task's budget for a search whose first line is a mate and that stopped
/// short of it, else the nodes searched.
pub fn arbiter_budget(lines: &[Value], searched: u64, budget: Option<i64>) -> u64 {
    let first = lines.first().and_then(Value::as_object);
    match (first, budget) {
        (Some(f), Some(b)) if !crate::showcase::is_none(f, "mate") && b > 0 && (b as u64) > searched => b as u64,
        _ => searched,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// test_mate_stop.py::ArbiterBudgetTests (5 tests).
    #[test]
    fn arbiter_budget_of_a_mate_stop() {
        let mate = |m: i64| json!({"move": "e2e4", "eval_cp": 9997, "mate": m, "pv": ["e2e4"]});
        let plain = json!({"move": "e2e4", "eval_cp": 30, "mate": null, "pv": ["e2e4"]});
        // test_a_mate_stop_arbitrates_with_its_budget
        assert_eq!(arbiter_budget(&[mate(3)], 2_432, Some(128_000_000)), 128_000_000);
        // test_a_mated_side_counts_too
        assert_eq!(arbiter_budget(&[mate(-4)], 2_432, Some(128_000_000)), 128_000_000);
        // test_a_pass_without_a_mate_arbitrates_with_its_nodes
        assert_eq!(arbiter_budget(std::slice::from_ref(&plain), 2_432, Some(128_000_000)), 2_432);
        // test_a_mate_in_a_later_line_is_not_a_mate_stop
        assert_eq!(arbiter_budget(&[plain, mate(3)], 2_432, Some(128_000_000)), 2_432);
        // test_a_full_search_is_unchanged
        assert_eq!(arbiter_budget(&[mate(3)], 130_000_000, Some(128_000_000)), 130_000_000);
        assert_eq!(arbiter_budget(&[], 7, Some(128_000_000)), 7);
        assert_eq!(arbiter_budget(&[mate(3)], 7, None), 7);
    }

    #[test]
    fn payload_parsing_follows_python() {
        let s = Search::from_payload(&json!({"lines": [], "nodes": "128", "elapsed": null, "restricted": 1})).unwrap();
        assert_eq!((s.nodes, s.elapsed, s.restricted), (128, 0.0, true));
        let s = Search::from_payload(&json!({"nodes": 12.9})).unwrap();
        assert_eq!(s.nodes, 12);
        assert!(Search::from_payload(&json!({"nodes": "x"})).is_err());
    }
}
