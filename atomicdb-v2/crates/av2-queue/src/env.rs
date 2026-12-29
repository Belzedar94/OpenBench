//! What the queue reads of the graph.
//!
//! The queue rules run inside the writer, which owns the graph overlay; they
//! read positions through [`QueueEnv`] and never write the graph.  Every
//! decision taken from these reads ends up in the deltas of the input
//! (`state::Delta`), so the queue state can be rebuilt from the log without
//! the graph.
//!
//! [`GraphEnv`] implements the trait over any `GraphRead` (the committed
//! store, the writer's batch overlay, or `av2_store::mem::MemGraph` in tests).

use av2_model::{GraphRead, PosId, Status};

/// The columns of a position the queue rules read.  All values are the v1
/// columns: `eval_cp`/`backed_eval` White's point of view, `None` = NULL.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PosInfo {
    pub exists: bool,
    pub status: Status,
    pub visits: i32,
    /// `campaign_id`, 0 = NULL.
    pub campaign: u32,
    pub expanded: bool,
    pub reachable: bool,
    pub eval_cp: Option<i32>,
    pub backed_eval: Option<i32>,
    /// `bool(backed_move)` (PRI-5.7 `is_interior`).
    pub backed_move: bool,
    pub mate_in: Option<i32>,
    /// `mate` of the first current line of `last_analysis` (PRI-5.4):
    /// `Some(0)` when that line has no mate, `None` when there is no line.
    pub first_line_mate: Option<i64>,
    pub white_to_move: bool,
    pub nodes_invested: u64,
    pub backed_nodes: u64,
    /// Its eval comes from the new net (`F_NEW_NET`).
    pub new_net: bool,
    /// `logic.tb_applicable(fen)` with the default 6 men (Q-2.27).
    pub tb_applicable: bool,
}

impl PosInfo {
    pub fn open(&self) -> bool {
        self.status == Status::Unknown
    }
    /// A proven win with no mate distance (a tablebase line, or a closure
    /// standing on one).  Owner, 1-Dec-2026: a user may still ask for
    /// analysis of it, so that a proven mate line can give it a distance.
    pub fn unmeasured(&self) -> bool {
        // Inside the tables' range a worker answers with the tables, never
        // with a mate line, so there is nothing a search could measure.
        matches!(self.status, Status::WhiteWin | Status::BlackWin) && self.mate_in.is_none() && !self.tb_applicable
    }
    /// A proven win with a distance a search could shorten (the "improve
    /// distance" request): not in the tables' range, not terminal (0).
    pub fn measured_win(&self) -> bool {
        matches!(self.status, Status::WhiteWin | Status::BlackWin) && self.mate_in.is_some_and(|m| m > 0) && !self.tb_applicable
    }
    /// What the "improve distance" request may search: a measured win, or
    /// an unmeasured one, which a proven line can give a distance (Eclipsia,
    /// 3-Dec-2026).  Not a mate on the next move: nothing is shorter
    /// (celierra, 29-Dec-2026).
    pub fn improvable(&self) -> bool {
        self.measured_win() && self.mate_in.is_some_and(|m| m > 2) || self.unmeasured()
    }
    /// What a USER request may be served on: an open position, or an
    /// unmeasured win.
    pub fn user_servable(&self) -> bool {
        self.open() || self.unmeasured()
    }
    /// PRI-1.2 `known_eval_of`.
    pub fn known_eval(&self) -> Option<i32> {
        match self.status {
            Status::WhiteWin => Some(10000),
            Status::BlackWin => Some(-10000),
            Status::Draw => Some(0),
            Status::Unknown => self.backed_eval.or(self.eval_cp),
        }
    }
}

/// How many positions the moves lead to.
fn positions_after(children: &[(String, u64)]) -> usize {
    children.iter().map(|c| c.1).collect::<std::collections::HashSet<u64>>().len()
}

