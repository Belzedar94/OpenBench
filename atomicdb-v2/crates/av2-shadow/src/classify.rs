//! Which differences are expected, and why.
//!
//! A difference that held still ([`crate::settle`]) is **explained** when a
//! class below accounts for it, and the class is active in the expectations
//! file (`atomicdb-v2/tests/shadow/expected.json`).  Everything else is
//! **unexplained**: the phase 6 gate wants none for 14 days.
//!
//! The classes follow the golden-case classification (`docs/golden-report.md`,
//! `av2-golden --classify`); the capture artefacts there (concurrent reads,
//! edges inserted mid-batch, post-commit rechecks) do not exist here, where
//! a difference only counts once both sides held still past v2's catch-up.
//!
//! | class | what it explains |
//! |---|---|
//! | `D1-mate-proof` | `proof` ENGINE on one side and ANDOR on the other, same `status`: the online mate proof stopped at a step budget (v2) or at a wall-clock second (production's hot patch); `clock_slack` and `won_line` of the same position follow it |
//! | `D1-walk-budget` | a served path `normalize.json` marks as budgeted (repetition and returning rows, their scores, the arrow): v1's 1.5 s line walk |
//! | `decision` | a served path `normalize.json` lists under an owner decision |
//! | `D2-noise-cut` | `backed_eval` within the noise cut (`epsilon_cp`), with the `backed_*` columns that follow; only once D2 is enabled in v2 |
//! | `D3-tie-order` | `best_move` / `backed_move` where v1's and v2's moves lead to children that stand equal (status, `mate_in`, best known eval) |
//! | `D4-claim-on-edge` | `eval_cp` of an open position no search has reached (a claim: `nodes_invested` and `backed_nodes` 0 on both sides) |
//! | `DEV-DTM-1` | the documented deviation of DTM-1.1 (`docs/rules-port-status.md`, "Documented deviations"): P decisive with the same `mate_in` m on both sides, v1's `best_move` child (v1's row) of P's status with `mate_in` != m - 1, v2's (v2's row) with m - 1; `backed_move` may differ the same way |
//! | `listed:<id>` | an entry of the file's `listed` array (a key, a field, values) |
//!
//! | `searched-nodes-pending` | `$.moves[i].searched_nodes` where v2 answers null: the queue's completed budgets do not reach the live store yet (until then v2 knows a child's deepest search only from the ladder fields of its ext record) |
//!
//! Served differences that follow from an explained stored difference of
//! the same position (`$.trust` after `proof`, `$.best_move` and the row
//! order after a move tie, ...) take its class.  A differing row of the
//! move table (`$.moves[i]...`) takes the class of the child it shows,
//! compared on its own row by the pass ([`crate::obs::ChildObs`]): an
//! explained child explains the row, an unexplained child leaves it
//! unexplained, an equal child leaves it to the rules above.

use std::collections::{BTreeMap, BTreeSet};

use av2_compat::diff::Severity;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::compare::body_severity;
use crate::obs::{Attempt, FieldDiff, Row};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Class {
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub why: String,
    /// `D2-noise-cut`: the noise cut in centipawns (`BACKED_EPSILON_CP`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epsilon_cp: Option<i64>,
}

/// An accepted difference named one by one.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Listed {
    pub id: String,
    pub why: String,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub what: Option<String>,
    #[serde(default)]
    pub field: Option<String>,
    #[serde(default)]
    pub v1: Option<Value>,
    #[serde(default)]
    pub v2: Option<Value>,
    /// Last UTC day (`YYYY-MM-DD`) the entry holds; empty = no end.
    #[serde(default)]
    pub until: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Expectations {
    pub version: u32,
    #[serde(default)]
    pub classes: BTreeMap<String, Class>,
    #[serde(default)]
    pub listed: Vec<Listed>,
}

pub const D1_MATE_PROOF: &str = "D1-mate-proof";
pub const D1_WALK_BUDGET: &str = "D1-walk-budget";
pub const DECISION: &str = "decision";
pub const D2_NOISE_CUT: &str = "D2-noise-cut";
pub const D3_TIE_ORDER: &str = "D3-tie-order";
pub const D4_CLAIM: &str = "D4-claim-on-edge";
pub const DEV_DTM_1: &str = "DEV-DTM-1";
pub const SEARCHED_PENDING: &str = "searched-nodes-pending";
pub const UNEXPLAINED: &str = "unexplained";

