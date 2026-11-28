//! Cut-over seeding of the queue arms' history (docs/queue.md section 12).
//!
//! The queue's background arms remember things v1 keeps outside the rows the
//! queue imports: which positions a repair / deep-wins search already ran on,
//! how many rows each arm made in the last hour, the sweep16 list and its
//! cursor, and the two history-walk cursors.  Without them the arms start
//! blind at cut-over (every hourly ceiling empty, repairs bought twice, the
//! sweep and the walks from the top).  This module reads what `sql/export.sql`
//! and the v1 state directory provide and hands it to the `import_*` hooks of
//! `av2_queue::QueueState`.  It is deliberately separate from the full-scale
//! load path (owned by the core agent), which calls [`seed_arms`] once the
//! queue rows are imported.
//!
//! Inputs (all optional; a missing file seeds nothing of that kind):
//! - `<export>/arm_searched.csv` (`position_id, arm`): searched COMPLETED rows
//!   of `REMEMBERED_ARMS` (`import_arm_searched`).
//! - `<export>/arm_created.csv` (`tbl, arm, created_ms`): rows of any arm
//!   created in the last hour of v1, AnalysisTask and SolveTask
//!   (`import_arm_created`, sorted by time).
//! - `<state>/sweep16.json` + `sweep16_cursor.json` (`import_sweep`).
//! - `<state>/idle_repair.json`, `<state>/autosolve.json` (`import_walk_cursor`).

use av2_queue::arm_state::WalkArm;
use av2_queue::sweep::{SweepPlan, WalkStats};
use av2_queue::{Ms, QueueState};
use std::path::Path;

/// What [`seed_arms`] did (for the load report).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeedReport {
    pub arm_searched: usize,
    /// Keys of `arm_searched.csv` not in the store.
    pub arm_searched_missing: usize,
    pub arm_created: usize,
    pub sweep_keys: usize,
    /// Sweep keys not in the store (dropped; the cursor is moved back by the
    /// dropped keys before it, so the next key is the same).
    pub sweep_missing: usize,
    pub sweep_cursor: Option<u64>,
    pub repair_cursor: Option<u64>,
    pub autosolve_cursor: Option<u64>,
}

/// Seed everything that is present.  `lookup` maps a v1 position key (hex)
/// to its v2 id.
pub fn seed_arms(
    q: &mut QueueState,
    export_dir: &Path,
    state_dir: Option<&Path>,
    lookup: &dyn Fn(&str) -> Option<u64>,
) -> Result<SeedReport, String> {
    let mut r = SeedReport::default();
    let p = export_dir.join("arm_searched.csv");
    if p.exists() {
        let (rows, missing) = read_arm_searched(&p, lookup)?;
        r.arm_searched = rows.len();
        r.arm_searched_missing = missing;
        for (pos, arm) in rows {
            q.import_arm_searched(pos, &arm);
        }
    }
    let p = export_dir.join("arm_created.csv");
    if p.exists() {
        let rows = read_arm_created(&p)?;
        r.arm_created = rows.len();
        for (arm, at) in rows {
            q.import_arm_created(&arm, at);
        }
    }
    if let Some(dir) = state_dir {
        if let Some((plan, cursor, missing)) = read_sweep(dir, lookup)? {
            r.sweep_keys = plan.keys.len();
            r.sweep_missing = missing;
            r.sweep_cursor = cursor;
            q.import_sweep(plan, cursor);
        }
        r.repair_cursor = read_walk_cursor(&dir.join("idle_repair.json"));
        q.import_walk_cursor(WalkArm::Repair, r.repair_cursor);
        r.autosolve_cursor = read_walk_cursor(&dir.join("autosolve.json"));
        q.import_walk_cursor(WalkArm::Autosolve, r.autosolve_cursor);
    }
    Ok(r)
}

fn col(h: &csv::StringRecord, name: &str) -> Result<usize, String> {
    h.iter().position(|c| c == name).ok_or_else(|| format!("missing column {name}"))
}