pub trait QueueEnv {
    fn pos(&self, pos: u64) -> PosInfo;
    /// Cheap reads the lease makes for every candidate (defaults: `pos`).
    fn status(&self, pos: u64) -> Status {
        self.pos(pos).status
    }
    fn visits(&self, pos: u64) -> i32 {
        self.pos(pos).visits
    }
    fn campaign(&self, pos: u64) -> u32 {
        self.pos(pos).campaign
    }
    fn tb_applicable(&self, pos: u64) -> bool {
        self.pos(pos).tb_applicable
    }
    /// The number of pieces ([`crate::budget::first_search`]).
    fn men(&self, _pos: u64) -> Option<u32> {
        None
    }
    /// A task of `source` on `pos` is still worth serving: the position is
    /// open, or it is an unmeasured win and the task is a user's
    /// ([`PosInfo::unmeasured`]).
    fn serves(&self, pos: u64, source: crate::model::Source) -> bool {
        let s = self.status(pos);
        s == Status::Unknown
            || (source == crate::model::Source::User && matches!(s, Status::WhiteWin | Status::BlackWin) && self.pos(pos).unmeasured())
    }
    /// [`serves`](Self::serves) for a task, plus the "improve distance"
    /// request: a user's task marked `improve` stays alive on a measured win
    /// (an unmeasured one is served to every user's task already).
    fn serves_task(&self, t: &crate::model::Task) -> bool {
        self.serves(t.pos, t.source)
            || (t.improve
                && t.source == crate::model::Source::User
                && matches!(self.status(t.pos), Status::WhiteWin | Status::BlackWin)
                && self.pos(t.pos).improvable())
    }
    /// Materialised out-edges `(move uci, child)` in edge order.
    fn children(&self, pos: u64) -> Vec<(String, u64)>;
    /// The child of the edge `(parent, mv)` as `parent` reads it: with
    /// claims on edges (D4) its `eval_cp` is the claim on that edge when it
    /// has no search of its own (`GraphRead::edge_core`).  Default: `pos`.
    fn edge_pos(&self, parent: u64, mv: &str, child: u64) -> PosInfo {
        let _ = (parent, mv);
        self.pos(child)
    }
    /// Parents of a position (incoming edges), in the order they were added.
    fn parents(&self, pos: u64) -> Vec<u64>;
    /// Q-2.26 `server_tables_wdl(fen) is not None`: the server's tables
    /// answer for this position.  v2 recommendation: close such positions at
    /// creation (preparer) so that this is never true for an open position.
    fn server_tables_cover(&self, _pos: u64) -> bool {
        false
    }
    /// The v1 **stored** `Position.priority` (the value the last priority
    /// pass wrote; 0.0 for positions born after 29-Aug, when production
    /// stopped recomputing it).  Tombstones and revivals are queue state and
    /// override it (`QueueState::queue_rank`).  The graph does not store it
    /// (D5); for the exact port it must come from the v1 export (see
    /// docs/queue.md, decision for the store).
    fn queue_rank(&self, _pos: u64) -> f64 {
        0.0
    }
    /// The priority computed in memory (`RegretSelector`, D5), used only
    /// when `QueueConfig::computed_priority` is switched on.
    fn computed_priority(&self, _pos: u64) -> Option<f64> {
        None
    }
    /// The bought and searched rungs of the task rows folded out of the
    /// queue (ext `ladder_bought`/`ladder_searched`, Q-6.2).
    fn ladder(&self, _pos: u64) -> crate::state::Ladder {
        crate::state::Ladder::default()
    }
    /// The position's `last_analysis` JSON as v1 stores it (a list of
    /// lines), `None` when there is none (Q-7.1 ranking, Q-7.12 witness,
    /// Q-6.43 verdicts, Q-10.20 idle repair, SOL-4.2 autosolve).
    fn analysis(&self, _pos: u64) -> Option<serde_json::Value> {
        None
    }
    /// `analysis_passes` JSON (Q-6.43 `showcase_restricted`).
    fn analysis_passes(&self, _pos: u64) -> Option<serde_json::Value> {
        None
    }
    /// `Position.best_move` (UCI), `None` for NULL (Q-7.12).
    fn best_move(&self, _pos: u64) -> Option<String> {
        None
    }
    /// `len(logic.legal_moves(fen))` (Q-6.43 `lines_short`).  An expanded
    /// position has one edge per legal move (EXP-1), and every open
    /// position with a stored search is expanded (`ingest_analysis` expands
    /// before it stores, `ingest.py:1036`), so the default counts the edges;
    /// `None` (unexpanded) reads as "not short", v1's unreadable-FEN answer.
    /// Moves to one position count once: the engine gives them one line (the
    /// four promotions with one capture; math_god, 29-Dec-2026).
    fn legal_move_count(&self, pos: u64) -> Option<usize> {
        self.pos(pos).expanded.then(|| positions_after(&self.children(pos)))
    }
    /// The account's cap of pending requests (Q-5.10): `REQUEST_QUEUE_MAX`,
    /// or `TRUSTED_REQUEST_QUEUE_MAX` for an account on v1's
    /// `TrustedAccount` list (owner, 1-Dec-2026).  Like every other read
    /// here, the decision taken from it lands in the deltas, so a replay of
    /// the log never asks again.
    fn request_queue_cap(&self, _account: &str) -> usize {
        crate::consts::REQUEST_QUEUE_MAX
    }
    /// Whether `account` is on the `TrustedAccount` list: only such an
    /// account's workers lease a `trusted_only` row.  The lease it decides
    /// lands in the deltas like every other read here.
    fn account_trusted(&self, _account: &str) -> bool {
        false
    }
}

