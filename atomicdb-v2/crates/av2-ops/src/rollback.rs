//! The rollback export (plan section 8, step 6): every worker payload v2
//! accepted after the cut-over, in the order v2 committed them, as JSON
//! lines for v1's `manage.py atomicdb_v2_replay`, which turns each into an
//! `IngestJob` exactly as `views.api_submit` would have.
//!
//! The source is the facts: `SearchLanded` carries the submit body byte for
//! byte (`payload`), the task id, the account and the machine.  The task's
//! `RequestQueued` fact, when the task was created by v2 (an id v1 never
//! handed out), travels with it so that v1 can create a task of the same
//! kind.  The position's FEN comes from the graph (a stopped store), so v1
//! can create a position that only v2 had.
//!
//! Every other fact after the cut-over is counted and, with `others`,
//! written out as it is: v1 does not replay them (see docs/ops.md,
//! "What the rollback does not carry back").
//!
//! Output, one JSON object per line:
//!
//! ```text
//! {"av2_rollback_export":1,"after_seq":N,"until_seq":M,"store":...}      header
//! {"v2_seq":S,"v2_index":I,"task":T,"position":KEY,"fen":...,"account":...,
//!  "machine":...,"engine_sha":...,"net_sha":...,"budget_nodes":...,"multipv":...,
//!  "nodes":...,"time_s":...,"received_unix_ms":...,"payload":{...},"request":{...}|null}
//! ```

use av2_facts::Fact;
use av2_model::{GraphRead, Key};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Options {
    /// The store (stopped).  Its `archive/` and `log/` are read; it is also
    /// opened (recovery) to look FENs up, unless `no_graph`.
    pub store: PathBuf,
    /// Export frames with a sequence number above this (the cut-over's seq).
    pub after_seq: u64,
    pub until_seq: u64,
    pub out: PathBuf,
    /// Other facts after `after_seq`, as they are.
    pub others: Option<PathBuf>,
    pub no_graph: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    pub frames_read: u64,
    pub frames_after: u64,
    pub first_seq: Option<u64>,
    pub last_seq: Option<u64>,
    pub searches: u64,
    pub searches_without_fen: u64,
    pub searches_with_request: u64,
    pub other_facts: BTreeMap<String, u64>,
}

impl Summary {
    pub fn json(&self) -> Value {
        json!({
            "stage": "rollback_export",
            "frames_read": self.frames_read,
            "frames_after_cutover": self.frames_after,
            "first_seq": self.first_seq,
            "last_seq": self.last_seq,
            "searches": self.searches,
            "searches_without_fen": self.searches_without_fen,
            "searches_with_request": self.searches_with_request,
            "not_replayed": self.other_facts,
        })
    }
}

fn fact_value(f: &Fact) -> Value {
    serde_json::from_str(&f.to_json_line()).unwrap_or(Value::Null)
}

