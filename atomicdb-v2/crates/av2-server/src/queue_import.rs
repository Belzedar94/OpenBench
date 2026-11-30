//! The cut-over import of v1's live queue into the store (docs/queue.md
//! section 15; `deploy/scripts/cutover.sh` step 6a; binary
//! `av2-queue-import`).
//!
//! Run with the follower and the writer stopped (the store has one writer).
//! It reads the CSV files of `deploy/scripts/v1-queue-export.sql`
//! (`av2_tools::queue_import::build`), takes the tombstones from
//! `<store>/v1prio.col`, and logs the queue as `Input::Import` frames
//! (`av2_queue::fact::import_facts`): the first starts with `Delta::Reset`,
//! so whatever the follower's queue held (the rows its landings minted, its
//! own revivals) is replaced by v1's queue.  The writer then starts from its
//! newest snapshot plus the frames after it (`restart::RestartState::load`),
//! which ends with exactly this queue; the import checks that by doing the
//! same load and comparing digests.
//!
//! Tombstones and revivals: `v1prio.col` holds v1's stored priorities as of
//! the archive the store was loaded from; a value at or below `DEAD / 2` is
//! a tombstone (`import_dead`).  A tombstone of the archive that the
//! follower's queue saw revived (`Input::Revive` after an expansion, as v1
//! writes `priority = 0.0`) stays revived.  Tombstones v1's selector made
//! after the archive are not known here (no cheap way to read them from the
//! live database: `priority` has no usable index); they rank with the
//! archive's value.

use crate::restart::{RestartState, key_lookup};
use av2_model::{GraphRead, PosId};
use av2_queue::{QueueConfig, QueueState, StoredPriority};
use av2_store::{Config, Store};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::Instant;

/// A log frame holds 16 MB (`av2_store::log::MAX_FRAME`); stay well under.
pub const DEFAULT_FRAME_BYTES: usize = 8 << 20;

#[derive(Clone, Debug)]
pub struct Options {
    /// The export directory (`v1-queue-export.sql`).
    pub csv: PathBuf,
    /// v1's arm state files (`sweep16.json` ...); default `<csv>/state`.
    pub state_dir: Option<PathBuf>,
    /// The store; `None` counts the export only (no key mapping, no write).
    pub store: Option<PathBuf>,
    pub dry_run: bool,
    pub now: i64,
    pub frame_bytes: usize,
    /// Refuse (before writing) when more PENDING/LEASED v1 rows than this
    /// have no position in the store.
    pub allow_lost: u64,
    pub note: String,
}

