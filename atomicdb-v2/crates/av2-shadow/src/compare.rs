//! Field-by-field comparison of what v1 and v2 hold and serve for a position.
//!
//! - Stored values: every column v2 models (`av2_shim::v1::MODELED`), both
//!   sides normalised with `av2_shim::v1::normalise` (the golden replay's
//!   rules).  `priority` and `updated` are not compared (owner decision D5,
//!   plan 2.2.4).
//! - Out-edges: move -> child key.
//! - The served answer (`api/query`): av2-compat's comparison under
//!   `tests/golden/normalize.json`, in snapshot mode with key order checked.

use std::collections::BTreeMap;

use av2_compat::diff::{Mode, Options, Severity, compare};
use av2_compat::rules::{EndpointRules, Rules};
use av2_model::{GraphRead, PosId, key::Key};
use av2_shim::v1::{self, Encoded};
use serde_json::{Number, Value};
use xxhash_rust::xxh3::Xxh3;

use crate::obs::{FieldDiff, Row};

/// Out-edges of a position: move (UCI) -> child key.
pub type Edges = BTreeMap<String, String>;

/// What one side holds and serves for one position.  `row` is `None` when
/// the side does not have the position.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Side {
    pub row: Option<Row>,
    pub edges: Edges,
    /// The `api/query` body, when it was asked for.
    pub body: Option<String>,
}

impl Side {
    /// A hash of everything compared, to tell whether a side moved between
    /// two attempts.
    pub fn hash(&self) -> u64 {
        let mut h = Xxh3::new();
        match &self.row {
            None => h.update(b"absent"),
            Some(r) => {
                for c in v1::MODELED {
                    let v = v1::normalise(c, r.get(*c).unwrap_or(&Value::Null));
                    h.update(c.as_bytes());
                    h.update(v.to_string().as_bytes());
                }
            }
        }
        for (m, k) in &self.edges {
            h.update(m.as_bytes());
            h.update(k.as_bytes());
        }
        if let Some(b) = &self.body {
            h.update(b"body");
            h.update(b.as_bytes());
        }
        h.digest()
    }
}

/// Every modeled column of a v2 position, as v1 would store it.
pub fn row_of(g: &dyn GraphRead, id: PosId) -> Row {
    let core = g.core(id);
    let ext = g.ext(id).unwrap_or_default();
    let blob = |r: av2_model::BlobRef| if r.is_none() { None } else { g.blob(r) };
    let enc = Encoded { core, ext, fen: g.fen(id), analysis: blob(ext.analysis), passes: blob(ext.passes), won_line: blob(ext.won_line) };
    v1::decode(&enc)
}

/// The out-edges of a v2 position, keyed by move.
pub fn edges_of(g: &dyn GraphRead, id: PosId) -> Edges {
    let mut buf = Vec::new();
    g.children(id, &mut buf);
    buf.iter().map(|e| (e.mv.to_uci(), key_of(g, e.child))).collect()
}

/// The v1 key (sha256 hex of the canonical FEN) of a v2 position.
pub fn key_of(g: &dyn GraphRead, id: PosId) -> String {
    g.fen(id).map(|f| Key::of_canonical_fen(&f).to_hex()).unwrap_or_default()
}

/// The v2 id of a v1 key.
pub fn id_of(g: &dyn GraphRead, key: &str) -> Option<PosId> {
    let fp = Key::from_hex(key).ok()?.fingerprint();
    g.lookup(&fp)
}

const INT_COLUMNS: &[&str] = &[
    "eval_cp",
    "backed_eval",
    "backed_plies",
    "backed_nodes",
    "mate_in",
    "clock_slack",
    "depth_invested",
    "nodes_invested",
    "visits",
    "campaign_id",
];
const BOOL_COLUMNS: &[&str] = &["expanded", "reachable"];

