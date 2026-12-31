//! The trail of a search (Max, 28-Dec-2026): the eval and the best move it had
//! at 8M, 16M, 32M... nodes, sent by workers of build 2026122802 or later.
//! It says how much a longer search would have changed.  With it, what the
//! quick look after the search found (`AV2_LOOK_NODES`): how many replies it
//! looked at, how many are mates, and the eval of each one (celierra,
//! 28-Dec-2026: to test the entropy from the replies on new solves).
//!
//! For measurements only, so it stays out of the log and the database: one
//! JSON line a search in `trails/<yyyy-mm>.jsonl`, next to the store.  A trail
//! that is malformed or cannot be written is dropped; the search is not.

use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

/// Points of one trail: 8M doubled eleven times is past every budget.
const MAX_POINTS: usize = 12;
const MAX_BYTES: usize = 1_000;

/// What the quick look found today, for the queue page: `look-today.json`.
pub const TODAY: &str = "look-today.json";

pub struct Trails {
    dir: PathBuf,
    /// `(day, replies looked at, mates)`.
    today: Mutex<(String, u64, u64)>,
}

fn today_of(raw: &str) -> Option<(String, u64, u64)> {
    let v: Value = serde_json::from_str(raw).ok()?;
    Some((v["day"].as_str()?.to_string(), v["replies"].as_u64()?, v["mates"].as_u64()?))
}

