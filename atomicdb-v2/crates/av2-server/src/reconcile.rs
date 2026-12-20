//! The v1 reconcile of the follow window (30-Nov-2026, one-off).
//!
//! The follower (`mirror.rs`) created the positions v2 did not hold yet with
//! v1's row as it stood, but never re-read a position v2 already held.  So
//! whatever v1 wrote to such a position during the follow window without a
//! search landing on it in v2 (a child closed by its parent's mate line, a
//! node expanded by a request, a shorter mate distance, a search that landed
//! between the dump's snapshot and the follower's first job) never reached
//! v2.  v1 was the source of truth until the cut-over, so the repair is the
//! one the load applied to everything else: v1's frozen row.
//!
//! Rules (owner/coordinator decision, 30-Nov):
//! - only a position v2 has not written since the cut-over (`core.version <=
//!   mark`, the cut-over's seq) and whose row differs from v1's;
//! - never a downgrade: a position v2 holds closed while v1 has it open, or
//!   closed the other way, is left alone and counted;
//! - `expanded` only when v2 has an edge for every legal move (v1's flag over
//!   a position whose edges v2 lacks would claim a coverage v2 cannot read);
//! - the reachable flag only gains;
//! - then the climb (status cascade, distances, backed ascent) from every
//!   position written, and the queue absorbs what that closes.
//!
//! The rows come as `COPY ... TO STDOUT` text in [`COLS`] order, from a file
//! under `<home>/reconcile/` named in `POST /admin/reconcile` on the service
//! listener (loopback peers only); `dry=1` classifies on the committed graph
//! without writing.

use crate::mirror::PosData;
use crate::pipeline::{PipelineInput, PipelineOutput};
use av2_model::record::{F_EXPANDED, F_REACHABLE};
use av2_model::{Core, Edge, Ext, Fingerprint, GraphRead, PosId, Status};
use av2_tools::export::{self, Cols};
use csv::StringRecord;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The v1 columns of a reconcile file, in order (the follower's set).
pub const COLS: &[&str] = &[
    "key",
    "fen",
    "eval_cp",
    "status",
    "closure",
    "best_move",
    "expanded",
    "depth_invested",
    "nodes_invested",
    "visits",
    "campaign_id",
    "won_line",
    "last_analysis",
    "time_invested",
    "mate_in",
    "proof",
    "backed_eval",
    "backed_move",
    "backed_nodes",
    "backed_plies",
    "clock_slack",
    "reachable",
    "analysis_passes",
];

/// Fact kind of a reconcile batch (opaque: what was written and why).
pub const FACT_KIND: &str = "v1.reconcile";

/// One v1 row, with the number of legal moves of its FEN (computed before
/// the writer).
#[derive(Clone, Debug)]
pub struct Row {
    pub fp: Fingerprint,
    pub key: String,
    pub data: PosData,
    pub legal: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct ReconcileInput {
    pub now: crate::pipeline::Ms,
    /// The cut-over's seq: a position written after it is v2's own.
    pub mark: u64,
    pub rows: Vec<Row>,
    /// The second pass ([`decide_closure`]): closures only, whatever wrote
    /// the position since `mark`.
    pub closure_only: bool,
}

/// What a batch did (or would do).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcileOutput {
    pub rows: u64,
    /// `missing`, `touched`, `equal`, `v2_ahead`, `conflict`, `written`.
    pub outcome: BTreeMap<String, u64>,
    /// Per written row, each field class that differed.
    pub gaps: BTreeMap<String, u64>,
    /// Positions the climb closed after the writes.
    pub climb_closed: u64,
    /// Up to 50 written keys, for the log.
    pub sample: Vec<String>,
}

impl ReconcileOutput {
    pub fn absorb(&mut self, o: &ReconcileOutput) {
        self.rows += o.rows;
        for (k, v) in &o.outcome {
            *self.outcome.entry(k.clone()).or_default() += v;
        }
        for (k, v) in &o.gaps {
            *self.gaps.entry(k.clone()).or_default() += v;
        }
        self.climb_closed += o.climb_closed;
        for s in &o.sample {
            if self.sample.len() < 50 {
                self.sample.push(s.clone());
            }
        }
    }
    pub fn json(&self) -> Value {
        json!({"rows": self.rows, "outcome": self.outcome, "gaps": self.gaps, "climb_closed": self.climb_closed, "sample": self.sample})
    }
}

/// The decision for one row.
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Missing,
    Touched,
    Equal,
    V2Ahead,
    Conflict,
    /// Write `core` and `ext` (blobs filled by the writer); the gap classes.
    Write {
        id: PosId,
        core: Core,
        ext: Ext,
        gaps: Vec<&'static str>,
        /// Which of the row's blobs (analysis, passes, won line) go in.
        blobs: [bool; 3],
    },
}