/// A column of a v1 row read as text (Postgres `COPY` text format, `None` =
/// NULL), typed as Django would hand it over.
pub fn typed(column: &str, text: Option<&str>) -> Value {
    let Some(t) = text else { return Value::Null };
    if INT_COLUMNS.contains(&column) {
        return t.parse::<i64>().map(Value::from).unwrap_or_else(|_| Value::String(t.into()));
    }
    if BOOL_COLUMNS.contains(&column) {
        return match t {
            "t" | "true" => Value::Bool(true),
            "f" | "false" => Value::Bool(false),
            _ => Value::String(t.into()),
        };
    }
    if column == "time_invested" {
        // Rust's parser rounds correctly; serde_json's default one can be
        // one ulp off (`221.45999999999998`).
        return t.parse::<f64>().ok().and_then(Number::from_f64).map(Value::Number).unwrap_or_else(|| Value::String(t.into()));
    }
    if v1::JSON_COLUMNS.contains(&column) {
        return serde_json::from_str(t).unwrap_or_else(|_| Value::String(t.into()));
    }
    Value::String(t.into())
}

/// Longest text kept verbatim for a large column in an attempt.
pub const SLIM_TEXT: usize = 160;

/// A large column's value as an attempt keeps it: the JSON columns and
/// `won_line` longer than [`SLIM_TEXT`] become `"~<bytes>B #<xxh3> <prefix>"`
/// (two different values never print the same; the classes read none of
/// them).  Other columns are kept as they are.
pub fn slim_value(column: &str, v: Value) -> Value {
    if !(v1::JSON_COLUMNS.contains(&column) || column == "won_line") || v.is_null() {
        return v;
    }
    let text = match &v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    if text.len() <= SLIM_TEXT {
        return v;
    }
    let prefix: String = text.chars().take(80).collect();
    Value::String(format!("~{}B #{:016x} {prefix}", text.len(), xxhash_rust::xxh3::xxh3_64(text.as_bytes())))
}

/// The columns the classes read; an attempt keeps only these of each row.
pub const EVIDENCE_COLUMNS: &[&str] = &[
    "status",
    "closure",
    "proof",
    "mate_in",
    "clock_slack",
    "eval_cp",
    "backed_eval",
    "backed_move",
    "backed_plies",
    "backed_nodes",
    "best_move",
    "nodes_invested",
];

/// A row cut to [`EVIDENCE_COLUMNS`].
pub fn slim_row(row: &Row) -> Row {
    EVIDENCE_COLUMNS.iter().filter_map(|c| row.get(*c).map(|v| ((*c).to_string(), v.clone()))).collect()
}

/// The stored columns that differ.
pub fn diff_rows(v1_row: &Row, v2_row: &Row) -> Vec<FieldDiff> {
    let mut out = Vec::new();
    for c in v1::MODELED {
        let a = v1::normalise(c, v1_row.get(*c).unwrap_or(&Value::Null));
        let b = v1::normalise(c, v2_row.get(*c).unwrap_or(&Value::Null));
        if a != b {
            out.push(FieldDiff::new("row", c, slim_value(c, a), slim_value(c, b)));
        }
    }
    out
}

/// The out-edges that differ (missing on one side, or leading elsewhere).
pub fn diff_edges(v1_edges: &Edges, v2_edges: &Edges) -> Vec<FieldDiff> {
    let mut out = Vec::new();
    let opt = |k: Option<&String>| k.map(|s| Value::String(s.clone())).unwrap_or(Value::Null);
    for m in v1_edges.keys().chain(v2_edges.keys().filter(|m| !v1_edges.contains_key(*m))) {
        let (a, b) = (v1_edges.get(m), v2_edges.get(m));
        if a != b {
            out.push(FieldDiff::new("edge", m, opt(a), opt(b)));
        }
    }
    out
}

/// The comparison of served answers: av2-compat's rules for `api/query`.
pub struct BodyRules {
    rules: EndpointRules,
}

impl BodyRules {
    pub fn load(path: &std::path::Path) -> Result<BodyRules, String> {
        Ok(BodyRules { rules: Rules::load(path)?.for_endpoint("query")? })
    }

    /// The rules file that ships with the workspace.
    pub fn default_rules() -> Result<BodyRules, String> {
        BodyRules::load(std::path::Path::new(av2_compat::defaults::RULES))
    }