/// `arm_searched.csv` → `(position id, arm)`, and how many keys were unknown.
pub fn read_arm_searched(path: &Path, lookup: &dyn Fn(&str) -> Option<u64>) -> Result<(Vec<(u64, String)>, usize), String> {
    let mut rdr = csv::Reader::from_path(path).map_err(|e| e.to_string())?;
    let h = rdr.headers().map_err(|e| e.to_string())?.clone();
    let (k, a) = (col(&h, "position_id")?, col(&h, "arm")?);
    let (mut out, mut missing) = (Vec::new(), 0);
    for rec in rdr.records() {
        let rec = rec.map_err(|e| e.to_string())?;
        match lookup(&rec[k]) {
            Some(id) => out.push((id, rec[a].to_string())),
            None => missing += 1,
        }
    }
    Ok((out, missing))
}

/// `arm_created.csv` → `(arm, created ms)`, oldest first (the hourly log is
/// kept sorted; retention pops from the front).
pub fn read_arm_created(path: &Path) -> Result<Vec<(String, Ms)>, String> {
    let mut rdr = csv::Reader::from_path(path).map_err(|e| e.to_string())?;
    let h = rdr.headers().map_err(|e| e.to_string())?.clone();
    let (a, c) = (col(&h, "arm")?, col(&h, "created_ms")?);
    let mut out = Vec::new();
    for rec in rdr.records() {
        let rec = rec.map_err(|e| e.to_string())?;
        if rec[a].is_empty() {
            continue;
        }
        let at: Ms = rec[c].parse().map_err(|e| format!("created_ms {:?}: {e}", &rec[c]))?;
        out.push((rec[a].to_string(), at));
    }
    out.sort_by_key(|x| x.1);
    Ok(out)
}

/// v1 `sweep16.json` / `sweep16_cursor.json` → plan with v2 ids, the cursor
/// (only when its `build_id` matches, as `_load_cursor`), and how many keys
/// were unknown.  `None` when there is no plan file (the sweep is off), or it
/// has no `keys` list (v1 treats it as no plan).
pub fn read_sweep(dir: &Path, lookup: &dyn Fn(&str) -> Option<u64>) -> Result<Option<(SweepPlan, Option<u64>, usize)>, String> {
    let Ok(text) = std::fs::read_to_string(dir.join("sweep16.json")) else { return Ok(None) };
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("sweep16.json: {e}"))?;
    let Some(keys) = v.get("keys").and_then(|k| k.as_array()) else { return Ok(None) };
    let build_id = v.get("build_id").and_then(|b| b.as_str()).unwrap_or("").to_string();
    let cursor_v1 = std::fs::read_to_string(dir.join("sweep16_cursor.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .filter(|c| c.get("build_id").and_then(|b| b.as_str()) == Some(build_id.as_str()))
        .and_then(|c| c.get("cursor").and_then(|n| n.as_u64()));
    let (mut ids, mut missing, mut missing_before) = (Vec::with_capacity(keys.len()), 0usize, 0u64);
    for (i, k) in keys.iter().enumerate() {
        match k.as_str().and_then(lookup) {
            Some(id) => ids.push(id),
            None => {
                missing += 1;
                if cursor_v1.map(|c| (i as u64) < c).unwrap_or(false) {
                    missing_before += 1;
                }
            }
        }
    }
    let n = |name: &str| v.get(name).and_then(|x| x.as_u64()).unwrap_or(0) as usize;
    let plan = SweepPlan {
        build_id,
        built_at: v.get("built_at").and_then(|b| b.as_str()).and_then(iso_ms).unwrap_or(0),
        tree_count: n("tree_count"),
        rest_count: n("rest_count"),
        tree_stats: v.get("tree_stats").and_then(|s| serde_json::from_value::<WalkStats>(s.clone()).ok()).unwrap_or_default(),
        scanned: v.get("scan_stats").and_then(|s| s.get("scanned")).and_then(|x| x.as_u64()).unwrap_or(0),
        keys: ids,
    };
    Ok(Some((plan, cursor_v1.map(|c| c - missing_before), missing)))
}

/// v1 `{"cursor": n}`: any read error or a non-positive / non-int value is
/// "the top" (`None`).
pub fn read_walk_cursor(path: &Path) -> Option<u64> {
    let t = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&t).ok()?;
    v.get("cursor").and_then(|c| c.as_i64()).filter(|&c| c > 0).map(|c| c as u64)
}

