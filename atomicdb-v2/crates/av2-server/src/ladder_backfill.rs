//! The v1 ladder backfill (30-Nov-2026, one-off repair).
//!
//! A position's searched and bought rungs (`Ext::ladder_bought`,
//! `ladder_searched`, `searched_exact`; queue file Q-6.2) are the COMPLETED
//! `AnalysisTask` rows the queue no longer holds in memory.  The CSV export
//! derives them (`sql/export.sql`), but `av2-load --pgdump` reads
//! `atomicdb_position`, which has no such columns, and the cut-over imported
//! only v1's live queue: every position v1 searched came into v2 with an
//! empty ladder.  The explorer's DEPTH column, `only_if_missing`, the next
//! rung and the exhausted ladder (Q-6.12..Q-6.14) then read "never searched"
//! and the request doors queued those positions again.
//!
//! The repair folds v1's frozen COMPLETED rows into the ext ladder by the
//! export's rule: rows with `generation < visits` (the rows on the current or
//! a later generation came over with the queue import), `bought` = the
//! largest `budget_nodes`, `searched` = the largest among rows that searched.
//! `visits` is the position's as v2 holds it now: a row v1 kept in memory at
//! the cut-over and that v2 has since folded or moved past is below it, and
//! folding is a max, so it changes nothing.  Merging is a max too: a ladder
//! only grows, a second pass writes nothing, and v2's own folds are kept.
//!
//! Input files: `COPY ... TO STDOUT` text, one task per line, columns `key`
//! (64 hex), `generation`, `budget_nodes`, `searched` (0/1 or f/t), from
//! `<home>/ladder-backfill/` named in `POST /admin/ladder-backfill` on the
//! service listener (loopback peers only); `dry=1` classifies on the committed
//! graph without writing.

use crate::pipeline::{PipelineInput, PipelineOutput};
use av2_model::{Ext, Fingerprint, GraphRead, PosId};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Fact kind of a backfill batch (opaque: what was written).
pub const FACT_KIND: &str = "v1.ladder_backfill";

/// One v1 COMPLETED task: its generation, its budget and whether it searched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Done {
    pub generation: i64,
    pub budget: u64,
    pub searched: bool,
}

/// Every COMPLETED task of one position in a file.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub fp: Fingerprint,
    pub key: String,
    pub tasks: Vec<Done>,
}

#[derive(Clone, Debug)]
pub struct LadderInput {
    pub now: crate::pipeline::Ms,
    pub rows: Vec<Row>,
}

/// What a batch did (or would do).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LadderOutput {
    pub rows: u64,
    /// `missing` (no such position), `no_ext`, `nothing_below_visits`,
    /// `equal` (v2's ladder already holds it), `written`.
    pub outcome: BTreeMap<String, u64>,
    /// Written rows whose searched rung grew / whose bought rung grew.
    pub searched_grew: u64,
    pub bought_grew: u64,
    /// Up to 20 written keys, for the log.
    pub sample: Vec<String>,
}

impl LadderOutput {
    pub fn absorb(&mut self, o: &LadderOutput) {
        self.rows += o.rows;
        for (k, v) in &o.outcome {
            *self.outcome.entry(k.clone()).or_default() += v;
        }
        self.searched_grew += o.searched_grew;
        self.bought_grew += o.bought_grew;
        for s in &o.sample {
            if self.sample.len() < 20 {
                self.sample.push(s.clone());
            }
        }
    }
    pub fn json(&self) -> Value {
        json!({"rows": self.rows, "outcome": self.outcome, "searched_grew": self.searched_grew,
               "bought_grew": self.bought_grew, "sample": self.sample})
    }
    fn count(&mut self, what: &str) {
        *self.outcome.entry(what.into()).or_default() += 1;
    }
}

/// The decision for one row.
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Missing,
    NoExt,
    NothingBelowVisits,
    Equal,
    Write { id: PosId, ext: Ext, searched_grew: bool, bought_grew: bool },
}

impl Decision {
    pub fn name(&self) -> &'static str {
        match self {
            Decision::Missing => "missing",
            Decision::NoExt => "no_ext",
            Decision::NothingBelowVisits => "nothing_below_visits",
            Decision::Equal => "equal",
            Decision::Write { .. } => "written",
        }
    }
}

