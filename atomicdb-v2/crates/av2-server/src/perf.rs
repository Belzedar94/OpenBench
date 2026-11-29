//! The perf sample sink: the v1 baseline's event files, written by v2.
//!
//! v1 measures itself with `atomicdb/perf_events.py` (one JSON line per
//! applied job and per drainer batch, in `events-YYYYMMDD.jsonl` under
//! `ATOMICDB_PERF_DIR`) and `Scripts/atomicdb_perf_sample.py` /
//! `atomicdb_perf_report.py` (docs/atomicdb/v2-baseline.md, section 1).
//! With `--perf-dir` the service appends the same two kinds to the same
//! files, so the before/after reports use the same numbers:
//!
//! - `job`, one per search submit (the inputs the service's classifier
//!   counts, `Service::start_classified`): `ms` from submit to visible,
//!   plus `created_t` and `visible_t` (epoch seconds), which v1 reads from
//!   `IngestJob.created`/`updated` by primary key instead.  The `job` id is
//!   negative (`-(seq * 65536 + index)`) so it can never collide with a v1
//!   `IngestJob` id in the same window.
//! - `drain`, one per committed batch: `ms` (start of the batch to its
//!   acknowledgement), `climb_ms` (the rules' compute: in v2 the landing and
//!   the climb are the same batch), `settled` (search inputs in it),
//!   `commit_t`, `jobs`, and v2's own stages (`inputs`, `fsync_ms`,
//!   `apply_ms`, `seq`).  In v2 "own result visible" and "climbed" are the
//!   same instant; the report shows both rows and they agree.
//! - `av2_sample`, once a minute: positions, graph/log/archive bytes, the
//!   queue depth and the last sequence number (v1's minute sample reads the
//!   same from Postgres catalogues).
//!
//! `atomicdb-v2/deploy/perf/av2_perf_report.py` runs v1's report over these
//! files.  Every line is `"src":"v2"`.  Writing is one `write` of a short
//! line to a file opened with O_APPEND (v1's processes share the files the
//! same way); any error is swallowed: a measurement never fails a batch.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub struct PerfSink {
    dir: PathBuf,
    file: Mutex<Option<(String, File)>>,
    pid: u32,
}

/// `YYYYMMDD` of a UTC day number (days since 1970-01-01).
pub fn ymd(days: i64) -> (i64, u32, u32) {
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// Epoch seconds of `t`.
pub fn epoch(t: SystemTime) -> f64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn day_name(t: f64) -> String {
    let (y, m, d) = ymd((t / 86_400.0).floor() as i64);
    format!("{y:04}{m:02}{d:02}")
}

/// One batch, as the writer saw it.
pub struct BatchTimes<'a> {
    pub seq: u64,
    /// `(created, search?)` per input, in batch order.
    pub inputs: &'a [(SystemTime, bool)],
    pub started: SystemTime,
    pub acked: SystemTime,
    pub compute: Duration,
    pub fsync: Duration,
    pub apply: Duration,
}

impl PerfSink {
    /// The sink, if `dir` exists (v1's rule: no directory, no events).
    pub fn open(dir: &Path) -> Option<PerfSink> {
        dir.is_dir().then(|| PerfSink { dir: dir.to_path_buf(), file: Mutex::new(None), pid: std::process::id() })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Append one line (the fields of `body` after `t`, `kind`, `pid`).
    pub fn event(&self, t: f64, kind: &str, body: &str) {
        let line = if body.is_empty() {
            format!("{{\"t\":{t:.3},\"kind\":\"{kind}\",\"pid\":{},\"src\":\"v2\"}}\n", self.pid)
        } else {
            format!("{{\"t\":{t:.3},\"kind\":\"{kind}\",\"pid\":{},\"src\":\"v2\",{body}}}\n", self.pid)
        };
        let day = day_name(t);
        let mut g = match self.file.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if g.as_ref().is_none_or(|(d, _)| *d != day) {
            let path = self.dir.join(format!("events-{day}.jsonl"));
            *g = OpenOptions::new().create(true).append(true).open(path).ok().map(|f| (day.clone(), f));
        }
        if let Some((_, f)) = g.as_mut() {
            let _ = f.write_all(line.as_bytes());
        }
    }

    /// The `job` lines of a batch's search inputs and its `drain` line.
    pub fn batch(&self, b: &BatchTimes<'_>) {
        let acked = epoch(b.acked);
        let mut jobs = Vec::new();
        for (i, (created, search)) in b.inputs.iter().enumerate() {
            if !search {
                continue;
            }
            let id = -((b.seq as i64).saturating_mul(65_536) + i as i64);
            jobs.push(id);
            let c = epoch(*created);
            self.event(
                acked,
                "job",
                &format!(
                    "\"job\":{id},\"ms\":{:.2},\"created_t\":{c:.3},\"visible_t\":{acked:.3},\"seq\":{}",
                    (acked - c).max(0.0) * 1e3,
                    b.seq
                ),
            );
        }
        let ms = (acked - epoch(b.started)).max(0.0) * 1e3;
        let ids: Vec<String> = jobs.iter().map(|j| j.to_string()).collect();
        self.event(
            acked,
            "drain",
            &format!(
                "\"ms\":{ms:.2},\"climb_ms\":{:.2},\"settled\":{},\"commit_t\":{acked:.3},\"jobs\":[{}],\"inputs\":{},\"fsync_ms\":{:.2},\"apply_ms\":{:.3},\"seq\":{}",
                b.compute.as_secs_f64() * 1e3,
                jobs.len(),
                ids.join(","),
                b.inputs.len(),
                b.fsync.as_secs_f64() * 1e3,
                b.apply.as_secs_f64() * 1e3,
                b.seq
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(ymd(0), (1970, 1, 1));
        assert_eq!(ymd(20_785), (2026, 11, 28));
        assert_eq!(ymd(11_016), (2000, 2, 29));
        assert_eq!(day_name(1_795_867_200.5), "20261128");
    }

    #[test]
    fn lines_are_v1_shaped() {
        let d = tempfile::tempdir().unwrap();
        let s = PerfSink::open(d.path()).unwrap();
        let t0 = UNIX_EPOCH + Duration::from_secs(1_795_867_200);
        let inputs = [(t0, true), (t0, false), (t0 + Duration::from_millis(5), true)];
        s.batch(&BatchTimes {
            seq: 7,
            inputs: &inputs,
            started: t0 + Duration::from_millis(10),
            acked: t0 + Duration::from_millis(30),
            compute: Duration::from_millis(3),
            fsync: Duration::from_millis(16),
            apply: Duration::from_micros(40),
        });
        let text = std::fs::read_to_string(d.path().join("events-20261128.jsonl")).unwrap();
        let lines: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["kind"], "job");
        assert_eq!(lines[0]["job"], -(7 * 65_536));
        assert!((lines[0]["ms"].as_f64().unwrap() - 30.0).abs() < 0.01);
        assert_eq!(lines[1]["job"], -(7 * 65_536 + 2));
        assert_eq!(lines[2]["kind"], "drain");
        assert_eq!(lines[2]["settled"], 2);
        assert_eq!(lines[2]["inputs"], 3);
        assert_eq!(lines[2]["jobs"].as_array().unwrap().len(), 2);
        assert!((lines[2]["ms"].as_f64().unwrap() - 20.0).abs() < 0.01);
        assert!((lines[2]["climb_ms"].as_f64().unwrap() - 3.0).abs() < 0.01);
    }
}
