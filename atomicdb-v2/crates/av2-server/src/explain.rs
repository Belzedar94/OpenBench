//! `explain` (plan section 3.6): for a position, its current values and the
//! batch that produced them, with the facts of that batch; on request, every
//! fact of the history that names the position.
//!
//! The record's `version` is the sequence number of the last batch that
//! wrote its core (`av2_model::record::Core::version`), so the batch is found
//! by reading one segment: segment files are named by their first sequence
//! number, in `log/` (not yet checkpointed) or `archive/` (facts only, zstd).
//! A write that touched only the ext record (no core write) does not move
//! `version`; `history` shows those batches too.
//!
//! Used by the service's admin listener (`GET /explain?key=...`) and by
//! `av2-ops explain` on a stopped store or a backup copy.

use av2_facts::Fact;
use av2_model::{Edge, Fingerprint, GraphRead, Key, PosId};
use av2_store::log::{self, Seg};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// What to explain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// 64 hex characters (sha256 of the canonical FEN, v1's `Position.key`)
    /// or 24 (a fingerprint, as slices exported with key prefixes use).
    Key(String),
    Id(u64),
}

#[derive(Clone, Debug)]
pub struct Request {
    pub target: Target,
    /// Also walk the whole log and archive for facts that name the position.
    pub history: bool,
    /// Stop the history walk after this many matching facts.
    pub history_limit: usize,
    /// Edges listed (the block can hold a few hundred).
    pub edges_limit: usize,
}

impl Request {
    /// From a query string: `key=HEX` or `id=N`, `history=1`, `limit=N`, `edges=N`.
    pub fn from_query(q: &str) -> Result<Request, String> {
        let mut target = None;
        let mut history = false;
        let mut history_limit = 200;
        let mut edges_limit = 64;
        for (k, v) in q.split('&').filter_map(|kv| kv.split_once('=')) {
            match k {
                "key" => target = Some(Target::Key(v.trim().to_ascii_lowercase())),
                "id" => target = Some(Target::Id(v.parse().map_err(|_| format!("id {v:?}: not a number"))?)),
                "history" => history = v == "1" || v == "true",
                "limit" => history_limit = v.parse().map_err(|_| format!("limit {v:?}: not a number"))?,
                "edges" => edges_limit = v.parse().map_err(|_| format!("edges {v:?}: not a number"))?,
                _ => {}
            }
        }
        let target = target.ok_or("key=HEX or id=N is required")?;
        Ok(Request { target, history, history_limit, edges_limit })
    }
}

/// The segment directories of a store, oldest facts first.
pub fn fact_dirs(store: &Path) -> Vec<PathBuf> {
    [store.join("archive"), store.join("log")].into_iter().filter(|d| d.is_dir()).collect()
}

fn resolve(g: &dyn GraphRead, t: &Target) -> Result<(PosId, Option<String>), String> {
    match t {
        Target::Id(id) => {
            if *id >= g.len() {
                return Err(format!("no position {id} (the graph has {})", g.len()));
            }
            let key = g.fen(PosId(*id)).map(|f| Key::of_canonical_fen(&f).to_hex());
            Ok((PosId(*id), key))
        }
        Target::Key(k) => {
            let (fp, full) = match k.len() {
                64 => {
                    let key = Key::from_hex(k).map_err(|e| format!("key: {e}"))?;
                    (key.fingerprint(), Some(k.clone()))
                }
                24 => (Fingerprint::from_hex(k).map_err(|e| format!("key: {e}"))?, None),
                n => return Err(format!("key: {n} hex characters, want 64 (or a 24-character fingerprint)")),
            };
            let id = g.lookup(&fp).ok_or_else(|| format!("unknown position {k}"))?;
            Ok((id, full))
        }
    }
}