impl Decision {
    pub fn name(&self) -> &'static str {
        match self {
            Decision::Missing => "missing",
            Decision::Touched => "touched",
            Decision::Equal => "equal",
            Decision::V2Ahead => "v2_ahead",
            Decision::Conflict => "conflict",
            Decision::Write { .. } => "written",
        }
    }
}

/// Same content: byte for byte, or as JSON (the analysis and passes blobs
/// are JSON that v1 and v2 may spell differently).
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    if a == b {
        return true;
    }
    match (serde_json::from_slice::<Value>(a), serde_json::from_slice::<Value>(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn blob_eq(g: &dyn GraphRead, r: av2_model::graph::BlobRef, v1: &Option<Vec<u8>>) -> bool {
    match (r.is_none(), v1) {
        (true, None) => true,
        (false, Some(b)) => g.blob(r).is_some_and(|x| same_bytes(&x, b)),
        // v1 has none: v2's own blob is kept, so nothing differs.
        (false, None) => true,
        (true, Some(_)) => false,
    }
}

/// Decide one row against the graph (read only).
pub fn decide(g: &dyn GraphRead, row: &Row, mark: u64) -> Decision {
    let Some(id) = g.lookup(&row.fp) else { return Decision::Missing };
    let old = g.core(id);
    if old.version > mark {
        return Decision::Touched;
    }
    let v1 = &row.data.core;
    let (s2, s1) = (old.status(), v1.status());
    if s2 != Status::Unknown && s1 == Status::Unknown {
        return Decision::V2Ahead;
    }
    if s2 != Status::Unknown && s1 != Status::Unknown && s2 != s1 {
        return Decision::Conflict;
    }
    let mut core = *v1;
    core.version = old.version;
    core.set_flag(F_REACHABLE, old.flag(F_REACHABLE) || v1.flag(F_REACHABLE));
    let mut edges: Vec<Edge> = Vec::new();
    g.children(id, &mut edges);
    let covered = row.legal.is_some_and(|n| n > 0 && edges.len() >= n);
    let expanded = old.flag(F_EXPANDED) || (v1.flag(F_EXPANDED) && covered);
    core.set_flag(F_EXPANDED, expanded);
    let old_ext = g.ext(id).unwrap_or_default();
    let mut ext = old_ext;
    if let Some(e) = &row.data.ext {
        ext.nodes_invested = e.nodes_invested;
        ext.backed_nodes = e.backed_nodes;
        ext.time_invested = e.time_invested;
        ext.depth_invested = e.depth_invested;
        ext.visits = e.visits;
        ext.campaign = e.campaign;
        // The ladder columns are not in a reconcile file ([`COLS`]: v1 keeps
        // them in the queue's tables, export.sql derives them), so v2's stay.
    }
    let mut gaps: Vec<&'static str> = Vec::new();
    if s2 == Status::Unknown && s1 != Status::Unknown {
        gaps.push("closure");
    } else if (old.closure(), old.proof()) != (v1.closure(), v1.proof()) {
        gaps.push("closure_kind");
    }
    if old.mate_in != v1.mate_in {
        gaps.push("mate_in");
    }
    if old.clock_slack != v1.clock_slack {
        gaps.push("clock_slack");
    }
    if old.flag(F_EXPANDED) != expanded {
        gaps.push("expanded");
    } else if v1.flag(F_EXPANDED) && !expanded {
        gaps.push("expanded_without_edges");
    }
    if old.eval_cp != v1.eval_cp || (old_ext.nodes_invested, old_ext.visits) != (ext.nodes_invested, ext.visits) {
        gaps.push("search");
    }
    if old.best_move != v1.best_move {
        gaps.push("best_move");
    }
    // A closed position's backed value is its status (BKD): v1 and v2 spell
    // it differently, which is no gap.
    let closed_both = s2 != Status::Unknown && s1 != Status::Unknown;
    if closed_both {
        core.backed_eval = old.backed_eval;
        core.backed_move = old.backed_move;
        core.backed_plies = old.backed_plies;
    } else if (old.backed_eval, old.backed_move, old.backed_plies) != (v1.backed_eval, v1.backed_move, v1.backed_plies) {
        gaps.push("backed");
    }
    let [a, p, w] = &row.data.blobs;
    if !blob_eq(g, old_ext.analysis, a) {
        gaps.push("analysis");
    }
    if !blob_eq(g, old_ext.passes, p) {
        gaps.push("passes");
    }
    if !blob_eq(g, old_ext.won_line, w) {
        gaps.push("won_line");
    }
    if ext != old_ext && !gaps.contains(&"search") {
        gaps.push("counters");
    }
    // Only the expanded flag being held back is no write.
    let real: Vec<&&str> = gaps.iter().filter(|g| **g != "expanded_without_edges").collect();
    if real.is_empty() {
        return Decision::Equal;
    }
    Decision::Write { id, core, ext, gaps, blobs: [true; 3] }
}

/// How much a proof grade assures, for "never downgrade" (DISPUTED and
/// none assure nothing).
fn proof_rank(p: av2_model::Proof) -> u8 {
    use av2_model::Proof;
    match p {
        Proof::AndOr | Proof::Provari => 3,
        Proof::TbLine => 2,
        Proof::Engine => 1,
        Proof::None | Proof::Disputed => 0,
    }
}

/// The second pass (30-Nov, coordinator): v1's closure onto a position v2
/// may have written since the cut-over, closure fields only (status,
/// closure, proof, mate distance, clock slack, best move, won line), and
/// only where
/// - v1 is closed and v2 still open (`closure`), or
/// - both are closed the same way and v1's proof grade is strictly
///   stronger (`closure_grade`).
///
/// Never a downgrade, never a flip: v2 closed the other way is a
/// `conflict`, v2 closed with an equal or stronger grade is `equal`, v2
/// closed while v1 is open is `v2_ahead`.  Everything else of the position
/// (eval, backed, counters, analysis, flags) stays v2's.
pub fn decide_closure(g: &dyn GraphRead, row: &Row) -> Decision {
    let Some(id) = g.lookup(&row.fp) else { return Decision::Missing };
    let old = g.core(id);
    let v1 = &row.data.core;
    let (s2, s1) = (old.status(), v1.status());
    if s1 == Status::Unknown {
        return if s2 == Status::Unknown { Decision::Equal } else { Decision::V2Ahead };
    }
    if s2 != Status::Unknown && s2 != s1 {
        return Decision::Conflict;
    }
    let gap = if s2 == Status::Unknown {
        "closure"
    } else if proof_rank(v1.proof()) > proof_rank(old.proof()) {
        "closure_grade"
    } else {
        return Decision::Equal;
    };
    let mut core = old;
    core.set_status(s1, v1.closure(), v1.proof());
    core.mate_in = v1.mate_in;
    core.clock_slack = v1.clock_slack;
    core.best_move = v1.best_move;
    let ext = g.ext(id).unwrap_or_default();
    Decision::Write { id, core, ext, gaps: vec![gap], blobs: [false, false, row.data.blobs[2].is_some()] }
}

/// Parse a reconcile file (COPY text, [`COLS`] order).
pub fn parse_copy(text: &str) -> Result<Vec<Row>, String> {
    let cols = Cols::new(&StringRecord::from(COLS.to_vec()));
    let mut rec = StringRecord::new();
    let mut scratch = Vec::new();
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        av2_tools::pgdump::decode_line(line.as_bytes(), &mut rec, &mut scratch).map_err(|e| format!("line {}: {e}", n + 1))?;
        let p = export::parse_position(&cols, &rec).map_err(|e| format!("line {}: {e}", n + 1))?;
        let key = cols.get(&rec, "key").unwrap_or_default().to_string();
        let legal = p.fen.as_deref().and_then(|f| av2_chess::legal_moves(f).ok()).map(|v| v.len());
        let ext = p.needs_ext().then_some(p.ext);
        out.push(Row {
            fp: p.fp,
            key,
            legal,
            data: PosData {
                fen: p.fen,
                core: p.core,
                ext,
                blobs: [p.analysis.map(String::into_bytes), p.passes.map(String::into_bytes), p.won_line.map(String::into_bytes)],
            },
        });
    }
    Ok(out)
}

/// The query of `POST /admin/reconcile`: `file=NAME&mark=N[&dry=1][&chunk=N]`.
#[derive(Clone, Debug, PartialEq)]
pub struct AdminQuery {
    pub file: String,
    pub mark: u64,
    pub dry: bool,
    pub chunk: usize,
    /// `mode=closure`: the second pass ([`decide_closure`]).
    pub closure: bool,
}

pub fn parse_query(q: &str) -> Result<AdminQuery, String> {
    let (mut file, mut mark, mut dry, mut chunk, mut closure) = (None, None, false, 200usize, false);
    for kv in q.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        match k {
            "file" => file = Some(v.to_string()),
            "mark" => mark = Some(v.parse::<u64>().map_err(|_| format!("mark {v:?}"))?),
            "dry" => dry = matches!(v, "1" | "true"),
            "mode" => match v {
                "closure" => closure = true,
                "full" => closure = false,
                _ => return Err(format!("mode {v:?}: full or closure")),
            },
            "chunk" => chunk = v.parse::<usize>().map_err(|_| format!("chunk {v:?}"))?.clamp(1, 2_000),
            _ => return Err(format!("unknown parameter {k:?}")),
        }
    }
    let file = file.ok_or("file= is required")?;
    if file.is_empty() || file.contains('/') || file.contains('\\') || file.starts_with('.') {
        return Err("file must be a plain name inside the reconcile directory".into());
    }
    Ok(AdminQuery { file, mark: mark.ok_or("mark= is required")?, dry, chunk, closure })
}