/// Whether `account` is one of the trusted accounts (`account_trusted`).
pub fn trusted_in(trusted: &std::collections::BTreeSet<String>, account: &str) -> bool {
    !account.is_empty() && trusted.contains(account)
}

/// The cap of `account` given the trusted accounts (`request_queue_cap`).
pub fn queue_cap_for(trusted: &std::collections::BTreeSet<String>, account: &str) -> usize {
    if !account.is_empty() && trusted.contains(account) {
        crate::consts::TRUSTED_REQUEST_QUEUE_MAX
    } else {
        crate::consts::REQUEST_QUEUE_MAX
    }
}

/// The lines list of a stored `last_analysis` blob (a JSON list, or the
/// `{"lines": [...]}` form `first_line_mate` also reads).
pub fn analysis_blob_lines(analysis_json: &[u8]) -> Option<serde_json::Value> {
    match serde_json::from_slice::<serde_json::Value>(analysis_json).ok()? {
        a @ serde_json::Value::Array(_) => Some(a),
        serde_json::Value::Object(mut o) => match o.remove("lines") {
            Some(a @ serde_json::Value::Array(_)) => Some(a),
            _ => None,
        },
        _ => None,
    }
}
/// Where v1's stored priority comes from (`QueueEnv::queue_rank`).
pub trait StoredPriority {
    fn get(&self, pos: u64) -> f64;
}

impl StoredPriority for std::collections::HashMap<u64, f64> {
    fn get(&self, pos: u64) -> f64 {
        std::collections::HashMap::get(self, &pos).copied().unwrap_or(0.0)
    }
}

/// The read-only `<store>/v1prio.col` written by `av2-load`
/// (`av2_model::record::V1PRIO_FILE`): f64 LE per position id.
pub struct V1Priority {
    map: Option<memmap2::Mmap>,
}

impl V1Priority {
    /// Open `<store_dir>/v1prio.col`; a store without one reads 0.0 everywhere.
    pub fn open(store_dir: &std::path::Path) -> std::io::Result<V1Priority> {
        let path = store_dir.join(av2_model::record::V1PRIO_FILE);
        if !path.exists() {
            return Ok(V1Priority { map: None });
        }
        let f = std::fs::File::open(path)?;
        // SAFETY: written once by the loader, never modified afterwards.
        let map = unsafe { memmap2::Mmap::map(&f)? };
        Ok(V1Priority { map: Some(map) })
    }
    /// Positions with a non-zero stored value.
    pub fn non_zero(&self) -> usize {
        self.map.as_ref().map(|m| m.as_chunks::<8>().0.iter().filter(|c| **c != [0u8; 8]).count()).unwrap_or(0)
    }
}

