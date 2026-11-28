//! Reading a position's showcase (v1 `Position.last_analysis`) the way the
//! idle repair and the autosolve arms read it (Q-10.20, SOL-4.1, SOL-4.2).
//!
//! `last_analysis` is a JSON list of line dicts.  The *current* lines are the
//! dict lines without a truthy `prior_pass` (the lines kept from a wider pass
//! before it are not what the position shows).  Python's `isinstance(x, int)`
//! is true for booleans; the helpers below follow that where v1 does not
//! exclude `bool` explicitly.

use serde_json::Value;

/// Python truthiness of a JSON value.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `isinstance(v, int)` (booleans included, as Python counts them).
pub fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(*b as i64),
        Value::Number(n) if n.is_i64() => n.as_i64(),
        // A u64 beyond i64: still an int; saturate (only compared against
        // small thresholds).
        Value::Number(n) if n.is_u64() => Some(i64::MAX),
        _ => None,
    }
}

/// `isinstance(v, int) and not isinstance(v, bool)`.
pub fn py_int_not_bool(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(_) => None,
        other => py_int(other),
    }
}

/// The lines of a `last_analysis` value: the list itself (`for line in
/// (last_analysis or [])`).  A dict iterates its keys in Python, which are
/// never line dicts, so it has no lines; the v2 blob form `{"lines": [...]}`
/// is unwrapped by the environment before it gets here.
pub fn lines(last_analysis: Option<&Value>) -> &[Value] {
    crate::frontier::analysis_lines(last_analysis)
}

/// The top line has no mate and an int score outside the mate band (the
/// tail of `idle_repair.shallow_showcase` and `backlog.best_line_shallow`).
pub fn quiet_top(top: &serde_json::Map<String, Value>) -> bool {
    if top.get("mate").map(|m| !m.is_null()).unwrap_or(false) {
        return false;
    }
    matches!(top.get("eval_cp").and_then(py_int), Some(s) if s.unsigned_abs() < crate::consts::MATE_BAND as u64)
}

/// The current lines: dict lines without a truthy `prior_pass`.
pub fn current_lines(last_analysis: Option<&Value>) -> Vec<&serde_json::Map<String, Value>> {
    lines(last_analysis)
        .iter()
        .filter_map(|l| l.as_object())
        .filter(|o| !o.get("prior_pass").map(truthy).unwrap_or(false))
        .collect()
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `ingest.info_fields(raw).get(name)`: the integer after the last
/// `\bname (\d+)\b` match of a UCI `info` line (`_INFO_RE.findall`, later
/// matches overwrite earlier ones in the dict).  `None` when `raw` is not a
/// non-empty string or holds no such field.  A value too large for `u64` is
/// `u64::MAX` (Python's `int` has no bound; only compared with thresholds).
pub fn info_field(raw: Option<&Value>, name: &str) -> Option<u64> {
    const FIELDS: [&str; 6] = ["depth", "seldepth", "nodes", "nps", "time", "hashfull"];
    let Some(Value::String(raw)) = raw else { return None };
    if raw.is_empty() {
        return None;
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut found = None;
    let mut i = 0;
    // findall scans left to right; at each position the alternatives are
    // tried in order and a match resumes the scan after its end.
    while i < chars.len() {
        let boundary = i == 0 || !is_word(chars[i - 1]);
        let mut matched = None;
        if boundary && is_word(chars[i]) {
            for f in FIELDS {
                let fc: Vec<char> = f.chars().collect();
                let end = i + fc.len();
                if end >= chars.len() || chars[i..end] != fc[..] || chars[end] != ' ' {
                    continue;
                }
                let mut j = end + 1;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
                if j == end + 1 {
                    continue;
                }
                // `\b` after the digits: end of text or a non-word char
                // (a digit run cannot backtrack to a boundary inside it).
                if j < chars.len() && is_word(chars[j]) {
                    continue;
                }
                let digits: String = chars[end + 1..j].iter().collect();
                matched = Some((f, digits.parse::<u64>().unwrap_or(u64::MAX), j));
                break;
            }
        }
        match matched {
            Some((f, value, j)) => {
                if f == name {
                    found = Some(value);
                }
                i = j;
            }
            None => i += 1,
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn info_fields_like_v1() {
        let raw = json!("info depth 15 seldepth 24 multipv 1 score cp 30 nodes 128001500 nps 6000000 hashfull 412 tbhits 0 time 21000 pv e1e2");
        assert_eq!(info_field(Some(&raw), "depth"), Some(15));
        assert_eq!(info_field(Some(&raw), "seldepth"), Some(24));
        assert_eq!(info_field(Some(&raw), "nodes"), Some(128_001_500));
        // Later matches win; `seldepth` is not `depth`; digits must end on a boundary.
        assert_eq!(info_field(Some(&json!("info depth 3 depth 9")), "depth"), Some(9));
        assert_eq!(info_field(Some(&json!("info seldepth 9")), "depth"), None);
        assert_eq!(info_field(Some(&json!("info depth 9x")), "depth"), None);
        assert_eq!(info_field(Some(&json!("")), "depth"), None);
        assert_eq!(info_field(Some(&json!(12)), "depth"), None);
        assert_eq!(info_field(None, "depth"), None);
    }

    #[test]
    fn current_lines_skip_prior_passes() {
        let a = json!([{"move": "a", "prior_pass": true}, "junk", {"move": "b", "prior_pass": 0}]);
        let c = current_lines(Some(&a));
        assert_eq!(c.len(), 1);
        assert_eq!(c[0]["move"], "b");
        assert!(current_lines(Some(&json!({"lines": []}))).is_empty());
    }
}