/// Decide one row against the graph (read only).
pub fn decide(g: &dyn GraphRead, row: &Row) -> Decision {
    let Some(id) = g.lookup(&row.fp) else { return Decision::Missing };
    let Some(old) = g.ext(id) else { return Decision::NoExt };
    let visits = old.visits as i64;
    let (mut bought, mut searched): (Option<u64>, Option<u64>) = (None, None);
    for t in row.tasks.iter().filter(|t| t.generation < visits) {
        bought = bought.max(Some(t.budget));
        if t.searched {
            searched = searched.max(Some(t.budget));
        }
    }
    if bought.is_none() {
        return Decision::NothingBelowVisits;
    }
    let mut ext = old;
    let bought_units = bought.map(Ext::ladder_units).unwrap_or(0);
    let bought_grew = bought_units > old.ladder_bought;
    if bought_grew {
        ext.ladder_bought = bought_units;
    }
    let searched_grew = match searched {
        Some(s) if Some(s) > old.searched_nodes() => {
            ext.ladder_searched = Ext::ladder_units(s);
            ext.searched_exact = s;
            true
        }
        _ => false,
    };
    if !bought_grew && !searched_grew {
        return Decision::Equal;
    }
    Decision::Write { id, ext, searched_grew, bought_grew }
}

fn flag(s: &str) -> Result<bool, String> {
    match s {
        "1" | "t" | "true" => Ok(true),
        "0" | "f" | "false" => Ok(false),
        _ => Err(format!("searched {s:?}")),
    }
}

/// Parse a backfill file (tab-separated, one task per line) into one row
/// per position, in first-seen order.  Lines without a tab (psql's `SET`
/// echoes) are skipped.
pub fn parse(text: &str) -> Result<Vec<Row>, String> {
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<Row> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if !line.contains('\t') {
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        let [key, generation, budget, searched] = f[..] else {
            return Err(format!("line {}: {} columns, 4 expected", n + 1, f.len()));
        };
        let bad = |what: &str, v: &str| format!("line {}: {what} {v:?}", n + 1);
        let t = Done {
            generation: generation.parse().map_err(|_| bad("generation", generation))?,
            budget: budget.parse().map_err(|_| bad("budget_nodes", budget))?,
            searched: flag(searched).map_err(|e| format!("line {}: {e}", n + 1))?,
        };
        match at.get(key) {
            Some(&i) => out[i].tasks.push(t),
            None => {
                let fp = Fingerprint::from_hex(key).map_err(|e| format!("line {}: key {key:?}: {e}", n + 1))?;
                at.insert(key.to_string(), out.len());
                out.push(Row { fp, key: key.to_string(), tasks: vec![t] });
            }
        }
    }
    Ok(out)
}

/// Classify `rows` on a read view (the dry run).
pub fn dry_run(g: &dyn GraphRead, rows: &[Row]) -> LadderOutput {
    let mut o = LadderOutput { rows: rows.len() as u64, ..Default::default() };
    for r in rows {
        let d = decide(g, r);
        o.count(d.name());
        if let Decision::Write { searched_grew, bought_grew, .. } = d {
            o.searched_grew += searched_grew as u64;
            o.bought_grew += bought_grew as u64;
            if o.sample.len() < 20 {
                o.sample.push(r.key.clone());
            }
        }
    }
    o
}

/// The writer's side of one batch: decide each row on the graph as it
/// stands and write the grown ladders.  Only ext records change; the queue
/// reads the ladder from them (`QueueEnv::ladder`), so it needs no input.
pub fn apply(
    g: &mut dyn av2_model::GraphWrite,
    r: &LadderInput,
    facts: &mut Vec<av2_facts::Fact>,
) -> Result<LadderOutput, av2_rules::RulesError> {
    let mut o = LadderOutput { rows: r.rows.len() as u64, ..Default::default() };
    for row in &r.rows {
        let d = decide(&*g, row);
        o.count(d.name());
        if let Decision::Write { id, ext, searched_grew, bought_grew } = d {
            g.put_ext(id, ext)?;
            o.searched_grew += searched_grew as u64;
            o.bought_grew += bought_grew as u64;
            if o.sample.len() < 20 {
                o.sample.push(row.key.clone());
            }
        }
    }
    if o.outcome.get("written").is_some_and(|&n| n > 0) {
        facts.push(av2_facts::Fact::Opaque(av2_facts::Opaque { kind: FACT_KIND.into(), data: av2_facts::RawJson(o.json().to_string()) }));
    }
    Ok(o)
}

/// The query of `POST /admin/ladder-backfill`: `file=NAME[&dry=1][&chunk=N][&pause_ms=N]`.
#[derive(Clone, Debug, PartialEq)]
pub struct AdminQuery {
    pub file: String,
    pub dry: bool,
    /// Positions per writer input.
    pub chunk: usize,
    /// Sleep between writer inputs (throttle).
    pub pause_ms: u64,
}

