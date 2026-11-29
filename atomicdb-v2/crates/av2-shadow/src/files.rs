//! The shadow's files on disk: closed days compressed, old detail dropped.
//!
//! `obs/<day>.jsonl` is appended to during its UTC day.  Once the day is
//! over it becomes `obs/<day>.jsonl.zst` (zstd).  Raw attempts are kept for
//! `keep_days` days; an older day's attempts are deleted only once its
//! report (`reports/day-<day>.json`, the aggregates and the unexplained
//! list) exists, so the gate's history never loses a day.  Readers take
//! either form.

use std::io::Read;
use std::path::{Path, PathBuf};

use crate::obs::day_number;

/// Days of raw attempts kept by default (the gate's window).
pub const KEEP_DAYS: u64 = 14;

/// The text of `path`, or of `path.zst` when only that exists (both, in
/// that order, when both do); empty when neither can be read.
pub fn read_text(path: &Path) -> String {
    let mut text = String::new();
    let zst = zst_of(path);
    if let Ok(raw) = std::fs::read(&zst) {
        match ruzstd::decoding::StreamingDecoder::new(&raw[..]) {
            Ok(mut d) => {
                let mut out = Vec::new();
                if d.read_to_end(&mut out).is_ok() {
                    text.push_str(&String::from_utf8_lossy(&out));
                }
            }
            Err(_) => eprintln!("av2-shadow: {}: not zstd", zst.display()),
        }
    }
    if let Ok(t) = std::fs::read_to_string(path) {
        text.push_str(&t);
    }
    text
}

fn zst_of(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".zst");
    PathBuf::from(s)
}

/// What [`compact`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Compacted {
    pub compressed: Vec<String>,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub deleted: Vec<String>,
}

/// Compress every closed day (before `today`) of `out/obs/` and delete the
/// attempts of days older than `keep_days` that have a report.
pub fn compact(out: &Path, today: &str, keep_days: u64) -> Result<Compacted, String> {
    let mut c = Compacted::default();
    let Some(t) = day_number(today) else { return Err(format!("not a day: {today}")) };
    let dir = out.join("obs");
    let Ok(rd) = std::fs::read_dir(&dir) else { return Ok(c) };
    let mut files: Vec<(String, PathBuf, bool)> = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let (day, zst) = match (name.strip_suffix(".jsonl.zst"), name.strip_suffix(".jsonl")) {
            (Some(d), _) => (d.to_string(), true),
            (None, Some(d)) => (d.to_string(), false),
            _ => continue,
        };
        if day_number(&day).is_some() {
            files.push((day, e.path(), zst));
        }
    }
    files.sort();
    for (day, path, zst) in files {
        let n = day_number(&day).unwrap_or(t);
        if n >= t {
            continue;
        }
        let reported = crate::report::reports_dir(out).join(format!("day-{day}.json")).exists();
        if (t - n) as u64 > keep_days && reported {
            std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            c.deleted.push(path.file_name().unwrap_or_default().to_string_lossy().to_string());
            continue;
        }
        if zst {
            continue;
        }
        let raw = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let target = zst_of(&path);
        // A day compressed earlier and then appended to (a pass that started
        // just before midnight): keep both texts, the older first.
        let mut all = Vec::new();
        if target.exists() {
            let old = std::fs::read(&target).map_err(|e| format!("{}: {e}", target.display()))?;
            let mut d = ruzstd::decoding::StreamingDecoder::new(&old[..]).map_err(|e| format!("{}: {e}", target.display()))?;
            d.read_to_end(&mut all).map_err(|e| format!("{}: {e}", target.display()))?;
        }
        all.extend_from_slice(&raw);
        let packed = ruzstd::encoding::compress_to_vec(&all[..], ruzstd::encoding::CompressionLevel::Fastest);
        let tmp = target.with_extension("zst.tmp");
        std::fs::write(&tmp, &packed).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &target).map_err(|e| format!("{}: {e}", target.display()))?;
        std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        c.bytes_before += raw.len() as u64;
        c.bytes_after += packed.len() as u64;
        c.compressed.push(day);
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_days_are_compressed_and_old_ones_dropped_once_reported() {
        let d = tempfile::tempdir().unwrap();
        let obs = d.path().join("obs");
        std::fs::create_dir_all(&obs).unwrap();
        std::fs::create_dir_all(d.path().join("reports")).unwrap();
        let line = "{\"key\":\"k\"}\n".repeat(1000);
        for day in ["2026-11-01", "2026-11-02", "2026-11-27", "2026-11-28"] {
            std::fs::write(obs.join(format!("{day}.jsonl")), &line).unwrap();
        }
        std::fs::write(d.path().join("reports").join("day-2026-11-01.json"), "{}").unwrap();
        let c = compact(d.path(), "2026-11-28", 14).unwrap();
        // 11-01 is old and reported: deleted; 11-02 is old but unreported: kept, compressed.
        assert_eq!(c.deleted, vec!["2026-11-01.jsonl"]);
        assert_eq!(c.compressed, vec!["2026-11-02", "2026-11-27"]);
        assert!(c.bytes_after * 10 < c.bytes_before, "{c:?}");
        assert!(obs.join("2026-11-28.jsonl").exists(), "today stays as it is");
        assert_eq!(read_text(&obs.join("2026-11-27.jsonl")), line);
        // Appended after compression: both texts survive the next compaction.
        std::fs::write(obs.join("2026-11-27.jsonl"), "{\"key\":\"late\"}\n").unwrap();
        compact(d.path(), "2026-11-28", 14).unwrap();
        assert_eq!(read_text(&obs.join("2026-11-27.jsonl")), format!("{line}{{\"key\":\"late\"}}\n"));
        // Nothing to do twice.
        assert_eq!(compact(d.path(), "2026-11-28", 14).unwrap().compressed, Vec::<String>::new());
        assert!(compact(d.path(), "x", 14).is_err());
    }
}