/// The values of one position, as JSON (v1 column names where there is one).
fn values(g: &dyn GraphRead, id: PosId, key: &Option<String>, edges_limit: usize) -> Value {
    let c = g.core(id);
    let mut edges: Vec<Edge> = Vec::new();
    g.children(id, &mut edges);
    let mut parents: Vec<PosId> = Vec::new();
    g.parents(id, &mut parents);
    let ext = g.ext(id).map(|e| {
        json!({
            "nodes_invested": e.nodes_invested,
            "backed_nodes": e.backed_nodes,
            "time_invested": e.time_invested,
            "depth_invested": e.depth_invested,
            "visits": e.visits,
            "campaign_id": if e.campaign == 0 { Value::Null } else { json!(e.campaign) },
            "ladder_bought": e.ladder_bought,
            "ladder_searched": e.ladder_searched,
            "searched_exact": e.searched_exact,
            "has_analysis": !e.analysis.is_none(),
            "has_passes": !e.passes.is_none(),
            "has_won_line": !e.won_line.is_none(),
        })
    });
    let mv = |m: av2_model::Move| if m.is_none() { Value::Null } else { json!(m.to_uci()) };
    json!({
        "id": id.0,
        "key": key,
        "fen": g.fen(id),
        "core": {
            "status": c.status().v1(),
            "closure": c.closure().v1(),
            "proof": c.proof().v1(),
            "eval_cp": c.eval(),
            "backed_eval": c.backed(),
            "backed_move": mv(c.backed_move),
            "best_move": mv(c.best_move),
            "backed_plies": c.backed_plies,
            "mate_in": c.mate(),
            "clock_slack": c.slack(),
            "expanded": c.expanded(),
            "reachable": c.flag(av2_model::record::F_REACHABLE),
            "black_to_move": c.black_to_move(),
            "flags": c.flags,
            "version": c.version,
        },
        "ext": ext,
        "children": edges.len(),
        "edges": edges.iter().take(edges_limit).map(|e| json!([e.mv.to_uci(), e.child.0])).collect::<Vec<_>>(),
        "parents": parents.iter().take(edges_limit).map(|p| p.0).collect::<Vec<_>>(),
        "parents_total": parents.len(),
    })
}

/// True when the fact names the position (by key, fingerprint or id).
pub fn mentions(f: &Fact, id: u64, key: Option<&str>, fp: &str) -> bool {
    let k = |s: &str| key.is_some_and(|k| s.eq_ignore_ascii_case(k)) || s.eq_ignore_ascii_case(fp) || s == format!("id:{id}");
    match f {
        Fact::PositionCreated(p) => p.id == id || k(&p.key),
        Fact::EdgesAdded(e) => e.parent == id || e.edges.iter().any(|(_, c)| *c == id),
        Fact::SearchLanded(s) => k(&s.position),
        Fact::ProofAccepted(p) => k(&p.position),
        Fact::ProofRevoked(p) => k(&p.position),
        Fact::RequestQueued(r) => k(&r.position),
        // Queue records and opaque facts name positions by id or key inside
        // free JSON: a textual match.
        Fact::Queue(raw) => {
            key.is_some_and(|k| raw.0.contains(k))
                || raw.0.contains(&format!("\"pos\":{id},"))
                || raw.0.contains(&format!("\"pos\":{id}}}"))
        }
        Fact::Opaque(o) => key.is_some_and(|k| o.data.0.contains(k)),
        _ => false,
    }
}

/// The segment of `dirs` that holds frame `seq`, if any: the last segment
/// whose first sequence number is not above it, in the archive first.
fn segment_for(dirs: &[PathBuf], seq: u64) -> Vec<Seg> {
    let mut out = Vec::new();
    for d in dirs {
        if let Ok(segs) = log::scan(d)
            && let Some(s) = segs.iter().rev().find(|s| s.first <= seq)
        {
            out.push(s.clone());
        }
    }
    out
}