    pub fn diff(&self, v1_body: &str, v2_body: &str) -> Vec<FieldDiff> {
        if v1_body == v2_body {
            return Vec::new();
        }
        let (a, b) = match (av2_compat::json::parse(v1_body), av2_compat::json::parse(v2_body)) {
            (Ok(a), Ok(b)) => (a, b),
            _ => {
                let mut d = FieldDiff::new("body", "$", Value::String(v1_body.into()), Value::String(v2_body.into()));
                d.note = "failure not JSON".into();
                return vec![d];
            }
        };
        let found = compare(&self.rules, Options { mode: Mode::Snapshot, strict_order: true }, &a, &b);
        if found.is_empty() {
            // Same values, other bytes (number text, escaping, spacing).
            let mut d = FieldDiff::new("body", "$", Value::String(v1_body.into()), Value::String(v2_body.into()));
            d.note = "failure bytes".into();
            return vec![d];
        }
        found
            .into_iter()
            .map(|d| {
                let mut f = FieldDiff::new("body", &d.path, Value::String(d.expected), Value::String(d.actual));
                f.note = format!("{} {}", d.severity.name(), d.what);
                f
            })
            .collect()
    }
}

/// The row path (`$.moves[3]`) of a served difference inside the move
/// table, if it is one.
pub fn move_row_path(field: &str) -> Option<&str> {
    let rest = field.strip_prefix("$.moves[")?;
    let end = rest.find(']')?;
    rest[..end].parse::<usize>().ok()?;
    Some(&field[..8 + end + 1])
}

/// For every differing row of the move table: `(row path, move)`.  The path
/// indexes v1's rows, except for a row only v2 has (`extra row`), which
/// indexes v2's; av2-compat names the move of a missing or extra row.
pub fn move_rows(diffs: &[FieldDiff], v1_body: &str, v2_body: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let parsed = |b: &str| av2_compat::json::parse(b).ok();
    let (b1, b2) = (parsed(v1_body), parsed(v2_body));
    let uci_at = |body: &Option<av2_compat::json::Json>, i: usize| -> Option<String> {
        body.as_ref()?.get("moves")?.as_array()?.get(i)?.get("uci")?.as_str().map(str::to_string)
    };
    for d in diffs.iter().filter(|d| d.what == "body") {
        let Some(path) = move_row_path(&d.field) else { continue };
        if out.contains_key(path) {
            continue;
        }
        let i: usize = path[8..path.len() - 1].parse().unwrap_or(0);
        let named = d.note.split_once("row uci=").map(|(_, u)| u.trim().trim_matches('"').to_string());
        let uci = if d.note.contains("extra row") { named.or_else(|| uci_at(&b2, i)) } else { named.or_else(|| uci_at(&b1, i)) };
        if let Some(u) = uci {
            out.insert(path.to_string(), u);
        }
    }
    out
}

/// Is this body difference allowed by `normalize.json` itself (a budgeted
/// path in snapshot mode, or an owner decision)?
pub fn body_severity(d: &FieldDiff) -> Option<Severity> {
    let first = d.note.split(' ').next()?;
    match first {
        "failure" => Some(Severity::Failure),
        "warning" => Some(Severity::Warning),
        "info" => Some(Severity::Info),
        _ => None,
    }
}

