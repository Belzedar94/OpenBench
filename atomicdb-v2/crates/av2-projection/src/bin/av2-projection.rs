//! `av2-projection`: build, follow and measure `meta.sqlite`.
//!
//! ```text
//! av2-projection import   --csv DIR --db meta.sqlite [--seq N]
//! av2-projection import-delta --csv DIR --db meta.sqlite --seq N [--counts DIR/counts.csv] [--dry-run]
//! av2-projection verify   --db meta.sqlite --counts counts.csv [--at-least]
//! av2-projection catch-up --store DIR --db meta.sqlite [--frames-per-tx 512] [--follow] [--poll-ms 500]
//! av2-projection stats    --db meta.sqlite
//! av2-projection compact  --store DIR --db meta.sqlite --out NEW.sqlite [--sample 20000] [--mb-per-sec 40]
//! av2-projection bench    --dir SCRATCH [--tasks 200000] [--accounts 120] [--machines 300] [--events-per-task 2]
//!                         [--inputs-per-frame 8] [--iters 200] [--keep]
//! ```
//!
//! `import` reads the CSV files of `sql/export.sql` (a restored backup,
//! never the live database) or of `sql/projection_bulk.sql` (the cut-over's
//! bulk, on the live v1 before the pause).  `import-delta` applies the
//! cut-over's delta (`sql/projection_delta.sql`, v1 quiescent) onto such a
//! file in one transaction, checks v1's row counts and sets `applied_seq`
//! (docs/projection.md 7).  `verify` compares v1's counts with the file
//! (`table,rows[,max_id]`; `--at-least`: the file may hold more rows, after the switch).
//! `catch-up` reads `log/` and `archive/` of a
//! store directory without opening the store; keys of v2 ids come from
//! `PositionCreated` facts and, when `DIR/graph` is there, from its files.
//! `compact` copies the file without the rows of `pos_key`, which the service
//! no longer needs, and with the closings packed, comparing a sample of both;
//! the live file is only read (docs/projection.md 6).  `bench` writes a synthetic
//! log with production's shape into SCRATCH, projects it (throughput), then
//! times the main page queries on the result.

use av2_facts::meta::{Meta, MetaOp};
use av2_facts::{Clock, Fact, RawJson};
use av2_projection::query::{self, MetaReader};
use av2_projection::{LogTail, NoResolver, Projector, Resolver, key_from_graph};
use av2_queue::model::{Ping, Task};
use av2_queue::{Delta, Source, TState};
use av2_store::mapped::Maps;
use av2_store::view::View;
use std::path::{Path, PathBuf};
use std::time::Instant;