/// Every built-in class, in report order.
pub const CLASSES: &[&str] = &[D1_MATE_PROOF, D1_WALK_BUDGET, DECISION, D2_NOISE_CUT, D3_TIE_ORDER, D4_CLAIM, DEV_DTM_1, SEARCHED_PENDING];

impl Expectations {
    pub fn load(path: &std::path::Path) -> Result<Expectations, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let e: Expectations = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        if e.version != 1 {
            return Err(format!("{}: version {} (this build reads 1)", path.display(), e.version));
        }
        for name in e.classes.keys() {
            if !CLASSES.contains(&name.as_str()) {
                return Err(format!("{}: unknown class {name:?}", path.display()));
            }
        }
        Ok(e)
    }

    /// The file that ships with the workspace.
    pub fn default_path() -> std::path::PathBuf {
        std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/shadow/expected.json"))
    }

    pub fn active(&self, class: &str) -> bool {
        self.classes.get(class).is_some_and(|c| c.active)
    }

    fn epsilon(&self) -> i64 {
        self.classes.get(D2_NOISE_CUT).and_then(|c| c.epsilon_cp).unwrap_or(10)
    }

    /// A short digest of the file's content, recorded in every report.
    pub fn digest(&self) -> String {
        let text = serde_json::to_string(self).unwrap_or_default();
        format!("{:016x}", xxhash_rust::xxh3::xxh3_64(text.as_bytes()))
    }
}

/// The classification of one settled difference.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Verdict {
    pub explained: bool,
    /// Distinct classes, `unexplained` included when any field is.
    pub classes: Vec<String>,
    /// The class of each difference, in the attempt's order.
    pub per_diff: Vec<String>,
}

fn text<'a>(row: Option<&'a Row>, col: &str) -> Option<&'a str> {
    row?.get(col)?.as_str().filter(|s| !s.is_empty())
}

fn int(row: Option<&Row>, col: &str) -> Option<i64> {
    row?.get(col)?.as_i64()
}

fn both<T: PartialEq>(a: Option<T>, b: Option<T>) -> bool {
    a.is_some() && a == b
}

/// The served paths a class may also explain on its position.
fn served_follow(class: &str, path: &str, what: &str) -> bool {
    let at = |p: &str| path == p || path.starts_with(&format!("{p}.")) || path.starts_with(&format!("{p}["));
    match class {
        D1_MATE_PROOF => at("$.trust"),
        D3_TIE_ORDER | DEV_DTM_1 => at("$.best_move") || (path == "$.moves" && what.contains("row order")),
        D2_NOISE_CUT => at("$.score") || at("$.backed_plies") || at("$.best_move") || (path == "$.moves" && what.contains("row order")),
        D4_CLAIM => at("$.point") || at("$.score"),
        _ => false,
    }
}

fn listed_match(l: &Listed, key: &str, d: &FieldDiff, day: &str) -> bool {
    if l.until.as_deref().is_some_and(|u| !u.is_empty() && day > u) {
        return false;
    }
    l.key.as_deref().is_none_or(|k| k == key)
        && l.what.as_deref().is_none_or(|w| w == d.what)
        && l.field.as_deref().is_none_or(|f| f == d.field)
        && l.v1.as_ref().is_none_or(|v| *v == d.v1)
        && l.v2.as_ref().is_none_or(|v| *v == d.v2)
}