/// What happened, as JSON for the cut-over log and the record.
pub fn run(o: &Options) -> Result<Value, String> {
    let t0 = Instant::now();
    let state_dir = o.state_dir.clone().unwrap_or_else(|| o.csv.join("state"));
    let state_dir = state_dir.exists().then_some(state_dir);
    let Some(store_dir) = &o.store else {
        // Counts only: every key gets an id of its own, nothing is filtered.
        let ids = std::cell::RefCell::new(HashMap::<String, u64>::new());
        let lookup = |k: &str| {
            let mut m = ids.borrow_mut();
            let n = m.len() as u64;
            Some(*m.entry(k.to_string()).or_insert(n))
        };
        let (q, rep) = av2_tools::queue_import::build(&o.csv, state_dir.as_deref(), &lookup, &|_| 0, QueueConfig::default())?;
        return Ok(json!({
            "mode": "count-only", "report": rep.to_json(), "queue": counts(&q),
            "secs": t0.elapsed().as_secs_f64(),
        }));
    };
    let cfg = Config { background_checkpoint: false, durable: true, ..Config::default() };
    let mut store = Store::open(store_dir, cfg).map_err(|e| format!("{}: {e}", store_dir.display()))?;
    let reader = store.reader();
    let lookup = key_lookup(&reader);
    let lookup_u64 = |k: &str| lookup(k).map(|p| p.0);
    let n = reader.read(|g| g.len());
    let visits = |pos: u64| reader.read(|g| if pos >= g.len() { 0 } else { g.ext(PosId(pos)).map(|e| e.visits).unwrap_or(0) });

    // The follower's queue as the writer would start with it.
    let t_load = Instant::now();
    let before = RestartState::load(store_dir, || QueueState::new(QueueConfig::default()), &lookup)?;
    let follower = before.queue.as_ref().expect("a queue");
    let follower_counts = counts(follower);
    let follower_revived: BTreeSet<u64> = follower.revived_positions().collect();
    let config = follower.config().clone();
    let secs_load = t_load.elapsed().as_secs_f64();

    let t_build = Instant::now();
    let (mut q, rep) = av2_tools::queue_import::build(&o.csv, state_dir.as_deref(), &lookup_u64, &visits, config)?;
    // Tombstones from the stored priorities.
    let prio = av2_queue::V1Priority::open(store_dir).map_err(|e| e.to_string())?;
    let prio_present = store_dir.join(av2_model::record::V1PRIO_FILE).exists();
    let (mut dead, mut revived) = (0u64, 0u64);
    for pos in 0..n {
        if prio.get(pos) <= av2_tools::v1prio::TOMBSTONE_AT_OR_BELOW {
            if follower_revived.contains(&pos) {
                q.import_revived(pos);
                revived += 1;
            } else {
                q.import_dead(pos);
                dead += 1;
            }
        }
    }
    let secs_build = t_build.elapsed().as_secs_f64();
    let lost = rep.lost_live();
    let mut out = json!({
        "mode": if o.dry_run { "dry-run" } else { "import" },
        "store": store_dir.display().to_string(), "store_positions": n, "store_seq_before": store.last_seq(),
        "v1prio": {"present": prio_present, "nonzero": prio.non_zero(), "tombstones": dead, "revived_kept": revived},
        "report": rep.to_json(), "queue": counts(&q), "follower_queue_replaced": follower_counts,
        "secs_follower_state": secs_load, "secs_build": secs_build,
    });
    if lost > o.allow_lost {
        out["error"] = json!(format!("{lost} PENDING/LEASED v1 rows have no position in the store (allowed {})", o.allow_lost));
        if !o.dry_run {
            return Err(out.to_string());
        }
    }
    let t_frames = Instant::now();
    let facts = av2_queue::fact::import_facts(&q, o.now, &o.note, o.frame_bytes)?;
    let bytes: usize = facts.iter().map(|f| av2_facts::encode_all(std::slice::from_ref(f)).len()).sum();
    out["frames"] = json!(facts.len());
    out["frame_bytes_total"] = json!(bytes);
    out["digest"] = json!(q.digest());
    if o.dry_run {
        out["secs_total"] = json!(t0.elapsed().as_secs_f64());
        return Ok(out);
    }
    let mut seqs = Vec::new();
    for f in &facts {
        let b = av2_facts::encode_all(std::slice::from_ref(f));
        let batch = store.batch();
        seqs.push(store.commit(batch, &b).map_err(|e| format!("commit: {e}"))?);
    }
    let secs_commit = t_frames.elapsed().as_secs_f64();
    // Verify: the writer's own restart path ends with this queue.
    let t_verify = Instant::now();
    let after = RestartState::load(store_dir, || QueueState::new(QueueConfig::default()), &lookup)?;
    let got = after.queue.as_ref().expect("a queue");
    let ok = got.digest() == q.digest();
    out["seqs"] = json!([seqs.first(), seqs.last()]);
    out["store_seq_after"] = json!(store.last_seq());
    out["verified"] = json!(ok);
    out["queue_after_restart"] = counts(got);
    out["secs_commit"] = json!(secs_commit);
    out["secs_verify"] = json!(t_verify.elapsed().as_secs_f64());
    store.close().map_err(|e| format!("close: {e}"))?;
    out["secs_total"] = json!(t0.elapsed().as_secs_f64());
    if !ok {
        return Err(format!("the queue rebuilt from the log differs from the import: {out}"));
    }
    Ok(out)
}

/// Counts of a queue by task state and source (`PENDING/USER` ...), solves
/// by state, and the rest.
pub fn counts(q: &QueueState) -> Value {
    let mut tasks: std::collections::BTreeMap<String, u64> = Default::default();
    for t in q.tasks() {
        *tasks.entry(format!("{}/{}", t.state.v1(), t.source.v1())).or_default() += 1;
    }
    let mut solves: std::collections::BTreeMap<String, u64> = Default::default();
    for s in q.solves() {
        *solves.entry(format!("{:?}", s.state).to_uppercase()).or_default() += 1;
    }
    json!({
        "tasks": tasks, "pending": q.pending_count(), "leased": q.leased_count(), "solves": solves,
        "pings": q.pings().count(), "max_task_id": q.max_task_id(),
        "dead": q.dead_positions().count(), "revived": q.revived_positions().count(),
    })
}