/// Run the export.  `fen_of(key)` answers the FEN of a position by its key.
pub fn export_with(opts: &Options, fen_of: &dyn Fn(&str) -> Option<String>) -> Result<Summary, String> {
    let dirs = crate::fact_dirs(&opts.store);
    if dirs.is_empty() {
        return Err(format!("{}: no log/ and no archive/", opts.store.display()));
    }
    // Pass 1: the tasks queued by v2 (any time: a v2 task may have been queued
    // before the cut-over, while v2 followed v1) and the searches to export.
    let mut requests: HashMap<u64, Value> = HashMap::new();
    let mut s = Summary::default();
    let frames = crate::frames(&dirs, |fr| {
        let after = fr.seq > opts.after_seq && fr.seq <= opts.until_seq;
        for f in av2_facts::decode_all(fr.facts).map_err(|e| format!("frame {}: {e}", fr.seq))? {
            match &f {
                Fact::RequestQueued(r) => {
                    requests.insert(r.task, fact_value(&f)["fact"].clone());
                }
                Fact::SearchLanded(_) if after => s.searches += 1,
                _ => {}
            }
        }
        Ok(())
    })?;
    s.frames_read = frames;
    s.searches = 0;
    let out = std::fs::File::create(&opts.out).map_err(|e| format!("{}: {e}", opts.out.display()))?;
    let mut out = std::io::BufWriter::new(out);
    let mut others = match &opts.others {
        Some(p) => Some(std::io::BufWriter::new(std::fs::File::create(p).map_err(|e| format!("{}: {e}", p.display()))?)),
        None => None,
    };
    let header = json!({
        "av2_rollback_export": 1,
        "after_seq": opts.after_seq,
        "until_seq": if opts.until_seq == u64::MAX { Value::Null } else { json!(opts.until_seq) },
        "store": opts.store.display().to_string(),
        "exported_unix": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
    });
    writeln!(out, "{header}").map_err(|e| e.to_string())?;
    // Pass 2: write, in commit order.
    crate::frames(&dirs, |fr| {
        if fr.seq <= opts.after_seq || fr.seq > opts.until_seq {
            return Ok(());
        }
        s.frames_after += 1;
        s.first_seq.get_or_insert(fr.seq);
        s.last_seq = Some(fr.seq);
        for (i, f) in av2_facts::decode_all(fr.facts).map_err(|e| format!("frame {}: {e}", fr.seq))?.into_iter().enumerate() {
            match &f {
                Fact::SearchLanded(l) => {
                    s.searches += 1;
                    let fen = if l.position.len() == 64 { fen_of(&l.position) } else { None };
                    if fen.is_none() {
                        s.searches_without_fen += 1;
                    }
                    let request = requests.get(&l.task).cloned();
                    if request.is_some() {
                        s.searches_with_request += 1;
                    }
                    let payload: Value =
                        if l.payload.0.is_empty() { Value::Null } else { serde_json::from_str(&l.payload.0).unwrap_or(Value::Null) };
                    let line = json!({
                        "v2_seq": fr.seq,
                        "v2_index": i,
                        "task": l.task,
                        "position": l.position,
                        "fen": fen,
                        "account": l.account,
                        "machine": l.machine,
                        "engine_sha": l.engine_sha,
                        "net_sha": l.net_sha,
                        "budget_nodes": l.budget_nodes,
                        "multipv": l.multipv,
                        "nodes": l.nodes,
                        "time_s": l.time_s,
                        "received_unix_ms": l.received_unix_ms,
                        "payload": payload,
                        "request": request,
                    });
                    writeln!(out, "{line}").map_err(|e| e.to_string())?;
                }
                other => {
                    *s.other_facts.entry(other.name().to_string()).or_default() += 1;
                    if let Some(o) = others.as_mut() {
                        writeln!(o, "{}", json!({"seq": fr.seq, "fact": fact_value(other)})).map_err(|e| e.to_string())?;
                    }
                }
            }
        }
        Ok(())
    })?;
    out.flush().map_err(|e| e.to_string())?;
    if let Some(o) = others.as_mut() {
        o.flush().map_err(|e| e.to_string())?;
    }
    Ok(s)
}

/// `export_with`, looking FENs up in the store itself (opened: recovery runs).
pub fn export(opts: &Options) -> Result<Summary, String> {
    if opts.no_graph {
        return export_with(opts, &|_| None);
    }
    let store = open_quiet(&opts.store)?;
    let reader = store.reader();
    let fen_of = |key: &str| -> Option<String> {
        let fp = Key::from_hex(key).ok()?.fingerprint();
        reader.read(|v| v.lookup(&fp).and_then(|id| v.fen(id)))
    };
    let r = export_with(opts, &fen_of);
    drop(store);
    r
}

/// Open a store for reading by tools: no background checkpoint thread.
pub fn open_quiet(dir: &Path) -> Result<av2_store::Store, String> {
    av2_store::Store::open(dir, av2_store::Config { background_checkpoint: false, ..av2_store::Config::default() })
        .map_err(|e| format!("{}: {e}", dir.display()))
}
