//! `av2-shadow`: compare v2 with v1, report nightly, count clean days.
//!
//! ```text
//! av2-shadow pass   --out DIR --v2-store STORE --v1-host root@HOST --ssh-key KEY
//!                   [--v1-api https://belzedar.duckdns.org --api-rate 2 --bodies 120]
//!                   [--touched 2000 --since-secs 1800 --parents 500 --random 1000]
//!                   [--root KEY]... [--main-line-plies 40] [--settle-secs 600]
//!                   [--max-attempts 4] [--seed S] [--allow-backup-window]
//! av2-shadow report --out DIR [--day YYYY-MM-DD | --yesterday | --all]
//!                   [--expected FILE] [--min-positions 2000] [--min-passes 12]
//!                   [--settle-secs 600] [--link URL]
//!                   [--keep-days 14]          then compacts (see `compact`)
//! av2-shadow compact --out DIR [--keep-days 14]   closed days to .zst, raw detail of
//!                                             reported days older than N deleted
//! av2-shadow gate   --out DIR                 exit 0 when the gate has passed, 3 otherwise
//! av2-shadow demo   --out DIR [--day YYYY-MM-DD]
//! av2-shadow probe  --v1-host root@HOST --ssh-key KEY [--keys 200] [--repeat 3]
//! ```
//!
//! `demo` runs two passes over the golden fixture with v2 perturbed and
//! writes the sample report; `probe` reads the fixture's positions from
//! production (read-only, by key) and compares them with the fixture.
//!
//! `pass --v2-store` opens the store itself, so the store must not be open
//! anywhere else (a store has one writer and no read-only open): use it on
//! a stopped follower's store or a copy.  A live shadow runs the same pass
//! inside the follower's process (`av2_shadow::pass::run` with the writer's
//! `Reader`), see `docs/shadow.md`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use av2_shadow::classify::Expectations;
use av2_shadow::obs::{day_of, now_unix};
use av2_shadow::{fixture, pass, report, v1, v2};

struct Args {
    flags: Vec<(String, Option<String>)>,
}

impl Args {
    fn parse(args: &[String]) -> Args {
        let mut flags = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let a = &args[i];
            if let Some(name) = a.strip_prefix("--") {
                let val = args.get(i + 1).filter(|v| !v.starts_with("--")).cloned();
                if val.is_some() {
                    i += 1;
                }
                flags.push((name.to_string(), val));
            } else {
                die(&format!("unexpected argument {a:?}"));
            }
            i += 1;
        }
        Args { flags }
    }
    fn get(&self, name: &str) -> Option<&str> {
        self.flags.iter().rev().find(|(k, _)| k == name).and_then(|(_, v)| v.as_deref())
    }
    fn all(&self, name: &str) -> Vec<String> {
        self.flags.iter().filter(|(k, _)| k == name).filter_map(|(_, v)| v.clone()).collect()
    }
    fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|(k, _)| k == name)
    }
    fn num<T: std::str::FromStr>(&self, name: &str, default: T) -> T {
        match self.get(name) {
            None => default,
            Some(v) => v.parse().unwrap_or_else(|_| die(&format!("--{name}: not a number: {v}"))),
        }
    }
    fn need(&self, name: &str) -> &str {
        self.get(name).unwrap_or_else(|| die(&format!("--{name} is required")))
    }
}

fn die(msg: &str) -> ! {
    eprintln!("av2-shadow: {msg}");
    std::process::exit(2)
}

fn usage() -> ! {
    eprintln!("usage: av2-shadow pass|report|gate|demo --out DIR ...  (see the crate docs or docs/shadow.md)");
    std::process::exit(2)
}