impl StoredPriority for V1Priority {
    fn get(&self, pos: u64) -> f64 {
        let Some(m) = &self.map else { return 0.0 };
        let at = pos as usize * 8;
        m.get(at..at + 8).map(|b| f64::from_le_bytes(b.try_into().unwrap())).unwrap_or(0.0)
    }
}

/// A [`QueueEnv`] over a graph, with optional overrides for the values the
/// graph does not hold (imported priority, the trusted accounts).
pub struct GraphEnv<'a, G: GraphRead + ?Sized> {
    pub graph: &'a G,
    pub priority: Option<&'a dyn StoredPriority>,
    /// v1's `TrustedAccount` usernames (the writer's people state); `None`
    /// gives every account `REQUEST_QUEUE_MAX`.
    pub trusted: Option<&'a std::collections::BTreeSet<String>>,
}

impl<'a, G: GraphRead + ?Sized> GraphEnv<'a, G> {
    pub fn new(graph: &'a G) -> Self {
        GraphEnv { graph, priority: None, trusted: None }
    }
}

/// The number of pieces of a FEN.
pub fn men_of(fen: &str) -> u32 {
    fen.split_whitespace().next().unwrap_or("").chars().filter(char::is_ascii_alphabetic).count() as u32
}

/// `logic.tb_applicable(fen, max_men)`: piece count <= max, no castling, no en passant.
pub fn tb_applicable(fen: &str, max_men: u32) -> bool {
    let mut parts = fen.split_whitespace();
    let Some(board) = parts.next() else { return false };
    let _stm = parts.next();
    let castling = parts.next().unwrap_or("-");
    let ep = parts.next().unwrap_or("-");
    men_of(board) <= max_men && castling == "-" && ep == "-"
}

/// The `mate` of the first current line of a v1 `last_analysis` blob
/// (PRI-5.4): the first dict line that is not a `prior_pass`.
pub fn first_line_mate(analysis_json: &[u8]) -> Option<i64> {
    let v: serde_json::Value = serde_json::from_slice(analysis_json).ok()?;
    let lines = match &v {
        serde_json::Value::Array(a) => a.as_slice(),
        serde_json::Value::Object(o) => match o.get("lines") {
            Some(serde_json::Value::Array(a)) => a.as_slice(),
            _ => return None,
        },
        _ => return None,
    };
    for line in lines {
        let Some(obj) = line.as_object() else { continue };
        if obj.get("prior_pass").map(truthy).unwrap_or(false) {
            continue;
        }
        return Some(obj.get("mate").and_then(|m| m.as_i64()).unwrap_or(0));
    }
    None
}

fn truthy(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        serde_json::Value::Object(o) => !o.is_empty(),
    }
}

