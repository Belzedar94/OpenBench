//! av2-queue-import: v1's live queue into the v2 store at the cut-over
//! (docs/queue.md section 15, `deploy/scripts/cutover.sh` step 6a).
//!
//! ```text
//! av2-queue-import --csv DIR [--store DIR] [--state-dir DIR] [--dry-run]
//!                  [--allow-lost N] [--now-ms MS] [--frame-bytes N] [--note TEXT] [--json OUT]
//! ```
//!
//! - `--csv`: the files of `deploy/scripts/v1-queue-export.sql`;
//! - `--store`: the v2 store, follower and writer STOPPED; without it the
//!   export is only counted;
//! - `--dry-run`: map, build and count; nothing is written;
//! - `--allow-lost N` (default 0): how many PENDING/LEASED v1 rows may lack
//!   a position in the store before the import refuses.
//!
//! Prints one JSON document (also to `--json OUT`); exit 0 on success, 1 on
//! any refusal or mismatch.

use av2_server::queue_import::{DEFAULT_FRAME_BYTES, Options, run};
use av2_tools::{Args, emit};

fn main() {
    let a = Args::parse();
    let now = a
        .get("now-ms")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0));
    let o = Options {
        csv: a.path("csv"),
        state_dir: a.get("state-dir").map(Into::into),
        store: a.get("store").map(Into::into),
        dry_run: a.flag("dry-run"),
        now,
        frame_bytes: a.n("frame-bytes", DEFAULT_FRAME_BYTES as u64) as usize,
        allow_lost: a.n("allow-lost", 0),
        note: a.s("note", "v1 live queue at the cut-over"),
    };
    let out = a.get("json").map(std::path::PathBuf::from);
    match run(&o) {
        Ok(v) => emit(&out, &v.to_string()),
        Err(e) => {
            eprintln!("av2-queue-import: {e}");
            std::process::exit(1);
        }
    }
}
