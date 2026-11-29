//! The input path of the v1 follower (plan sections 7.4 and 8.4): what v1
//! appended since the last poll (edges with the positions they reach, ingest
//! jobs, events), applied to the graph as one input so that a poll and the
//! follower's cursor land in the same log frame (exactly once across a
//! crash: on restart the follower resumes from the newest cursor in the log,
//! see [`last_cursor`]).
//!
//! What it does today, until rules-core wires stage (a):
//! - edges and their positions go into the graph (`PositionCreated` and
//!   `EdgesAdded` facts); an edge already present is skipped, so a replayed
//!   poll changes nothing;
//! - ingest jobs are logged as `SearchLanded` facts (payload byte for byte);
//! - events are logged as opaque facts.
//!
//! When the real rules land, [`MirrorRules`] hands each landing to them
//! instead of only logging it: the follower and its input stay the same.

use av2_facts::{EdgeOrigin, EdgesAdded, Fact, Opaque, PositionCreated, RawJson, SearchLanded};
use av2_model::{Core, Edge, Ext, Fingerprint, GraphWrite, Move, PosId};
use av2_rules::{Rules, RulesError};
use std::path::Path;

/// Opaque fact kinds written by the mirror.
pub const CURSOR_KIND: &str = "v1.cursor";
pub const EVENT_KIND: &str = "v1.dbevent";

/// A v1 position as the follower read it, for creating it in v2.
#[derive(Clone, Debug, Default)]
pub struct PosData {
    pub fen: Option<String>,
    pub core: Core,
    /// Counters; the three blob references are filled from `blobs`.
    pub ext: Option<Ext>,
    /// `last_analysis`, `analysis_passes`, `won_line`.
    pub blobs: [Option<Vec<u8>>; 3],
}

/// One end of an edge: its key, and its data when the follower fetched it
/// (it does when the position was not in the graph at poll time).
#[derive(Clone, Debug)]
pub struct PosRef {
    pub fp: Fingerprint,
    pub key: String,
    pub data: Option<Box<PosData>>,
}

#[derive(Clone, Debug)]
pub struct V1Edge {
    pub v1_id: u64,
    pub parent: PosRef,
    pub mv: Move,
    pub child: PosRef,
}

#[derive(Clone, Debug)]
pub struct V1Event {
    pub id: u64,
    /// The event as a JSON object (`id`, `ts`, `kind`, `payload`).
    pub json: String,
}

/// Everything one poll brought, applied atomically.
#[derive(Clone, Debug, Default)]
pub struct MirrorInput {
    /// Positions v1 has without an edge to them yet (API seeds and requests),
    /// created as they are.
    pub positions: Vec<PosRef>,
    pub edges: Vec<V1Edge>,
    pub landings: Vec<SearchLanded>,
    pub events: Vec<V1Event>,
    /// The follower's cursor after this poll (JSON), logged last.
    pub cursor: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MirrorOutput {
    pub positions_created: u32,
    pub edges_added: u32,
    /// Edges already in the graph (a replayed poll, or a v1 duplicate).
    pub edges_present: u32,
    /// Edges whose move already led elsewhere from the same parent (v1 has a few).
    pub duplicate_moves: u32,
}

#[derive(Debug, Default)]
pub struct MirrorRules;

fn ensure(g: &mut dyn GraphWrite, p: &PosRef, out: &mut MirrorOutput, facts: &mut Vec<Fact>) -> Result<PosId, RulesError> {
    if let Some(id) = g.lookup(&p.fp) {
        return Ok(id);
    }
    let Some(d) = &p.data else {
        return Err(RulesError::Rejected(format!("position {} is neither in the graph nor in the poll", p.key)));
    };
    let id = g.create(p.fp, d.fen.as_deref(), d.core)?;
    if let Some(mut e) = d.ext {
        let refs = [&mut e.analysis, &mut e.passes, &mut e.won_line];
        for (b, r) in d.blobs.iter().zip(refs) {
            if let Some(bytes) = b {
                *r = g.put_blob(bytes)?;
            }
        }
        g.put_ext(id, e)?;
    }
    out.positions_created += 1;
    facts.push(Fact::PositionCreated(PositionCreated { id: id.0, key: p.key.clone(), fen: d.fen.clone() }));
    Ok(id)
}

impl Rules for MirrorRules {
    type Input = MirrorInput;
    type Output = MirrorOutput;