impl<G: GraphRead + ?Sized> QueueEnv for GraphEnv<'_, G> {
    fn pos(&self, pos: u64) -> PosInfo {
        if pos >= self.graph.len() {
            return PosInfo::default();
        }
        let id = PosId(pos);
        let core = self.graph.core(id);
        let ext = self.graph.ext(id).unwrap_or_default();
        let fen = self.graph.fen(id);
        let white = !core.black_to_move();
        PosInfo {
            exists: true,
            status: core.status(),
            visits: ext.visits,
            campaign: ext.campaign,
            expanded: core.expanded(),
            reachable: core.flag(av2_model::record::F_REACHABLE),
            eval_cp: core.eval().map(i32::from),
            backed_eval: core.backed().map(i32::from),
            backed_move: !core.backed_move.is_none(),
            mate_in: core.mate().map(i32::from),
            first_line_mate: if ext.analysis.is_none() { None } else { self.graph.blob(ext.analysis).and_then(|b| first_line_mate(&b)) },
            white_to_move: white,
            nodes_invested: ext.nodes_invested,
            backed_nodes: ext.backed_nodes,
            new_net: core.flag(av2_model::record::F_NEW_NET),
            tb_applicable: fen.as_deref().map(|f| tb_applicable(f, 6)).unwrap_or(false),
        }
    }

    fn edge_pos(&self, parent: u64, mv: &str, child: u64) -> PosInfo {
        let mut info = self.pos(child);
        if info.exists
            && parent < self.graph.len()
            && let Ok(m) = av2_model::Move::parse(mv)
        {
            info.eval_cp = self.graph.edge_core(PosId(parent), &av2_model::Edge { child: PosId(child), mv: m }).eval().map(i32::from);
        }
        info
    }

    fn status(&self, pos: u64) -> Status {
        if pos >= self.graph.len() { Status::Unknown } else { self.graph.core(PosId(pos)).status() }
    }
    fn visits(&self, pos: u64) -> i32 {
        if pos >= self.graph.len() { 0 } else { self.graph.ext(PosId(pos)).map(|e| e.visits).unwrap_or(0) }
    }
    fn campaign(&self, pos: u64) -> u32 {
        if pos >= self.graph.len() { 0 } else { self.graph.ext(PosId(pos)).map(|e| e.campaign).unwrap_or(0) }
    }
    fn men(&self, pos: u64) -> Option<u32> {
        if pos >= self.graph.len() {
            return None;
        }
        self.graph.fen(PosId(pos)).map(|f| men_of(&f))
    }
    fn tb_applicable(&self, pos: u64) -> bool {
        pos < self.graph.len() && self.graph.fen(PosId(pos)).map(|f| tb_applicable(&f, 6)).unwrap_or(false)
    }

    fn children(&self, pos: u64) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        if pos < self.graph.len() {
            self.graph.children(PosId(pos), &mut out);
        }
        out.into_iter().map(|e| (e.mv.to_uci(), e.child.0)).collect()
    }

    fn parents(&self, pos: u64) -> Vec<u64> {
        let mut out = Vec::new();
        if pos < self.graph.len() {
            self.graph.parents(PosId(pos), &mut out);
        }
        out.into_iter().map(|p| p.0).collect()
    }

    fn queue_rank(&self, pos: u64) -> f64 {
        self.priority.map(|p| p.get(pos)).unwrap_or(0.0)
    }

    fn ladder(&self, pos: u64) -> crate::state::Ladder {
        if pos >= self.graph.len() {
            return crate::state::Ladder::default();
        }
        self.graph.ext(PosId(pos)).map(|e| crate::state::Ladder::from_ext(&e)).unwrap_or_default()
    }

    fn analysis(&self, pos: u64) -> Option<serde_json::Value> {
        if pos >= self.graph.len() {
            return None;
        }
        let ext = self.graph.ext(PosId(pos))?;
        if ext.analysis.is_none() {
            return None;
        }
        self.graph.blob(ext.analysis).and_then(|b| analysis_blob_lines(&b))
    }

    fn analysis_passes(&self, pos: u64) -> Option<serde_json::Value> {
        if pos >= self.graph.len() {
            return None;
        }
        let ext = self.graph.ext(PosId(pos))?;
        if ext.passes.is_none() {
            return None;
        }
        self.graph.blob(ext.passes).and_then(|b| serde_json::from_slice(&b).ok())
    }

    fn best_move(&self, pos: u64) -> Option<String> {
        if pos >= self.graph.len() {
            return None;
        }
        let m = self.graph.core(PosId(pos)).best_move;
        if m.is_none() { None } else { Some(m.to_uci()) }
    }

    fn request_queue_cap(&self, account: &str) -> usize {
        match self.trusted {
            Some(t) => queue_cap_for(t, account),
            None => crate::consts::REQUEST_QUEUE_MAX,
        }
    }

    fn account_trusted(&self, account: &str) -> bool {
        self.trusted.map(|t| trusted_in(t, account)).unwrap_or(false)
    }
}

