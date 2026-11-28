//! The JSON side of a landing: what is stored of a pass (EXP-2.3, EXP-2.4).
//!
//! Lines are kept as the worker sent them (`serde_json::Value` objects, every
//! key preserved); these functions reproduce v1's Python on them, type tests
//! included (`isinstance(line, dict)`, `line.get('mate') is None`, truthiness).

use serde_json::{Map, Value, json};
use std::sync::LazyLock;

/// `ingest.STORED_PV_MAX_PLIES`.
pub const STORED_PV_MAX_PLIES: usize = 24;
/// `ingest.PASS_HISTORY_MAX`.
pub const PASS_HISTORY_MAX: usize = 6;
/// The showcase keeps the first 8 lines of a pass (`lines[:8]`).
pub const SHOWCASE_LINES: usize = 8;
/// `last_analysis` holds at most 10 entries (`(snapshot + prior)[:10]`).
pub const SHOWCASE_MAX_ENTRIES: usize = 10;

/// Python truthiness of a JSON value.
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `line.get(name) is None`: missing or JSON null.
pub fn is_none(line: &Map<String, Value>, name: &str) -> bool {
    matches!(line.get(name), None | Some(Value::Null))
}

static INFO_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\b(depth|seldepth|nodes|nps|time|hashfull) (\d+)\b").expect("valid regex"));

/// `ingest.info_fields(raw)`: the integers of a UCI `info` line (the last
/// occurrence of a name wins, as a Python dict comprehension does).  Empty for
/// a missing or non-string raw line.
pub fn info_fields(raw: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(Value::String(raw)) = raw else { return out };
    for c in INFO_RE.captures_iter(raw) {
        let n = &c[2];
        // Python's int() of a digit string never fails; beyond u64 keep the
        // number as an f64 (no real engine prints one).
        let v = n.parse::<u64>().map(Value::from).unwrap_or_else(|_| json!(n.parse::<f64>().unwrap_or(f64::MAX)));
        out.insert(c[1].to_string(), v);
    }
    out
}

/// `ingest.capped_analysis(lines)`: what is stored of a pass.  Non-objects
/// are dropped; a line with no mate score and a list PV longer than
/// [`STORED_PV_MAX_PLIES`] keeps the first plies and gets `pv_truncated`.
pub fn capped_analysis(lines: &[Value]) -> Vec<Value> {
    let mut stored = Vec::new();
    for line in lines {
        let Value::Object(m) = line else { continue };
        if is_none(m, "mate")
            && let Some(Value::Array(pv)) = m.get("pv")
            && pv.len() > STORED_PV_MAX_PLIES
        {
            let mut c = m.clone();
            c.insert("pv".into(), Value::Array(pv[..STORED_PV_MAX_PLIES].to_vec()));
            c.insert("pv_truncated".into(), Value::Bool(true));
            stored.push(Value::Object(c));
            continue;
        }
        stored.push(line.clone());
    }
    stored
}

/// `ingest.pass_summary(lines, nodes_budget, best_eval, best_move,
/// restricted, showcase, now)`: one entry of `analysis_passes`.
pub fn pass_summary(
    lines: &[Value],
    nodes_budget: u64,
    best_eval: Option<&Value>,
    best_move: Option<&str>,
    restricted: bool,
    showcase: bool,
    at: &str,
) -> Value {
    let top = lines.iter().find_map(Value::as_object);
    let info = info_fields(top.and_then(|t| t.get("raw")));
    let mut entry = Map::new();
    entry.insert("budget".into(), json!(nodes_budget));
    entry.insert("lines".into(), json!(lines.iter().filter(|l| l.is_object()).count()));
    entry.insert("eval_cp".into(), best_eval.cloned().unwrap_or(Value::Null));
    entry.insert("move".into(), best_move.map(Value::from).unwrap_or(Value::Null));
    entry.insert("mate".into(), top.and_then(|t| t.get("mate")).cloned().unwrap_or(Value::Null));
    entry.insert("restricted".into(), json!(restricted));
    entry.insert("showcase".into(), json!(showcase));
    entry.insert("at".into(), json!(at));
    for name in ["depth", "seldepth", "nodes"] {
        if let Some(v) = info.get(name) {
            entry.insert(name.into(), v.clone());
        }
    }
    Value::Object(entry)
}