// The release's allocator for the whole binary (feature mimalloc-override,
// docs/ops.md 11.2), as av2-server and av2-follow.
#[cfg(feature = "mimalloc-override")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}
fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}
fn num(args: &[String], name: &str, default: u64) -> u64 {
    arg(args, name).and_then(|v| v.replace('_', "").parse().ok()).unwrap_or(default)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let r = match args.get(1).map(String::as_str) {
        Some("import") => cmd_import(&args),
        Some("import-delta") => cmd_import_delta(&args),
        Some("verify") => cmd_verify(&args),
        Some("meta-unseen") => cmd_meta_unseen(&args),
        Some("catch-up") => cmd_catch_up(&args),
        Some("stats") => cmd_stats(&args),
        Some("compact") => cmd_compact(&args),
        Some("bench") => cmd_bench(&args),
        Some("tail-only") => {
            // Read and decode the log without projecting (measures the tail).
            let store = PathBuf::from(arg(&args, "--store").unwrap_or_default());
            let mut tail = LogTail::new(&store);
            let t = Instant::now();
            let (mut frames, mut facts) = (0u64, 0u64);
            let mut after = 0;
            loop {
                let n = tail
                    .read::<av2_projection::ProjError>(after, u64::MAX, 512, |_, f| {
                        let v = av2_facts::decode_all(f).unwrap_or_default();
                        facts += v.len() as u64;
                        if flag(&args, "--parse") {
                            #[derive(serde::Deserialize)]
                            #[allow(dead_code)]
                            struct Rec {
                                input: serde_json::Value,
                                deltas: Vec<Delta>,
                            }
                            for f in &v {
                                if let Fact::Queue(r) = f {
                                    let _: Rec = serde_json::from_str(&r.0).unwrap();
                                }
                            }
                        }
                        Ok(())
                    })
                    .unwrap();
                if n == 0 {
                    break;
                }
                after += n as u64;
                frames += n as u64;
            }
            println!("{frames} frames, {facts} facts in {:.3} s", t.elapsed().as_secs_f64());
            Ok(())
        }
        _ => {
            eprintln!("usage: av2-projection import|import-delta|verify|catch-up|stats|compact|bench ... (see the module docs)");
            std::process::exit(2);
        }
    };
    if let Err(e) = r {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

type Res = Result<(), Box<dyn std::error::Error>>;

fn need(args: &[String], name: &str) -> Result<String, Box<dyn std::error::Error>> {
    arg(args, name).ok_or_else(|| format!("missing {name}").into())
}

fn cmd_import(args: &[String]) -> Res {
    let csv = PathBuf::from(need(args, "--csv")?);
    let db = PathBuf::from(need(args, "--db")?);
    if db.exists() {
        return Err(format!("{} exists: import into a fresh file", db.display()).into());
    }
    let seq = num(args, "--seq", 0);
    let mut conn = rusqlite::Connection::open(&db)?;
    av2_projection::schema::prepare_writer(&conn)?;
    // A fresh file that a failure throws away: no journal, no syncs, a large
    // cache for the random-key indexes (task.key, closure_provenance's key).
    // Back to WAL at the end, as the projector expects.
    conn.pragma_update(None, "journal_mode", "OFF")?;
    conn.pragma_update(None, "synchronous", "OFF")?;
    conn.pragma_update(None, "cache_size", -import_cache_kib())?;
    let rep = av2_projection::import::import_dir(&mut conn, &csv, seq, |f, n| eprintln!("  {f}: {n} rows"))?;
    for (f, n) in &rep.loaded {
        println!("{f:28} {n:>12}");
    }
    for f in &rep.missing {
        println!("{f:28} (missing)");
    }
    for (f, t, rows, in_table) in &rep.row_diffs {
        println!("ROWS DIFFER {f}: {rows} rows in the file, {in_table} in {t} (duplicate keys in the export)");
    }
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
    // Fold the WAL into the file so that it can be moved alone.
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    println!("imported in {:.1} s; applied_seq = {seq}", rep.seconds);
    Ok(())
}

/// The page cache of `import` and `import-delta`, KiB: `AV2_PROJ_CACHE_MB`
/// (default 1024).
fn import_cache_kib() -> i64 {
    std::env::var("AV2_PROJ_CACHE_MB").ok().and_then(|v| v.parse::<i64>().ok()).unwrap_or(1024) * 1024
}

fn print_checks(checks: &[av2_projection::import::CountCheck]) -> bool {
    let mut ok = true;
    for c in checks {
        println!("count {:24} v1 {:>12} meta {:>12} {}", c.table, c.v1, c.meta, if c.ok() { "ok" } else { "DIFFERS" });
        ok &= c.ok();
    }
    ok
}

fn cmd_import_delta(args: &[String]) -> Res {
    let csv = PathBuf::from(need(args, "--csv")?);
    let db = PathBuf::from(need(args, "--db")?);
    if !db.exists() {
        return Err(format!("{}: no such file (import the bulk first)", db.display()).into());
    }
    let seq: u64 = need(args, "--seq")?.parse().map_err(|_| "--seq: not a number")?;
    let opt =
        av2_projection::import::DeltaOptions { seq, counts: arg(args, "--counts").map(PathBuf::from), dry_run: flag(args, "--dry-run") };
    let mut conn = rusqlite::Connection::open(&db)?;
    av2_projection::schema::prepare_writer(&conn)?;
    conn.pragma_update(None, "cache_size", -import_cache_kib())?;
    let rep = av2_projection::import::import_delta(&mut conn, &csv, &opt, |f, n| eprintln!("  {f}: {n} rows"))?;
    for (f, n) in &rep.loaded {
        println!("{f:28} {n:>12}");
    }
    for f in &rep.missing {
        println!("{f:28} (not in the delta: kept from the bulk)");
    }
    println!("open tasks deleted by v1 since the bulk: {}", rep.deleted_tasks);
    println!("notifications seen since the bulk: {}", rep.seen_marked);
    print_checks(&rep.checks);
    if rep.committed {
        // Fold the WAL into the file so that it can be moved alone.
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        println!("delta imported in {:.1} s; applied_seq = {seq}", rep.seconds);
    } else {
        println!("dry run: delta applied and checked in {:.1} s, then rolled back (file unchanged)", rep.seconds);
    }
    Ok(())
}

/// `meta_unseen.csv` for the delta: the file's unseen notifications below
/// the watermark per (account, block of ids).
fn cmd_meta_unseen(args: &[String]) -> Res {
    let db = PathBuf::from(need(args, "--db")?);
    let floor: i64 = need(args, "--floor")?.parse().map_err(|_| "--floor: not a number")?;
    let c = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    println!("username,b,n");
    let mut w = csv::Writer::from_writer(std::io::stdout());
    for (u, b, n) in av2_projection::import::meta_unseen_blocks(&c, floor)? {
        w.write_record([u, b.to_string(), n.to_string()])?;
    }
    w.flush()?;
    Ok(())
}

fn cmd_verify(args: &[String]) -> Res {
    let db = PathBuf::from(need(args, "--db")?);
    let counts = PathBuf::from(need(args, "--counts")?);
    let c = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let checks = av2_projection::import::verify_counts(&c, &counts, flag(args, "--at-least"))?;
    if print_checks(&checks) {
        println!("all {} counts equal", checks.len());
        Ok(())
    } else {
        Err("row counts differ from v1".into())
    }
}

/// Keys from the files of `DIR/graph`, mapped read-only.  They may be older
/// than the log's tail, so it does not claim to answer for every id.
struct GraphFiles(Maps);
impl GraphFiles {
    fn open(store: &Path) -> std::io::Result<GraphFiles> {
        Ok(GraphFiles(Maps::open_read_only(&store.join("graph"))?))
    }
}
impl Resolver for GraphFiles {
    fn key_of(&self, id: u64) -> Option<String> {
        key_from_graph(&View::new(&self.0), id)
    }
}

fn cmd_compact(args: &[String]) -> Res {
    let graph = GraphFiles::open(Path::new(&need(args, "--store")?))?;
    let (db, out) = (PathBuf::from(need(args, "--db")?), PathBuf::from(need(args, "--out")?));
    let t = Instant::now();
    let (sample, per_sec) = (num(args, "--sample", 20_000), num(args, "--mb-per-sec", 40) * 1_000_000);
    let rep = av2_projection::compact::compact(&db, &out, &|id| graph.key_of(id), sample, per_sec, |what, n| {
        println!("{:>7.1} s  {what:36} {n:>12}", t.elapsed().as_secs_f64())
    })?;
    let gb = |p: &Path| std::fs::metadata(p).map(|m| m.len() as f64 / 1e9).unwrap_or(0.0);
    println!(
        "{:.1} s: {:.2} GB -> {:.2} GB, applied_seq = {}, {} keys equal to the graph's, {} closings packed ({} with their provenance), {} compared",
        t.elapsed().as_secs_f64(),
        gb(&db),
        gb(&out),
        rep.applied_seq,
        rep.sampled,
        rep.packed,
        rep.with_provenance,
        rep.compared
    );
    Ok(())
}

fn cmd_catch_up(args: &[String]) -> Res {
    let store = PathBuf::from(need(args, "--store")?);
    let db = PathBuf::from(need(args, "--db")?);
    let per_tx = num(args, "--frames-per-tx", 512) as usize;
    let resolver: Box<dyn Resolver> =
        if store.join("graph").join("ctl").exists() { Box::new(GraphFiles::open(&store)?) } else { Box::new(NoResolver) };
    let mut p = Projector::open(&db, resolver)?;
    let mut tail = LogTail::new(&store);
    let from = p.applied_seq();
    let c = p.catch_up(&mut tail, u64::MAX, per_tx)?;
    println!(
        "frames {from}..{}: {} frames, {} facts in {:.2} s ({:.0} facts/s)",
        c.last_seq,
        c.frames,
        c.facts,
        c.elapsed.as_secs_f64(),
        c.facts as f64 / c.elapsed.as_secs_f64().max(1e-9)
    );
    if flag(args, "--follow") {
        let poll = std::time::Duration::from_millis(num(args, "--poll-ms", 500));
        let stop = std::sync::atomic::AtomicBool::new(false);
        p.run(&mut tail, &|| u64::MAX, poll, per_tx, &stop)?;
    }
    Ok(())
}

fn cmd_stats(args: &[String]) -> Res {
    let db = PathBuf::from(need(args, "--db")?);
    let c = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut st = c.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")?;
    let tables: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    for t in tables {
        let n: i64 = c.query_row(&format!("SELECT COUNT(*) FROM \"{t}\""), [], |r| r.get(0))?;
        println!("{t:24} {n:>12}");
    }
    let mut st = c.prepare("SELECT name, value FROM meta ORDER BY name")?;
    for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (n, v) = row?;
        println!("meta {n} = {v}");
    }
    Ok(())
}

// ------------------------------------------------------------------ bench

/// A tiny deterministic generator (xorshift*), so runs are comparable.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

fn key_of(i: u64) -> String {
    format!("{:064x}", (i as u128).wrapping_mul(0x9E37_79B9_7F4A_7C15_F39C_C060_5CED_C835))
}

fn queue_fact(now: i64, op: &str, deltas: &[Delta], events: &[serde_json::Value]) -> Fact {
    let rec = serde_json::json!({"input": {"op": op, "now": now}, "deltas": deltas, "events": events});
    Fact::Queue(RawJson(rec.to_string()))
}

fn cmd_bench(args: &[String]) -> Res {
    let dir = PathBuf::from(need(args, "--dir")?);
    let tasks = num(args, "--tasks", 200_000);
    let accounts = num(args, "--accounts", 120);
    let machines = num(args, "--machines", 300);
    let events_per_task = num(args, "--events-per-task", 2);
    let per_frame = num(args, "--inputs-per-frame", 8) as usize;
    let iters = num(args, "--iters", 200) as usize;
    std::fs::create_dir_all(&dir)?;
    let store = dir.join("store");
    let db = dir.join("meta.sqlite");
    for p in [store.clone(), db.clone(), db.with_extension("sqlite-wal"), db.with_extension("sqlite-shm")] {
        if p.is_dir() {
            std::fs::remove_dir_all(&p)?;
        } else if p.exists() {
            std::fs::remove_file(&p)?;
        }
    }
    let t = Instant::now();
    let (frames, facts, bytes, now) = synth_log(&store, tasks, accounts, machines, events_per_task, per_frame)?;
    println!(
        "synthetic log: {tasks} tasks, {frames} frames, {facts} facts, {:.1} MB in {:.1} s",
        bytes as f64 / 1e6,
        t.elapsed().as_secs_f64()
    );

    let mut p = Projector::open(&db, Box::new(av2_projection::FnResolver(|id| Some(key_of(id)))))?;
    let mut tail = LogTail::new(&store);
    let c = p.catch_up(&mut tail, u64::MAX, 512)?;
    let secs = c.elapsed.as_secs_f64();
    println!(
        "projector: {} frames, {} facts ({} task rows, {} events, {} closures, {} meta ops, {} notifications) in {:.2} s",
        c.frames, c.facts, p.stats.task_rows, p.stats.events, p.stats.closures, p.stats.meta_ops, p.stats.notifications, secs
    );
    println!(
        "projector throughput: {:.0} frames/s, {:.0} facts/s, {:.0} task rows/s, log read {:.1} MB",
        c.frames as f64 / secs,
        c.facts as f64 / secs,
        p.stats.task_rows as f64 / secs,
        tail.bytes_read as f64 / 1e6
    );
    // Idempotence: a second catch-up applies nothing.
    let again = p.catch_up(&mut LogTail::new(&store), u64::MAX, 512)?;
    assert_eq!(again.frames, 0);
    drop(p);
    let size = std::fs::metadata(&db)?.len() + std::fs::metadata(db.with_extension("sqlite-wal")).map(|m| m.len()).unwrap_or(0);
    println!("meta.sqlite: {:.1} MB ({:.0} B per task)", size as f64 / 1e6, size as f64 / tasks as f64);

    let r = MetaReader::open(&db)?;
    let user = "user7".to_string();
    let mut rng = Rng(7);
    let mut keys = Vec::new();
    for _ in 0..64 {
        keys.push(key_of(rng.below(tasks)));
    }
    let mut table: Vec<(&str, Vec<f64>)> = Vec::new();
    let mut time = |name: &'static str, f: &mut dyn FnMut(usize)| {
        let mut v = Vec::with_capacity(iters);
        for i in 0..iters {
            let t = Instant::now();
            f(i);
            v.push(t.elapsed().as_secs_f64() * 1e3);
        }
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        table.push((name, v));
    };
    time("fleet snapshot, measured (every 60 s)", &mut |_| {
        r.measure_fleet(now).unwrap();
    });
    time("leaderboard (contributors page, snapshot cached)", &mut |_| {
        r.leaderboard(now, query::LEADERBOARD_ROWS, Some(query::FULL_LEADERBOARD_ROWS), true).unwrap();
    });
    time("clubs", &mut |_| {
        r.clubs(now).unwrap();
    });
    time("contributor page (snapshot cached)", &mut |i| {
        r.contributor(&format!("user{}", i % accounts as usize), now, false).unwrap();
    });
    time("account queue (queue/<user>/)", &mut |i| {
        r.account_queue(&format!("user{}", i % accounts as usize), now).unwrap();
    });
    time("anonymous queue", &mut |_| {
        r.anonymous_queue(now).unwrap();
    });
    time("workers of account (snapshot cached)", &mut |_| {
        r.workers_of(&user, now).unwrap();
    });
    time("notices (bell, 10 rows)", &mut |i| {
        r.notices(&format!("user{}", i % accounts as usize), query::DROPDOWN_ROWS).unwrap();
    });
    time("milestones (12)", &mut |_| {
        r.milestones(query::MILESTONES_SHOWN).unwrap();
    });
    time("worker metrics (home)", &mut |_| {
        r.worker_metrics(now).unwrap();
    });
    time("activity (home)", &mut |_| {
        r.activity(now).unwrap();
    });
    time("attribution 24h/7d (home)", &mut |_| {
        r.attribution(now).unwrap();
    });
    time("served by requester (queue)", &mut |_| {
        r.served_by_requester(now).unwrap();
    });
    time("task history of a key", &mut |i| {
        r.task_history(&keys[i % keys.len()], 50).unwrap();
    });
    time("campaigns proposed", &mut |_| {
        r.campaigns("PROPOSED").unwrap();
    });
    time("community names map", &mut |_| {
        r.community_names().unwrap();
    });
    println!("\n| query | p50 ms | p90 ms | p99 ms | max ms |");
    println!("|---|---:|---:|---:|---:|");
    for (name, v) in &table {
        let q = |f: f64| v[((v.len() as f64 - 1.0) * f).round() as usize];
        println!("| {name} | {:.3} | {:.3} | {:.3} | {:.3} |", q(0.5), q(0.9), q(0.99), v[v.len() - 1]);
    }
    if !flag(args, "--keep") {
        drop(r);
        let _ = std::fs::remove_dir_all(&store);
        for p in [db.clone(), db.with_extension("sqlite-wal"), db.with_extension("sqlite-shm")] {
            let _ = std::fs::remove_file(p);
        }
    }
    Ok(())
}