/// An in-memory environment for tests and the shadow: positions are plain
/// structs, edges are lists.
#[derive(Clone, Debug, Default)]
pub struct MemEnv {
    pub positions: std::collections::BTreeMap<u64, PosInfo>,
    pub edges: std::collections::BTreeMap<u64, Vec<(String, u64)>>,
    pub tables: std::collections::BTreeSet<u64>,
    pub priority: std::collections::BTreeMap<u64, f64>,
    /// The ext ladder fields (`Applied::ladder` writes land here in tests).
    pub ladders: std::collections::BTreeMap<u64, crate::state::Ladder>,
    /// `last_analysis` / `analysis_passes` JSON, `best_move` (frontier, backlog).
    pub analysis: std::collections::BTreeMap<u64, serde_json::Value>,
    pub passes: std::collections::BTreeMap<u64, serde_json::Value>,
    pub best_moves: std::collections::BTreeMap<u64, String>,
    /// Legal-move counts of positions whose edges a test does not build.
    pub legal_counts: std::collections::BTreeMap<u64, usize>,
    /// Trusted accounts (`request_queue_cap`).
    pub trusted: std::collections::BTreeSet<String>,
    /// Numbers of pieces (`men`).
    pub men: std::collections::BTreeMap<u64, u32>,
}

impl MemEnv {
    pub fn new() -> MemEnv {
        MemEnv::default()
    }
    /// An open position with v1 defaults.
    pub fn add(&mut self, pos: u64) -> &mut PosInfo {
        self.positions.entry(pos).or_insert_with(|| PosInfo { exists: true, white_to_move: true, ..PosInfo::default() })
    }
    pub fn info(&mut self, pos: u64) -> &mut PosInfo {
        self.add(pos)
    }
    /// Close a position.  A win closed here carries a distance, as a search's
    /// closure does; an unmeasured win (no distance, owner 1-Dec-2026) is
    /// set explicitly with `info(pos).mate_in = None`.
    pub fn close(&mut self, pos: u64, status: Status) {
        let p = self.add(pos);
        p.status = status;
        if matches!(status, Status::WhiteWin | Status::BlackWin) && p.mate_in.is_none() {
            p.mate_in = Some(1);
        }
    }
    pub fn edge(&mut self, parent: u64, mv: &str, child: u64) {
        self.add(parent);
        self.add(child);
        self.edges.entry(parent).or_default().push((mv.to_string(), child));
    }
}

impl QueueEnv for MemEnv {
    fn pos(&self, pos: u64) -> PosInfo {
        self.positions.get(&pos).cloned().unwrap_or_default()
    }
    fn children(&self, pos: u64) -> Vec<(String, u64)> {
        self.edges.get(&pos).cloned().unwrap_or_default()
    }
    fn men(&self, pos: u64) -> Option<u32> {
        self.men.get(&pos).copied()
    }
    fn parents(&self, pos: u64) -> Vec<u64> {
        let mut out = Vec::new();
        for (p, kids) in &self.edges {
            if kids.iter().any(|(_, c)| *c == pos) && !out.contains(p) {
                out.push(*p);
            }
        }
        out
    }
    fn server_tables_cover(&self, pos: u64) -> bool {
        self.tables.contains(&pos)
    }
    fn queue_rank(&self, pos: u64) -> f64 {
        self.priority.get(&pos).copied().unwrap_or(0.0)
    }
    fn ladder(&self, pos: u64) -> crate::state::Ladder {
        self.ladders.get(&pos).copied().unwrap_or_default()
    }
    fn analysis(&self, pos: u64) -> Option<serde_json::Value> {
        self.analysis.get(&pos).cloned()
    }
    fn analysis_passes(&self, pos: u64) -> Option<serde_json::Value> {
        self.passes.get(&pos).cloned()
    }
    fn best_move(&self, pos: u64) -> Option<String> {
        self.best_moves.get(&pos).cloned()
    }
    fn legal_move_count(&self, pos: u64) -> Option<usize> {
        if let Some(n) = self.legal_counts.get(&pos) {
            return Some(*n);
        }
        self.pos(pos).expanded.then(|| positions_after(&self.children(pos)))
    }
    fn request_queue_cap(&self, account: &str) -> usize {
        queue_cap_for(&self.trusted, account)
    }
    fn account_trusted(&self, account: &str) -> bool {
        trusted_in(&self.trusted, account)
    }
}