/// Python's `a < b` for an int and a JSON number; `None` where Python would
/// raise (`int < None`, `int < str`).
pub fn int_lt(a: u64, b: &Value) -> Option<bool> {
    match b {
        Value::Number(n) => Some(match (n.as_u64(), n.as_i64()) {
            (Some(u), _) => a < u,
            (None, Some(_)) => false, // negative
            _ => (a as f64) < n.as_f64().unwrap_or(f64::NAN),
        }),
        Value::Bool(x) => Some(a < *x as u64),
        _ => None,
    }
}

/// Python's `a > b` for an int and a JSON number.
pub fn int_gt(a: u64, b: &Value) -> Option<bool> {
    match b {
        Value::Number(n) => Some(match (n.as_u64(), n.as_i64()) {
            (Some(u), _) => a > u,
            (None, Some(_)) => true,
            _ => (a as f64) > n.as_f64().unwrap_or(f64::NAN),
        }),
        Value::Bool(x) => Some(a > *x as u64),
        _ => None,
    }
}

/// The stored showcase as v1 splits it.
#[derive(Debug, Clone, Default)]
pub struct Stored {
    /// `current`: every entry that is not an object with a truthy
    /// `prior_pass` (non-objects count as current, as in v1).
    pub current: Vec<Value>,
    /// `prior`: the objects with a truthy `prior_pass`.
    pub prior: Vec<Value>,
}

impl Stored {
    pub fn split(stored: &[Value]) -> Stored {
        let mut s = Stored::default();
        for ln in stored {
            match ln {
                Value::Object(m) if truthy(m.get("prior_pass")) => s.prior.push(ln.clone()),
                _ => s.current.push(ln.clone()),
            }
        }
        s
    }

    /// `current[0].get('_budget', 0)` when the first current entry is an
    /// object, else 0.
    pub fn stored_budget(&self) -> Value {
        match self.current.first() {
            Some(Value::Object(m)) => m.get("_budget").cloned().unwrap_or(json!(0)),
            _ => json!(0),
        }
    }
}

/// CLM-2.1 `seed_arbitrates`: false when the position has a current showcase
/// (objects without a truthy `prior_pass`) and `arbiter < showcase[0]._budget`.
/// `None` where v1 raises (a `_budget` that is not a number).
pub fn seed_arbitrates(stored: &[Value], arbiter: u64) -> Option<bool> {
    let first = stored.iter().filter_map(Value::as_object).find(|m| !truthy(m.get("prior_pass")));
    match first {
        None => Some(true),
        Some(m) => {
            let budget = m.get("_budget").cloned().unwrap_or(json!(0));
            Some(!int_lt(arbiter, &budget)?)
        }
    }
}

/// The outcome of the showcase arbitration (EXP-2.3).
#[derive(Debug, Clone, PartialEq)]
pub struct Arbitration {
    /// The pass is under the budget of the current showcase.
    pub shallower: bool,
    /// The pass takes the showcase.
    pub took_showcase: bool,
    /// The new `last_analysis` when the pass takes the showcase.
    pub last_analysis: Option<Vec<Value>>,
}

/// EXP-2.3: `snapshot = capped_analysis(lines[:8])` with `_budget = arbiter`
/// on its first line, arbitrated against the stored `last_analysis`.
/// `None` where v1 raises (a non-numeric stored `_budget`, or a pass that
/// must keep a current entry that is not an object as a prior line).
pub fn arbitrate(lines: &[Value], arbiter: u64, stored: &[Value]) -> Option<Arbitration> {
    let mut snapshot = capped_analysis(&lines[..lines.len().min(SHOWCASE_LINES)]);
    if let Some(Value::Object(first)) = snapshot.first_mut() {
        first.insert("_budget".into(), json!(arbiter));
    }
    let Stored { current, mut prior } = Stored::split(stored);
    let stored_budget = Stored { current: current.clone(), prior: Vec::new() }.stored_budget();
    let shallower = !current.is_empty() && int_lt(arbiter, &stored_budget)?;
    let took_showcase = !shallower && (current.is_empty() || int_gt(arbiter, &stored_budget)? || snapshot.len() >= current.len());
    if !took_showcase {
        return Some(Arbitration { shallower, took_showcase, last_analysis: None });
    }
    if !current.is_empty() && current.len() > snapshot.len() {
        let mut kept = Vec::with_capacity(current.len());
        for ln in &current {
            let mut m = ln.as_object()?.clone();
            m.insert("prior_pass".into(), Value::Bool(true));
            kept.push(Value::Object(m));
        }
        prior = kept;
    } else if snapshot.len() >= prior.len() {
        prior.clear();
    }
    let mut out = snapshot;
    out.extend(prior);
    out.truncate(SHOWCASE_MAX_ENTRIES);
    Some(Arbitration { shallower, took_showcase, last_analysis: Some(out) })
}

