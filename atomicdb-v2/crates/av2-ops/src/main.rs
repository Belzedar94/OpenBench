//! av2-ops: the operator's tools for AtomicDB v2 (docs/ops.md).
//!
//! ```text
//! av2-ops restore-verify  --db DIR [--expect-seq N] [--structure] [--digest]
//!     Open a restored copy (recovery), scrub, check; exit 1 on a problem.
//! av2-ops explain         --db DIR (--key HEX | --id N) [--history]
//!     The explain endpoint on a stopped store or a backup copy.
//! ```
//!
//! Every command prints one JSON object on stdout (`--json FILE` appends it
//! there too).

use av2_ops::verify;
use av2_tools::{Args, die, emit};

fn main() {
    let a = Args::parse();
    let out = a.get("json").map(std::path::PathBuf::from);
    let cmd = a.positional.first().map(String::as_str).unwrap_or("");
    match cmd {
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
            let store = av2_ops::open_quiet(&db).unwrap_or_else(|e| die(&e));
            let snap = store.reader().read(|v| av2_server::explain::position_part(v, &req));
            let r = snap.and_then(|s| av2_server::explain::facts_part(s, &db, &req));
            drop(store);
            match r {
                Ok(v) => emit(&out, &v.to_string()),
                Err((_, e)) => die(&e),
            }
        }
        _ => die("usage: av2-ops <restore-verify|explain> ... (docs/ops.md)"),
    }
}