fn plain(mv: &str) -> bool {
    (4..=5).contains(&mv.len()) && mv.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// `[[millions of nodes, "cp" | "mate", value from White's side, move], ...]`,
/// written again from its parts; `None`: not a trail.
fn clean(raw: &str) -> Option<Vec<Value>> {
    if raw.len() > MAX_BYTES {
        return None;
    }
    let Value::Array(points) = serde_json::from_str(raw).ok()? else { return None };
    if points.is_empty() || points.len() > MAX_POINTS {
        return None;
    }
    let mut last = 0;
    let mut out = Vec::new();
    for p in &points {
        let [nodes, kind, value, mv] = p.as_array()?.as_slice() else { return None };
        let (nodes, kind, value, mv) = (nodes.as_u64()?, kind.as_str()?, value.as_i64()?, mv.as_str()?);
        if nodes <= last || nodes > 1_000_000 || !matches!(kind, "cp" | "mate") || value.abs() > 10_000 || !plain(mv) {
            return None;
        }
        last = nodes;
        out.push(serde_json::json!([nodes, kind, value, mv]));
    }
    Some(out)
}

/// `[nodes a reply, replies looked at, mates]`.
fn clean_look(raw: &str) -> Option<[u64; 3]> {
    let v: [u64; 3] = serde_json::from_str(raw).ok()?;
    (v[0] <= 100_000_000 && v[1] <= 256 && v[2] <= v[1]).then_some(v)
}

/// `[[move, "cp" | "mate", value from White's side], ...]`, one a reply.
pub(super) fn clean_evals(raw: &str) -> Option<Vec<Value>> {
    if raw.len() > 10_000 {
        return None;
    }
    let Value::Array(all) = serde_json::from_str(raw).ok()? else { return None };
    if all.is_empty() || all.len() > 256 {
        return None;
    }
    let one = |r: &Value| {
        let [mv, kind, value] = r.as_array()?.as_slice() else { return None };
        let (mv, kind, value) = (mv.as_str()?, kind.as_str()?, value.as_i64()?);
        (plain(mv) && matches!(kind, "cp" | "mate") && value.abs() <= 10_000).then(|| serde_json::json!([mv, kind, value]))
    };
    all.iter().map(one).collect()
}

impl Trails {
    pub fn open(dir: PathBuf) -> std::io::Result<Trails> {
        std::fs::create_dir_all(&dir)?;
        let today = std::fs::read_to_string(dir.join(TODAY)).ok().and_then(|s| today_of(&s)).unwrap_or_default();
        Ok(Trails { dir, today: Mutex::new(today) })
    }

    /// Keeps the trail of an accepted search, and its quick look.  `now`:
    /// `yyyy-mm-dd...`.
    #[allow(clippy::too_many_arguments)]
    pub fn keep(&self, now: &str, task: u64, fen: &str, nodes: u64, engine: &str, trail: &str, looked: &str, evals: &str) {
        let (trail, looked, Some(month)) = (clean(trail), clean_look(looked), now.get(..7)) else { return };
        if trail.is_none() && looked.is_none() {
            return;
        }
        let mut row = serde_json::json!({ "at": now, "task": task, "fen": fen, "nodes": nodes, "engine": engine });
        if let Some(t) = trail {
            row["trail"] = Value::Array(t);
        }
        if let Some(l) = looked {
            row["looked"] = serde_json::json!(l);
            if let Some(e) = clean_evals(evals) {
                row["evals"] = Value::Array(e);
            }
        }
        let line = format!("{row}\n");
        let mut today = self.today.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.dir.join(format!("{month}.jsonl"));
        let done = std::fs::OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| f.write_all(line.as_bytes()));
        if let Err(e) = done {
            eprintln!("av2-server: trails: {}: {e}", path.display());
        }
        if let (Some([_, replies, mates]), Some(day)) = (looked, now.get(..10)) {
            if today.0 != day {
                *today = (day.to_string(), 0, 0);
            }
            today.1 += replies;
            today.2 += mates;
            let (path, tmp) = (self.dir.join(TODAY), self.dir.join("look-today.tmp"));
            let text = serde_json::json!({ "day": day, "replies": today.1, "mates": today.2 }).to_string();
            if let Err(e) = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &path)) {
                eprintln!("av2-server: trails: {}: {e}", path.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trail_is_read_and_anything_else_is_not() {
        assert_eq!(clean(r#"[[8,"cp",-120,"g1f3"],[16,"mate",12,"e7e8q"]]"#).unwrap().len(), 2);
        for bad in [
            "",
            "[]",
            "{}",
            r#"[[8,"cp",-120]]"#,
            r#"[[8,"wdl",1,"g1f3"]]"#,
            r#"[[8,"cp",20000,"g1f3"]]"#,
            r#"[[8,"cp",1,"G1f3; x"]]"#,
            r#"[[16,"cp",1,"g1f3"],[8,"cp",1,"g1f3"]]"#,
        ] {
            assert!(clean(bad).is_none(), "{bad}");
        }
        let long = format!("[{}]", (1..=13).map(|n| format!(r#"[{n},"cp",1,"g1f3"]"#)).collect::<Vec<_>>().join(","));
        assert!(clean(&long).is_none());
    }

    #[test]
    fn one_line_a_search_in_the_file_of_its_month() {
        let dir = std::env::temp_dir().join(format!("av2-trails-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let t = Trails::open(dir.clone()).unwrap();
        t.keep("2026-12-28T08:00:00Z", 7, "fen one", 64_000_100, "abc", r#"[[8,"cp",30,"g1f3"]]"#, "", "");
        t.keep("2026-12-28T08:00:01Z", 8, "fen two", 0, "abc", "nonsense", "[1,2,3]", "");
        t.keep(
            "2026-12-31T23:59:59Z",
            9,
            "fen three",
            20_000_000,
            "abc",
            r#"[[8,"cp",31,"e2e4"],[16,"cp",35,"g1f3"]]"#,
            "[10000,24,7]",
            r#"[["e7e5","cp",812],["f7f6","mate",3]]"#,
        );
        let rows: Vec<Value> =
            std::fs::read_to_string(dir.join("2026-12.jsonl")).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(rows.iter().map(|r| r["task"].as_u64().unwrap()).collect::<Vec<_>>(), [7, 9]);
        assert_eq!(rows[1]["trail"][1], serde_json::json!([16, "cp", 35, "g1f3"]));
        assert_eq!((rows[0].get("looked"), &rows[1]["looked"]), (None, &serde_json::json!([10000, 24, 7])));
        assert_eq!((rows[0].get("evals"), &rows[1]["evals"]), (None, &serde_json::json!([["e7e5", "cp", 812], ["f7f6", "mate", 3]])));
        for bad in ["", "[]", "{}", r#"[["e7e5","cp"]]"#, r#"[["e7e5","wdl",1]]"#, r#"[["e7e5","cp",20000]]"#, r#"[["E7 e5","cp",1]]"#] {
            assert!(clean_evals(bad).is_none(), "{bad}");
        }
        // The day's count goes on after a restart, and starts again at midnight.
        let count = || today_of(&std::fs::read_to_string(dir.join(TODAY)).unwrap()).unwrap();
        assert_eq!(count(), ("2026-12-31".to_string(), 24, 7));
        let t = Trails::open(dir.clone()).unwrap();
        t.keep("2026-12-31T23:59:59Z", 10, "f", 1, "abc", "", "[10000,20,3]", "");
        assert_eq!(count(), ("2026-12-31".to_string(), 44, 10));
        t.keep("2027-01-01T00:00:01Z", 11, "f", 1, "abc", "", "[10000,5,1]", "");
        assert_eq!(count(), ("2027-01-01".to_string(), 5, 1));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