/// `[pass_summary(...)] + [e for e in old if isinstance(e, dict)]`, newest
/// first, cut to [`PASS_HISTORY_MAX`].
pub fn push_pass(summary: Value, old: &[Value]) -> Vec<Value> {
    let mut out = vec![summary];
    out.extend(old.iter().filter(|e| e.is_object()).cloned());
    out.truncate(PASS_HISTORY_MAX);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(mv: &str, cp: i64) -> Value {
        json!({"move": mv, "eval_cp": cp, "pv": [mv]})
    }

    /// test_scale_prep.py::StoredPvCapTests (4 tests).
    #[test]
    fn stored_pv_cap() {
        let long: Vec<String> = (0..60).map(|i| format!("m{i}")).collect();
        // test_a_long_non_mate_pv_is_truncated
        let l = json!({"move": "e2e4", "pv": long, "mate": null, "eval_cp": 1});
        let c = capped_analysis(&[l]);
        assert_eq!(c[0]["pv"].as_array().unwrap().len(), STORED_PV_MAX_PLIES);
        assert_eq!(c[0]["pv_truncated"], json!(true));
        // test_a_mate_line_is_kept_whole
        let m = json!({"move": "e2e4", "pv": long, "mate": 30});
        let c = capped_analysis(&[m]);
        assert_eq!(c[0]["pv"].as_array().unwrap().len(), 60);
        assert!(c[0].get("pv_truncated").is_none());
        // test_a_short_pv_is_untouched
        let s = json!({"move": "e2e4", "pv": ["e2e4", "e7e5"]});
        assert_eq!(capped_analysis(std::slice::from_ref(&s)), vec![s]);
        // test_non_dict_lines_are_dropped
        assert_eq!(capped_analysis(&[json!("nonsense"), Value::Null, line("a2a3", 1)]).len(), 1);
    }

    #[test]
    fn info_fields_reads_the_raw_line() {
        let raw = json!(
            "info depth 30 seldepth 39 multipv 1 score cp 1981 nodes 128000000 nps 1763619 hashfull 261 tbhits 407 time 72578 pv c1d1"
        );
        let f = info_fields(Some(&raw));
        assert_eq!(f["depth"], json!(30));
        assert_eq!(f["seldepth"], json!(39));
        assert_eq!(f["nodes"], json!(128000000u64));
        assert_eq!(f["time"], json!(72578));
        assert!(info_fields(None).is_empty());
        assert!(info_fields(Some(&json!(3))).is_empty());
    }

    #[test]
    fn arbitration_shapes() {
        let five: Vec<Value> = (0..5).map(|i| line(&format!("a2a{}", 3 + i), 50 - 10 * i)).collect();
        let a = arbitrate(&five, 128_000_000, &[]).unwrap();
        assert!(a.took_showcase && !a.shallower);
        let stored = a.last_analysis.unwrap();
        assert_eq!(stored[0]["_budget"], json!(128_000_000));
        // narrower and shallower: keeps everything.
        let two = &five[..2];
        let b = arbitrate(two, 8_000_000, &stored).unwrap();
        assert!(b.shallower && !b.took_showcase && b.last_analysis.is_none());
        // narrower and deeper: takes it, the wide lines become prior.
        let c = arbitrate(two, 512_000_000, &stored).unwrap();
        let la = c.last_analysis.unwrap();
        assert_eq!(la.len(), 7);
        assert_eq!(la.iter().filter(|l| truthy(l.get("prior_pass"))).count(), 5);
        // same budget, narrower: not shallower, does not take it.
        let d = arbitrate(two, 128_000_000, &stored).unwrap();
        assert!(!d.shallower && !d.took_showcase);
        assert_eq!(seed_arbitrates(&stored, 8_000_000), Some(false));
        assert_eq!(seed_arbitrates(&stored, 128_000_000), Some(true));
        assert_eq!(seed_arbitrates(&[], 1), Some(true));
    }
}