fn frame_facts(seg: &Seg, seq: u64) -> Option<(Vec<Fact>, usize)> {
    let r = log::read_segment(&seg.path).ok()?;
    for &(at, len) in &r.frames {
        let fr = log::parse_body(&r.data[at..at + len])?;
        if fr.seq == seq {
            return Some((av2_facts::decode_all(fr.facts).unwrap_or_default(), fr.redo.len()));
        }
    }
    None
}

/// What one consistent read of the graph gives `explain`.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub id: PosId,
    pub key: Option<String>,
    pub fp: String,
    pub version: u64,
    pub values: Value,
}

/// The cheap part, inside one read of the committed graph (no file I/O, so
/// a reader can repeat it when a batch lands meanwhile).
pub fn position_part(g: &dyn GraphRead, req: &Request) -> Result<Snapshot, (u16, String)> {
    let (id, key) =
        resolve(g, &req.target).map_err(|e| (if e.starts_with("unknown") || e.starts_with("no position") { 404 } else { 400 }, e))?;
    let fp = match (&key, &req.target) {
        (Some(k), _) => Key::from_hex(k).map(|k| k.fingerprint().to_hex()).unwrap_or_default(),
        (None, Target::Key(k)) => k.clone(),
        _ => String::new(),
    };
    let values = values(g, id, &key, req.edges_limit);
    Ok(Snapshot { id, key, fp, version: g.core(id).version, values })
}

/// The facts: the frame of the batch that last wrote the core, and with
/// `history` every fact that names the position.
pub fn facts_part(s: Snapshot, store_dir: &Path, req: &Request) -> Result<Value, (u16, String)> {
    let Snapshot { id, key, fp, version, values } = s;
    let dirs = fact_dirs(store_dir);
    let mut batch = Value::Null;
    if version > 0 {
        for seg in segment_for(&dirs, version) {
            if let Some((facts, redo_bytes)) = frame_facts(&seg, version) {
                let list: Vec<Value> = facts
                    .iter()
                    .map(|f| {
                        let line: Value = serde_json::from_str(&f.to_json_line()).unwrap_or(Value::Null);
                        json!({"mentions": mentions(f, id.0, key.as_deref(), &fp), "fact": line})
                    })
                    .collect();
                batch = json!({
                    "seq": version,
                    "segment": seg.path.display().to_string(),
                    "facts_total": list.len(),
                    "facts_naming_it": list.iter().filter(|x| x["mentions"] == json!(true)).count(),
                    "redo_bytes": redo_bytes,
                    "facts": list,
                });
                break;
            }
        }
        if batch.is_null() {
            // Released without an archive (`Archive::Delete`), or a load from an
            // export (version = the genesis batch).
            batch = json!({"seq": version, "missing": "the frame is in neither log/ nor archive/"});
        }
    }
    let mut out = json!({"position": values, "batch": batch});
    if req.history {
        let mut hist = Vec::new();
        let mut frames = 0u64;
        let mut last = 0u64;
        let mut truncated = false;
        for d in &dirs {
            let r = log::for_each_frame(d, |_, fr| {
                if fr.seq <= last || truncated {
                    return Ok(());
                }
                last = fr.seq;
                frames += 1;
                for f in av2_facts::decode_all(fr.facts).unwrap_or_default() {
                    if mentions(&f, id.0, key.as_deref(), &fp) {
                        if hist.len() >= req.history_limit {
                            truncated = true;
                            break;
                        }
                        let line: Value = serde_json::from_str(&f.to_json_line()).unwrap_or(Value::Null);
                        hist.push(json!({"seq": fr.seq, "fact": line}));
                    }
                }
                Ok(())
            });
            if let Err(e) = r {
                return Err((500, format!("reading {}: {e}", d.display())));
            }
        }
        out["history"] = json!({"frames_read": frames, "facts": hist, "truncated": truncated});
    }
    Ok(out)
}

/// Both parts on a graph that does not move (a stopped store, a backup).
pub fn explain(g: &dyn GraphRead, store_dir: &Path, req: &Request) -> Result<Value, (u16, String)> {
    facts_part(position_part(g, req)?, store_dir, req)
}