/// Classify the differences of `a` (a settled attempt) on UTC day `day`.
pub fn classify(a: &Attempt, exp: &Expectations, day: &str) -> Verdict {
    let r1 = a.evidence.v1_row.as_ref();
    let r2 = a.evidence.v2_row.as_ref();
    let row_diff = |field: &str| a.diffs.iter().find(|d| d.what == "row" && d.field == field);
    let same = |col: &str| both(r1.and_then(|r| r.get(col)), r2.and_then(|r| r.get(col)));

    // D1: the mate proof's budget, on `proof`.
    let proofs = ["ENGINE", "ANDOR"];
    let mate_proof = row_diff("proof").is_some_and(|d| {
        let (x, y) = (d.v1.as_str().unwrap_or(""), d.v2.as_str().unwrap_or(""));
        x != y && proofs.contains(&x) && proofs.contains(&y) && same("status")
    });
    // D2: the noise cut, on `backed_eval`.
    let eps = exp.epsilon();
    let noise = row_diff("backed_eval").is_some_and(|d| match (d.v1.as_i64(), d.v2.as_i64()) {
        (Some(x), Some(y)) => (x - y).abs() <= eps,
        _ => false,
    });
    // D4: a claim on a child no search reached.
    let unsearched = |r: Option<&Row>| {
        text(r, "status").unwrap_or("UNKNOWN") == "UNKNOWN" && int(r, "nodes_invested") == Some(0) && int(r, "backed_nodes") == Some(0)
    };
    let claim = unsearched(r1) && unsearched(r2);
    // DEV-DTM-1 (rules-port-status.md, "Documented deviations"): P decisive
    // with the same mate_in m on both sides; v1's move leads to a child of
    // P's status whose mate_in is not m - 1, v2's to one whose mate_in is.
    let dtm = (|| {
        let st = text(r1, "status").filter(|s| *s != "UNKNOWN")?;
        let m = int(r1, "mate_in")?;
        if text(r2, "status") != Some(st) || int(r2, "mate_in") != Some(m) {
            return None;
        }
        let (c1, c2) = (a.evidence.v1_best.as_ref()?, a.evidence.v2_best.as_ref()?);
        Some(c1.status.as_deref() == Some(st) && c1.mate_in != Some(m - 1) && c2.status.as_deref() == Some(st) && c2.mate_in == Some(m - 1))
    })()
    .unwrap_or(false);

    let mut per: Vec<Option<String>> = a
        .diffs
        .iter()
        .map(|d| {
            let c: Option<&str> = match (d.what.as_str(), d.field.as_str()) {
                ("row", "proof") if mate_proof => Some(D1_MATE_PROOF),
                ("row", "clock_slack" | "won_line") if mate_proof => Some(D1_MATE_PROOF),
                ("row", "best_move" | "backed_move") if a.evidence.tie == Some(true) => Some(D3_TIE_ORDER),
                ("row", "best_move" | "backed_move") if dtm => Some(DEV_DTM_1),
                ("row", "backed_eval" | "backed_nodes" | "backed_plies" | "backed_move") if noise => Some(D2_NOISE_CUT),
                ("row", "eval_cp") if claim => Some(D4_CLAIM),
                _ => None,
            };
            c.filter(|c| exp.active(c)).map(str::to_string)
        })
        .collect();
    // Served differences: first those that follow an explained stored one
    // (a changed arrow after a move tie is the tie, not the walk budget),
    // then what normalize.json itself allows.
    let stored: BTreeSet<String> = a.diffs.iter().zip(&per).filter(|(d, _)| d.what == "row").filter_map(|(_, c)| c.clone()).collect();
    // Rows of the move table that differ because the child they show does:
    // the child's verdict (an unexplained child leaves its row unexplained,
    // whatever the path).
    let child_verdicts: BTreeMap<&str, Verdict> = a
        .evidence
        .children
        .iter()
        .filter(|(_, c)| !c.diffs.is_empty())
        .map(|(p, c)| (p.as_str(), classify(&child_attempt(a, c), exp, day)))
        .collect();
    let explained_children: BTreeSet<&str> =
        child_verdicts.values().filter(|v| v.explained).flat_map(|v| v.classes.iter().map(String::as_str)).collect();
    let any_unexplained_child = child_verdicts.values().any(|v| !v.explained);
    let mut forced = vec![false; a.diffs.len()];
    for ((d, c), f) in a.diffs.iter().zip(per.iter_mut()).zip(forced.iter_mut()) {
        if c.is_some() || d.what != "body" {
            continue;
        }
        if let Some(v) = crate::compare::move_row_path(&d.field).and_then(|p| child_verdicts.get(p)) {
            if v.explained {
                *c = Some(v.classes.join("+"));
            } else {
                *f = true;
            }
            continue;
        }
        if d.field == "$.moves" && d.note.contains("row order") && !explained_children.is_empty() && !any_unexplained_child {
            *c = Some(explained_children.iter().copied().collect::<Vec<_>>().join("+"));
        }
    }
    for ((d, c), f) in a.diffs.iter().zip(per.iter_mut()).zip(&forced) {
        if c.is_some() || *f || d.what != "body" {
            continue;
        }
        *c = stored.iter().find(|s| served_follow(s, &d.field, &d.note)).cloned().or_else(|| {
            let class = if searched_pending(d) {
                SEARCHED_PENDING
            } else {
                match body_severity(d) {
                    Some(Severity::Warning) => D1_WALK_BUDGET,
                    Some(Severity::Info) => DECISION,
                    _ => return None,
                }
            };
            exp.active(class).then(|| class.to_string())
        });
    }
    // Listed entries.
    for (d, c) in a.diffs.iter().zip(per.iter_mut()) {
        if c.is_none()
            && let Some(l) = exp.listed.iter().find(|l| listed_match(l, &a.key, d, day))
        {
            *c = Some(format!("listed:{}", l.id));
        }
    }
    let per_diff: Vec<String> = per.into_iter().map(|c| c.unwrap_or_else(|| UNEXPLAINED.to_string())).collect();
    let classes: BTreeSet<String> = per_diff.iter().flat_map(|c| c.split('+').map(str::to_string)).collect();
    Verdict { explained: !classes.contains(UNEXPLAINED), classes: classes.into_iter().collect(), per_diff }
}