pub fn parse_query(q: &str) -> Result<AdminQuery, String> {
    let (mut file, mut dry, mut chunk, mut pause_ms) = (None, false, 2_000usize, 20u64);
    for kv in q.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        match k {
            "file" => file = Some(v.to_string()),
            "dry" => dry = matches!(v, "1" | "true"),
            "chunk" => chunk = v.parse::<usize>().map_err(|_| format!("chunk {v:?}"))?.clamp(1, 20_000),
            "pause_ms" => pause_ms = v.parse::<u64>().map_err(|_| format!("pause_ms {v:?}"))?.min(10_000),
            _ => return Err(format!("unknown parameter {k:?}")),
        }
    }
    let file = file.ok_or("file= is required")?;
    if file.is_empty() || file.contains('/') || file.contains('\\') || file.starts_with('.') {
        return Err("file must be a plain name inside the ladder-backfill directory".into());
    }
    Ok(AdminQuery { file, dry, chunk, pause_ms })
}

/// The admin handler: read the file, then classify (dry) or submit it in
/// chunks of `chunk` positions, one writer input each.
pub fn admin(
    svc: &crate::Service<PipelineInput, PipelineOutput>,
    dir: &Path,
    query: &str,
    now: crate::pipeline::Ms,
) -> Result<Value, (u16, String)> {
    let q = parse_query(query).map_err(|e| (400, e))?;
    let path: PathBuf = dir.join(&q.file);
    let text = std::fs::read_to_string(&path).map_err(|e| (404, format!("{}: {e}", path.display())))?;
    let rows = parse(&text).map_err(|e| (400, e))?;
    drop(text);
    if q.dry {
        let o = svc.reader().read(|g| dry_run(g, &rows));
        return Ok(json!({"dry": true, "file": q.file, "result": o.json()}));
    }
    let mut total = LadderOutput::default();
    let t = std::time::Instant::now();
    for chunk in rows.chunks(q.chunk) {
        let input = PipelineInput::Ladder(Box::new(LadderInput { now, rows: chunk.to_vec() }));
        match svc.submit_wait(input) {
            Ok(ack) => match ack.output {
                PipelineOutput::Laddered(o) => total.absorb(&o),
                _ => return Err((500, "unexpected writer output".into())),
            },
            Err(e) => return Err((500, format!("writer refused the batch: {e}"))),
        }
        if q.pause_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(q.pause_ms));
        }
    }
    Ok(json!({"dry": false, "file": q.file, "secs": t.elapsed().as_secs_f64(), "result": total.json()}))
}

/// `POST /admin/absorb-covered?file=NAME[&chunk=N]`: task ids, one per line
/// (first tab-separated column), absorbed when still PENDING (USER/AUTO/FILL) and
/// covered by a search of their position (`av2_queue::Input::AbsorbCovered`).
pub fn admin_absorb(
    svc: &crate::Service<PipelineInput, PipelineOutput>,
    dir: &Path,
    query: &str,
    now: crate::pipeline::Ms,
) -> Result<Value, (u16, String)> {
    let q = parse_query(query).map_err(|e| (400, e))?;
    if q.dry {
        return Err((400, "absorb-covered has no dry run: list the candidates first".into()));
    }
    let path: PathBuf = dir.join(&q.file);
    let text = std::fs::read_to_string(&path).map_err(|e| (404, format!("{}: {e}", path.display())))?;
    let ids = parse_ids(&text).map_err(|e| (400, e))?;
    let mut absorbed = 0usize;
    for chunk in ids.chunks(q.chunk.min(500)) {
        let input = PipelineInput::Queue(Box::new(av2_queue::Input::AbsorbCovered { now, tasks: chunk.to_vec() }));
        match svc.submit_wait(input) {
            Ok(ack) => match ack.output {
                PipelineOutput::Queue(av2_queue::Output::Absorbed { count }) => absorbed += count,
                _ => return Err((500, "unexpected writer output".into())),
            },
            Err(e) => return Err((500, format!("writer refused the batch: {e}"))),
        }
    }
    Ok(json!({"file": q.file, "listed": ids.len(), "absorbed": absorbed}))
}