/// The decision of one row in the pass `closure_only` names.
pub fn decide_in(g: &dyn GraphRead, row: &Row, mark: u64, closure_only: bool) -> Decision {
    if closure_only { decide_closure(g, row) } else { decide(g, row, mark) }
}

/// Classify `rows` on a read view (the dry run).
pub fn dry_run(g: &dyn GraphRead, rows: &[Row], mark: u64, closure_only: bool) -> ReconcileOutput {
    let mut o = ReconcileOutput { rows: rows.len() as u64, ..Default::default() };
    for r in rows {
        let d = decide_in(g, r, mark, closure_only);
        *o.outcome.entry(d.name().into()).or_default() += 1;
        if let Decision::Write { gaps, .. } = &d {
            for gp in gaps {
                *o.gaps.entry((*gp).into()).or_default() += 1;
            }
            if o.sample.len() < 50 {
                o.sample.push(r.key.clone());
            }
        }
    }
    o
}

/// The admin handler: read the file, then classify (dry) or submit it in
/// chunks of `chunk` rows, one writer input each.
pub fn admin(
    svc: &crate::Service<PipelineInput, PipelineOutput>,
    dir: &Path,
    query: &str,
    now: crate::pipeline::Ms,
) -> Result<Value, (u16, String)> {
    let q = parse_query(query).map_err(|e| (400, e))?;
    let path: PathBuf = dir.join(&q.file);
    let text = std::fs::read_to_string(&path).map_err(|e| (404, format!("{}: {e}", path.display())))?;
    let rows = parse_copy(&text).map_err(|e| (400, e))?;
    if q.dry {
        let o = svc.reader().read(|g| dry_run(g, &rows, q.mark, q.closure));
        return Ok(json!({"dry": true, "file": q.file, "result": o.json()}));
    }
    let mut total = ReconcileOutput::default();
    let t = std::time::Instant::now();
    for chunk in rows.chunks(q.chunk) {
        let input = PipelineInput::Reconcile(Box::new(ReconcileInput { now, mark: q.mark, rows: chunk.to_vec(), closure_only: q.closure }));
        match svc.submit_wait(input) {
            Ok(ack) => match ack.output {
                PipelineOutput::Reconciled(o) => total.absorb(&o),
                _ => return Err((500, "unexpected writer output".into())),
            },
            Err(e) => return Err((500, format!("writer refused the batch: {e}"))),
        }
    }
    Ok(json!({"dry": false, "file": q.file, "secs": t.elapsed().as_secs_f64(), "result": total.json()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::PipelineRules;
    use av2_model::record::F_BLACK_TO_MOVE;
    use av2_model::{Closure, Key, Proof};
    use av2_rules::Rules;
    use av2_rules::testkit::Fixture;

    /// A read view whose one position reports another version.
    struct Bumped<'a> {
        g: &'a av2_rules::testkit::TestGraph,
        id: PosId,
        version: u64,
    }
    impl GraphRead for Bumped<'_> {
        fn len(&self) -> u64 {
            self.g.len()
        }
        fn core(&self, id: PosId) -> Core {
            let mut c = self.g.core(id);
            if id == self.id {
                c.version = self.version;
            }
            c
        }
        fn ext(&self, id: PosId) -> Option<Ext> {
            self.g.ext(id)
        }
        fn children(&self, id: PosId, out: &mut Vec<Edge>) {
            self.g.children(id, out)
        }
        fn parents(&self, id: PosId, out: &mut Vec<PosId>) {
            self.g.parents(id, out)
        }
        fn lookup(&self, fp: &Fingerprint) -> Option<PosId> {
            self.g.lookup(fp)
        }
        fn fen(&self, id: PosId) -> Option<String> {
            self.g.fen(id)
        }
        fn blob(&self, r: av2_model::graph::BlobRef) -> Option<Vec<u8>> {
            self.g.blob(r)
        }
    }

    fn row(name: &str, core: Core, legal: Option<usize>) -> Row {
        let fp = Key::of_canonical_fen(name).fingerprint();
        Row { fp, key: name.into(), data: PosData { fen: None, core, ext: None, blobs: [None, None, None] }, legal }
    }

    fn won(black_to_move: bool, mate: u16, slack: u8) -> Core {
        let mut c = Core::default();
        c.set_flag(F_BLACK_TO_MOVE, black_to_move);
        c.set_status(Status::WhiteWin, Closure::MatePv, Proof::Engine);
        c.mate_in = mate;
        c.clock_slack = slack;
        c
    }

    #[test]
    fn decisions_follow_the_rules() {
        let mut f = Fixture::new();
        let open = f.named("open", true);
        let touched = f.named("touched", true);
        let ahead = f.named("ahead", true);
        let other = f.named("other", true);
        f.closed(ahead, Status::WhiteWin, Closure::Minimax, Proof::Engine, Some(5), Some(90), "");
        f.closed(other, Status::BlackWin, Closure::Minimax, Proof::Engine, Some(5), Some(90), "");
        let mark = 10;
        assert_eq!(decide(&f.g, &row("nowhere", won(true, 3, 97), None), mark), Decision::Missing);
        // The test graph keeps versions at 0: a view that says `touched` was
        // written after the mark.
        let view = Bumped { g: &f.g, id: touched, version: 50 };
        assert_eq!(decide(&view, &row("touched", won(true, 3, 97), None), mark), Decision::Touched);
        let mut v1_open = Core::default();
        v1_open.set_flag(F_BLACK_TO_MOVE, true);
        assert_eq!(decide(&f.g, &row("ahead", v1_open, None), mark), Decision::V2Ahead);
        assert_eq!(decide(&f.g, &row("other", won(true, 3, 97), None), mark), Decision::Conflict);
        assert_eq!(decide(&f.g, &row("open", f.core(open), None), mark), Decision::Equal);
        match decide(&f.g, &row("open", won(true, 3, 97), None), mark) {
            Decision::Write { id, core, gaps, .. } => {
                assert_eq!(id, open);
                assert_eq!((core.status(), core.mate_in, core.clock_slack), (Status::WhiteWin, 3, 97));
                assert!(gaps.contains(&"closure") && gaps.contains(&"mate_in"), "{gaps:?}");
            }
            d => panic!("{d:?}"),
        }
    }

    #[test]
    fn expanded_needs_every_legal_edge() {
        let mut f = Fixture::new();
        let p = f.named("p", false);
        let a = f.named("a", true);
        f.edge(p, "e2e4", a);
        let mut v1 = f.core(p);
        v1.set_flag(F_EXPANDED, true);
        // Two legal moves, one edge: the flag is held back and nothing is written.
        assert_eq!(decide(&f.g, &row("p", v1, Some(2)), 10), Decision::Equal);
        // Every legal move has its edge: the flag is v1's.
        match decide(&f.g, &row("p", v1, Some(1)), 10) {
            Decision::Write { core, gaps, .. } => {
                assert!(core.flag(F_EXPANDED));
                assert_eq!(gaps, vec!["expanded"]);
            }
            d => panic!("{d:?}"),
        }
    }

    /// The c3/c8c4/e2e4 shape: a child v1 closed is open in v2; the reconcile
    /// writes it and the climb closes the parent with its distance.
    #[test]
    fn the_climb_closes_what_the_written_rows_decide() {
        let mut f = Fixture::new();
        let parent = f.named("parent", false);
        let child = f.named("child", true);
        let quiet = f.named("quiet", true);
        f.edge(parent, "e2e4", child);
        f.edge(parent, "g1f3", quiet);
        f.set(parent, |c| c.set_flag(F_EXPANDED, true));
        let mut rules = PipelineRules::with_defaults(parent);
        let mut facts = Vec::new();
        let input = ReconcileInput { now: 1_000, mark: 10, rows: vec![row("child", won(true, 3, 97), None)], closure_only: false };
        let out = rules.apply(&mut f.g, &[PipelineInput::Reconcile(Box::new(input))], &mut facts).unwrap();
        let PipelineOutput::Reconciled(o) = &out[0] else { panic!("{out:?}") };
        assert_eq!(o.outcome.get("written"), Some(&1));
        assert_eq!(f.core(child).status(), Status::WhiteWin);
        let p = f.core(parent);
        assert_eq!(p.status(), Status::WhiteWin, "the parent closes from the written child");
        assert_eq!(p.mate_in, 4);
        assert_eq!(o.climb_closed, 1);
        assert!(facts.iter().any(|x| matches!(x, av2_facts::Fact::Opaque(op) if op.kind == FACT_KIND)));
        // A second pass finds nothing to do.
        let again = ReconcileInput { now: 2_000, mark: u64::MAX, rows: vec![row("child", won(true, 3, 97), None)], closure_only: false };
        let out = rules.apply(&mut f.g, &[PipelineInput::Reconcile(Box::new(again))], &mut facts).unwrap();
        let PipelineOutput::Reconciled(o) = &out[0] else { panic!() };
        assert_eq!(o.outcome.get("equal"), Some(&1));
    }

    /// v1's counters replace v2's, but the ladder (not in the file) is v2's.
    #[test]
    fn counters_are_v1s_and_the_ladder_stays() {
        let mut f = Fixture::new();
        let p = f.named("p", false);
        f.set_ext(p, |e| {
            e.time_invested = 12.0;
            e.nodes_invested = 100;
            e.ladder_bought = 3;
            e.ladder_searched = 2;
            e.searched_exact = 128_000_000;
        });
        let mut r = row("p", f.core(p), None);
        r.data.ext = Some(Ext { time_invested: 6.0, nodes_invested: 100, ..Ext::default() });
        match decide(&f.g, &r, 10) {
            Decision::Write { ext, gaps, .. } => {
                assert_eq!(ext.time_invested, 6.0);
                assert_eq!((ext.ladder_bought, ext.ladder_searched, ext.searched_exact), (3, 2, 128_000_000));
                assert_eq!(gaps, vec!["counters"]);
            }
            d => panic!("{d:?}"),
        }
        r.data.ext = Some(Ext { time_invested: 12.0, nodes_invested: 100, ..Ext::default() });
        assert_eq!(decide(&f.g, &r, 10), Decision::Equal);
    }

    /// The second pass: v1's closure onto a position v2 wrote since the
    /// mark, closure fields only; never a downgrade, never a flip.
    #[test]
    fn the_closure_pass_upgrades_only() {
        let mut f = Fixture::new();
        let open = f.named("open", true);
        let weaker = f.named("weaker", true);
        let stronger = f.named("stronger", true);
        let flipped = f.named("flipped", true);
        let ahead = f.named("ahead", true);
        f.set(open, |c| c.eval_cp = 321);
        f.closed(weaker, Status::WhiteWin, Closure::Minimax, Proof::Engine, Some(9), Some(80), "");
        f.closed(stronger, Status::WhiteWin, Closure::Minimax, Proof::AndOr, Some(9), Some(80), "");
        f.closed(flipped, Status::BlackWin, Closure::Minimax, Proof::Engine, Some(9), Some(80), "");
        f.closed(ahead, Status::WhiteWin, Closure::Minimax, Proof::Engine, Some(9), Some(80), "");
        let mut andor = won(true, 3, 97);
        andor.set_status(Status::WhiteWin, Closure::MatePv, Proof::AndOr);
        let mut r_open = row("open", won(true, 3, 97), None);
        r_open.data.blobs = [Some(b"[1]".to_vec()), None, Some(b"e7e5 d1h5".to_vec())];
        // Even written after any mark, an open position takes v1's closure,
        // and nothing else: its eval and analysis stay v2's.
        let view = Bumped { g: &f.g, id: open, version: u64::MAX };
        match decide_closure(&view, &r_open) {
            Decision::Write { core, gaps, blobs, .. } => {
                assert_eq!((core.status(), core.closure(), core.mate_in, core.clock_slack), (Status::WhiteWin, Closure::MatePv, 3, 97));
                assert_eq!(core.eval_cp, 321);
                assert_eq!(gaps, vec!["closure"]);
                assert_eq!(blobs, [false, false, true]);
            }
            d => panic!("{d:?}"),
        }
        match decide_closure(&f.g, &row("weaker", andor, None)) {
            Decision::Write { core, gaps, .. } => {
                assert_eq!(core.proof(), Proof::AndOr);
                assert_eq!(gaps, vec!["closure_grade"]);
            }
            d => panic!("{d:?}"),
        }
        assert_eq!(decide_closure(&f.g, &row("stronger", won(true, 3, 97), None)), Decision::Equal);
        assert_eq!(decide_closure(&f.g, &row("flipped", andor, None)), Decision::Conflict);
        let mut v1_open = Core::default();
        v1_open.set_flag(F_BLACK_TO_MOVE, true);
        assert_eq!(decide_closure(&f.g, &row("ahead", v1_open, None)), Decision::V2Ahead);
        assert_eq!(decide_closure(&f.g, &row("nowhere", andor, None)), Decision::Missing);
        // Through the writer: the won line goes in, the analysis does not.
        let mut rules = PipelineRules::with_defaults(open);
        let mut facts = Vec::new();
        let input = ReconcileInput { now: 1_000, mark: 0, rows: vec![r_open], closure_only: true };
        let out = rules.apply(&mut f.g, &[PipelineInput::Reconcile(Box::new(input))], &mut facts).unwrap();
        let PipelineOutput::Reconciled(o) = &out[0] else { panic!("{out:?}") };
        assert_eq!(o.outcome.get("written"), Some(&1));
        let e = f.ext(open);
        assert!(e.analysis.is_none());
        assert_eq!(f.g.blob(e.won_line).as_deref(), Some(&b"e7e5 d1h5"[..]));
        assert_eq!(f.core(open).status(), Status::WhiteWin);
    }

    #[test]
    fn the_query_is_checked() {
        assert_eq!(
            parse_query("file=b-0001.copy&mark=10006&dry=1").unwrap(),
            AdminQuery { file: "b-0001.copy".into(), mark: 10006, dry: true, chunk: 200, closure: false }
        );
        assert!(parse_query("file=../etc/passwd&mark=1").is_err());
        assert!(parse_query("file=a").is_err());
        assert!(parse_query("mark=1").is_err());
    }

    #[test]
    fn copy_text_rows_parse() {
        let k = "3d91b22783f37926d9b1b7623c3db513a096379a9081482ae1451953051f71f3";
        let fen = "r2r2k1/p3P3/3b1P2/5bp1/1p6/2P5/PP4PP/K2R1R2 b - - 0 1";
        let line = format!("{k}\t{fen}\t1189\tUNKNOWN\t\\N\t\\N\tt\t0\t0\t0\t\\N\t\\N\t\\N\t0\t\\N\t\\N\t1189\t\\N\t0\t0\t\\N\tt\t[]\n");
        let rows = parse_copy(&line).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, k);
        assert_eq!(rows[0].legal, Some(34));
        assert!(rows[0].data.core.flag(F_EXPANDED));
        assert_eq!(rows[0].data.core.eval_cp, 1189);
    }
}