/// A child of `a` (from its evidence) as an attempt of its own.
fn child_attempt(a: &Attempt, c: &crate::obs::ChildObs) -> Attempt {
    Attempt {
        key: c.key.clone(),
        source: a.source,
        pass: a.pass.clone(),
        at_unix: a.at_unix,
        v1_ids: None,
        v2_ids: None,
        v1_hash: 0,
        v2_hash: 0,
        body: false,
        diffs: c.diffs.clone(),
        evidence: crate::obs::Evidence { v1_row: c.v1_row.clone(), v2_row: c.v2_row.clone(), ..Default::default() },
    }
}

/// `$.moves[i].searched_nodes` where v2 has no value: the deepest completed
/// search of the child comes from the queue, which the live store does not
/// receive yet.
fn searched_pending(d: &FieldDiff) -> bool {
    let v2 = d.v2.as_str().unwrap_or("");
    crate::compare::move_row_path(&d.field).is_some_and(|p| d.field[p.len()..] == *".searched_nodes")
        && (v2 == "null" || v2.starts_with("null "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obs::{Evidence, Source};
    use serde_json::json;

    fn exp(active: &[&str]) -> Expectations {
        let mut e = Expectations { version: 1, ..Default::default() };
        for c in CLASSES {
            e.classes.insert((*c).into(), Class { active: active.contains(c), why: String::new(), epsilon_cp: Some(10) });
        }
        e
    }

    fn row(v: Value) -> Row {
        v.as_object().unwrap().clone()
    }

    fn attempt(diffs: Vec<FieldDiff>, r1: Value, r2: Value, tie: Option<bool>) -> Attempt {
        Attempt {
            key: "k".into(),
            source: Source::Random,
            pass: String::new(),
            at_unix: 0,
            v1_ids: None,
            v2_ids: None,
            v1_hash: 1,
            v2_hash: 2,
            body: true,
            diffs,
            evidence: Evidence { v1_row: Some(row(r1)), v2_row: Some(row(r2)), tie, ..Evidence::default() },
        }
    }

    fn d(what: &str, field: &str, v1: Value, v2: Value) -> FieldDiff {
        FieldDiff::new(what, field, v1, v2)
    }

    #[test]
    fn mate_proof_budget_and_what_follows() {
        let a = attempt(
            vec![
                d("row", "proof", json!("ENGINE"), json!("ANDOR")),
                d("row", "clock_slack", json!(null), json!(40)),
                FieldDiff { note: "failure value".into(), ..d("body", "$.trust", json!("\"ENGINE\""), json!("\"ANDOR\"")) },
            ],
            json!({"status": "WHITE_WIN", "proof": "ENGINE"}),
            json!({"status": "WHITE_WIN", "proof": "ANDOR"}),
            None,
        );
        let v = classify(&a, &exp(CLASSES), "2026-11-28");
        assert!(v.explained, "{v:?}");
        assert_eq!(v.classes, vec![D1_MATE_PROOF.to_string()]);
        // Inactive class: unexplained.
        assert!(!classify(&a, &exp(&[]), "2026-11-28").explained);
        // A status difference is never a proof budget.
        let b = attempt(
            vec![d("row", "proof", json!("ENGINE"), json!("ANDOR"))],
            json!({"status": "WHITE_WIN"}),
            json!({"status": "DRAW"}),
            None,
        );
        assert!(!classify(&b, &exp(CLASSES), "2026-11-28").explained);
    }

    #[test]
    fn ties_dtm_deviation_noise_and_claims() {
        let all = exp(CLASSES);
        let tie = attempt(vec![d("row", "best_move", json!("f7f8q"), json!("f7f8r"))], json!({}), json!({}), Some(true));
        assert_eq!(classify(&tie, &all, "x").classes, vec![D3_TIE_ORDER.to_string()]);
        let no_tie = attempt(vec![d("row", "best_move", json!("f7f8q"), json!("f7f8r"))], json!({}), json!({}), Some(false));
        assert!(!classify(&no_tie, &all, "x").explained);
        // DEV-DTM-1: `…5027665`, v1 27 next to a mate in 31 through c5c6; v2 f5g6.
        let p = json!({"closure": "MINIMAX", "status": "WHITE_WIN", "mate_in": 27});
        let child = |mv: &str, mate: i64| crate::obs::BestChild {
            mv: mv.into(),
            key: "c".into(),
            status: Some("WHITE_WIN".into()),
            mate_in: Some(mate),
        };
        let mut dtm = attempt(
            vec![d("row", "best_move", json!("c5c6"), json!("f5g6")), d("row", "backed_move", json!("c5c6"), json!("f5g6"))],
            p.clone(),
            p.clone(),
            Some(false),
        );
        dtm.evidence.v1_best = Some(child("c5c6", 30));
        dtm.evidence.v2_best = Some(child("f5g6", 26));
        assert_eq!(classify(&dtm, &all, "x").classes, vec![DEV_DTM_1.to_string()]);
        // v1's row is consistent (its move gives the distance): not the deviation.
        let mut fine = dtm.clone();
        fine.evidence.v1_best = Some(child("c5c6", 26));
        assert!(!classify(&fine, &all, "x").explained);
        // the distance itself differs: not the deviation.
        let mut far = dtm.clone();
        far.evidence.v2_row = Some(row(json!({"status": "WHITE_WIN", "mate_in": 25})));
        assert!(!classify(&far, &all, "x").explained);
        // without v1's child row nothing is assumed
        let mut blind = dtm.clone();
        blind.evidence.v1_best = None;
        assert!(!classify(&blind, &all, "x").explained);
        let noise = attempt(
            vec![d("row", "backed_eval", json!(120), json!(127)), d("row", "backed_plies", json!(3), json!(5))],
            json!({}),
            json!({}),
            None,
        );
        assert!(classify(&noise, &all, "x").explained);
        assert!(!classify(&noise, &exp(&[D3_TIE_ORDER]), "x").explained, "D2 is off until enabled");
        let far = attempt(vec![d("row", "backed_eval", json!(120), json!(160))], json!({}), json!({}), None);
        assert!(!classify(&far, &all, "x").explained);
        let open = json!({"status": "UNKNOWN", "nodes_invested": 0, "backed_nodes": 0});
        let claim = attempt(vec![d("row", "eval_cp", json!(35), json!(null))], open.clone(), open, None);
        assert_eq!(classify(&claim, &all, "x").classes, vec![D4_CLAIM.to_string()]);
        let searched = json!({"status": "UNKNOWN", "nodes_invested": 128000000, "backed_nodes": 0});
        let real = attempt(vec![d("row", "eval_cp", json!(35), json!(36))], searched.clone(), searched, None);
        assert!(!classify(&real, &all, "x").explained);
    }

    #[test]
    fn move_rows_take_their_childs_class() {
        let all = exp(CLASSES);
        let body = |field: &str, v1: &str, v2: &str| FieldDiff { note: "failure value".into(), ..d("body", field, json!(v1), json!(v2)) };
        let open = json!({"status": "UNKNOWN", "nodes_invested": 0, "backed_nodes": 0});
        let claim = crate::obs::ChildObs {
            uci: "e2e4".into(),
            key: "c1".into(),
            diffs: vec![d("row", "eval_cp", json!(35), json!(null))],
            v1_row: Some(row(open.clone())),
            v2_row: Some(row(open)),
        };
        let searched = json!({"status": "UNKNOWN", "nodes_invested": 9, "backed_nodes": 0});
        let real = crate::obs::ChildObs {
            uci: "d2d4".into(),
            key: "c2".into(),
            diffs: vec![d("row", "eval_cp", json!(35), json!(36))],
            v1_row: Some(row(searched.clone())),
            v2_row: Some(row(searched)),
        };
        let equal = crate::obs::ChildObs { uci: "g1f3".into(), key: "c3".into(), ..Default::default() };
        let mut a = attempt(
            vec![
                body("$.moves[0].score", "35", "null"),
                body("$.moves[0].point", "35", "null"),
                body("$.moves[2].searched_nodes", "int 128000000", "null null"),
            ],
            json!({}),
            json!({}),
            None,
        );
        a.evidence.children.insert("$.moves[0]".into(), claim);
        a.evidence.children.insert("$.moves[2]".into(), equal);
        let v = classify(&a, &all, "x");
        assert_eq!(v.per_diff, vec![D4_CLAIM, D4_CLAIM, SEARCHED_PENDING], "{v:?}");
        assert!(v.explained);
        // A child that differs unexplained leaves its row unexplained, even on
        // a budgeted path.
        let mut b = attempt(
            vec![FieldDiff { note: "warning value".into(), ..d("body", "$.moves[1].score", json!("35"), json!("36")) }],
            json!({}),
            json!({}),
            None,
        );
        b.evidence.children.insert("$.moves[1]".into(), real);
        assert_eq!(classify(&b, &all, "x").per_diff, vec![UNEXPLAINED]);
        // searched_nodes with a value on v2's side is a real difference.
        let c = attempt(vec![body("$.moves[2].searched_nodes", "int 128000000", "int 4000000")], json!({}), json!({}), None);
        assert!(!classify(&c, &all, "x").explained);
    }

    #[test]
    fn served_budgets_decisions_and_listed() {
        let mut e = exp(CLASSES);
        let walk = FieldDiff { note: "warning value".into(), ..d("body", "$.moves[2].repetition", json!("true"), json!("false")) };
        let dec = FieldDiff { note: "info decision D7".into(), ..d("body", "$.x", json!("1"), json!("2")) };
        let bad = FieldDiff { note: "failure value".into(), ..d("body", "$.status", json!("\"DRAW\""), json!("\"UNKNOWN\"")) };
        let a = attempt(vec![walk, dec, bad.clone()], json!({}), json!({}), None);
        let v = classify(&a, &e, "2026-11-28");
        assert_eq!(v.per_diff, vec![D1_WALK_BUDGET, DECISION, UNEXPLAINED]);
        e.listed.push(Listed {
            id: "status-x".into(),
            why: "test".into(),
            field: Some("$.status".into()),
            until: Some("2026-11-30".into()),
            ..Listed::default()
        });
        assert!(classify(&a, &e, "2026-11-28").explained);
        assert!(!classify(&a, &e, "2026-12-01").explained, "expired");
        // A served difference that follows no stored one stays unexplained.
        let lone = attempt(
            vec![FieldDiff { note: "failure value".into(), ..d("body", "$.trust", json!(""), json!("")) }],
            json!({}),
            json!({}),
            None,
        );
        assert!(!classify(&lone, &exp(CLASSES), "x").explained);
    }

    #[test]
    fn the_shipped_file_loads() {
        let e = Expectations::load(&Expectations::default_path()).unwrap();
        for c in CLASSES {
            assert!(e.classes.contains_key(*c), "{c} is missing from expected.json");
        }
        assert!(e.active(D2_NOISE_CUT), "D2 is in production since 30-Nov-2026: v2 has no noise cut");
    }
}