/// Every difference between the two sides of one position.
pub fn diff(v1_side: &Side, v2_side: &Side, body_rules: Option<&BodyRules>) -> Vec<FieldDiff> {
    let (a, b) = match (&v1_side.row, &v2_side.row) {
        (None, None) => return Vec::new(),
        (Some(_), None) => return vec![FieldDiff::new("presence", "position", Value::from("present"), Value::Null)],
        (None, Some(_)) => return vec![FieldDiff::new("presence", "position", Value::Null, Value::from("present"))],
        (Some(a), Some(b)) => (a, b),
    };
    let mut out = diff_rows(a, b);
    out.extend(diff_edges(&v1_side.edges, &v2_side.edges));
    if let (Some(rules), Some(x), Some(y)) = (body_rules, &v1_side.body, &v2_side.body) {
        out.extend(rules.diff(x, y));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(v: Value) -> Row {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn large_columns_are_kept_small() {
        let big = json!({"lines": vec![json!({"move": "e2e4", "pv": "e2e4 e7e5 g1f3 b8c6 f1b5"}); 40]});
        let s = slim_value("last_analysis", big.clone());
        let t = s.as_str().unwrap();
        assert!(t.starts_with('~') && t.len() < 140, "{t}");
        let mut other = big.clone();
        other["lines"][39]["move"] = json!("d2d4");
        assert_ne!(slim_value("last_analysis", other), s, "different values never print the same");
        assert_eq!(slim_value("eval_cp", json!(12)), json!(12));
        assert_eq!(slim_value("last_analysis", json!({"a": 1})), json!({"a": 1}));
        let r = row(json!({"status": "DRAW", "last_analysis": big, "visits": 3, "mate_in": null}));
        assert_eq!(slim_row(&r), row(json!({"status": "DRAW", "mate_in": null})));
    }

    #[test]
    fn typed_columns_from_copy_text() {
        assert_eq!(typed("eval_cp", Some("-37")), json!(-37));
        assert_eq!(typed("eval_cp", None), Value::Null);
        assert_eq!(typed("expanded", Some("t")), json!(true));
        assert_eq!(typed("time_invested", Some("221.45999999999998")), json!(221.45999999999998));
        assert_eq!(typed("last_analysis", Some("{\"a\": [1, 2.5]}")), json!({"a": [1, 2.5]}));
        assert_eq!(typed("status", Some("WHITE_WIN")), json!("WHITE_WIN"));
    }

    #[test]
    fn rows_compare_normalised() {
        let a = row(json!({"status": "UNKNOWN", "closure": "", "eval_cp": 12, "analysis_passes": null, "last_analysis": "{\"x\": 1}"}));
        let b = row(json!({"status": "UNKNOWN", "closure": null, "eval_cp": 12, "analysis_passes": [], "last_analysis": {"x": 1}}));
        assert!(diff_rows(&a, &b).is_empty(), "{:?}", diff_rows(&a, &b));
        let c = row(json!({"status": "WHITE_WIN", "eval_cp": 12}));
        let d = diff_rows(&a, &c);
        let fields: Vec<&str> = d.iter().map(|x| x.field.as_str()).collect();
        assert!(fields.contains(&"status") && fields.contains(&"last_analysis"), "{fields:?}");
    }

    #[test]
    fn edges_and_presence() {
        let a: Edges = [("e2e4".to_string(), "k1".to_string()), ("d2d4".into(), "k2".into())].into();
        let b: Edges = [("e2e4".to_string(), "k1".to_string()), ("g1f3".into(), "k3".into())].into();
        let d = diff_edges(&a, &b);
        assert_eq!(d.len(), 2);
        assert_eq!((d[0].field.as_str(), &d[0].v2), ("d2d4", &Value::Null));
        assert_eq!((d[1].field.as_str(), &d[1].v1), ("g1f3", &Value::Null));
        let present = Side { row: Some(Row::new()), ..Side::default() };
        let d = diff(&present, &Side::default(), None);
        assert_eq!(d[0].what, "presence");
        assert_ne!(present.hash(), Side::default().hash());
    }

    #[test]
    fn bodies_compare_under_normalize_json() {
        let rules = BodyRules::default_rules().unwrap();
        let body = r#"{"status": "UNKNOWN", "best_move": "e2e4", "moves": [{"uci": "e2e4", "score": 10}]}"#;
        assert!(rules.diff(body, body).is_empty());
        // best_move is budgeted: a warning, not a failure
        let other = r#"{"status": "UNKNOWN", "best_move": "d2d4", "moves": [{"uci": "e2e4", "score": 10}]}"#;
        let d = rules.diff(body, other);
        assert_eq!(d.len(), 1);
        assert_eq!(body_severity(&d[0]), Some(Severity::Warning));
        let wrong = r#"{"status": "DRAW", "best_move": "e2e4", "moves": [{"uci": "e2e4", "score": 10}]}"#;
        assert_eq!(body_severity(&rules.diff(body, wrong)[0]), Some(Severity::Failure));
        let spaced = r#"{"status":"UNKNOWN", "best_move": "e2e4", "moves": [{"uci": "e2e4", "score": 10}]}"#;
        assert_eq!(rules.diff(body, spaced)[0].note, "failure bytes");
    }
}