/// `YYYY-MM-DDTHH:MM:SS[.frac][+00:00|Z]` (Python `isoformat()` in UTC) to
/// epoch milliseconds; `None` if it does not parse.
pub fn iso_ms(s: &str) -> Option<Ms> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (num(0..4)?, num(5..7)?, num(8..10)?, num(11..13)?, num(14..16)?, num(17..19)?);
    let mut ms = 0i64;
    let mut rest = &s[19..];
    if let Some(f) = rest.strip_prefix('.') {
        let digits: String = f.chars().take_while(|c| c.is_ascii_digit()).collect();
        rest = &f[digits.len()..];
        let d3: String = format!("{digits:0<3}").chars().take(3).collect();
        ms = d3.parse().ok()?;
    }
    let offset_min = match rest {
        "" | "Z" => 0,
        o if o.len() == 6 && (o.starts_with('+') || o.starts_with('-')) => {
            let v = o[1..3].parse::<i64>().ok()? * 60 + o[4..6].parse::<i64>().ok()?;
            if o.starts_with('-') { -v } else { v }
        }
        _ => return None,
    };
    // Days from civil (Howard Hinnant).
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400 + h * 3_600 + mi * 60 + se - offset_min * 60) * 1_000 + ms) as Ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_queue::QueueConfig;

    #[test]
    fn iso_times() {
        assert_eq!(iso_ms("1970-01-01T00:00:00"), Some(0));
        assert_eq!(iso_ms("2026-11-28T11:06:00+00:00"), Some(1_795_863_960_000));
        assert_eq!(iso_ms("2026-11-28T12:06:00.5+01:00"), Some(1_795_863_960_500));
        assert_eq!(iso_ms("nonsense"), None);
    }

    #[test]
    fn seeds_what_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let (ex, st) = (dir.path().join("export"), dir.path().join("state"));
        std::fs::create_dir_all(&ex).unwrap();
        std::fs::create_dir_all(&st).unwrap();
        std::fs::write(ex.join("arm_searched.csv"), "position_id,arm\naa,repair\nbb,deep25\nzz,repair\n").unwrap();
        std::fs::write(ex.join("arm_created.csv"), "tbl,arm,created_ms\ntask,cascade,2000\nsolve,autosolve95,1000\ntask,,5\n").unwrap();
        std::fs::write(
            st.join("sweep16.json"),
            r#"{"build_id":"b1","built_at":"2026-11-28T03:30:00+00:00","tree_count":2,"rest_count":1,"keys":["aa","zz","bb"]}"#,
        )
        .unwrap();
        std::fs::write(st.join("sweep16_cursor.json"), r#"{"build_id":"b1","cursor":2}"#).unwrap();
        std::fs::write(st.join("idle_repair.json"), r#"{"cursor":77}"#).unwrap();
        std::fs::write(st.join("autosolve.json"), r#"{"cursor":0}"#).unwrap();
        let lookup = |k: &str| match k {
            "aa" => Some(1),
            "bb" => Some(2),
            _ => None,
        };
        let mut q = QueueState::new(QueueConfig::default());
        let r = seed_arms(&mut q, &ex, Some(&st), &lookup).unwrap();
        assert_eq!((r.arm_searched, r.arm_searched_missing, r.arm_created), (2, 1, 2));
        assert_eq!((r.sweep_keys, r.sweep_missing, r.sweep_cursor), (2, 1, Some(1)), "cursor 2 minus the dropped key before it");
        assert_eq!((r.repair_cursor, r.autosolve_cursor), (Some(77), None));
        assert!(q.arm_searched(1, "repair") && q.arm_searched(2, "deep25"));
        // A stale cursor (other build) is ignored, as `_load_cursor` does.
        std::fs::write(st.join("sweep16_cursor.json"), r#"{"build_id":"old","cursor":2}"#).unwrap();
        let (_, cursor, _) = read_sweep(&st, &lookup).unwrap().unwrap();
        assert_eq!(cursor, None);
        // Nothing there, nothing seeded.
        let r = seed_arms(&mut QueueState::new(QueueConfig::default()), &dir.path().join("none"), None, &lookup).unwrap();
        assert_eq!(r, SeedReport::default());
    }
}