/// Is any file of the store's log held open by another process?  On Windows
/// a file opened with no sharing fails while anyone else holds it; elsewhere
/// there is no such test and the caller must pass `--force-open`.
fn store_in_use(store: &Path) -> Result<bool, String> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        for sub in ["log", "graph"] {
            let Ok(rd) = std::fs::read_dir(store.join(sub)) else { continue };
            for e in rd.flatten() {
                if e.path().is_file() && std::fs::OpenOptions::new().read(true).share_mode(0).open(e.path()).is_err() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
    #[cfg(not(windows))]
    {
        let _ = store;
        Err("cannot tell whether the store is open elsewhere on this platform".into())
    }
}

fn cmd_pass(a: &Args) {
    let now = now_unix();
    if pass::in_backup_window(now) && !a.flag("allow-backup-window") {
        eprintln!("av2-shadow: 04:30-07:15 UTC is production's backup window; no pass");
        return;
    }
    let out = PathBuf::from(a.need("out"));
    let _lock = pass::Lock::take(&out, now, 3 * 3600).unwrap_or_else(|e| die(&e));
    let store_dir = PathBuf::from(a.need("v2-store"));
    match store_in_use(&store_dir) {
        Ok(false) => {}
        Ok(true) => die(&format!("{} is open in another process (the follower?): run the pass inside it", store_dir.display())),
        Err(e) if a.flag("force-open") => eprintln!("av2-shadow: {e}; opening anyway (--force-open)"),
        Err(e) => die(&format!("{e}; pass --force-open if nothing else has the store")),
    }
    let since = now.saturating_sub(a.num("since-secs", 1800u64));
    let tail = v2::log_tail(&store_dir, since, a.num("touched", 2000usize)).unwrap_or_else(|e| die(&e));
    let store = av2_store::Store::open(&store_dir, av2_store::Config { durable: true, ..av2_store::Config::default() })
        .unwrap_or_else(|e| die(&format!("{}: {e}", store_dir.display())));
    let reader = store.reader();
    let mut rows = v1::SshPsql::new(a.need("v1-host"), a.need("ssh-key"), Duration::from_secs(a.num("timeout-secs", 60u64)));
    let mut api = a.get("v1-api").map(|base| v1::PublicApi::new(base, a.num("api-rate", v1::PRODUCTION_RATE)));
    let rules = av2_shadow::compare::BodyRules::default_rules().unwrap_or_else(|e| die(&e));
    let cfg = pass::Config {
        out: out.clone(),
        fixed: Vec::new(),
        random: a.num("random", 1000usize),
        touched: a.num("touched", 2000usize),
        parents: a.num("parents", 500usize),
        roots: a.all("root"),
        main_line_plies: a.num("main-line-plies", 40usize),
        bodies: if api.is_some() { a.num("bodies", 120usize) } else { 0 },
        seed: a.num("seed", 1u64),
        settle_secs: a.num("settle-secs", 600u64),
        max_attempts: a.num("max-attempts", 4u32),
    };
    let cursor = tail.cursor.clone();
    let mut v2_ids = move || cursor.clone();
    let mut inp = pass::Inputs {
        v1_rows: &mut rows,
        v1_bodies: api.as_mut().map(|x| x as &mut dyn v1::V1Bodies),
        v2: &reader,
        v2_ids: &mut v2_ids,
        touched: tail.touched,
        body_rules: Some(&rules),
    };
    let s = pass::run(&cfg, &mut inp, now).unwrap_or_else(|e| die(&e));
    println!("{}", serde_json::to_string(&s).unwrap());
    drop(store);
}

fn thresholds(a: &Args) -> report::Thresholds {
    let d = report::Thresholds::default();
    report::Thresholds {
        min_positions: a.num("min-positions", d.min_positions),
        min_passes: a.num("min-passes", d.min_passes),
        settle_secs: a.num("settle-secs", d.settle_secs),
    }
}

fn expectations(a: &Args) -> Expectations {
    let path = a.get("expected").map(PathBuf::from).unwrap_or_else(Expectations::default_path);
    Expectations::load(&path).unwrap_or_else(|e| die(&e))
}

fn cmd_report(a: &Args) {
    let out = PathBuf::from(a.need("out"));
    let exp = expectations(a);
    let th = thresholds(a);
    let now = now_unix();
    let days: Vec<String> = if a.flag("all") {
        let mut d: Vec<String> = std::fs::read_dir(out.join("obs"))
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| {
                        let n = e.file_name().to_string_lossy().to_string();
                        n.strip_suffix(".jsonl.zst").or_else(|| n.strip_suffix(".jsonl")).map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();
        d.sort();
        d.dedup();
        d
    } else if let Some(d) = a.get("day") {
        vec![d.to_string()]
    } else {
        // Default: yesterday (UTC), the last complete day.
        vec![day_of(now.saturating_sub(86_400))]
    };
    for day in days {
        if av2_shadow::obs::day_number(&day).is_none() {
            die(&format!("not a day: {day}"));
        }
        let r = report::build(&out, &day, &exp, &th, now);
        let g = report::write(&out, &r, a.get("link")).unwrap_or_else(|e| die(&e));
        println!("{} {} positions={} unexplained={} days_clean={}", r.day, r.status, r.positions, r.unexplained, g.days_clean);
    }
    compact(&out, a.num("keep-days", av2_shadow::files::KEEP_DAYS));
}

/// Compress closed days, drop raw detail older than `keep_days` (reported days only).
fn compact(out: &Path, keep_days: u64) {
    match av2_shadow::files::compact(out, &day_of(now_unix()), keep_days) {
        Ok(c) => println!("compacted {:?} ({} -> {} bytes), deleted {:?}", c.compressed, c.bytes_before, c.bytes_after, c.deleted),
        Err(e) => die(&e),
    }
}

fn cmd_compact(a: &Args) {
    compact(&PathBuf::from(a.need("out")), a.num("keep-days", av2_shadow::files::KEEP_DAYS));
}

fn cmd_gate(a: &Args) {
    let out = PathBuf::from(a.need("out"));
    let g = report::gate(&report::reported_days(&out));
    println!("{}", serde_json::to_string_pretty(&g).unwrap());
    if !g.passed {
        std::process::exit(3);
    }
}

fn cmd_demo(a: &Args) {
    let out = PathBuf::from(a.need("out"));
    let day = a.get("day").map(str::to_string).unwrap_or_else(|| day_of(now_unix()));
    let start = av2_shadow::obs::day_number(&day).unwrap_or_else(|| die("--day")) as u64 * 86_400 + 12 * 3600;
    let store = tempdir_in(&out);
    let d = fixture::demo(&out, &store, start, &expectations(a)).unwrap_or_else(|e| die(&e));
    let _ = std::fs::remove_dir_all(&store);
    for (class, key) in &d.perturbed.by_class {
        println!("perturbed {class}: {key}");
    }
    println!("caught up: {}\nmoving: {}", d.caught_up, d.moving);
    println!(
        "{} {} positions={} unexplained={} report={}",
        d.report.day,
        d.report.status,
        d.report.positions,
        d.report.unexplained,
        report::reports_dir(&out).display()
    );
}

/// Read the golden fixture's positions from production now (one read-only
/// transaction per batch) and compare them with the fixture's rows of
/// 28-Nov: checks the v1 path end to end and shows how much moved since.
fn cmd_probe(a: &Args) {
    let now = now_unix();
    if pass::in_backup_window(now) {
        die("04:30-07:15 UTC is production's backup window");
    }
    let g = fixture::Golden::load(&fixture::golden_dir()).unwrap_or_else(|e| die(&e));
    let n = a.num("keys", 200usize).min(g.positions.len());
    let keys: Vec<String> = g.positions[..n].to_vec();
    let mut rows = v1::SshPsql::new(a.need("v1-host"), a.need("ssh-key"), Duration::from_secs(a.num("timeout-secs", 60u64)));
    let mut times = Vec::new();
    let mut last = None;
    for _ in 0..a.num("repeat", 3usize) {
        let t = std::time::Instant::now();
        let b = v1::V1Rows::read(&mut rows, &keys).unwrap_or_else(|e| die(&e));
        times.push(t.elapsed().as_secs_f64() * 1e3);
        last = Some(b);
    }
    let b = last.unwrap_or_else(|| die("--repeat 0"));
    let mut by_field: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let (mut same, mut moved, mut edges_moved) = (0, 0, 0);
    for k in &keys {
        let Some(now_row) = b.rows.get(k) else { continue };
        let d = av2_shadow::compare::diff_rows(&g.rows[k].row, now_row);
        if d.is_empty() {
            same += 1;
        } else {
            moved += 1;
        }
        for x in d {
            *by_field.entry(x.field).or_default() += 1;
        }
        let e0 = g.edges.get(k).cloned().unwrap_or_default();
        if !av2_shadow::compare::diff_edges(&e0, b.edges.get(k).unwrap_or(&Default::default())).is_empty() {
            edges_moved += 1;
        }
    }
    println!(
        "{}",
        serde_json::json!({
            "keys": keys.len(), "found": b.rows.len(), "same_as_fixture": same, "moved_since_fixture": moved,
            "edges_changed": edges_moved, "fields_moved": by_field, "v1_ids": b.ids, "read_ms": times,
        })
    );
}

fn tempdir_in(out: &Path) -> PathBuf {
    let p = out.join(format!("demo-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else { usage() };
    let a = Args::parse(&args[1..]);
    match cmd.as_str() {
        "pass" => cmd_pass(&a),
        "report" => cmd_report(&a),
        "gate" => cmd_gate(&a),
        "demo" => cmd_demo(&a),
        "probe" => cmd_probe(&a),
        "compact" => cmd_compact(&a),
        _ => usage(),
    }
}