/// Write a log with production's shape: every task goes PENDING ->
/// LEASED -> COMPLETED through three queue inputs (a request or a mint, a
/// lease, a submit, then the landing that notifies), pings on every lease
/// and submit, `events_per_task` events, a closure every 20 tasks, and the
/// people side (votes, names, notices seen) now and then.  Frames carry
/// `per_frame` inputs, as group commit does under load.  Returns (frames,
/// facts, bytes, end clock).
fn synth_log(
    store: &Path,
    tasks: u64,
    accounts: u64,
    machines: u64,
    events_per_task: u64,
    per_frame: usize,
) -> Result<(u64, u64, u64, i64), Box<dyn std::error::Error>> {
    let log = store.join("log");
    std::fs::create_dir_all(&log)?;
    let mut w = av2_store::log::LogWriter::create(&log, 1, 64 << 20, None)?;
    let mut rng = Rng(0x5eed);
    let start: i64 = 1_790_000_000_000;
    // Spread the tasks over ~30 days, the last days denser.
    let span = 30 * query::DAY_MS;
    let step = span / tasks.max(1) as i64;
    let mut now = start;
    let mut seq = 0u64;
    let (mut frames, mut facts, mut bytes) = (0u64, 0u64, 0u64);
    let mut pending: Vec<Fact> = Vec::new();
    let mut inputs = 0usize;
    let mut body = Vec::new();
    let mut flush = |pending: &mut Vec<Fact>, now: i64, w: &mut av2_store::log::LogWriter| -> std::io::Result<()> {
        if pending.is_empty() {
            return Ok(());
        }
        seq += 1;
        let mut all = vec![Fact::Clock(Clock { ms: now })];
        all.append(pending);
        let enc = av2_facts::encode_all(&all);
        body.clear();
        body.extend_from_slice(&seq.to_le_bytes());
        body.extend_from_slice(&(enc.len() as u32).to_le_bytes());
        body.extend_from_slice(&enc);
        w.append(seq, &body, false)?;
        frames += 1;
        facts += all.len() as u64;
        bytes += body.len() as u64 + 8;
        Ok(())
    };
    for id in 1..=tasks {
        now += step;
        let pos = rng.below(tasks * 4);
        let user = rng.below(10) < 6;
        let account = format!("user{}", rng.below(accounts));
        let machine_no = rng.below(machines);
        let machine = format!("m{machine_no}");
        let owner = format!("user{}", machine_no % accounts);
        let mut t = Task::new(id, pos, 0, [8_000_000u64, 32_000_000, 128_000_000, 512_000_000][rng.below(4) as usize], now);
        t.source = if user { Source::User } else { [Source::Auto, Source::Fill][rng.below(2) as usize] };
        if user {
            t.requested_by = account.clone();
            t.requested_at = Some(now);
            if rng.below(10) == 0 {
                t.also = vec![format!("user{}", rng.below(accounts))];
            }
        }
        let op = if user { "request" } else { "mint" };
        pending.push(queue_fact(now, op, &[Delta::Task { task: Box::new(t.clone()) }], &[]));
        // Lease.
        let lease_at = now + 1_000;
        t.state = TState::Leased;
        t.machine = machine.clone();
        t.leased_at = Some(lease_at);
        t.heartbeat_at = Some(lease_at);
        t.attempts = 1;
        let ping =
            Ping { threads: 16, hash_mb: 4096, os: "linux".into(), last_seen: lease_at, current_task: Some(id), ..Default::default() };
        pending.push(queue_fact(
            lease_at,
            "lease",
            &[Delta::Task { task: Box::new(t.clone()) }, Delta::Ping { machine: machine.clone(), user: owner.clone(), ping: ping.clone() }],
            &[],
        ));
        // Submit (+ the landing input with its events).
        let done_at = lease_at + 60_000;
        t.state = TState::Completed;
        t.nodes_searched = t.budget;
        t.elapsed = 55.0;
        t.delivered_by = owner.clone();
        t.completed = Some(done_at);
        let ping = Ping { last_seen: done_at, current_task: None, tasks_done: 1, last_result_at: Some(done_at), ..ping };
        pending.push(queue_fact(
            done_at,
            "submit",
            &[Delta::Task { task: Box::new(t.clone()) }, Delta::Ping { machine: machine.clone(), user: owner.clone(), ping }],
            &[],
        ));
        let evs: Vec<serde_json::Value> =
            (0..events_per_task).map(|k| serde_json::json!({"kind": if k == 0 { "VALUE_CASCADE" } else { "DEBT_ENQUEUED" }, "payload": {"pos": pos, "queued": 1}})).collect();
        let rec = serde_json::json!({"input": {"op": "landed", "now": done_at, "pos": pos, "task": id, "arbiter": t.budget}, "deltas": [], "events": evs});
        pending.push(Fact::Queue(RawJson(rec.to_string())));
        if id % 20 == 0 {
            pending.push(Fact::Closure(av2_facts::Closure {
                key: key_of(pos),
                status: "WHITE_WIN".into(),
                closure: "MINIMAX".into(),
                source: ["USER", "AUTO", "FILL"][rng.below(3) as usize].into(),
                task: Some(id),
                account: owner.clone(),
                ..Default::default()
            }));
        }
        if id % 50 == 0 {
            let op = match rng.below(3) {
                0 => MetaOp::NameVote {
                    key: key_of(pos),
                    voter: format!("t:{}", rng.below(1000)),
                    name: "Some Opening".into(),
                    value: 1,
                    ip: None,
                    minted: false,
                },
                1 => MetaOp::NoticesSeen { username: account.clone(), key: None, up_to: None },
                _ => MetaOp::NameSuggest {
                    id: None,
                    key: key_of(pos),
                    proposed_name: format!("Opening {id}"),
                    kind: "NEW".into(),
                    previous_name: String::new(),
                    comment: String::new(),
                    suggested_by: account.clone(),
                    ip: "127.0.0.1".into(),
                    line: String::new(),
                },
            };
            pending.push(Meta::new(done_at, op).to_fact());
        }
        inputs += 4;
        if inputs >= per_frame {
            flush(&mut pending, done_at, &mut w)?;
            inputs = 0;
        }
    }
    flush(&mut pending, now + 120_000, &mut w)?;
    w.sync()?;
    Ok((frames, facts, bytes, now + 120_000))
}
