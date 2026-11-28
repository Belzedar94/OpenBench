//! One MultiPV line of a search as v1 reads it: a JSON object with `move`,
//! `pv`, `mate`, `eval_cp` (after score normalisation, SB-8).  The accessors
//! reproduce v1's type tests (`isinstance(pv, list)`, `isinstance(ev, int)
//! and not isinstance(ev, bool)`, `mate is not None`).

use serde_json::Value;

/// `line.get('move')` when it is a string.
pub fn mv(line: &Value) -> Option<&str> {
    line.get("move").and_then(Value::as_str)
}

/// `line.get('pv')` when it is a list; its items as strings (a non-string
/// item can never equal a legal move, so it is kept as an impossible move).
pub fn pv(line: &Value) -> Option<Vec<String>> {
    let a = line.get("pv")?.as_array()?;
    Some(a.iter().map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| "\u{0}".into())).collect())
}

/// `line.get('mate')`, `None` for a missing key or JSON null.  v1 compares
/// it with 0 (`mate > 0`); a non-numeric value is treated as "not a mate".
pub fn mate(line: &Value) -> Option<f64> {
    let m = line.get("mate")?;
    if m.is_null() {
        return None;
    }
    if let Some(b) = m.as_bool() {
        return Some(if b { 1.0 } else { 0.0 });
    }
    m.as_f64()
}

/// True when `mate` is present at all (`line.get('mate') is not None`).
pub fn has_mate(line: &Value) -> bool {
    line.get("mate").is_some_and(|m| !m.is_null())
}

/// `eval_cp` when it is an `int` and not a `bool`.
pub fn eval_cp_int(line: &Value) -> Option<i64> {
    let e = line.get("eval_cp")?;
    if e.is_boolean() {
        return None;
    }
    e.as_i64()
}
