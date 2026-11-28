//! av2-ops: the operator's tools for AtomicDB v2 (docs/ops.md).
//!
//! ```text
//! av2-ops rollback-export --store DIR --after-seq N [--until-seq M] --out FILE
//!                         [--others FILE] [--no-graph]
//!     The worker payloads v2 accepted after seq N, for v1's
//!     `manage.py atomicdb_v2_replay`.  Run on a STOPPED store.
//! av2-ops restore-verify  --db DIR [--expect-seq N] [--structure] [--digest]
//!     Open a restored copy (recovery), scrub, check; exit 1 on a problem.
//! av2-ops explain         --db DIR (--key HEX | --id N) [--history]
//!     The explain endpoint on a stopped store or a backup copy.
//! av2-ops follow-cursor   --store DIR
//!     The v1 follower's newest cursor (edge/job/event ids), read from the log.
//! av2-ops inject          --db DIR --input FILE --rehearsal
//!     Rehearsals only: commit hand-written facts and positions.
//! av2-ops create          --db DIR --rehearsal
//!     Rehearsals only: an empty store.
//! ```
//!
//! Every command prints one JSON object on stdout (`--json FILE` appends it
//! there too).

use av2_ops::{inject, rollback, verify};
use av2_tools::{Args, die, emit};

fn main() {
    let a = Args::parse();
    let out = a.get("json").map(std::path::PathBuf::from);
    let cmd = a.positional.first().map(String::as_str).unwrap_or("");
    match cmd {
        "rollback-export" => {
            let opts = rollback::Options {
                store: a.path("store"),
                after_seq: a
                    .get("after-seq")
                    .map(|_| a.n("after-seq", 0))
                    .unwrap_or_else(|| die("--after-seq N (the cut-over's seq) is required")),
                until_seq: a.n("until-seq", u64::MAX),
                out: a.path("out"),
                others: a.get("others").map(std::path::PathBuf::from),
                no_graph: a.flag("no-graph"),
            };
            match rollback::export(&opts) {
                Ok(s) => emit(&out, &s.json().to_string()),
                Err(e) => die(&e),
            }
        }
        "restore-verify" => {
            let o = verify::Options {
                expect_seq: a.get("expect-seq").map(|_| a.n("expect-seq", 0)),
                digest: a.flag("digest"),
                structure: a.flag("structure"),
            };
            match verify::verify(&a.path("db"), &o) {
                Ok(r) => {
                    emit(&out, &r.to_string());
                    if r["ok"] != serde_json::json!(true) {
                        std::process::exit(1);
                    }
                }
                Err(e) => die(&e),
            }
        }
        "explain" => {
            let target = match (a.get("key"), a.get("id")) {
                (Some(k), _) => av2_server::explain::Target::Key(k.to_ascii_lowercase()),
                (None, Some(_)) => av2_server::explain::Target::Id(a.n("id", 0)),
                _ => die("--key HEX or --id N"),
            };
            let req = av2_server::explain::Request {
                target,
                history: a.flag("history"),
                history_limit: a.n("limit", 200) as usize,
                edges_limit: a.n("edges", 64) as usize,
            };
            let db = a.path("db");
            let store = rollback::open_quiet(&db).unwrap_or_else(|e| die(&e));
            let snap = store.reader().read(|v| av2_server::explain::position_part(v, &req));
            let r = snap.and_then(|s| av2_server::explain::facts_part(s, &db, &req));
            drop(store);
            match r {
                Ok(v) => emit(&out, &v.to_string()),
                Err((_, e)) => die(&e),
            }
        }
        "follow-cursor" => {
            // The v1 follower's newest cursor, from the log (av2-server mirror):
            // readable while the follower runs.
            match av2_server::mirror::last_cursor(&a.path("store")) {
                Ok(c) => {
                    let v: serde_json::Value = c.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(serde_json::Value::Null);
                    emit(&out, &serde_json::json!({"stage": "follow_cursor", "cursor": v}).to_string())
                }
                Err(e) => die(&e),
            }
        }
        "inject" => {
            if !a.flag("rehearsal") {
                die("inject writes facts nobody submitted: rehearsal stores only (--rehearsal)");
            }
            match inject::inject(&a.path("db"), &a.path("input")) {
                Ok(r) => emit(
                    &out,
                    &format!(
                        "{{\"stage\":\"inject\",\"batches\":{},\"positions_created\":{},\"facts\":{},\"first_seq\":{},\"last_seq\":{}}}",
                        r.batches, r.positions_created, r.facts, r.first_seq, r.last_seq
                    ),
                ),
                Err(e) => die(&e),
            }
        }
        "create" => {
            if !a.flag("rehearsal") {
                die("create makes an empty store for rehearsals (--rehearsal); production stores come from av2-load");
            }
            let db = a.path("db");
            let cfg = av2_store::Config {
                shard_bits: 6,
                initial_positions: 1 << 14,
                background_checkpoint: false,
                ..av2_store::Config::default()
            };
            let s = av2_store::Store::create(&db, cfg).unwrap_or_else(|e| die(&e.to_string()));
            s.close().unwrap_or_else(|e| die(&e.to_string()));
            emit(&out, &format!("{{\"stage\":\"create\",\"db\":{}}}", serde_json::json!(db.display().to_string())));
        }
        _ => die("usage: av2-ops <rollback-export|restore-verify|explain|follow-cursor|inject|create> ... (docs/ops.md)"),
    }
}