pub fn parse_ids(text: &str) -> Result<Vec<u64>, String> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let f = l.split('\t').next().unwrap_or("").trim();
            f.parse::<u64>().map_err(|_| format!("task id {f:?}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::PipelineRules;
    use av2_model::Key;
    use av2_rules::Rules;
    use av2_rules::testkit::Fixture;

    fn row(name: &str, tasks: &[(i64, u64, bool)]) -> Row {
        Row {
            fp: Key::of_canonical_fen(name).fingerprint(),
            key: name.into(),
            tasks: tasks.iter().map(|&(generation, budget, searched)| Done { generation, budget, searched }).collect(),
        }
    }

    #[test]
    fn the_file_groups_tasks_by_position() {
        let k1 = "a".repeat(64);
        let k2 = "b".repeat(64);
        let text = format!("SET\n{k1}\t0\t128000000\t1\n{k2}\t2\t2000000000\t0\n{k1}\t1\t512000000\tt\n");
        let rows = parse(&text).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].key, k1);
        assert_eq!(
            rows[0].tasks,
            vec![Done { generation: 0, budget: 128_000_000, searched: true }, Done { generation: 1, budget: 512_000_000, searched: true }]
        );
        assert_eq!(rows[1].tasks, vec![Done { generation: 2, budget: 2_000_000_000, searched: false }]);
        assert!(parse(&format!("{k1}\t0\t1\n")).is_err());
        assert!(parse(&format!("{k1}\tx\t1\t1\n")).is_err());
        assert_eq!(parse_ids("7\t9\n\n12\n").unwrap(), vec![7, 12]);
    }

    /// The prod shape: v1 searched at 128M (visits 1); v2 holds visits 1 and
    /// an empty ladder.  The row fills searched and bought; rows on the
    /// current generation (the queue import's) are not folded.
    #[test]
    fn decisions_follow_the_export_rule() {
        let mut f = Fixture::new();
        let p = f.named("p", true);
        let bare = f.named("bare", true);
        f.set_ext(p, |e| {
            e.visits = 2;
            e.nodes_invested = 4_796_109;
        });
        assert_eq!(decide(&f.g, &row("nowhere", &[(0, 1, true)])), Decision::Missing);
        assert_eq!(decide(&f.g, &row("bare", &[(0, 1, true)])), Decision::NoExt);
        let _ = bare;
        assert_eq!(decide(&f.g, &row("p", &[(2, 512_000_000, true)])), Decision::NothingBelowVisits);
        match decide(&f.g, &row("p", &[(0, 128_897_612, true), (1, 2_000_000_000, false), (2, 8_000_000_000, true)])) {
            Decision::Write { id, ext, searched_grew, bought_grew } => {
                assert_eq!(id, p);
                assert!(searched_grew && bought_grew);
                assert_eq!(ext.searched_nodes(), Some(128_897_612));
                assert_eq!(ext.ladder_bought, 2_000_000);
                assert_eq!((ext.visits, ext.nodes_invested), (2, 4_796_109), "the rest of the record is kept");
            }
            d => panic!("{d:?}"),
        }
    }

    /// Merging is a max: v2's own deeper folds stay, a shallower v1 row
    /// writes nothing.
    #[test]
    fn a_ladder_only_grows() {
        let mut f = Fixture::new();
        let p = f.named("p", true);
        f.set_ext(p, |e| {
            e.visits = 3;
            e.ladder_bought = 2_000_000;
            e.ladder_searched = 512_000;
            e.searched_exact = 512_000_000;
        });
        assert_eq!(decide(&f.g, &row("p", &[(0, 128_000_000, true)])), Decision::Equal);
        match decide(&f.g, &row("p", &[(1, 2_000_000_000, true)])) {
            Decision::Write { ext, searched_grew, bought_grew, .. } => {
                assert!(searched_grew && !bought_grew);
                assert_eq!((ext.ladder_bought, ext.ladder_searched, ext.searched_exact), (2_000_000, 2_000_000, 2_000_000_000));
            }
            d => panic!("{d:?}"),
        }
    }

    /// Through the writer: the ladder lands, a fact names the batch, the
    /// queue reads the rung (`searched_budget`), and the request door then
    /// answers `already-analyzed` instead of queueing the position again;
    /// a second pass writes nothing.
    #[test]
    fn the_writer_writes_and_the_queue_reads_it() {
        let mut f = Fixture::new();
        let root = f.named("root", false);
        let p = f.named("p", true);
        f.edge(root, "e2e4", p);
        f.set_ext(p, |e| e.visits = 1);
        let mut rules = PipelineRules::with_defaults(root);
        let mut facts = Vec::new();
        let input = LadderInput { now: 1_000, rows: vec![row("p", &[(0, 128_000_000, true)])] };
        let out = rules.apply(&mut f.g, &[PipelineInput::Ladder(Box::new(input.clone()))], &mut facts).unwrap();
        let PipelineOutput::Laddered(o) = &out[0] else { panic!("{out:?}") };
        assert_eq!(o.outcome.get("written"), Some(&1));
        assert!(facts.iter().any(|x| matches!(x, av2_facts::Fact::Opaque(op) if op.kind == FACT_KIND)));
        assert_eq!(f.g.ext(p).unwrap().searched_nodes(), Some(128_000_000));
        let env = av2_queue::GraphEnv::new(&f.g);
        assert_eq!(rules.queue.searched_budget(p.0, &env), Some(128_000_000));
        let out = rules.apply(&mut f.g, &[PipelineInput::Ladder(Box::new(input))], &mut facts).unwrap();
        let PipelineOutput::Laddered(o) = &out[0] else { panic!() };
        assert_eq!(o.outcome.get("equal"), Some(&1));
    }
}
