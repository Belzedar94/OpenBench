//! `av2-golden --explain CASE[:KEY]`: why a position of a case differs.
//!
//! For each position of the case that differs (or the one named by a key
//! prefix): its row as loaded, what v1 wrote, what v2 wrote, and the same
//! for every child; plus every value the case read of those rows, in query
//! order, so that a row that changed under the batch (a concurrent commit
//! seen by a later statement under READ COMMITTED) shows up.

use crate::case::{self, POSITION};
use crate::replay::{self, Mode};
use av2_model::{Edge, GraphRead, PosId};
use av2_shim::ShimGraph;
use av2_shim::registry;
use av2_shim::v1::Row;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

const COLS: &[&str] = &[
    "status",
    "closure",
    "proof",
    "eval_cp",
    "backed_eval",
    "backed_move",
    "backed_plies",
    "backed_nodes",
    "nodes_invested",
    "mate_in",
    "clock_slack",
    "best_move",
    "won_line",
];

fn short(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::String(s) if s.len() > 30 => format!("{}..", &s[..30]),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn line(row: &Row) -> String {
    COLS.iter().map(|c| format!("{}={}", c, row.get(*c).map(short).unwrap_or_else(|| "?".into()))).collect::<Vec<_>>().join(" ")
}

fn only(row: &Row) -> String {
    let mut parts: Vec<String> = row.iter().filter(|(c, _)| COLS.contains(&c.as_str())).map(|(c, v)| format!("{c}={}", short(v))).collect();
    parts.sort();
    parts.join(" ")
}

/// Every value read of `key` in the case: column -> distinct values in read order.
pub fn reads_of(case_v: &Value, key: &str) -> BTreeMap<String, Vec<Value>> {
    let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let empty = vec![];
    for q in case_v.get("queries").and_then(Value::as_array).unwrap_or(&empty) {
        let (Some(rows), Some(cols), Some(tables)) =
            (q.get("rows").and_then(Value::as_array), q.get("cols").and_then(Value::as_array), q.get("tables").and_then(Value::as_array))
        else {
            continue;
        };
        let sql = q.get("sql").and_then(Value::as_str).unwrap_or("");
        if two_positions(sql) {
            continue;
        }
        let pos_cols: Vec<(usize, &str)> = cols
            .iter()
            .zip(tables)
            .enumerate()
            .filter(|(_, (_, t))| t.as_str() == Some(POSITION))
            .map(|(i, (c, _))| (i, c.as_str().unwrap_or("")))
            .collect();
        if pos_cols.is_empty() {
            continue;
        }
        // The row's key: the position's own `key`, or the edge column it is joined on.
        let key_idx = pos_cols.iter().find(|(_, c)| *c == "key").map(|(i, _)| *i).or_else(|| {
            let fk = if sql.contains(r#""atomicdb_edge"."child_id" = T"#) {
                "child_id"
            } else if sql.contains(r#""atomicdb_edge"."parent_id" = T"#) {
                "parent_id"
            } else {
                return None;
            };
            cols.iter().zip(tables).position(|(c, t)| c.as_str() == Some(fk) && t.as_str() == Some(case::EDGE))
        });
        let Some(ki) = key_idx else { continue };
        for r in rows {
            let Some(r) = r.as_array() else { continue };
            if r.get(ki).and_then(Value::as_str) != Some(key) {
                continue;
            }
            for (i, c) in &pos_cols {
                if *c == "key" {
                    continue;
                }
                let v = av2_shim::v1::normalise(c, r.get(*i).unwrap_or(&Value::Null));
                let seen = out.entry(c.to_string()).or_default();
                if seen.last() != Some(&v) {
                    seen.push(v);
                }
            }
        }
    }
    out
}

/// A statement that reads two different positions per row (an edge joined
/// to its parent and to its child): its position columns cannot be told
/// apart by table, so it is left out of the read histories.
fn two_positions(sql: &str) -> bool {
    sql.contains(r#""atomicdb_position"."#) && regex::Regex::new(r#"\bT\d+\.""#).unwrap().is_match(sql)
}

fn keys_in(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::String(s) if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) => {
            out.insert(s.clone());
        }
        Value::Array(a) => a.iter().for_each(|x| keys_in(x, out)),
        _ => {}
    }
}