    fn apply(&mut self, g: &mut dyn GraphWrite, inputs: &[MirrorInput], facts: &mut Vec<Fact>) -> Result<Vec<MirrorOutput>, RulesError> {
        let mut outs = Vec::with_capacity(inputs.len());
        let mut es: Vec<Edge> = Vec::new();
        for inp in inputs {
            let mut o = MirrorOutput::default();
            for p in &inp.positions {
                ensure(g, p, &mut o, facts)?;
            }
            for e in &inp.edges {
                let p = ensure(g, &e.parent, &mut o, facts)?;
                let c = ensure(g, &e.child, &mut o, facts)?;
                es.clear();
                g.children(p, &mut es);
                if es.iter().any(|x| x.mv == e.mv && x.child == c) {
                    o.edges_present += 1;
                    continue;
                }
                if es.iter().any(|x| x.mv == e.mv) {
                    o.duplicate_moves += 1;
                }
                if es.len() >= u16::MAX as usize {
                    return Err(RulesError::Rejected(format!("position {} has too many edges", e.parent.key)));
                }
                es.push(Edge { child: c, mv: e.mv });
                g.set_children(p, &es)?;
                o.edges_added += 1;
                facts.push(Fact::EdgesAdded(EdgesAdded {
                    parent: p.0,
                    edges: vec![(e.mv.to_uci(), c.0)],
                    origin: Some(EdgeOrigin::Import),
                }));
            }
            // TODO(rules): hand each landing to stage (a) once it is wired.
            facts.extend(inp.landings.iter().cloned().map(Fact::SearchLanded));
            for ev in &inp.events {
                facts.push(Fact::Opaque(Opaque { kind: EVENT_KIND.into(), data: RawJson(ev.json.clone()) }));
            }
            // Hybrid mode logs its cursor after the landings, in a later input.
            if !inp.cursor.is_empty() {
                facts.push(Fact::Opaque(Opaque { kind: CURSOR_KIND.into(), data: RawJson(inp.cursor.clone()) }));
            }
            outs.push(o);
        }
        Ok(outs)
    }
}

/// The newest follower cursor in the store's log (then its archive), read
/// newest segment first; `None` if the follower never committed.  Call it
/// before opening the store.
pub fn last_cursor(store_dir: &Path) -> Result<Option<String>, String> {
    for sub in ["log", "archive"] {
        let dir = store_dir.join(sub);
        if !dir.exists() {
            continue;
        }
        let segs = av2_store::log::scan(&dir).map_err(|e| e.to_string())?;
        for s in segs.iter().rev() {
            let r = av2_store::log::read_segment(&s.path).map_err(|e| format!("{}: {e}", s.path.display()))?;
            for &(at, len) in r.frames.iter().rev() {
                let Some(fr) = av2_store::log::parse_body(&r.data[at..at + len]) else { continue };
                let Ok(fs) = av2_facts::decode_all(fr.facts) else { continue };
                if let Some(c) = fs.iter().rev().find_map(|f| match f {
                    Fact::Opaque(o) if o.kind == CURSOR_KIND => Some(o.data.0.clone()),
                    _ => None,
                }) {
                    return Ok(Some(c));
                }
            }
        }
    }
    Ok(None)
}

/// The newest follower cursor (as `last_cursor`) and the tasks landed after
/// it (`SEARCH_LANDED` facts later in the log): what mode (b) must not land
/// again after a restart.
pub fn last_cursor_and_landed(store_dir: &Path) -> Result<(Option<String>, std::collections::HashSet<u64>), String> {
    let mut landed = std::collections::HashSet::new();
    for sub in ["log", "archive"] {
        let dir = store_dir.join(sub);
        if !dir.exists() {
            continue;
        }
        let segs = av2_store::log::scan(&dir).map_err(|e| e.to_string())?;
        for s in segs.iter().rev() {
            let r = av2_store::log::read_segment(&s.path).map_err(|e| format!("{}: {e}", s.path.display()))?;
            for &(at, len) in r.frames.iter().rev() {
                let Some(fr) = av2_store::log::parse_body(&r.data[at..at + len]) else { continue };
                let Ok(fs) = av2_facts::decode_all(fr.facts) else { continue };
                for f in fs.iter().rev() {
                    if let Fact::Opaque(o) = f {
                        if o.kind == CURSOR_KIND {
                            return Ok((Some(o.data.0.clone()), landed));
                        }
                        if o.kind == "SEARCH_LANDED"
                            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&o.data.0)
                            && let Some(t) = v.get("task").and_then(serde_json::Value::as_u64)
                        {
                            landed.insert(t);
                        }
                    }
                }
            }
        }
    }
    Ok((None, landed))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Service, ServiceConfig};
    use av2_model::GraphRead;
    use av2_store::{Config, Store};

    fn fp(i: u8) -> Fingerprint {
        Fingerprint([i; 12])
    }
    fn pos(i: u8, data: bool) -> PosRef {
        PosRef {
            fp: fp(i),
            key: format!("{i:02x}"),
            data: data.then(|| {
                Box::new(PosData {
                    fen: Some("8/8/8/8/8/8/8/K6k w - - 0 1".into()),
                    core: Core { eval_cp: i as i16, ..Core::default() },
                    ext: Some(Ext { visits: 3, ..Ext::default() }),
                    blobs: [Some(b"{\"a\":1}".to_vec()), None, None],
                })
            }),
        }
    }

    #[test]
    fn applies_a_poll_once_and_resumes_from_the_log() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config { durable: false, ..Config::default() };
        let store = Store::create(d.path(), cfg.clone()).unwrap();
        let svc: std::sync::Arc<Service<MirrorInput, MirrorOutput>> = Service::start(store, MirrorRules, ServiceConfig::default()).unwrap();
        let mv = Move::parse("e2e4").unwrap();
        let poll = MirrorInput {
            positions: vec![],
            edges: vec![
                V1Edge { v1_id: 1, parent: pos(1, true), mv, child: pos(2, true) },
                V1Edge { v1_id: 2, parent: pos(2, false), mv: Move::parse("e7e5").unwrap(), child: pos(3, true) },
            ],
            landings: vec![SearchLanded {
                task: 9,
                position: "02".into(),
                payload: RawJson("{\"lines\":[]}".into()),
                ..Default::default()
            }],
            events: vec![V1Event { id: 5, json: "{\"id\":5}".into() }],
            cursor: "{\"edge\":2}".into(),
        };
        let o = svc.submit_wait(poll.clone()).unwrap().output;
        assert_eq!((o.positions_created, o.edges_added, o.edges_present), (3, 2, 0));
        // The same poll again (a crash before the follower saw the ack): nothing changes.
        let o = svc.submit_wait(MirrorInput { cursor: "{\"edge\":3}".into(), ..poll }).unwrap().output;
        assert_eq!((o.positions_created, o.edges_added, o.edges_present), (0, 0, 2));
        // A position that is neither in the graph nor fetched is refused.
        let bad = MirrorInput {
            edges: vec![V1Edge { v1_id: 4, parent: pos(7, false), mv, child: pos(8, false) }],
            cursor: "{\"edge\":4}".into(),
            ..Default::default()
        };
        assert!(svc.submit_wait(bad).is_err());
        let r = svc.reader();
        r.read(|v| {
            let a = v.lookup(&fp(1)).unwrap();
            let mut es = Vec::new();
            v.children(a, &mut es);
            assert_eq!(es.len(), 1);
            let c = v.lookup(&fp(2)).unwrap();
            assert_eq!(es[0].child, c);
            assert_eq!(v.core(c).eval_cp, 2);
            assert_eq!(v.blob(v.ext(c).unwrap().analysis).unwrap(), b"{\"a\":1}");
        });
        let store = svc.shutdown().unwrap();
        drop(store);
        assert_eq!(last_cursor(d.path()).unwrap().as_deref(), Some("{\"edge\":3}"));
    }
}