/// Values of a position that changed between two reads of the same case
/// although the case had not written that position before the second read:
/// another transaction committed in between (READ COMMITTED), so the batch
/// did not run on one snapshot and the pre-image is not all it saw.
pub fn concurrent_changes(case_v: &Value) -> Vec<(String, String, Value, Value)> {
    let mut seen: BTreeMap<(String, String), Value> = BTreeMap::new();
    let mut written: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    let empty = vec![];
    for q in case_v.get("queries").and_then(Value::as_array).unwrap_or(&empty) {
        let sql = q.get("sql").and_then(Value::as_str).unwrap_or("");
        if sql.trim_start().to_ascii_uppercase().starts_with("UPDATE \"ATOMICDB_POSITION\"") {
            keys_in(q.get("params").unwrap_or(&Value::Null), &mut written);
            continue;
        }
        let (Some(rows), Some(cols), Some(tables)) =
            (q.get("rows").and_then(Value::as_array), q.get("cols").and_then(Value::as_array), q.get("tables").and_then(Value::as_array))
        else {
            continue;
        };
        if two_positions(sql) {
            continue;
        }
        let pos_cols: Vec<(usize, &str)> = cols
            .iter()
            .zip(tables)
            .enumerate()
            .filter(|(_, (_, t))| t.as_str() == Some(POSITION))
            .map(|(i, (c, _))| (i, c.as_str().unwrap_or("")))
            .collect();
        let ki = pos_cols.iter().find(|(_, c)| *c == "key").map(|(i, _)| *i).or_else(|| {
            let fk = if sql.contains(r#""atomicdb_edge"."child_id" = T"#) { "child_id" } else { return None };
            cols.iter().zip(tables).position(|(c, t)| c.as_str() == Some(fk) && t.as_str() == Some(case::EDGE))
        });
        let Some(ki) = ki else { continue };
        for r in rows {
            let Some(r) = r.as_array() else { continue };
            let Some(key) = r.get(ki).and_then(Value::as_str) else { continue };
            for (i, c) in &pos_cols {
                if *c == "key" {
                    continue;
                }
                let v = av2_shim::v1::normalise(c, r.get(*i).unwrap_or(&Value::Null));
                match seen.get(&(key.to_string(), c.to_string())) {
                    Some(old) if *old != v && !written.contains(key) => {
                        out.push((key.to_string(), c.to_string(), old.clone(), v.clone()));
                    }
                    _ => {}
                }
                seen.insert((key.to_string(), c.to_string()), v);
            }
        }
    }
    out
}

/// The `DBEvent` kinds the case inserted, in order.
pub fn v1_events(case_v: &Value) -> Vec<String> {
    let empty = vec![];
    let mut out = Vec::new();
    for q in case_v.get("queries").and_then(Value::as_array).unwrap_or(&empty) {
        let sql = q.get("sql").and_then(Value::as_str).unwrap_or("");
        if sql.contains("INSERT INTO \"atomicdb_dbevent\"")
            && let Some(k) = q.get("params").and_then(Value::as_array).and_then(|p| p.get(1)).and_then(Value::as_str)
        {
            out.push(k.to_string());
        }
    }
    out
}

/// Edges (parent, child) the batch did not see when it asked for the
/// parents of `child` (a `child_id IN (...)` statement whose rows lack
/// `parent`) but read later: inserted by another transaction mid-batch.
pub fn late_edges(case_v: &Value) -> Vec<(String, String)> {
    let empty = vec![];
    let queries = case_v.get("queries").and_then(Value::as_array).unwrap_or(&empty);
    // child -> parents returned by the first parents-of query that named it
    let mut asked: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut out = BTreeSet::new();
    for q in queries {
        let sql = q.get("sql").and_then(Value::as_str).unwrap_or("");
        let cols: Vec<&str> =
            q.get("cols").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let rows = q.get("rows").and_then(Value::as_array);
        if sql.starts_with(r#"SELECT "atomicdb_edge"."parent_id" FROM "atomicdb_edge" WHERE "atomicdb_edge"."child_id""#) {
            let mut named = BTreeSet::new();
            keys_in(q.get("params").unwrap_or(&Value::Null), &mut named);
            let parents: BTreeSet<String> =
                rows.into_iter().flatten().filter_map(|r| r.get(0).and_then(Value::as_str).map(str::to_string)).collect();
            for child in named {
                asked.entry(child).or_insert_with(|| parents.clone());
            }
            continue;
        }
        let (Some(pi), Some(ci)) = (cols.iter().position(|c| *c == "parent_id"), cols.iter().position(|c| *c == "child_id")) else {
            continue;
        };
        for r in rows.into_iter().flatten() {
            let (Some(p), Some(ch)) = (r.get(pi).and_then(Value::as_str), r.get(ci).and_then(Value::as_str)) else { continue };
            if asked.get(ch).is_some_and(|ps| !ps.contains(p)) {
                out.insert((p.to_string(), ch.to_string()));
            }
        }
    }
    out.into_iter().collect()
}

/// Is `id` on a cycle of at most `depth` plies?
pub fn on_cycle(g: &dyn GraphRead, id: PosId, depth: usize) -> bool {
    let mut frontier = vec![id];
    let mut seen: BTreeSet<PosId> = BTreeSet::new();
    let mut buf = Vec::new();
    for _ in 0..depth {
        let mut next = Vec::new();
        for p in frontier {
            buf.clear();
            g.children(p, &mut buf);
            for e in &buf {
                if e.child == id {
                    return true;
                }
                if seen.insert(e.child) {
                    next.push(e.child);
                }
            }
        }
        if next.is_empty() || seen.len() > 200_000 {
            return false;
        }
        frontier = next;
    }
    false
}

/// The columns a climb writes: the cascade's (`_CASCADE_WRITTEN_FIELDS`)
/// and the ascent's.  Anything else a drain case lists as written came from
/// another transaction that committed before the post image was read.
pub const CLIMB_WRITES: &[&str] =
    &["status", "closure", "proof", "best_move", "mate_in", "clock_slack", "backed_eval", "backed_move", "backed_plies", "backed_nodes"];

/// A first classification of a differing case, in order of precedence (the
/// evidence is printed by `explain`; the class is a hypothesis to confirm by
/// reading it):
///
/// - `D2: carried cut`: v1 cut an ascent at the ply guard (`BACKED_GUARD`)
///   and carried it on in further commits (`carry_cut_ascents`, BKD-9.2),
///   which v2 does not port (it runs ascents to rest once D2 lands);
/// - `CAS-6: recheck after commit`: v1 committed, read the positions its
///   ascents read again and climbed again in a second transaction
///   (`LANDING_RECHECK`), seeing what other transactions committed in
///   between; v2 has one writer and does not port the rechecks;
/// - `loop`: v2 pumped a value round a cycle (backed_plies >= 32), the
///   repetition rules (rules steps 11-14) are not ported;
/// - `capture: concurrent read`: a position the climb decides on (a differing
///   position or one of its children) changed between two reads of the
///   batch: v1 did not run on one snapshot (READ COMMITTED);
/// - `capture: concurrent write`: the case lists as written by the climb a
///   column the climb never writes (another transaction's commit, seen by
///   the post image);
/// - `loop`: a differing position lies on a cycle of at most 64 plies;
/// - `D3: tie order`: every failing difference is a move column (a tie
///   between equal children broken in another order: cascade pop order or
///   the order of rewrites);
/// - `unexplained`.
pub fn classify(case_v: &Value) -> (String, Vec<String>) {
    let rep = replay::replay(case_v, "", Mode::V2);
    let pre = case::pre_image(case_v);
    let w = case::written(case_v);
    let g = replay::load_graph(&pre, &w);
    let failing: Vec<&replay::Diff> = rep.diffs.iter().filter(|d| replay::FAILURES.contains(&d.class)).collect();
    let diff_keys: BTreeSet<String> = failing.iter().map(|d| d.key.clone()).collect();
    let mut ev = Vec::new();
    let high_plies = failing.iter().filter(|d| d.column == "backed_plies" && d.v2.as_u64().is_some_and(|p| p >= 32)).count();
    if high_plies > 0 {
        ev.push(format!("{high_plies} v2 backed_plies >= 32 (a value pumped round a loop)"));
    }
    // Positions the decision of a differing position reads: itself and its children.
    let mut near: BTreeSet<String> = diff_keys.clone();
    let mut buf = Vec::new();
    for k in &diff_keys {
        if let Some(id) = g.id(k) {
            buf.clear();
            g.children(id, &mut buf);
            near.extend(buf.iter().map(|e| g.key(e.child).to_string()));
        }
    }
    let conc: Vec<_> = concurrent_changes(case_v).into_iter().filter(|(k, c, ..)| near.contains(k) && c != "updated").collect();
    if !conc.is_empty() {
        let keys: BTreeSet<&String> = conc.iter().map(|(k, ..)| k).collect();
        ev.push(format!("{} values of {} positions the climb decides on changed under the batch", conc.len(), keys.len()));
    }
    let late: Vec<(String, String)> = late_edges(case_v).into_iter().filter(|(p, ch)| near.contains(p) || near.contains(ch)).collect();
    if !late.is_empty() {
        ev.push(format!("{} edges near the differing positions appeared under the batch (inserted by another transaction)", late.len()));
    }
    let foreign: BTreeSet<String> = w
        .updated
        .iter()
        .filter(|(k, _)| diff_keys.contains(*k))
        .flat_map(|(_, cols)| {
            cols.iter()
                .filter(|(c, v)| !CLIMB_WRITES.contains(&c.as_str()) && av2_shim::v1::is_modeled(c) && !v.is_null())
                .map(|(c, _)| c.clone())
        })
        .collect();
    if !foreign.is_empty() {
        ev.push(format!("v1 'wrote' columns a climb never writes: {}", foreign.into_iter().collect::<Vec<_>>().join(",")));
    }
    let looped = diff_keys.iter().filter(|k| g.id(k).is_some_and(|id| on_cycle(&g, id, 64))).count();
    if looped > 0 {
        ev.push(format!("{looped} of {} differing positions lie on a cycle of <= 64 plies", diff_keys.len()));
    }
    let moves_only = !failing.is_empty() && failing.iter().all(|d| d.column == "best_move" || d.column == "backed_move");
    if moves_only {
        ev.push("only move columns differ".into());
    }
    let events = v1_events(case_v);
    let carried = events.iter().any(|e| e == "BACKED_GUARD") && w.commits > 1;
    if carried {
        ev.push(format!("v1 hit BACKED_GUARD and committed {} times (carried the cut ascent on, BKD-9.2)", w.commits));
    }
    // v2's value is one v1 itself wrote earlier in the case and then
    // changed again (v2 agrees with v1's first pass).
    let mut histories: BTreeMap<String, BTreeMap<String, Vec<Value>>> = BTreeMap::new();
    let mut first_pass = 0usize;
    for d in &failing {
        let h = histories.entry(d.key.clone()).or_insert_with(|| reads_of(case_v, &d.key));
        let v2 = av2_shim::v1::normalise(&d.column, &d.v2);
        if h.get(&d.column).is_some_and(|vals| vals.iter().skip(1).any(|x| *x == v2)) {
            first_pass += 1;
        }
    }
    if first_pass > 0 {
        ev.push(format!("{first_pass} of {} differing values are values v1 wrote earlier in the case and changed again", failing.len()));
    }
    let rechecked = events.iter().any(|e| e == "LANDING_RECHECK") && w.commits > 1 && first_pass * 2 >= failing.len();
    if rechecked {
        ev.push(format!(
            "v1 rechecked after its commit (LANDING_RECHECK, {} commits): a second climb that reads other transactions' commits",
            w.commits
        ));
    }
    // DEV-DTM-1 (`docs/rules-port-status.md`, DTM-1.1): v1 itself ends with
    // a row whose `best_move` child does not give its `mate_in`; v2 writes
    // the move the distance comes from.  Only when every failing value is a
    // move or distance column of such a row.
    let contradictory: BTreeSet<String> = diff_keys.iter().filter(|k| v1_contradicts(&g, &w, k)).cloned().collect();
    let dev_dtm = !failing.is_empty()
        && failing.iter().all(|d| contradictory.contains(&d.key) && ["best_move", "backed_move", "mate_in"].contains(&d.column.as_str()));
    if !contradictory.is_empty() {
        ev.push(format!(
            "{} differing positions end in v1 with a best_move whose child does not give mate_in - 1 (DEV-DTM-1)",
            contradictory.len()
        ));
    }
    let class = if dev_dtm {
        "DEV-DTM-1: v1 row contradicts itself"
    } else if carried {
        "D2: carried cut"
    } else if rechecked {
        "CAS-6: recheck after commit"
    } else if high_plies > 0 {
        "loop"
    } else if !conc.is_empty() || !late.is_empty() {
        "capture: concurrent read"
    } else if ev.iter().any(|e| e.starts_with("v1 'wrote'")) {
        "capture: concurrent write"
    } else if looped > 0 {
        "loop"
    } else if moves_only {
        "D3: tie order"
    } else {
        "unexplained"
    };
    (class.to_string(), ev)
}
pub fn explain(case_v: &Value, key_prefix: Option<&str>) -> String {
    let mut s = String::new();
    let rep = replay::replay(case_v, "", Mode::V2);
    let _ = writeln!(s, "case {} status={} counts={:?}", rep.id, rep.status, rep.counts);
    let (class, ev) = classify(case_v);
    let _ = writeln!(s, "class: {class}: {}", ev.join("; "));
    let _ = writeln!(s, "v1 commits: {}, events: {}", case::written(case_v).commits, v1_events(case_v).join(","));
    for (k, c, a, b) in concurrent_changes(case_v).iter().take(40) {
        let _ = writeln!(s, "   concurrent: {} {c}: {} -> {}", &k[..12], short(a), short(b));
    }
    let pre = case::pre_image(case_v);
    let w = case::written(case_v);
    let mut g = replay::load_graph(&pre, &w);
    g.issues.clear();
    let before: Vec<Row> = (0..g.len()).map(|i| g.row(PosId(i))).collect();
    let args = json!({"args": [case_v.get("inputs").cloned().unwrap_or(Value::Null)],
                      "kwargs": {"seed_rows": case_v.get("seed_rows").cloned().unwrap_or(Value::Null)}});
    let mut extra = registry::Extra::from_value(case_v);
    extra.tables = pre.other_tables();
    for (k, v) in replay::current_overrides() {
        extra.settings.insert(k, v);
    }
    let kind = case_v.get("kind").and_then(Value::as_str).unwrap_or("");
    if let Some(name) = replay::entry_for(kind)
        && let Err(e) = registry::call(name, &mut g, &args, &extra)
    {
        let _ = writeln!(s, "v2 error: {e}");
        return s;
    }
    let keys: BTreeSet<String> = match key_prefix {
        Some(p) => (0..g.len()).map(|i| g.key(PosId(i)).to_string()).filter(|k| k.starts_with(p)).collect(),
        None => rep.diffs.iter().filter(|d| d.class != "match").map(|d| d.key.clone()).collect(),
    };
    let mut buf: Vec<Edge> = Vec::new();
    for key in keys {
        let Some(id) = g.id(&key) else { continue };
        let _ = writeln!(s, "\n== {} {}", &key[..16.min(key.len())], if g.is_stub(id) { "(stub)" } else { "" });
        let _ = writeln!(s, "   before: {}", line(&before[id.index()]));
        let _ = writeln!(s, "   read:   {}", g.given_columns(id).join(","));
        let _ = writeln!(s, "   v1 put: {}", w.updated.get(&key).map(only).unwrap_or_default());
        let _ = writeln!(s, "   v2 now: {}", line(&g.row(id)));
        for (c, vals) in reads_of(case_v, &key) {
            if vals.len() > 1 {
                let _ = writeln!(s, "   reread {c}: {}", vals.iter().map(short).collect::<Vec<_>>().join(" -> "));
            }
        }
        buf.clear();
        g.children(id, &mut buf);
        let mut kids = buf.clone();
        kids.sort_by_key(|e| e.mv.to_uci());
        for e in kids {
            let ck = g.key(e.child).to_string();
            let b = &before[e.child.index()];
            let blank = |c: &str| b.get(c).is_none_or(Value::is_null);
            if blank("eval_cp")
                && blank("backed_eval")
                && b.get("status").and_then(Value::as_str) == Some("UNKNOWN")
                && !w.updated.contains_key(&ck)
            {
                continue; // an unsearched reply: nothing to say
            }
            let read: BTreeSet<&str> = g.given_columns(e.child).iter().map(String::as_str).collect();
            let missing: Vec<&str> = COLS.iter().copied().filter(|c| !read.contains(c)).collect();
            let _ = writeln!(s, "   {} -> {}{}", e.mv.to_uci(), &ck[..12.min(ck.len())], if g.is_stub(e.child) { " (stub)" } else { "" });
            let _ = writeln!(s, "        before: {}", line(&before[e.child.index()]));
            if let Some(v1) = w.updated.get(&ck) {
                let _ = writeln!(s, "        v1 put: {}", only(v1));
            }
            let now = g.row(e.child);
            if now != before[e.child.index()] {
                let _ = writeln!(s, "        v2 now: {}", line(&now));
            }
            if !missing.is_empty() && !g.is_stub(e.child) {
                let _ = writeln!(s, "        not read: {}", missing.join(","));
            }
            for (c, vals) in reads_of(case_v, &ck) {
                if vals.len() > 1 {
                    let _ = writeln!(s, "        reread {c}: {}", vals.iter().map(short).collect::<Vec<_>>().join(" -> "));
                }
            }
        }
    }
    s
}

/// The statements of a case that mention a key (in parameters or rows), in
/// order: `--explain CASE:KEY --queries`.
pub fn queries_mentioning(case_v: &Value, key_prefix: &str) -> String {
    let mut s = String::new();
    let empty = vec![];
    let hit = |v: &Value| v.to_string().contains(key_prefix);
    for (i, q) in case_v.get("queries").and_then(Value::as_array).unwrap_or(&empty).iter().enumerate() {
        let in_params = q.get("params").is_some_and(hit);
        let in_rows = q.get("rows").is_some_and(hit);
        if in_params || in_rows {
            let sql: String = q.get("sql").and_then(Value::as_str).unwrap_or("").chars().take(150).collect();
            let n = q.get("rows").and_then(Value::as_array).map_or(0, Vec::len);
            let _ = writeln!(s, "#{i:<4} params={} rows={} ({n} rows) {sql}", in_params as u8, in_rows as u8);
        }
    }
    s
}

/// A case as a self-contained JSON for the v1 oracle
/// (`atomicdb/v2shim/test_golden_v1.py`): the isolated graph v2 started from
/// (every position with every modeled column, defaults where the case read
/// nothing), the seed rows and settings, what v1 wrote, and the rows v2 left.
pub fn export(case_v: &Value) -> Value {
    let pre = case::pre_image(case_v);
    let w = case::written(case_v);
    let mut g = replay::load_graph(&pre, &w);
    g.issues.clear();
    let positions: Vec<Value> = (0..g.len()).map(|i| Value::Object(g.row(PosId(i)))).collect();
    let mut edges = Vec::new();
    let mut buf: Vec<Edge> = Vec::new();
    for i in 0..g.len() {
        buf.clear();
        g.children(PosId(i), &mut buf);
        for e in &buf {
            edges.push(json!({"parent": g.key(PosId(i)), "move": e.mv.to_uci(), "child": g.key(e.child)}));
        }
    }
    let args = json!({"args": [case_v.get("inputs").cloned().unwrap_or(Value::Null)],
                      "kwargs": {"seed_rows": case_v.get("seed_rows").cloned().unwrap_or(Value::Null)}});
    let mut extra = registry::Extra::from_value(case_v);
    extra.tables = pre.other_tables();
    let kind = case_v.get("kind").and_then(Value::as_str).unwrap_or("");
    let mut v2_error = Value::Null;
    if let Some(name) = replay::entry_for(kind)
        && let Err(e) = registry::call(name, &mut g, &args, &extra)
    {
        v2_error = json!(e.to_string());
    }
    let ch = g.changes();
    let v2_updated: serde_json::Map<String, Value> = ch.updated.into_iter().map(|(k, r)| (k, Value::Object(r))).collect();
    json!({
        "id": case_v.get("id"),
        "kind": kind,
        "inputs": case_v.get("inputs"),
        "seed_rows": case_v.get("seed_rows"),
        "settings": case_v.get("settings"),
        "positions": positions,
        "edges": edges,
        "v1_updated": w.updated,
        "v2_updated": v2_updated,
        "v2_error": v2_error,
    })
}

/// A column of `key` as v1 left it: what the batch wrote, else the pre image.
fn v1_final(g: &ShimGraph, w: &case::Written, key: &str, col: &str) -> Value {
    if let Some(v) = w.updated.get(key).and_then(|r| r.get(col)) {
        return v.clone();
    }
    if let Some(v) = w.inserted.get(key).and_then(|r| r.get(col)) {
        return v.clone();
    }
    g.id(key).map(|id| g.row(id).get(col).cloned().unwrap_or(Value::Null)).unwrap_or(Value::Null)
}

/// Whether v1 left `key` with a `mate_in` its `best_move` child does not
/// give (the child's own `mate_in` is not `mate_in - 1`).
fn v1_contradicts(g: &ShimGraph, w: &case::Written, key: &str) -> bool {
    let (Some(mate), Some(best)) = (v1_final(g, w, key, "mate_in").as_i64(), v1_final(g, w, key, "best_move").as_str().map(str::to_string))
    else {
        return false;
    };
    let child = w.edges.get(&(key.to_string(), best.clone())).cloned().or_else(|| g.edge_child(key, &best));
    let Some(child) = child else { return false };
    match v1_final(g, w, &child, "mate_in").as_i64() {
        Some(cm) => cm != mate - 1,
        None => false,
    }
}
