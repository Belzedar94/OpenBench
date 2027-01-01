//! `SiteRead` over the real store (feature `store`): the explorer from
//! av2-store's lock-free reader, proof numbers from av2-proof, queue marks
//! and the live request from a read copy of av2-queue's state, legal moves
//! and SAN from av2-chess.
//!
//! What has no source in v2 yet (the relational projection of plan D7:
//! openings, contributors, snapshots, milestones, campaigns, notices) is
//! answered by the fixture handed in as `rest`, so every page renders; each
//! method says which.
//!
//! # Consistency
//!
//! Each explorer page is read inside ONE `Reader::read` call (a seqlock: the
//! closure re-runs if a batch was applied meanwhile), so a page never mixes
//! two commits.  The closure only copies records out; SAN and legal moves are
//! computed after it, from the FENs it copied.
//!
//! # Page version
//!
//! The explorer of a position is keyed on the largest `Core.version` (the
//! sequence number of the batch that last changed a record) among the
//! position and its children, plus the queue copy's generation: a commit
//! elsewhere in the graph leaves the page cached.

use crate::fixture::FixtureSite;
use crate::format::budget_label;
use crate::read::*;
use av2_model::{GraphRead, Key, PosId};
use av2_prepare::provari_walk::Seen;
use av2_prepare::provari_walk::pack::{Opened, Pack, Packs};
use av2_prepare::tb::ProofTables;
pub use av2_projection::MetaReader;
use av2_queue::{QueueState, TState};
use std::sync::Arc;

/// The workers page, the home's live sections, the roots page and the
/// campaigns' reach from their real sources.
mod live;
/// What players say of endgames.
mod notes;
pub use live::{CatalogueEntry, Census, ReachRow, catalogue_entries, measure_census, measure_reach};
pub use notes::NoteRules;

/// v1 `ingest.REQUEST_LADDER`.
const LADDER: [u64; 5] = [64_000_000, 128_000_000, 512_000_000, 2_000_000_000, 10_000_000_000];
/// v1 `ingest.SUBTREE_TASK_CAP`.
const SUBTREE_CAP: u32 = 78;
/// v1 reads at most eight parents for the transpositions toggle.
const MAX_PARENTS: usize = 8;

/// v1 `name_flags_discord.DEFAULT_GUILD` and `DEFAULT_CHANNEL`
/// (`#opening-names`): a flag's poll link (`message_url`).
const DISCORD_GUILD: &str = "1532350146367586304";
const DISCORD_NAMES_CHANNEL: &str = "1570156441153835039";

/// v1 `name_votes.DEFAULT_MIN_VOTES` (`ATOMICDB_NAME_REVIEW_MIN_VOTES` unset).
const NAME_REVIEW_MIN_VOTES: u32 = 4;

/// v1 `name_votes.current_name`: the name a position shows, and whether a
/// community name in force is what it shows.
fn current_name(cat: &av2_view::openings::Catalog, key: &str) -> (Option<String>, bool) {
    use av2_view::openings::OpeningNames;
    if let Some(c) = av2_view::openings::in_force(cat, key) {
        return (Some(c.name.clone()), true);
    }
    if cat.hidden(key) { (None, false) } else { (cat.catalog_name(key).map(str::to_string), false) }
}

/// v1 `name_votes.poll_url`: a flag's Discord poll, or `''`.
fn poll_url(message_id: &str) -> String {
    if message_id.is_empty() {
        return String::new();
    }
    format!("https://discord.com/channels/{DISCORD_GUILD}/{DISCORD_NAMES_CHANNEL}/{message_id}")
}
/// v1 `opening_routes.san_text`: a stored line (comma-separated UCI) as
/// numbered SAN from the start position; `''` when it does not replay.
fn san_text(line: &str) -> String {
    let mut fen = av2_chess::start_fen();
    let mut sans = Vec::new();
    for u in line.split(',') {
        let (Ok(s), Ok(next)) = (av2_chess::san_plus(&fen, u), av2_chess::apply_move(&fen, u)) else { return String::new() };
        sans.push(s);
        fen = next;
    }
    let toks: Vec<&str> = sans.iter().map(String::as_str).collect();
    av2_view::roots::numbered(&toks)
}

/// The moves of a page as a name's line (`SiteRead::play_as_line`).
fn route_line(key: &str, route: &[String]) -> Option<String> {
    av2_view::routes::validate(route, Some(key)).ok().map(|_| route.join(","))
}

/// A read copy of the writer's queue, published after each commit (see
/// `docs/web.md`, "Running inside av2-server"), with its generation.
#[derive(Default)]
pub struct QueueCopy {
    pub state: QueueState,
    pub generation: u64,
}

pub type SharedQueue = Arc<av2_queue::Published<QueueCopy>>;

/// The one thing `QueueState::searched_budget` / `completed_max_budget` read
/// of the graph: the rungs folded out of the queue into the position's
/// `Ext` (Q-6.2).  The page passes the `Ext` it copied in the same snapshot
/// as the rest of the page, so no second read of the store is needed.
struct ExtLadder<'a>(&'a av2_model::Ext);

/// The size of the first search of this position.
fn first_search_of(fen: &str) -> u64 {
    av2_queue::budget::first_search(|| Some(av2_queue::env::men_of(fen)))
}

impl av2_queue::QueueEnv for ExtLadder<'_> {
    fn pos(&self, _pos: u64) -> av2_queue::PosInfo {
        av2_queue::PosInfo::default()
    }
    fn children(&self, _pos: u64) -> Vec<(String, u64)> {
        Vec::new()
    }
    fn parents(&self, _pos: u64) -> Vec<u64> {
        Vec::new()
    }
    fn ladder(&self, _pos: u64) -> av2_queue::Ladder {
        av2_queue::Ladder::from_ext(self.0)
    }
}

pub struct StoreSite {
    pub(crate) reader: av2_store::Reader,
    pub(crate) proofs: Option<av2_proof::SharedProofs>,
    queue: Option<SharedQueue>,
    /// The relational projection (`meta.sqlite`, plan D7), once av2-server
    /// hands it over: the pages it answers stop reading the fixture.
    meta: Option<Arc<MetaReader>>,
    /// Sample data for what has no source yet, in development and tests only
    /// ([`StoreSite::with_fixture`]).  Without it such a page renders empty:
    /// production never shows sample rows.
    rest: Option<FixtureSite>,
    claims: Option<OpenClaims>,
    names: Option<Names>,
    /// Changes whenever a name decision changes the names in force (see
    /// [`StoreSite::with_names_epoch`]).
    names_epoch: Option<NamesEpoch>,
    /// v1 `name_votes.min_votes()` (`ATOMICDB_NAME_REVIEW_MIN_VOTES`, default 4).
    min_votes: u32,
    /// The opening catalogue in its own order (the roots page).
    catalogue: Arc<Vec<CatalogueEntry>>,
    /// The aggregates v1 keeps in its shared cache (`live::Snap`).
    live: live::Live,
    /// Rebuild outdated snapshots on a background thread (tests: inline).
    background: bool,
    /// The line labels of positions (see [`StoreSite::label_cached`]).
    labels: std::sync::Mutex<LabelCache>,
    /// The places in the visitor queue (`av2_queue::eta`): one merge of the
    /// service order per 20 s at most, shared by every page.
    places: av2_queue::eta::PlacesCache,
    /// The count of the quick look (av2-server `api::trails::TODAY`).
    looks: Option<std::path::PathBuf>,
    /// What the quick looks saw of the moves nobody searched.
    quick: Option<Arc<av2_store::looks::Looks>>,
    /// The bits kept each day for the conquest map.
    pub(crate) map_days: Option<crate::conquest::Days>,
    /// The finished tables of endings.
    endings: Option<av2_tb::endings::Endings>,
    /// Whose notes on endgames count; `None` while the notes are off.
    notes: Option<NoteRules>,
    /// The positions with an accepted proof, and the last event read: tens of
    /// thousands, and a page asks for them at every position inside one.
    proved: std::sync::RwLock<(i64, std::collections::HashSet<PosId>)>,
    /// The proof cache, and the tables a proof may end in: `None` opens no
    /// proof.
    packs: Option<(Arc<Packs>, Option<Arc<ProofTables>>)>,
}

/// (key, route, fallback) -> (when computed, label).
type LabelCache = std::collections::HashMap<(String, String, String), (std::time::Instant, Label)>;

/// The opening names in force (catalogue + approved community names -
/// hides), as av2-server's `api::openings::Openings::current` hands them.
pub type Names = Arc<dyn Fn() -> Arc<av2_view::openings::Catalog> + Send + Sync>;

/// The epoch of the names in force (av2-server: `api::openings::Openings::epoch`):
/// it changes with every approved name, hide or declared line, and the pages
/// that show names fold it into their version.
pub type NamesEpoch = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Where the explorer reads open `PendingClaim`s (v1 `_open_claims`): the
/// writer's claim book (av2-closure `ClaimBook::open_on`, D4), wired by the
/// server with [`StoreSite::with_claims`].  `Mate` wins over `Tb`.
pub type OpenClaims = Arc<dyn Fn(PosId) -> Option<av2_view::source::ClaimKind> + Send + Sync>;

/// Unix milliseconds now (the projection's helpers take the time as an
/// argument).
pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `contributors.leaderboard` boards as the page's rows.
fn board_rows(boards: &[av2_projection::query::Board], window: &str) -> Vec<ContributorRow> {
    boards
        .iter()
        .find(|b| b.window == window)
        .map(|b| b.rows.iter().map(|s| ContributorRow { user: s.name.clone(), nodes: s.nodes, tasks: s.tasks, machines: 0 }).collect())
        .unwrap_or_default()
}

/// Whether the value of an open position is held (`backed::held_value`) and
/// not its best reply's: Black to move, the best reply known gives White
/// more, and some replies have no value.  `replies`: their values, White's
/// side.
fn held_by(
    core: &av2_model::Core,
    three_rules: bool,
    analysis: impl FnOnce() -> Option<Vec<u8>>,
    replies: &[Option<i32>],
) -> Option<crate::read::Held> {
    let value = i32::from(core.backed()?);
    if !core.is_open() || !core.black_to_move() {
        return None;
    }
    let missing = replies.iter().filter(|r| r.is_none()).count() as u32;
    let best = replies.iter().copied().flatten().min()?;
    if missing == 0 || best <= value {
        return None;
    }
    let shown: serde_json::Value = serde_json::from_slice(&analysis()?).ok()?;
    let show = av2_rules::backed::showcase_of(Some(&shown));
    (av2_rules::backed::held_value(core, &show, three_rules) == Some(value))
        .then_some(crate::read::Held { replies: missing, best: (best < av2_rules::conv::MATE_BAND).then_some(-best) })
}

/// What the last search of an open position says of the moves outside its
/// lines, for the side to move.
fn limit_of(core: &av2_model::Core, analysis: Option<&[u8]>) -> Option<crate::read::Limit> {
    if !core.is_open() {
        return None;
    }
    let shown: serde_json::Value = serde_json::from_slice(analysis?).ok()?;
    let show = av2_rules::backed::showcase_of(Some(&shown));
    let bound = show.bound?;
    let cp = if core.black_to_move() { -bound } else { bound };
    // "No better than a win" says nothing; "no better than a loss" does
    // (math_god, 26-Dec-2026).
    if cp >= av2_rules::conv::MATE_BAND {
        return None;
    }
    Some(crate::read::Limit { cp, lines: show.lines.iter().map(|m| m.to_uci()).collect() })
}

/// [`held_by`] with the plain minimax, either side to move: the replies with
/// no number count as just behind the last line of the position's own search,
/// and that is better for the mover than every number known.
fn held_plain(core: &av2_model::Core, replies: &[Option<i32>]) -> Option<crate::read::Held> {
    let mover = |v: i32| if core.black_to_move() { -v } else { v };
    let value = mover(i32::from(core.backed()?));
    let missing = replies.iter().filter(|r| r.is_none()).count() as u32;
    let best = replies.iter().copied().flatten().map(mover).max()?;
    (core.is_open() && missing > 0 && best < value)
        .then_some(crate::read::Held { replies: missing, best: (best > -av2_rules::conv::MATE_BAND).then_some(best) })
}

/// [`held_by`] of a stored position.
fn held_at(v: &dyn GraphRead, id: PosId) -> Option<crate::read::Held> {
    let core = v.core(id);
    let plain = v.plain_evals();
    if !core.is_open() || !(core.black_to_move() || plain) || core.backed().is_none() {
        return None;
    }
    let ext = av2_rules::read::ext_of(v, id);
    if ext.analysis.is_none() {
        return None;
    }
    let mut edges = Vec::new();
    v.children(id, &mut edges);
    let replies: Vec<Option<i32>> = edges.iter().map(|e| av2_rules::conv::best_known_eval(&v.edge_core(id, e))).collect();
    if plain {
        return held_plain(&core, &replies);
    }
    held_by(&core, av2_rules::config::three_rules(), || v.blob(ext.analysis), &replies)
}

/// What one explorer read copies out of the store.
struct Raw {
    id: PosId,
    fen: String,
    core: av2_model::Core,
    ext: av2_model::Ext,
    analysis: Option<Vec<u8>>,
    won_line: Option<Vec<u8>>,
    /// The move table and header values, from the rules (`av2_view`): the
    /// same rows `api/query` prints, plus the page's words and marks.
    table: av2_view::explorer::ExplorerTable,
    /// What holds its value (BKD-4.4), and its moves', by UCI.
    held: Option<crate::read::Held>,
    limit: Option<crate::read::Limit>,
    /// Its own search is the old net's, and its evals count divided.
    divided: Option<i32>,
    held_moves: std::collections::HashMap<String, crate::read::Held>,
    /// What the quick looks saw of its open moves, by UCI.
    looks: std::collections::HashMap<String, i32>,
    parents: Vec<(PosId, String, av2_model::Core, String)>,
    line: Option<Vec<(String, String, String)>>,
    /// The key the line starts from when it does not reach the start
    /// position (a partial history, shown after "…"); `None` for a line
    /// from the start.
    line_top: Option<String>,
    /// Where the arrow's move leads ([`best_line`]).
    best: Vec<(String, String, String)>,
}

/// The longest "Best line" of a position's page.
const BEST_LINE_PLIES: usize = 14;

/// The moves after `first`, the board's arrow, each position's best move
/// next: `(FEN before, UCI, key after)`.  It stops at a solved position and
/// before it comes back to where it began.
fn best_line(v: &dyn GraphRead, id: PosId, first: Option<&str>) -> Vec<(String, String, String)> {
    let mut es = Vec::new();
    v.children(id, &mut es);
    let Some((first, child)) = first.and_then(|f| Some((f, es.iter().find(|e| e.mv.to_uci() == f)?.child))) else {
        return vec![];
    };
    let rest = av2_view::roots::walk_main_line(v, child, BEST_LINE_PLIES - 1);
    let mut fen = v.fen(id).unwrap_or_default();
    let start = Key::of_canonical_fen(&av2_chess::canonical_fen(&fen)).to_hex();
    let mut out = Vec::new();
    for uci in std::iter::once(first).chain(rest.moves.iter().map(String::as_str)) {
        let Ok(next) = av2_chess::apply_move(&fen, uci) else { break };
        let key = Key::of_canonical_fen(&av2_chess::canonical_fen(&next)).to_hex();
        if key == start {
            break;
        }
        out.push((std::mem::replace(&mut fen, next), uci.to_string(), key));
    }
    out
}

/// The longest line [`mate_line`] walks.
const MATE_LINE_PLIES: usize = 80;

/// The moves from a solved position to mate, as `best_line`'s: the winner
/// plays the shortest win the tree has, the other side what lasts longest.
/// Every step has fewer plies to mate than the one before, so it ends.  A
/// position whose moves aren't stored goes on with the line that solved it.
/// Empty when nothing says how far the mate is.  A move of that line whose
/// position the tree doesn't have comes without a key.
fn mate_line(v: &dyn GraphRead, id: PosId) -> Vec<(String, String, String)> {
    let (status, black_first) = (v.core(id).status(), v.core(id).black_to_move());
    let key = |fen: &str| Key::of_canonical_fen(&av2_chess::canonical_fen(fen)).to_hex();
    let (mut at, mut fen, mut out, mut es) = (id, v.fen(id).unwrap_or_default(), Vec::new(), Vec::new());
    while out.len() < MATE_LINE_PLIES && !fen.is_empty() {
        let c = v.core(at);
        let winner = (status == av2_model::Status::BlackWin) == (black_first ^ (out.len() % 2 == 1));
        // A mate below that hasn't reached this position yet: the winner can
        // play it, a loser without a length may have a longer reply.
        let own = if winner { c.mate().or(Some(u16::MAX)) } else { c.mate() };
        let Some(left) = own.filter(|&m| m > 0 && !c.is_open()) else { break };
        es.clear();
        v.children(at, &mut es);
        let kids = es.iter().filter_map(|e| {
            let k = v.core(e.child);
            let m = k.mate().filter(|&m| m < left && k.status() == status)?;
            Some((m, e.mv == c.best_move, e))
        });
        let next = if winner { kids.min_by_key(|&(m, best, _)| (m, !best)) } else { kids.max_by_key(|&(m, best, _)| (m, best)) };
        if let Some((_, _, e)) = next {
            let Some(after) = v.fen(e.child) else { break };
            out.push((std::mem::replace(&mut fen, after), e.mv.to_uci(), String::new()));
            out.last_mut().unwrap().2 = key(&fen);
            at = e.child;
            continue;
        }
        let text = v.ext(at).filter(|x| !x.won_line.is_none()).and_then(|x| v.blob(x.won_line)).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        if text.split_whitespace().count() == usize::from(left) {
            for uci in text.split_whitespace() {
                let Ok(after) = av2_chess::apply_move(&fen, uci) else { break };
                let k = Some(key(&after)).filter(|k| StoreSite::lookup(v, k).is_some()).unwrap_or_default();
                out.push((std::mem::replace(&mut fen, after), uci.to_string(), k));
            }
        }
        break;
    }
    out
}

/// Those moves as links that carry the route on, numbered when the route
/// comes from the start position (`base`, its moves).  Without a key, no link.
fn next_steps(steps: &[(String, String, String)], base: Option<&[String]>) -> Vec<LineStep> {
    let mut route = base.unwrap_or_default().to_vec();
    steps
        .iter()
        .enumerate()
        .map(|(i, (fen, uci, key))| {
            let (white, full) = (fen.split(' ').nth(1) != Some("b"), route.len() / 2 + 1);
            let num = match (base.is_some(), white, i) {
                (true, true, _) => format!("{full}."),
                (true, false, 0) => format!("{full}..."),
                _ => String::new(),
            };
            route.push(uci.clone());
            let play = if base.is_some() { format!("?play={}", crate::format::query_value(&route.join(","))) } else { String::new() };
            let url = if key.is_empty() { String::new() } else { format!("/atomicdb/explore/{key}/{play}") };
            LineStep { num, san: san(fen, uci), uci: uci.clone(), key: key.clone(), url }
        })
        .collect()
}

/// The moves an open proof has here and the tree does not, with their mates:
/// the winner's among the wins as short, the loser's before the shorter ones.
fn add_proof_moves(rows: &mut Vec<ChildRow>, pack: &Pack, seen: &Seen) {
    let win = if pack.white_wins() { Status::WhiteWin } else { Status::BlackWin };
    for m in &seen.moves {
        if rows.iter().any(|r| r.uci == m.uci) {
            continue;
        }
        let n = m.length + u32::from(seen.winner_to_move);
        let row = ChildRow {
            uci: m.uci.clone(),
            san: m.san.clone(),
            status: win,
            closure: Some("SOLVE".into()),
            // As the rows of the tree: 2n - 1 for a mate in n.
            mate_plies: (pack.tablebases == 0).then_some((2 * n).saturating_sub(1)),
            outside: true,
            ..Default::default()
        };
        let before = |r: &ChildRow| match (seen.winner_to_move, r.status == win) {
            (true, true) => r.mate_plies.is_some_and(|p| row.mate_plies.is_none_or(|q| p <= q)),
            (true, false) => false,
            (false, true) => r.mate_plies >= row.mate_plies,
            (false, false) => true,
        };
        let at = rows.iter().position(|r| !before(r)).unwrap_or(rows.len());
        rows.insert(at, row);
    }
}

/// Closed by a provari proof, its own or one above it.
fn in_provari(c: &av2_model::Core) -> bool {
    c.closure() == av2_model::Closure::Solve && c.proof() == av2_model::record::Proof::Provari
}

/// Positions looked at above one for the proof it is part of.
const PROOF_CLIMB: usize = 4_000;

impl StoreSite {
    /// The open campaign with the most votes in the last seven days.  One
    /// vote is its author's own; the list is most voted first, so a tie goes
    /// to the more voted one.
    fn campaign_trending(&self, waiting: &[CampaignRow]) -> Option<(CampaignRow, u64)> {
        let week = self.meta.as_ref()?.campaign_votes_since(now_ms() - 7 * 86_400_000).unwrap_or_default();
        waiting
            .iter()
            .filter_map(|c| Some((c, *week.get(&c.id)?)))
            .filter(|&(_, n)| n >= 2)
            .rev()
            .max_by_key(|&(_, n)| n)
            .map(|(c, n)| (c.clone(), n))
    }

    /// The home page's openings in the tree with their values now, best for
    /// White first.
    fn main_openings(&self) -> Vec<MainOpening> {
        let mut rows = self.reader.read(|v| {
            let one = |&(name, play, line): &(&str, &str, &str)| -> Option<MainOpening> {
                let mut fen = av2_chess::start_fen();
                for mv in play.split(',') {
                    fen = av2_chess::apply_move(&fen, mv).ok()?;
                }
                let key = Key::of_canonical_fen(&fen).to_hex();
                let c = v.core(Self::lookup(v, &key)?);
                Some(MainOpening {
                    key,
                    fen,
                    name: name.into(),
                    play: play.into(),
                    line: line.into(),
                    value: av2_view::roots::value_of(c.status(), c.backed().map(i32::from), c.eval().map(i32::from)),
                    status: c.status().into(),
                })
            };
            let mut rows: Vec<MainOpening> = MAIN_OPENINGS.iter().filter_map(one).collect();
            rows.sort_by_key(|o| std::cmp::Reverse(o.value));
            rows
        });
        // The best one stands over the big board, which names every position by
        // its opening: "2N" became "Two Knights" on the way back to it (torom).
        if let Some(o) = rows.first_mut()
            && let Some(name) = self.opening_name(&o.key)
        {
            o.name = name;
        }
        rows
    }

    pub fn new(reader: av2_store::Reader, proofs: Option<av2_proof::SharedProofs>, queue: Option<SharedQueue>) -> StoreSite {
        StoreSite {
            reader,
            proofs,
            queue,
            meta: None,
            rest: None,
            claims: None,
            names: None,
            names_epoch: None,
            min_votes: NAME_REVIEW_MIN_VOTES,
            catalogue: Arc::new(Vec::new()),
            live: live::Live::default(),
            background: true,
            labels: Default::default(),
            places: Default::default(),
            looks: None,
            quick: None,
            map_days: None,
            endings: None,
            notes: None,
            proved: Default::default(),
            packs: None,
        }
    }

    /// The names epoch (`NamesEpoch`): explorer, home and roots pages are
    /// rebuilt when a name decision lands, v1's `invalidate_names`.
    pub fn with_names_epoch(mut self, epoch: NamesEpoch) -> StoreSite {
        self.names_epoch = Some(epoch);
        self
    }

    /// v1 `name_votes.min_votes()`: `ATOMICDB_NAME_REVIEW_MIN_VOTES`, at least 1.
    pub fn with_min_votes(mut self, min_votes: u32) -> StoreSite {
        self.min_votes = min_votes.max(1);
        self
    }

    /// Where the server counts what the quick look found today.
    pub fn with_looks(mut self, file: std::path::PathBuf) -> StoreSite {
        self.looks = Some(file);
        self
    }

    /// What the quick looks saw of the moves nobody searched.
    pub fn with_quick_looks(mut self, looks: Arc<av2_store::looks::Looks>) -> StoreSite {
        self.quick = Some(looks);
        self
    }

    /// What a quick look saw of a move, for the side that plays it, on the
    /// scale of the scores.
    fn quick_look(&self, child: PosId, white_moves: bool) -> Option<i32> {
        use crate::pages::explore::{MATE_BASE, TB_LOW};
        let v = match self.quick.as_ref()?.get(child.0)? {
            av2_store::looks::Look::Eval(cp) => i32::from(cp).clamp(1 - TB_LOW, TB_LOW - 1),
            av2_store::looks::Look::Mate(m) => {
                // The move itself is one more for the side that mates with it.
                let n = i32::from(m.unsigned_abs()) + i32::from((m > 0) == white_moves);
                i32::from(m.signum()) * (MATE_BASE - n.min(499))
            }
        };
        Some(if white_moves { v } else { -v })
    }

    /// The proof cache (math_god, 31-Dec-2026), and the tables that a proof
    /// may end in.
    pub fn with_proof_cache(mut self, packs: Arc<Packs>, tables: Option<Arc<ProofTables>>) -> StoreSite {
        self.packs = Some((packs, tables));
        self
    }

    /// The finished tables of endings, for `endgames/`.
    pub fn with_endings(mut self, endings: av2_tb::endings::Endings) -> StoreSite {
        self.endings = Some(endings);
        self
    }

    /// Where the conquest map keeps a file a day.
    pub fn with_map_days(mut self, dir: std::path::PathBuf) -> StoreSite {
        self.map_days = Some(crate::conquest::Days::new(dir));
        self
    }

    /// Mates the quick look found today (UTC).
    fn looked_mates(&self) -> u64 {
        let read = || -> Option<u64> {
            let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(self.looks.as_ref()?).ok()?).ok()?;
            (v["day"].as_str()? == &crate::time::iso_minutes(now_ms() / 1000)[..10]).then(|| v["mates"].as_u64()).flatten()
        };
        read().unwrap_or(0)
    }

    /// The opening catalogue's entries in order (`catalogue_entries` of
    /// `atomic_openings_v1.json`), for the roots page's openings table.
    pub fn with_catalogue(mut self, entries: Vec<CatalogueEntry>) -> StoreSite {
        self.catalogue = Arc::new(entries);
        self
    }

    /// Answer what has no source yet from sample data (development, tests).
    pub fn with_fixture(mut self, rest: FixtureSite) -> StoreSite {
        self.rest = Some(rest);
        self
    }

    /// Name positions from `names` (the explorer's opening, the opening of
    /// a waiting request's line).
    pub fn with_names(mut self, names: Names) -> StoreSite {
        self.names = Some(names);
        self
    }

    /// v1 `_named_right_here`: the community name in force, else the
    /// catalogue's unless an approver hid it; the fixture's without names.
    pub(crate) fn opening_name(&self, key: &str) -> Option<String> {
        use av2_view::openings::OpeningNames;
        let Some(names) = &self.names else { return self.rest(|f| f.opening_of(key)) };
        let cat = names();
        if let Some(c) = av2_view::openings::in_force(&*cat, key) {
            return Some(c.name.clone());
        }
        if cat.hidden(key) { None } else { cat.catalog_name(key).map(str::to_string) }
    }

    /// v1 `explore`'s `opening` (`_navigation_opening` +
    /// `_route_community_opening`): the position's own name, else the name
    /// of the deepest named position of the page's route (the validated
    /// `?play=` or the canonical line from the start position: `line`, one
    /// `(fen, uci, child key)` per ply), so the name stays on every page of
    /// the opening and not only on the named position.  An inherited name
    /// links to the position that bears it, along the route up to its ply
    /// (v1 `_opening_name_url`).  Without a route from the start position,
    /// only the position's own name (v1's exact lookup).
    fn route_opening(&self, key: &str, line: Option<&[(String, String, String)]>) -> Option<Opening> {
        let own = |name| Opening { name, position_key: Some(key.to_string()), ..Default::default() };
        if let Some(name) = self.opening_name(key) {
            return Some(own(name));
        }
        let line = line?;
        let root = self.root_key();
        // keys[i] is the position after i plies of the route.
        let keys: Vec<&str> = std::iter::once(root.as_str()).chain(line.iter().map(|s| s.2.as_str())).collect();
        let (ply, named) = keys.iter().enumerate().rev().skip(1).find_map(|(i, k)| self.opening_name(k).map(|n| (i, n)))?;
        let ucis: Vec<String> = line[..ply].iter().map(|s| s.1.clone()).collect();
        let url = if ucis.is_empty() {
            format!("/atomicdb/explore/{}/", keys[ply])
        } else {
            format!("/atomicdb/explore/{}/?play={}", keys[ply], crate::pages::shell::play_param(&ucis))
        };
        Some(Opening { name: named, position_key: Some(keys[ply].to_string()), url: Some(url), ..Default::default() })
    }

    /// The names in force now: the catalogue (with its reference lines,
    /// from `with_names`) and the projection's community layer and hides.
    fn names_now(&self, m: &MetaReader) -> Option<(av2_view::openings::Catalog, av2_projection::query::CommunityNames)> {
        use av2_view::openings::{Catalog, CommunityName};
        let mut cat = self
            .names
            .as_ref()
            .map(|n| {
                let c = n();
                Catalog { names: c.names.clone(), lines: c.lines.clone(), ..Catalog::default() }
            })
            .unwrap_or_default();
        let community = m.community_names().ok()?;
        for (k, e) in &community.names {
            cat.community.insert(k.clone(), CommunityName::from_v1(&e.name, &e.kind, &e.suggested_by));
        }
        cat.hidden = community.hidden.keys().cloned().collect();
        Some((cat, community))
    }

    /// v1 `name_vote_views.votes` from the projection.
    fn name_votes_from(&self, m: &MetaReader, voter: Option<&str>) -> Option<NameVotes> {
        use av2_view::openings::OpeningNames;
        let (cat, _) = self.names_now(m)?;
        // `name_votes.current_names`: the catalogue's names not hidden, and
        // the community names in force.
        let mut current: std::collections::BTreeMap<String, String> =
            cat.names.iter().filter(|(k, _)| !cat.hidden(k)).map(|(k, n)| (k.clone(), n.clone())).collect();
        for k in cat.community.keys() {
            if let Some(e) = av2_view::openings::in_force(&cat, k) {
                current.insert(k.clone(), e.name.clone());
            }
        }
        let shown = |k: &str, n: &str| current.get(k).is_some_and(|c| c == n);
        let votes = m.name_tallies().ok()?.into_iter().filter(|((k, n), _)| shown(k, n)).map(|((k, _), t)| (k, t)).collect();
        let mine = match voter {
            Some(v) => m
                .name_votes_of(v)
                .ok()?
                .into_iter()
                .filter(|(k, n, _)| shown(k, n))
                .map(|(k, _, value)| (k, if value > 0 { "up" } else { "down" }.to_string()))
                .collect(),
            None => Default::default(),
        };
        let under_review = m
            .open_flag_rows()
            .ok()?
            .into_iter()
            .filter(|f| shown(&f.key, &f.name))
            .map(|f| (f.key, poll_url(&f.discord_message_id)))
            .collect();
        Some(NameVotes { votes, mine, under_review, min_votes: self.min_votes })
    }

    /// The moderation page from the projection (`SiteRead::suggestions`).
    fn moderation(&self, m: &MetaReader) -> Option<SuggestionsView> {
        use av2_view::openings::OpeningNames;
        // v1 `views.SUGGESTION_MODERATION_PAGE`, the history's 20,
        // `name_vote_views.FLAGS_SHOWN`, `HIDDEN_SHOWN`, `ROUTES_SHOWN`.
        const PENDING: usize = 100;
        const HISTORY: usize = 20;
        const FLAGS: usize = 100;
        const HIDDEN: usize = 100;
        const ROUTES: usize = 200;
        let (cat, community) = self.names_now(m)?;
        let current = |key: &str| current_name(&cat, key);
        let (pending, resolved) = m.moderation_suggestions(PENDING, HISTORY).ok()?;
        let all = m.all_descriptions().ok()?;
        let shown: std::collections::HashMap<&str, &str> =
            all.iter().filter(|(d, _)| d.status == "APPROVED").map(|(d, _)| (d.key.as_str(), d.text.as_str())).collect();
        let described = |status: &str| -> Vec<DescriptionItem> {
            let rows = all.iter().filter(|(d, _)| d.status == status).map(|(d, ip)| DescriptionItem {
                id: d.id,
                key: d.key.clone(),
                name: current(&d.key).0.unwrap_or_default(),
                text: d.text.clone(),
                link: d.link.clone(),
                replaces: if status == "PENDING" {
                    shown.get(d.key.as_str()).copied().unwrap_or_default().to_string()
                } else {
                    String::new()
                },
                suggested_by: d.suggested_by.clone(),
                ip: ip.clone(),
                at: d.resolved_at.unwrap_or(d.created) / 1000,
                by: d.resolved_by.clone(),
            });
            rows.collect()
        };
        let (descriptions, mut in_force) = (described("PENDING"), described("APPROVED"));
        in_force.sort_by_key(|d| std::cmp::Reverse(d.at));
        let flags_all = m.open_flag_rows().ok()?;
        let routes = m.routes().ok()?;
        let tallies = m.name_tallies().ok()?;
        let declared: av2_view::routes::Declared =
            routes.iter().map(|r| (r.key.clone(), r.line.split(',').filter(|u| !u.is_empty()).map(str::to_string).collect())).collect();
        let names: &dyn OpeningNames = &cat;
        let labels = |v: &dyn GraphRead, key: &str| -> (String, String) {
            Self::lookup(v, key)
                .and_then(|id| av2_view::lineage::line_reading(v, id, av2_view::lineage::PREVIEW_PLIES, Some(names)))
                .map(|r| (r.preview, r.full))
                .unwrap_or_default()
        };
        let secs = |ms: i64| ms / 1000;
        Some(self.reader.read(|v| {
            let item = |(r, ip): &(av2_projection::query::SuggestionRow, String), live: bool| {
                // The moves the suggestion came with; else those of the links to
                // the name; else the order the tree reached the position in.
                let line_san = if r.line.is_empty() { String::new() } else { san_text(&r.line) };
                let line = if line_san.is_empty() {
                    av2_view::routes::route_for(&r.key, cat.lines.get(&r.key).map_or(&[][..], Vec::as_slice), &declared).unwrap_or_default()
                } else {
                    r.line.split(',').map(str::to_string).collect()
                };
                let (preview, full) = match san_text(&line.join(",")) {
                    s if line.is_empty() || s.is_empty() => labels(v, &r.key),
                    s => (s.clone(), s),
                };
                let url = match av2_view::routes::openable(v, &[(r.key.clone(), line)]).get(&r.key) {
                    Some(l) => av2_view::routes::explore_url(&r.key, Some(l)),
                    None => String::new(),
                };
                let mut drifted = String::new();
                // The "current" of the row is the name when it was proposed:
                // a pending EDIT or HIDE whose name moved says so.
                if live && (r.kind == "EDIT" || r.kind == "HIDE") {
                    let now = current(&r.key).0;
                    if now.as_deref().unwrap_or("") != r.previous_name {
                        drifted = now.unwrap_or_else(|| "(no name)".into());
                    }
                }
                SuggestionItem {
                    id: r.id,
                    kind: r.kind.clone(),
                    proposed_name: r.proposed_name.clone(),
                    previous_name: r.previous_name.clone(),
                    comment: r.comment.clone(),
                    suggested_by: r.suggested_by.clone(),
                    ip: ip.clone(),
                    created: secs(r.created),
                    status: r.status.clone(),
                    resolved_by: r.resolved_by.clone(),
                    resolved_at: r.resolved_at.map(secs),
                    key: r.key.clone(),
                    san: if preview.is_empty() { "start position".into() } else { preview },
                    full: if full.is_empty() { "start position".into() } else { full },
                    drifted,
                    line_san,
                    url,
                }
            };
            // `flags_context`: the shown name's tallies, most decided first.
            let mut flags: Vec<FlagItem> = flags_all
                .iter()
                .take(FLAGS)
                .map(|f| {
                    let (name, community) = current(&f.key);
                    let (up, down) = name.as_ref().and_then(|n| tallies.get(&(f.key.clone(), n.clone()))).copied().unwrap_or((0, 0));
                    let (preview, full) = labels(v, &f.key);
                    let catalogue = cat.catalog_name(&f.key).unwrap_or("").to_string();
                    FlagItem {
                        id: f.id,
                        name: f.name.clone(),
                        named_by: f.named_by.clone(),
                        community,
                        can_restore: community && !catalogue.is_empty() && Some(&catalogue) != name.as_ref(),
                        can_remove: community,
                        can_hide: name.is_some(),
                        catalogue,
                        key: f.key.clone(),
                        url: av2_view::routes::name_url(&f.key, &cat, &declared),
                        san: if preview.is_empty() { f.key.chars().take(12).collect() } else { preview },
                        full,
                        up,
                        down,
                        flagged_at: secs(f.flagged_at),
                        poll_url: if f.discord_message_id.is_empty() { String::new() } else { poll_url(&f.discord_message_id) },
                        post_error: f.post_error.clone(),
                        post_attempts: f.post_attempts.max(0) as u32,
                    }
                })
                .collect();
            flags.sort_by_key(|f| (-(f.down as i64 - f.up as i64), f.flagged_at));
            // `hidden_context`: newest first, undated last.
            let mut hidden: Vec<(&String, &av2_projection::query::HiddenEntry)> = community.hidden.iter().collect();
            hidden
                .sort_by(|a, b| (b.1.approved_at.is_some(), b.1.approved_at, b.0).cmp(&(a.1.approved_at.is_some(), a.1.approved_at, a.0)));
            let hidden_items = hidden
                .iter()
                .take(HIDDEN)
                .map(|(k, h)| {
                    let (preview, full) = labels(v, k);
                    HiddenItem {
                        key: (*k).clone(),
                        name: h.previous.clone(),
                        by: h.approved_by.clone(),
                        at: h.approved_at.map(secs),
                        san: if preview.is_empty() { k.chars().take(12).collect() } else { preview },
                        full,
                    }
                })
                .collect();
            // `routes_context`: newest first.
            let mut by_date: Vec<&av2_projection::query::Route> = routes.iter().collect();
            by_date.sort_by_key(|r| std::cmp::Reverse(r.set_at));
            let route_items = by_date
                .iter()
                .take(ROUTES)
                .map(|r| {
                    let line: Vec<String> = r.line.split(',').map(str::to_string).collect();
                    RouteItem {
                        key: r.key.clone(),
                        name: current(&r.key).0.unwrap_or_default(),
                        line_san: if r.line_san.is_empty() { r.line.clone() } else { r.line_san.clone() },
                        url: av2_view::routes::explore_url(&r.key, Some(&line)),
                        by: r.set_by.clone(),
                        at: Some(secs(r.set_at)),
                    }
                })
                .collect();
            SuggestionsView {
                pending: pending.iter().map(|r| item(r, true)).collect(),
                pending_total: m.pending_suggestions_count().unwrap_or(pending.len() as u64),
                descriptions: descriptions.clone(),
                described: in_force.clone(),
                history: resolved.iter().map(|r| item(r, false)).collect(),
                flags_total: flags_all.len() as u64,
                flags,
                flag_min_votes: self.min_votes,
                hidden_total: community.hidden.len() as u64,
                hidden: hidden_items,
                routes_total: routes.len() as u64,
                routes: route_items,
                name_max: 80,
            }
        }))
    }

    /// `f` of the fixture, or the empty value without one.
    fn rest<T: Default>(&self, f: impl FnOnce(&FixtureSite) -> T) -> T {
        self.rest.as_ref().map(f).unwrap_or_default()
    }

    /// Read open claims from `claims` (unset: no row carries a claim mark).
    pub fn with_claims(mut self, claims: OpenClaims) -> StoreSite {
        self.claims = Some(claims);
        self
    }

    /// Read the relational pages from the projection.
    pub fn with_meta(mut self, meta: Arc<MetaReader>) -> StoreSite {
        self.meta = Some(meta);
        self
    }

    /// v1 `_suggest_pending_context` for an account: its newest PENDING
    /// suggestion on `key`, `(name, comment, move order)`.  The move order is
    /// given as v1's fallback, the UCI moves joined by spaces (the SAN form,
    /// `opening_routes.san_text`, is not ported yet).
    fn pending_suggestion(&self, key: &str, user: &str) -> Option<(String, String, String)> {
        let rows = self.meta.as_ref()?.suggestions("PENDING", 1000, false).ok()?;
        rows.into_iter()
            .filter(|r| r.key == key && r.suggested_by == user)
            .max_by_key(|r| (r.created, r.id))
            .map(|r| (r.proposed_name, r.comment, r.line.split(',').filter(|m| !m.is_empty()).collect::<Vec<_>>().join(" ")))
    }

    pub(crate) fn lookup(v: &dyn GraphRead, key: &str) -> Option<PosId> {
        let k = Key::from_hex(key).ok()?;
        let id = v.lookup(&k.fingerprint())?;
        // The fingerprint is 96 bits: confirm the hit on the full key.
        (Key::of_canonical_fen(&v.fen(id)?) == k).then_some(id)
    }

    /// The uploaded proof of a position.
    fn proof_of(&self, key: &str) -> Option<ProofFile> {
        let e = self.meta.as_ref()?.accepted_proof(key).ok().flatten()?;
        let number = |k: &str| e.payload.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
        let opens = self.packs.as_ref().is_some_and(|(p, _)| Self::proof_blob(&e).is_ok_and(|b| p.get(b).is_none()));
        Some(ProofFile { bytes: number("bytes"), positions: number("positions"), opens })
    }

    /// The stored proof of an upload, or why the site cannot open it.
    fn proof_blob(e: &av2_projection::query::Event) -> Result<u64, &'static str> {
        let number = |k: &str| e.payload.get(k).and_then(|v| v.as_u64());
        if number("won_positions").max(number("positions")).unwrap_or(0) > PROOF_OPENS_MOST {
            return Err("This proof is too large to open here.");
        }
        if number("tablebases").unwrap_or(0) > 6 {
            // The walk reads Syzygy tables, and there are none with more pieces.
            return Err("This proof ends in our own tables of pawn endings, and the site cannot open those yet.");
        }
        number("proof_blob").ok_or("There is no proof of this position.")
    }

    /// The nearest uploaded proof above `id` that goes through it: a proof has
    /// every reply of the loser and one move of the winner, the best one.
    fn proof_above(&self, id: PosId) -> Option<ProofAbove> {
        let seen = self.proved.read().unwrap_or_else(|e| e.into_inner()).0;
        let new = self.meta.as_ref()?.accepted_proof_keys(seen).ok()?;
        if let Some(last) = new.iter().map(|e| e.0).max() {
            let ids = self.reader.read(|v| new.iter().filter_map(|(_, k)| Self::lookup(v, k)).collect::<Vec<_>>());
            let mut proved = self.proved.write().unwrap_or_else(|e| e.into_inner());
            proved.0 = proved.0.max(last);
            proved.1.extend(ids);
        }
        let proved = self.proved.read().unwrap_or_else(|e| e.into_inner());
        let proved = &proved.1;
        let (key, plies) = self.reader.read(|v| {
            let win = v.core(id).status();
            let (mut seen, mut level) = (std::collections::HashSet::from([id]), vec![id]);
            let (mut ps, mut es) = (Vec::new(), Vec::new());
            let (mut plies, mut looked) = (0, 0);
            while !level.is_empty() {
                plies += 1;
                let mut next = Vec::new();
                for at in level {
                    ps.clear();
                    v.parents(at, &mut ps);
                    for &p in &ps {
                        looked += 1;
                        if looked > PROOF_CLIMB {
                            return None;
                        }
                        let c = v.core(p);
                        if c.status() != win || !in_provari(&c) || seen.contains(&p) {
                            continue;
                        }
                        if (win == av2_model::Status::BlackWin) == c.black_to_move() {
                            es.clear();
                            v.children(p, &mut es);
                            if !es.iter().any(|e| e.child == at && e.mv == c.best_move) {
                                continue;
                            }
                        }
                        if proved.contains(&p) {
                            return Some((Key::of_canonical_fen(&v.fen(p)?).to_hex(), plies));
                        }
                        seen.insert(p);
                        next.push(p);
                    }
                }
                level = next;
            }
            None
        })?;
        Some(ProofAbove { file: self.proof_of(&key)?, key, plies })
    }

    fn read_raw(&self, key: &str, route: &[String]) -> Option<Raw> {
        let root = av2_chess::root_key().to_hex();
        let queue = self.queue.as_ref().and_then(|q| q.read().ok());
        self.reader.read(|v| {
            let id = Self::lookup(v, key)?;
            let core = v.core(id);
            let ext = av2_rules::read::ext_of(v, id);
            // v1 `explore`: the active route is the validated `?play=`, or
            // else the canonical line when it starts at the start position
            // (`_canonical_route`); the rows are valued on it and the moves
            // back onto it are blocked.
            let explicit = Self::lookup(v, &root)
                .and_then(|r| av2_view::explorer::route_from(v, r, route).ok())
                .filter(|ids| ids.last() == Some(&id) && !route.is_empty());
            let lineage =
                if explicit.is_none() { av2_view::lineage::best_line_to_root(v, id, av2_view::lineage::EXPLORER_LINE_PLIES) } else { None };
            let route_ids: Option<Vec<PosId>> = explicit.clone().or_else(|| {
                let l = lineage.as_ref().filter(|l| l.from_root())?;
                Some(std::iter::once(l.top).chain(l.steps.iter().map(|s| s.1)).collect())
            });
            let src =
                SiteSource { g: v, proofs: self.proofs.as_ref(), queue: queue.as_ref().map(|q| &q.state), claims: self.claims.as_ref() };
            let table =
                av2_view::explorer::explorer_table(&src, id, route_ids.as_deref(), None, &mut av2_view::lines::LineBudget::default());
            let white_moves = !core.black_to_move();
            let mut edges = Vec::new();
            if white_moves || self.quick.is_some() {
                v.children(id, &mut edges);
            }
            let looks = edges
                .iter()
                .filter(|e| v.core(e.child).is_open())
                .filter_map(|e| Some((e.mv.to_uci(), self.quick_look(e.child, white_moves)?)))
                .collect();
            edges.retain(|_| white_moves);
            let held_moves = edges.iter().filter_map(|e| Some((e.mv.to_uci(), held_at(v, e.child)?))).collect();
            let mut ps = Vec::new();
            v.parents(id, &mut ps);
            let mut parents = Vec::new();
            for p in ps.into_iter().take(MAX_PARENTS) {
                let mut pe = Vec::new();
                v.children(p, &mut pe);
                if let Some(e) = pe.iter().find(|e| e.child == id) {
                    parents.push((p, e.mv.to_uci(), v.core(p), v.fen(p).unwrap_or_default()));
                }
            }
            // The route counts only if it leads here from the start position.
            let line = (|| {
                let mut at = Self::lookup(v, &root)?;
                let mut steps = Vec::new();
                for uci in route {
                    let fen = v.fen(at)?;
                    let mut es = Vec::new();
                    v.children(at, &mut es);
                    let e = es.iter().find(|e| &e.mv.to_uci() == uci)?;
                    steps.push((fen, uci.clone(), Key::of_canonical_fen(&v.fen(e.child)?).to_hex()));
                    at = e.child;
                }
                (at == id).then_some(steps)
            })()
            .filter(|_| explicit.is_some());
            // Without a route that leads here: the canonical line, or, when
            // the search back cannot reach the start position (a position
            // spawned by FEN, or a deep one past the search's ceilings), the
            // part of the history it did find, shown after "…" as v1 did
            // (math_god, midbored, 18-Dec-2026).
            let mut line_top = None;
            let line = line.or_else(|| {
                let l = lineage.as_ref().filter(|l| !l.steps.is_empty())?;
                let mut at = l.top;
                let mut steps = Vec::new();
                for (k, (mv, child)) in l.keys.iter().zip(&l.steps) {
                    steps.push((v.fen(at)?, mv.to_uci(), k.clone()));
                    at = *child;
                }
                if !l.from_root() {
                    line_top = Some(l.top_key.clone());
                }
                Some(steps)
            });
            let analysis = (!ext.analysis.is_none()).then(|| v.blob(ext.analysis)).flatten();
            let best = if core.is_open() { best_line(v, id, table.arrow.as_deref()) } else { vec![] };
            Some(Raw {
                id,
                fen: v.fen(id)?,
                core,
                limit: limit_of(&core, analysis.as_deref()).map(|l| crate::read::Limit { cp: v.of_search(id, l.cp as i16).into(), ..l }),
                divided: (v.of_search(id, 6_000) != 6_000).then(|| self.reader.old_counts()),
                analysis,
                won_line: (!ext.won_line.is_none()).then(|| v.blob(ext.won_line)).flatten(),
                ext,
                table,
                held: held_at(v, id),
                held_moves,
                looks,
                parents,
                line,
                line_top,
                best,
            })
        })
    }

    pub(crate) fn queue_read<R>(&self, f: impl FnOnce(&QueueState) -> R) -> Option<R> {
        let q = self.queue.as_ref()?.read().ok()?;
        Some(f(&q.state))
    }

    /// The accounts with "Discreet requests" on (jean_heibig, 21-Dec-2026);
    /// empty without a projection.
    pub(crate) fn discreet_set(&self) -> std::collections::HashSet<String> {
        self.meta.as_ref().and_then(|m| m.discreet_accounts().ok()).unwrap_or_default()
    }

    /// Has `user` turned "Discreet requests" on?
    fn is_discreet(&self, user: &str) -> bool {
        !user.is_empty() && self.meta.as_ref().is_some_and(|m| m.discreet(user).unwrap_or(false))
    }

    /// v1 `contributors._queue_rows` / `present_queue` rows, in one store
    /// snapshot: each line labelled ([`label`]), the waiting rows' place
    /// from the queue copy (`queue_ahead_pair` + 1), the opening of each line
    /// from `names` (empty without them).
    fn present_lists(
        &self,
        lists: &av2_projection::query::QueueLists,
        now_ms: i64,
    ) -> (Vec<ProfileTask>, Vec<ProfileTask>, Vec<ProfileTask>) {
        let now = now_ms / 1000;
        let ago = |ms: Option<i64>| ms.map(|t| crate::time::ago(t / 1000, now)).unwrap_or_default();
        let rows = lists.leased.iter().chain(&lists.pending).chain(&lists.done);
        self.label_ahead(&rows.map(|t| (t.key.as_deref().unwrap_or(""), t.route.as_str())).collect::<Vec<_>>());
        self.reader.read(|v| {
            let q = self.queue.as_ref().and_then(|q| q.read().ok());
            let env = av2_queue::GraphEnv::new(v);
            let base = |t: &av2_projection::query::TaskRow| {
                let key = t.key.clone().unwrap_or_default();
                let l = self.label_cached(v, &key, &t.route, "the start position");
                ProfileTask {
                    key,
                    play: l.play,
                    san: l.san,
                    full: l.full,
                    opening: l.opening,
                    budget: t.budget_nodes,
                    task_id: t.id,
                    ..Default::default()
                }
            };
            // The places from the shared cache (one merge per 20 s at most,
            // never for a list with nothing waiting).
            let places = q.as_ref().filter(|_| !lists.pending.is_empty()).and_then(|q| {
                self.places.get(now_ms, || q.state.queue_places(now_ms, &env)).map(|p| (p.served_since(&q.state, now_ms), p))
            });
            let ahead = |id: u64| places.as_ref().and_then(|(since, p)| p.ahead(id, *since));
            let leased = lists
                .leased
                .iter()
                .map(|t| ProfileTask {
                    // With its account when the name does not carry it.
                    machine: av2_queue::machine_label(
                        &t.machine,
                        q.as_ref().and_then(|q| q.state.task(t.id).and_then(|task| q.state.lease_account(task))),
                    ),
                    since: ago(t.leased_at),
                    quiet: t.quiet(now_ms),
                    eta_secs: q.as_ref().and_then(|q| q.state.task(t.id).and_then(|task| q.state.run_estimate(task, now_ms))),
                    ..base(t)
                })
                .collect();
            let pending = lists
                .pending
                .iter()
                .map(|t| ProfileTask {
                    place: ahead(t.id).map(|a| a as u32 + 1),
                    when: ago(Some(t.request_time())),
                    backers: t.backers,
                    background: t.background,
                    ..base(t)
                })
                .collect();
            let done = lists.done.iter().map(|t| ProfileTask { nodes: t.nodes_searched, when: ago(t.completed), ..base(t) }).collect();
            (leased, pending, done)
        })
    }
}

fn notice_prefs(p: av2_projection::query::NoticePrefs) -> NoticePrefs {
    NoticePrefs {
        mate: p.mate,
        eval: p.eval,
        eval_cp: p.eval_cp,
        batch: p.batch,
        single: p.single,
        workers: p.workers,
        mate_min: p.mate_min,
    }
}

/// The position a route (comma-separated UCI from the start) ends on.
fn route_end(route: &str) -> Option<String> {
    let mut fen = av2_chess::start_fen();
    for uci in route.split(',').filter(|_| !route.is_empty()) {
        fen = av2_chess::apply_move(&fen, uci).ok()?;
    }
    (!route.is_empty()).then(|| av2_chess::key_of(&fen).to_hex())
}

/// A stored status word.
fn status_word(s: &str) -> Status {
    match s {
        "WHITE_WIN" => Status::WhiteWin,
        "BLACK_WIN" => Status::BlackWin,
        "DRAW" => Status::Draw,
        _ => Status::Unknown,
    }
}

/// The headline value of a position, from White's side.
pub(crate) fn core_value(c: &av2_model::Core) -> Option<i32> {
    av2_view::roots::value_of(c.status(), c.backed().map(i32::from), c.eval().map(i32::from))
}

/// A notice in words, without its line.
fn notice_text(n: &av2_projection::query::Notice) -> String {
    let cp = |v: Option<i32>| av2_view::roots::value_text(v, av2_model::Status::Unknown);
    let many = crate::format::thousands(n.count);
    match (n.kind.as_str(), n.status.as_str()) {
        ("mate", _) if n.count > 1 => format!("{many} positions solved"),
        ("eval", _) if n.count > 1 => format!("{many} evals moved"),
        ("single", _) if n.count > 1 => format!("{many} analyses are ready"),
        ("mate", "WHITE_WIN") => "White wins".into(),
        ("mate", "BLACK_WIN") => "Black wins".into(),
        ("mate", _) => "Draw".into(),
        ("eval", _) => format!("{} \u{2192} {}", cp(n.before), cp(n.after)),
        ("batch", _) => format!("{many} analyses are ready"),
        ("sweep", "solved") => "Sweep done, the position is solved".into(),
        ("sweep", state) => {
            let solved = crate::format::thousands(n.after.unwrap_or(0).max(0) as u64);
            let head = if state == "cap" { "Sweep used all its requests" } else { "Sweep done" };
            format!("{head}: {many} search{}, {solved} solved", if n.count == 1 { "" } else { "es" })
        }
        ("workers", name) => {
            let on = if name.is_empty() { format!("{many} computers") } else { name.into() };
            // Every one with an old net: it gets no search until it is updated.
            let why = match n.after {
                Some(1) => ": please update them",
                Some(2) => ". On a Mac, use the browser for now",
                _ => "",
            };
            format!("Your workers on {on} stopped{why}")
        }
        _ => "Ready".into(),
    }
}

/// v1 `views.MILESTONES_SHOWN`.
const MILESTONES_SHOWN: usize = 50;
/// v1 `views.HOME_PROPOSED_CAMPAIGNS`.
const HOME_PROPOSED_CAMPAIGNS: usize = 6;

/// One proof upload in words (`av2_closure::provari` and the server's check
/// write the payload); the position's line is added by the caller.
fn proof_upload(e: &av2_projection::query::Event) -> ProofUpload {
    let text = |k: &str| e.payload.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let number = |k: &str| e.payload.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
    let accepted = e.kind == "PROVARI_ACCEPTED";
    let words = if accepted {
        let side = if text("attacker") == "BLACK" { "Black" } else { "White" };
        let mate = match (number("tablebases"), number("moves")) {
            (0, n) if n > 0 => format!(", mate in at most {n} move{}", if n == 1 { "" } else { "s" }),
            _ => ", with the tablebases".to_string(),
        };
        match text("outcome") {
            "closed" => format!("The position closed: {side} wins{mate}."),
            "improved" => format!("The position was closed already, and now has a shorter mate: {side} wins{mate}."),
            _ => format!("Correct ({side} wins{mate}), but the position already had a result that is as good."),
        }
    } else {
        text("reason").to_string()
    };
    let some = |k: &str| Some(number(k)).filter(|n| accepted && *n > 0);
    ProofUpload {
        id: e.id,
        ts: e.ts / 1000,
        user: text("account").to_string(),
        key: e.key.clone().or_else(|| Some(text("key").to_string())).filter(|k| !k.is_empty()),
        accepted,
        mate: some("moves").filter(|_| number("tablebases") == 0),
        size: some("positions"),
        text: words,
        ..Default::default()
    }
}

/// v1 `_friendly_events` for one event, in words: the result and how it was
/// found, `Campaign <n> solved: <result>` (no line), else the kind; the line
/// of the payload's `key` labelled (`_line_labels`).
fn milestone(v: &dyn GraphRead, e: &av2_projection::query::Event) -> Milestone {
    let field = |k: &str| match e.payload.get(k) {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Null) => "None".into(),
        None => "?".into(),
        Some(other) => other.to_string(),
    };
    let mut key = e.payload.get("key").and_then(|k| k.as_str()).unwrap_or("").to_string();
    let (san, full) = if key.is_empty() {
        (String::new(), String::new())
    } else {
        StoreSite::lookup(v, &key).map(|id| av2_view::lineage::line_labels(v, id, av2_view::lineage::PREVIEW_PLIES)).unwrap_or_default()
    };
    let text = match e.kind.as_str() {
        "NODE_CLOSED" => crate::format::result_words(&field("status")).to_string(),
        "CAMPAIGN_CLOSED" => {
            key.clear();
            format!("Campaign {} solved: {}", field("campaign"), crate::format::result_words(&field("status")))
        }
        k => k.to_string(),
    };
    let how = (e.kind == "NODE_CLOSED").then(|| {
        let closure = field("closure");
        (crate::format::closure_words(&closure).to_string(), closure)
    });
    Milestone {
        ts: e.ts / 1000,
        text,
        how,
        san: (!san.is_empty()).then_some(san),
        full: (!full.is_empty()).then_some(full),
        key: (!key.is_empty()).then_some(key),
    }
}

impl StoreSite {
    /// v1 `lanes.measure_queue`: per account, the USER rows the queue
    /// charges (PENDING or LEASED on a position still open: `CHARGED`,
    /// `SERVEABLE`) from the queue copy, and the nodes delivered in the last
    /// hour from the projection (`served_by_requester`); busiest first.
    fn queue_rows(&self, m: &MetaReader, queue: &SharedQueue) -> Vec<QueueRow> {
        use av2_queue::QueueEnv;
        use std::collections::BTreeMap;
        let now = now_ms();
        let served = m.served_by_requester(now).unwrap_or_default();
        let mut rows: BTreeMap<String, QueueRow> = BTreeMap::new();
        self.reader.read(|v| {
            rows.clear();
            let Ok(q) = queue.read() else { return };
            let env = av2_queue::GraphEnv::new(v);
            for t in q.state.tasks() {
                if t.source != av2_queue::Source::User
                    || !matches!(t.state, TState::Pending | TState::Leased)
                    || env.status(t.pos) != av2_model::Status::Unknown
                {
                    continue;
                }
                let e =
                    rows.entry(t.requested_by.clone()).or_insert_with(|| QueueRow { user: t.requested_by.clone(), ..Default::default() });
                e.nodes += t.budget;
                if t.state == TState::Pending {
                    e.waiting += 1;
                    let age = ((now - t.requested_at.unwrap_or(t.created)).max(0) / 1000) as u64;
                    e.oldest_seconds = Some(e.oldest_seconds.map_or(age, |o| o.max(age)));
                } else {
                    e.running += 1;
                }
            }
            for (who, n) in q.state.starts_by_account(now) {
                rows.entry(who.to_string()).or_insert_with(|| QueueRow { user: who.to_string(), ..Default::default() }).started = n as u64;
            }
        });
        for (who, nodes) in &served {
            rows.entry(who.clone()).or_insert_with(|| QueueRow { user: who.clone(), ..Default::default() }).served += nodes;
        }
        let total: u64 = rows.values().map(|r| r.served).sum();
        let mut rows: Vec<QueueRow> = rows
            .into_values()
            .map(|mut r| {
                r.share = if total > 0 { (1000.0 * r.served as f64 / total as f64).round() / 10.0 } else { 0.0 };
                r
            })
            .collect();
        // v1: `(-waiting, -nodes, account or '~')`.
        rows.sort_by(|a, b| {
            let name = |r: &QueueRow| if r.user.is_empty() { "~".to_string() } else { r.user.clone() };
            b.waiting.cmp(&a.waiting).then(b.nodes.cmp(&a.nodes)).then_with(|| name(a).cmp(&name(b)))
        });
        rows
    }
}

/// A line's labels as v1 `_presented` gives them: the declared route when
/// it still validates (and then `play` carries it), else the canonical line
/// (`av2_view::lineage`); `fallback` when neither has a move.
#[derive(Clone)]
struct Label {
    play: String,
    san: String,
    full: String,
    /// The last named opening on the line (`names` given), else empty.
    opening: String,
}

/// A request of a discreet account (jean_heibig, 21-Dec-2026): public pages
/// show neither its line next to a name nor a name next to its line.
pub(crate) fn is_private(t: &av2_queue::Task, discreet: &std::collections::HashSet<String>) -> bool {
    t.source == av2_queue::Source::User && !t.requested_by.is_empty() && discreet.contains(&t.requested_by)
}

fn label(v: &dyn GraphRead, key: &str, route: &str, fallback: &str, names: Option<&dyn av2_view::openings::OpeningNames>) -> Label {
    use av2_view::lineage::{PREVIEW_PLIES, line_reading, route_reading};
    if let Some(r) = route_reading(v, route, key, PREVIEW_PLIES, names).filter(|r| !r.preview.is_empty()) {
        return Label { play: route.to_string(), san: r.preview, full: r.full, opening: r.opening };
    }
    match StoreSite::lookup(v, key).and_then(|id| line_reading(v, id, PREVIEW_PLIES, names)).filter(|r| !r.preview.is_empty()) {
        Some(r) => Label { play: String::new(), san: r.preview, full: r.full, opening: r.opening },
        None => Label { play: String::new(), san: fallback.to_string(), full: fallback.to_string(), opening: String::new() },
    }
}

/// How long a line label is reused: a position's canonical line and the name
/// of its opening change rarely, and a stale label is a label, never a value.
const LABEL_TTL: std::time::Duration = std::time::Duration::from_secs(600);
/// Labels kept at most (the live workers, their tasks and the queue pages).
const LABEL_CAP: usize = 8192;
/// Lines looked up at the same time for a long list.
const LABEL_THREADS: usize = 8;

impl StoreSite {
    fn boards(&self, boards: Option<av2_projection::query::Result<Vec<av2_projection::query::Board>>>) -> Leaderboard {
        match boards {
            Some(Ok(b)) => Leaderboard {
                last_24h: board_rows(&b, "Last 24 hours"),
                week: board_rows(&b, "Last 7 days"),
                all_time: board_rows(&b, "All time"),
            },
            _ => self.rest(|f| f.leaderboard()),
        }
    }

    /// [`label`], remembered for [`LABEL_TTL`].  The
    /// canonical line of a position is a lineage walk (`av2_view::lineage`,
    /// up to 1024 positions and 96 plies) that costs about 0.2 s on the
    /// production tree; `workers/` labels every live worker's task and took
    /// 18 to 50 s per render (torom, 1-Dec-2026).
    fn label_cached(&self, v: &dyn GraphRead, key: &str, route: &str, fallback: &str) -> Label {
        let k = (key.to_string(), route.to_string(), fallback.to_string());
        if let Ok(m) = self.labels.lock()
            && let Some((at, l)) = m.get(&k)
            && at.elapsed() < LABEL_TTL
        {
            return l.clone();
        }
        let cat = self.names.as_ref().map(|n| n());
        let l = label(v, key, route, fallback, cat.as_deref().map(|c| c as &dyn av2_view::openings::OpeningNames));
        if let Ok(mut m) = self.labels.lock() {
            if m.len() >= LABEL_CAP {
                m.retain(|_, (at, _)| at.elapsed() < LABEL_TTL);
                if m.len() >= LABEL_CAP {
                    m.clear();
                }
            }
            m.insert(k, (std::time::Instant::now(), l.clone()));
        }
        l
    }

    /// Look up the lines `(key, route)` of a long list, several at a time, so
    /// that [`label_cached`](Self::label_cached) has them: one after another,
    /// the 150 lines of a busy account took 11 to 15 s (30-Dec-2026).  Nothing
    /// starts for those it has: every page of a signed-in person asks for the
    /// lines of the last notices.
    fn label_ahead(&self, lines: &[(&str, &str)]) {
        let Ok(kept) = self.labels.lock() else { return };
        let fresh = |key: &str, route: &str| {
            let k = (key.to_string(), route.to_string(), "the start position".to_string());
            kept.get(&k).is_some_and(|(at, _)| at.elapsed() < LABEL_TTL)
        };
        let lines: Vec<(&str, &str)> = lines.iter().copied().filter(|(key, route)| !fresh(key, route)).collect();
        drop(kept);
        if lines.is_empty() {
            return;
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let work = || {
            while let Some((key, route)) = lines.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                self.reader.read(|v| self.label_cached(v, key, route, "the start position"));
            }
        };
        std::thread::scope(|s| {
            for _ in 1..LABEL_THREADS.min(lines.len()) {
                s.spawn(work);
            }
            work();
        });
    }

    /// Labels computed so far and still kept (tests).
    #[cfg(test)]
    fn labels_kept(&self) -> usize {
        self.labels.lock().map(|m| m.len()).unwrap_or(0)
    }
}

/// What the rules read besides the graph (`av2_view::source::ViewSource`):
/// the deepest search from the queue copy, pn/dn of the active campaign,
/// work in flight from the queue copy.  v1's `writing` mark (a delivered
/// result waiting in the ingest queue) has no v2 counterpart: group commit
/// applies a submit with its batch.  Open claims (`PendingClaim`) have no v2
/// source yet.
struct SiteSource<'a> {
    g: &'a dyn GraphRead,
    proofs: Option<&'a av2_proof::SharedProofs>,
    queue: Option<&'a QueueState>,
    claims: Option<&'a OpenClaims>,
}

impl av2_view::source::ViewSource for SiteSource<'_> {
    fn graph(&self) -> &dyn GraphRead {
        self.g
    }
    fn searched_budget(&self, id: PosId) -> Option<u64> {
        self.queue.and_then(|q| q.searched_budget(id.0, &av2_queue::GraphEnv::new(self.g)))
    }
    fn proof_numbers(&self, id: PosId) -> Option<(u64, u64)> {
        av2_proof::look_up(self.proofs, |p| p.numbers_for(&[id]).into_iter().next().flatten())
    }
    fn proof_entropy(&self, id: PosId) -> Option<f64> {
        av2_proof::look_up(self.proofs, |p| p.entropy_for(self.g, id))
    }
    fn move_entropy(&self, parent: PosId, mv: av2_model::Move, child: PosId) -> Option<f64> {
        av2_proof::look_up(self.proofs, |p| p.row_entropy(self.g, parent, &av2_model::Edge { child, mv }))
    }
    fn shown_move_entropy(&self, parent: PosId, mv: av2_model::Move, child: PosId) -> (Option<f64>, bool) {
        let s = av2_proof::look_up(self.proofs, |p| p.row_entropy_with_source(self.g, parent, &av2_model::Edge { child, mv }));
        (s.map(|x| x.0), s.is_some_and(|x| x.1))
    }
    fn shown_proof_entropy(&self, id: PosId) -> (Option<f64>, bool) {
        let s = av2_proof::look_up(self.proofs, |p| p.entropy_with_source(self.g, id));
        (s.map(|x| x.0), s.is_some_and(|x| x.1))
    }
    fn serves_entropy(&self) -> bool {
        self.proofs.is_some()
    }
    fn open_claim(&self, id: PosId) -> Option<av2_view::source::ClaimKind> {
        self.claims.and_then(|f| f(id))
    }
    fn pending(&self, id: PosId) -> av2_view::source::PendingSet {
        let mut s = av2_view::source::PendingSet::default();
        if let Some(q) = self.queue {
            for t in q.live_tasks_of(id.0) {
                if t.state == TState::Leased {
                    s.running = true;
                } else {
                    s.queued = true;
                }
            }
        }
        s
    }
}

fn status_of(c: &av2_model::Core) -> Status {
    c.status().into()
}

fn closure_of(c: &av2_model::Core) -> Option<String> {
    let s = c.closure().v1();
    (!s.is_empty()).then(|| s.to_string())
}

/// White-side value to the side to move of the position that shows it.
fn for_mover(white_value: Option<i32>, mover_white: bool) -> Option<i32> {
    white_value.map(|v| if mover_white { v } else { -v })
}

pub(crate) fn san(fen: &str, uci: &str) -> String {
    av2_chess::san_plus(fen, uci).unwrap_or_else(|_| uci.to_string())
}

/// v1 `_numbered_line` numbering.
fn numbered(steps: &[(String, String, String)]) -> Vec<LineStep> {
    let mut out = Vec::new();
    let mut route = Vec::new();
    for (i, (fen, uci, key)) in steps.iter().enumerate() {
        let white = fen.split(' ').nth(1) != Some("b");
        let full = fen.split(' ').nth(5).and_then(|n| n.parse::<usize>().ok()).unwrap_or(i / 2 + 1).max(i / 2 + 1);
        let num = if white {
            format!("{full}.")
        } else if i == 0 {
            format!("{full}...")
        } else {
            String::new()
        };
        route.push(uci.clone());
        out.push(LineStep {
            num,
            san: san(fen, uci),
            uci: uci.clone(),
            key: key.clone(),
            url: format!("/atomicdb/explore/{key}/?play={}", crate::format::query_value(&route.join(","))),
        });
    }
    out
}

/// A history that does not reach the start position (v1 `… tail`): no move
/// numbers, since nothing says how many moves came before it, and each
/// step opens its position without a route, as a route counts only from the
/// start position.
fn partial(steps: &[(String, String, String)]) -> Vec<LineStep> {
    steps
        .iter()
        .map(|(fen, uci, key)| LineStep {
            num: String::new(),
            san: san(fen, uci),
            uci: uci.clone(),
            key: key.clone(),
            url: format!("/atomicdb/explore/{key}/"),
        })
        .collect()
}

/// Raw engine lines from the stored `last_analysis` JSON (v1
/// `_analysis_lines_for_display`): its `raw` text, `prior_pass` marking the
/// earlier wider pass.
fn analysis_lines(blob: &[u8]) -> Vec<RawLine> {
    let Ok(serde_json::Value::Array(lines)) = serde_json::from_slice::<serde_json::Value>(blob) else { return vec![] };
    lines
        .iter()
        .filter_map(|l| {
            let raw = l.get("raw").and_then(|r| r.as_str())?.to_string();
            Some(RawLine { raw, prior: l.get("prior_pass").and_then(|p| p.as_bool()).unwrap_or(false), net: None, divided: None })
        })
        .collect()
}

/// Names the net of each pass (the last one, the earlier wider one).
fn name_nets(lines: &mut [RawLine], searches: &[(u64, String)]) {
    for prior in [false, true] {
        let nodes = lines.iter().filter(|l| l.prior == prior).filter_map(|l| crate::nets::nodes_of(&l.raw)).max();
        let net = nodes.and_then(|n| crate::nets::net_of_pass(n, searches)).map(str::to_string);
        for l in lines.iter_mut().filter(|l| l.prior == prior) {
            l.net = net.clone();
        }
    }
}

impl SiteRead for StoreSite {
    fn plain_evals(&self) -> bool {
        self.reader.read(|v| v.plain_evals())
    }

    fn small_first(&self) -> Option<(u32, u32)> {
        av2_queue::budget::small_first()
    }

    fn epoch(&self) -> u64 {
        self.reader.applied_seq()
    }

    fn root_key(&self) -> String {
        av2_chess::root_key().to_hex()
    }

    fn page_version(&self, kind: PageKind, key: Option<&str>) -> u64 {
        let qgen = self.queue.as_ref().and_then(|q| q.read().ok().map(|c| c.generation)).unwrap_or(0);
        // The pages v1 rebuilds on a clock (the graph commits every few
        // milliseconds, so the epoch would never let them be cached): the
        // home and the workers page every 15 s (`stale_while_revalidate`,
        // `cache_page(15)`), the roots page every 30 s.
        let every = |secs: i64| (now_ms() / 1000).div_euclid(secs) as u64;
        // The pages that show opening names also move when a name decision
        // lands (v1 `name_votes.invalidate_names`): the names epoch.
        let names = self.names_epoch.as_ref().map_or(0, |e| e()).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        match (kind, key) {
            (PageKind::Home, _) => every(15) ^ names,
            (PageKind::Workers, _) => every(15),
            (PageKind::Roots, _) => every(30) ^ names,
            (PageKind::Contributors, _) => every(60),
            (PageKind::Milestones, _) => every(60) ^ names,
            // The positions where the notes of players disagree.
            (PageKind::Endgames, _) => every(60),
            (PageKind::Explorer, Some(k)) => {
                let v = self.reader.read(|v| {
                    let id = Self::lookup(v, k)?;
                    // A proof that opens or leaves changes the solved pages.
                    let packs = self.packs.as_ref().filter(|_| !v.core(id).is_open()).map_or(0, |(p, _)| p.stamp());
                    let mut edges = Vec::new();
                    v.children(id, &mut edges);
                    let newest = edges.iter().map(|e| v.core(e.child).version).fold(v.core(id).version, u64::max);
                    // An eval shown from its own file changes without the record.
                    let mut shown = 0u64;
                    if let Some(q) = &self.quick {
                        for look in edges.iter().map(|e| q.get(e.child.0)) {
                            shown = (shown.rotate_left(5) ^ u64::from(look.map_or(0, |l| l.word()))).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                        }
                    }
                    if v.plain_evals() {
                        for c in edges.iter().map(|e| e.child).chain([id]).map(|x| v.core(x)) {
                            shown = (shown.rotate_left(5)
                                ^ u64::from(c.backed_eval as u16)
                                ^ u64::from(c.eval_cp as u16) << 32
                                ^ u64::from(c.backed_move.0) << 16)
                                .wrapping_mul(0x9e37_79b9_7f4a_7c15);
                        }
                    }
                    Some(newest ^ shown >> 24 ^ packs.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 24)
                });
                // Shift the record versions up so the queue generation still counts.
                v.unwrap_or(0).wrapping_mul(1 << 20) ^ qgen ^ names ^ self.notes_version(k)
            }
            (PageKind::Static, _) => 0,
            _ => self.epoch() ^ (qgen << 40),
        }
    }

    fn endings(&self) -> Option<&av2_tb::endings::Endings> {
        self.endings.as_ref()
    }
    fn open_proof(&self, key: &str) -> ProofOpen {
        let Some((packs, tables)) = &self.packs else { return ProofOpen::No("This site opens no proofs.") };
        let event = self.meta.as_ref().and_then(|m| m.accepted_proof(key).ok().flatten());
        let blob = match event.as_ref().map(Self::proof_blob) {
            Some(Ok(b)) => b,
            Some(Err(why)) => return ProofOpen::No(why),
            None => return ProofOpen::No("There is no proof of this position."),
        };
        let reader = self.reader.clone();
        match packs.open(blob, tables.clone(), move || reader.read(|v| v.blob(av2_model::BlobRef(blob)))) {
            Opened::Here(_) => ProofOpen::Open,
            Opened::Soon => ProofOpen::Soon,
            Opened::Never(_) => ProofOpen::No("This proof cannot be opened here. You can still download it."),
        }
    }
    fn mate_line(&self, key: &str, play: &str) -> Vec<LineStep> {
        let steps = self.reader.read(|v| Self::lookup(v, key).map(|id| mate_line(v, id))).unwrap_or_default();
        let from_start = (key == self.root_key()).then(Vec::new);
        next_steps(&steps, self.validated_play(key, play).or(from_start).as_deref())
    }
    fn conquest(&self, key: &str, route: &[String]) -> Option<serde_json::Value> {
        serde_json::to_value(self.map_below(key, route)?).ok()
    }

    fn explorer(&self, key: &str, route: &[String]) -> Option<ExplorerView> {
        let raw = self.read_raw(key, route)?;
        let core = raw.core;
        let mover_white = !core.black_to_move();
        let closed = !core.is_open();
        let walked = raw.ext.nodes_invested == 0 && raw.ext.backed_nodes == 0;
        let backed = |c: &av2_model::Core, e: &av2_model::Ext| {
            (c.backed().is_some() && c.backed_plies > 0)
                .then_some(Backed { plies: u32::from(c.backed_plies), light: e.nodes_invested == 0 && e.backed_nodes == 0 })
        };
        let won_line: Vec<String> = raw
            .won_line
            .as_deref()
            .map(|b| String::from_utf8_lossy(b).split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();
        let mut won_san = Vec::new();
        let mut at = raw.fen.clone();
        for m in &won_line {
            won_san.push(san(&at, m));
            match av2_chess::apply_move(&at, m) {
                Ok(next) => at = next,
                Err(_) => break,
            }
        }
        // The rows come from the rules (`av2_view::explorer`, v1
        // `_child_moves` + `_with_search_depth` + `_with_pending_marks`): the
        // same values, flags and order `api/query` serves.
        let t = &raw.table;
        let mut rows: Vec<ChildRow> = t
            .rows
            .iter()
            .map(|r| {
                let m = &r.row;
                ChildRow {
                    uci: m.uci.clone(),
                    san: r.san.clone(),
                    key: m.key.clone(),
                    status: m.status.into(),
                    closure: (!m.closure.v1().is_empty()).then(|| m.closure.v1().to_string()),
                    trust: (m.status != av2_model::Status::Unknown).then(|| m.trust.to_string()),
                    unexplored: m.unexplored,
                    score: m.score,
                    // v1 shows `M{n}` with n = (plies + 1) // 2; ChildRow
                    // carries plies, so the n of the rules goes back as 2n - 1.
                    mate_plies: m.mate.map(|n| (2 * n.unsigned_abs()).saturating_sub(1) as u32),
                    backed: r.backed.then_some(Backed { plies: m.backed_plies as u32, light: r.backed_light }),
                    held: raw.held_moves.get(&m.uci).copied(),
                    borrowed: m.borrowed,
                    claim: r.claim.clone(),
                    shallow: false,
                    look: if m.score.is_none() && !r.blocked { raw.looks.get(&m.uci).copied() } else { None },
                    repetition: m.repetition,
                    blocked: r.blocked,
                    returns: m.returns,
                    own_search: (m.nodes_invested > 0).then_some(m.point.map(|p| (p, m.nodes_invested))).flatten(),
                    proof: r.pn.zip(r.dn),
                    est_bits: r.est_bits,
                    est_estimate: r.est_estimate,
                    searched_nodes: m.searched_nodes,
                    visits: m.visits.max(0) as u64,
                    pending: r.pending.map(|(label, tip)| Pending { label: label.into(), tip: tip.into() }),
                    enters_opening: if r.blocked { None } else { self.opening_name(&m.key) },
                    line_value: m.line_value,
                    returning: r.returning.as_ref().map(|w| ReturningChip {
                        lead: w.lead.to_string(),
                        short_san: w.short_san.clone(),
                        short_uci: w.short_uci.clone(),
                        full_san: w.full_san.clone(),
                        plies: w.plies as u32,
                        exit: w.exit.as_ref().map(|x| (x.side.to_string(), x.san.clone(), x.pawns.clone())),
                    }),
                    claim_mark: r.claim_mark.map(|(l, t)| (l.to_string(), t.to_string())),
                    arrow: t.arrow.as_deref() == Some(m.uci.as_str()),
                    outside: false,
                }
            })
            .collect();
        // The moves without a score keep their places in the table; among
        // them the best look for the side to move comes first.
        if !raw.looks.is_empty() {
            let at: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].score.is_none() && !rows[i].status.is_closed()).collect();
            let mut part: Vec<ChildRow> = at.iter().map(|&i| rows[i].clone()).collect();
            part.sort_by_key(|r| std::cmp::Reverse(r.look));
            for (i, r) in at.into_iter().zip(part) {
                rows[i] = r;
            }
        }
        if closed && let Some((pack, seen)) = self.packs.as_ref().and_then(|(p, _)| p.see(&raw.fen)) {
            add_proof_moves(&mut rows, &pack, &seen);
        }
        let legal: Vec<LegalMove> = t.playable.iter().map(|(u, s)| LegalMove { uci: u.clone(), san: s.clone() }).collect();
        let searched_here =
            self.queue_read(|q| q.completed_max_budget(raw.id.0, &ExtLadder(&raw.ext))).flatten().unwrap_or(raw.ext.nodes_invested);
        let next = if searched_here == 0 { Some(first_search_of(&raw.fen)) } else { LADDER.iter().find(|&&n| n > searched_here).copied() };
        let mut analysis = raw.analysis.as_deref().map(analysis_lines).unwrap_or_default();
        analysis.iter_mut().filter(|l| !l.prior).for_each(|l| l.divided = raw.divided);
        if !analysis.is_empty()
            && let Some(searches) = self.meta.as_ref().and_then(|m| m.searches_of(key).ok())
        {
            name_nets(&mut analysis, &searches);
        }
        let pv_verify_lines = analysis
            .iter()
            .filter(|l| !l.prior)
            .enumerate()
            .filter_map(|(i, l)| {
                let first = l.raw.split(" pv ").nth(1)?.split(' ').next()?;
                Some((i as u32 + 1, san(&raw.fen, first)))
            })
            .collect();
        let pv_verify_losses = crate::read::line_losses(analysis.iter().filter(|l| !l.prior).map(|l| l.raw.as_str()));
        let discreet = self.discreet_set();
        let live = self
            .queue_read(|q| {
                q.live_tasks_of(raw.id.0).first().map(|t| {
                    let nodes = crate::format::human(t.budget);
                    match (t.state, t.machine.as_str()) {
                        (TState::Leased, m) if !m.is_empty() => {
                            // The countdown only when the slot's speed is fresh
                            // (`av2_queue::eta`): an unknown here is noise.
                            let left = q
                                .run_estimate(t, now_ms())
                                .map(|s| format!(" \u{b7} est. {} left", crate::format::eta(Some(s))))
                                .unwrap_or_default();
                            // A discreet account's request names no machine
                            // (the machine's name carries its owner's).
                            if is_private(t, &discreet) {
                                return LiveRequest { text: format!("Searching now \u{b7} {nodes} nodes{left}"), chip: "hot".into() };
                            }
                            let on = av2_queue::machine_label(m, q.lease_account(t));
                            LiveRequest { text: format!("Searching now on {on} \u{b7} {nodes} nodes{left}"), chip: "hot".into() }
                        }
                        _ => LiveRequest { text: format!("Waiting for a worker \u{b7} {nodes} nodes"), chip: "cold".into() },
                    }
                })
            })
            .flatten();
        let unexplored_count = rows.iter().filter(|r| r.unexplored).count() as u32;
        // v1 `_moves_summary`, without its "Moves here: " prefix.
        let summary = t.moves_summary.strip_prefix("Moves here: ").unwrap_or(&t.moves_summary).to_string();
        let (line, line_from_root, line_top_key) = match (&raw.line, &raw.line_top) {
            (Some(steps), None) => (numbered(steps), true, None),
            (Some(steps), Some(top)) => (partial(steps), false, Some(top.clone())),
            (None, _) => (vec![], key == self.root_key(), None),
        };
        let base = line_from_root.then(|| line.iter().map(|s| s.uci.clone()).collect::<Vec<_>>());
        let best_line = next_steps(&raw.best, base.as_deref());
        let entropy_attacker = self
            .proofs
            .as_ref()
            .and_then(|p| p.read().ok())
            .and_then(|p| av2_proof::campaign::headline_campaign(&p.campaigns).map(|c| c.goal.is_or_node(core.black_to_move())));
        // An accepted proof always leaves its position closed.
        let proof_file = if closed { self.proof_of(key) } else { None };
        let proof_above = if proof_file.is_none() && in_provari(&core) { self.proof_above(raw.id) } else { None };
        let opening = self.route_opening(key, raw.line.as_deref().filter(|_| raw.line_top.is_none()));
        // Only on the position the name belongs to, not on those below it.
        let description = self
            .meta
            .as_ref()
            .filter(|_| opening.as_ref().is_some_and(|o| o.url.is_none()))
            .and_then(|m| m.description(key).ok().flatten())
            .map(|d| OpeningDescription { text: d.text, link: d.link });
        Some(ExplorerView {
            notes: self.notes_view(key, &raw.fen, closed),
            entropy_attacker,
            proof_file,
            proof_above,
            description,
            best_line,
            pos: PositionView {
                key: key.to_string(),
                fen: raw.fen.clone(),
                status: status_of(&core),
                closure: closure_of(&core),
                trust: closed.then(|| av2_view::query::trust_of(&core).to_string()),
                score: if closed { None } else { for_mover(av2_rules::conv::best_known_eval(&core), mover_white) },
                backed: backed(&core, &raw.ext),
                held: raw.held,
                limit: raw.limit,
                walked: walked && core.backed().is_some(),
                mate_in: closed.then(|| core.mate().map(u32::from)).flatten(),
                won_line_san: won_san.join(" "),
                won_line,
                best_move: raw.table.arrow.clone(),
                visits: raw.ext.visits.max(0) as u64,
                nodes_invested: raw.ext.nodes_invested,
                time_invested: raw.ext.time_invested,
                analysis,
                moves_summary: summary,
            },
            legal,
            line,
            line_from_root,
            line_top_key,
            // A partial history names no opening: it does not start where
            // the openings do.
            opening,
            parents: raw
                .parents
                .iter()
                .map(|(_, uci, _, fen)| ParentLink { key: Key::of_canonical_fen(fen).to_hex(), san: san(fen, uci), uci: uci.clone() })
                .collect(),
            request: RequestState {
                due_label: next.map(budget_label).unwrap_or_else(|| budget_label(LADDER[0])),
                frontier_exhausted: next.is_none(),
                subtree_cap: SUBTREE_CAP,
                unexplored_count,
                pv_verify_lines,
                pv_verify_losses,
            },
            live,
            rows,
        })
    }

    /// Projection (watch list, records, snapshots, names, votes) and the
    /// graph's current values (`live::roots_view`); the fixture without a
    /// projection.
    fn roots(&self) -> RootsView {
        self.roots_view()
    }

    /// The queue table needs the lanes aggregate (av2-queue Q-5.9, marked
    /// "projection"): fixture until then.
    /// The backlog box from the queue copy (`backlog_counts`, v1
    /// `backlog.boxes`); the fleet's last hour from the projection.  The
    /// per-account table needs the lanes aggregate (av2-queue Q-5.9), not
    /// read here yet: the fixture's in development, empty otherwise.
    fn queue(&self) -> QueueView {
        let mut v = self.rest(|f| f.queue());
        if let Some(counts) = self.queue_read(|q| q.backlog_counts()) {
            v.backlog = crate::pages::backlog::BACKLOGS
                .iter()
                .map(|&(name, title, about, _)| {
                    let (open, adopted, adopters, held) = counts.get(name).copied().unwrap_or_default();
                    BacklogRow {
                        name: name.into(),
                        title: title.into(),
                        about: about.into(),
                        open: open as u64,
                        held: held as u64,
                        adopted: adopted as u64,
                        adopters: adopters as u64,
                        sizes: crate::pages::backlog::sizes_of(name),
                        fully_adopted: open == 0 && adopted > 0,
                    }
                })
                .filter(|b| b.name != crate::pages::backlog::MAIN_LINES || b.open + b.adopted > 0)
                .collect();
        }
        if let Some(Ok(n)) = self.meta.as_ref().map(|m| m.fleet_nodes_last_hour(now_ms())) {
            v.fleet_nodes_last_hour = n;
        }
        v.looked_mates = self.looked_mates();
        // Two counter reads, no scan.
        let now = now_ms();
        v.pace = self.queue_read(|q| {
            let (starts, waiting) = (q.user_starts_since(now, av2_queue::eta::WAIT_RATE_WINDOW), q.user_pending_count());
            QueuePace { starts: starts as u64, waiting: waiting as u64 }
        });
        if let (Some(m), Some(queue)) = (&self.meta, &self.queue) {
            v.rows = self.queue_rows(m, queue);
        }
        v
    }

    /// The account's subscriptions and `adopted_waiting`, from the queue copy.
    fn backlog_viewer(&self, user: &str) -> BacklogViewer {
        let Some(queue) = self.queue.as_ref() else { return BacklogViewer::default() };
        self.reader.read(|v| {
            let Ok(q) = queue.read() else { return BacklogViewer::default() };
            let env = av2_queue::GraphEnv::new(v);
            BacklogViewer {
                subs: q
                    .state
                    .backlog_subs()
                    .filter(|s| s.username == user)
                    .map(|s| BacklogSub {
                        backlog: s.backlog.clone(),
                        active: s.active,
                        batch_size: s.batch_size,
                        last_status: s.last_status.clone(),
                    })
                    .collect(),
                waiting_adopted: q.state.adopted_waiting(user, &env),
                places: q.state.adopt_places(user, now_ms()),
            }
        })
    }

    /// Projection (`MetaReader::leaderboard`, v1 `contributors.leaderboard`,
    /// the week included); the fixture without one.  Every board has every
    /// account: the page orders them, shows ten and folds the rest behind
    /// "Show N more".
    fn leaderboard(&self) -> Leaderboard {
        self.boards(self.meta.as_ref().map(|m| m.leaderboard(now_ms(), usize::MAX, None, true)))
    }

    fn leaderboard_at_hand(&self) -> Leaderboard {
        self.boards(self.meta.as_ref().map(|m| m.leaderboard_at_hand(now_ms(), usize::MAX)))
    }

    /// Projection (`MetaReader::solved`), each mate named and measured from
    /// the graph: it may be shorter by now, or gone.
    fn solved(&self, since: &str) -> SolvedBoard {
        use av2_projection::query::DAY_MS;
        let Some(m) = &self.meta else { return self.rest(|f| f.solved(since)) };
        let now = now_ms();
        let from = match since {
            // Like the nodes: today (UTC) and the six days before.
            "week" => now.div_euclid(DAY_MS) * DAY_MS - 6 * DAY_MS,
            "all" => 0,
            _ => now - DAY_MS,
        };
        let Ok((solved, first)) = m.solved(from) else { return SolvedBoard::default() };
        let discreet = self.discreet_set();
        let by = self.reader.read(|v| {
            let best = |longest: &[(u64, String)]| {
                let now = |key: &str| Some(u64::from(v.core(Self::lookup(v, key)?).mate()?));
                let mut best: Option<(u64, &String)> = None;
                for (then, key) in longest {
                    // The rest were shorter from the start.
                    if best.is_some_and(|b| b.0 >= *then) {
                        break;
                    }
                    best = best.max(now(key).map(|m| (m, key)));
                }
                let (mate, key) = best?;
                let l = self.label_cached(v, key, "", "the start position");
                let name = if l.opening.is_empty() { l.full } else { l.opening };
                Some(BestSolve { key: key.clone(), name, mate: mate.div_ceil(2) })
            };
            solved
                .iter()
                .map(|(user, s)| {
                    let best = if discreet.contains(user) { None } else { best(&s.longest) };
                    (user.clone(), SolvedRow { n: s.n, best })
                })
                .collect()
        });
        let began = first.filter(|f| *f > from).map(|f| crate::pages::milestones::day(f / 1000));
        SolvedBoard { by, note: began.map(|day| format!("Solved positions are counted since {day}.")) }
    }

    /// The queue copy's pings and leases, the projection's speeds
    /// (`live::workers_view`); the fixture's in development.
    fn workers(&self) -> WorkersView {
        if self.queue.is_none() && self.rest.is_some() {
            return self.rest(|f| f.workers());
        }
        self.workers_view()
    }

    fn totals(&self) -> TreeTotals {
        let mut t = self.rest(|f| f.totals());
        t.positions = self.reader.read(|v| v.len());
        t
    }

    fn home(&self) -> HomeView {
        let mut h = self.rest(|f| f.home());
        h.main_lines = self.main_openings();
        if self.meta.is_some() {
            let r = self.roots();
            h.set_solved(&r.openings);
            h.today = TodayNews::pick(r.positions.iter().chain(&r.openings));
            if let Some(t) = &mut h.today {
                t.opening.fen = self.reader.read(|v| Self::lookup(v, &t.opening.key).and_then(|id| v.fen(id))).unwrap_or_default();
            }
            h.top = self.leaderboard().last_24h.into_iter().take(HOME_TOP).collect();
        }
        // v1 `metrics.tree_totals`: the hourly capture while recent, else
        // the census of the graph, with the time it was taken.
        let totals = self.tree_totals();
        if let Some((total, closed, nodes, at)) = totals {
            h.total = Some(total);
            h.closed = Some(closed);
            h.nodes = Some(nodes);
            h.counters_at = Some(crate::time::ymd_hm(at.div_euclid(1000)));
        }
        // v1 "Root conquest": the start position's moves solved, the share
        // of the tree solved, the last day's closures and nodes.
        let (n_first, solved_first) = self.reader.read(|v| {
            let Some(root) = Self::lookup(v, &self.root_key()) else { return (0, 0) };
            let mut edges = Vec::new();
            v.children(root, &mut edges);
            (edges.len(), edges.iter().filter(|e| v.core(e.child).status() != av2_model::Status::Unknown).count())
        });
        if n_first > 0 {
            let activity = self.activity();
            let (total, closed) = totals.map(|t| (t.0, t.1)).unwrap_or((0, 0));
            h.progress = Some(Progress {
                solved_first: solved_first as u32,
                n_first: n_first as u32,
                solved_pct: if total > 0 { (1000.0 * closed as f64 / total as f64).round_ties_even() / 10.0 } else { 0.0 },
                closed_24h: activity.closed_24h,
                nodes_24h: activity.nodes_24h,
            });
        }
        if self.meta.is_some() {
            (h.health, h.attribution) = self.proof_health();
            h.campaign_cards = self.campaign_cards();
        }
        if let Some(p) = &self.proofs
            && let Ok(p) = p.read()
        {
            let (pn, dn) = self.reader.read(|v| p.headline_numbers(v));
            h.root_pn = pn;
            h.root_dn = dn;
        }
        // The live meters (v1 `metrics._compute`) and the open campaigns
        // (`_campaign_context`: six shown, the rest counted).
        if let Some(m) = &self.meta {
            h.analyses = Some(self.activity().analyses);
            if let Ok(w) = m.worker_metrics(now_ms()) {
                h.workers = Some(w.workers);
                h.cores = Some(w.cores);
                h.nps = Some(w.nps);
                h.positions_pm = Some(w.positions_per_minute);
            }
            let waiting = self.campaigns();
            h.campaigns_proposed_total = waiting.len();
            h.campaign_trending = self.campaign_trending(&waiting);
            h.campaigns_proposed = waiting.into_iter().take(HOME_PROPOSED_CAMPAIGNS).collect();
        }
        // "in queue" (`activity_totals['requested']`): PENDING USER rows on
        // positions still open.
        if let Some(queue) = &self.queue {
            use av2_queue::QueueEnv;
            h.requested = self.reader.read(|v| {
                let q = queue.read().ok()?;
                let env = av2_queue::GraphEnv::new(v);
                Some(
                    q.state
                        .tasks()
                        .filter(|t| {
                            t.state == TState::Pending
                                && t.source == av2_queue::Source::User
                                && env.status(t.pos) == av2_model::Status::Unknown
                        })
                        .count() as u64,
                )
            });
        }
        h
    }

    /// Projection (`MetaReader::milestones`, the hidden kinds already left
    /// out), worded as v1 `_friendly_events`, each line labelled from the
    /// graph.
    fn milestones(&self) -> Vec<Milestone> {
        let Some(m) = &self.meta else { return self.rest(|f| f.milestones()) };
        let events = m.milestones(MILESTONES_SHOWN).unwrap_or_default();
        self.reader.read(|v| events.iter().map(|e| milestone(v, e)).collect())
    }

    fn keeps_requests_private(&self, user: &str) -> bool {
        self.is_discreet(user)
    }

    /// Projection (`MetaReader::proof_uploads`), each position labelled from
    /// the graph; a discreet account's name is left out of the shared list.
    fn proofs(&self, user: Option<&str>, sort: &str, page: usize) -> Vec<ProofUpload> {
        use crate::read::PROOFS_A_PAGE;
        let Some(m) = &self.meta else { return self.rest(|f| f.proofs(user, sort, page)) };
        let events = m.proof_uploads(user, sort, page * PROOFS_A_PAGE, PROOFS_A_PAGE).unwrap_or_default();
        self.label_ahead(&events.iter().filter_map(|(e, _)| Some((e.key.as_deref()?, ""))).collect::<Vec<_>>());
        let discreet = self.discreet_set();
        self.reader.read(|v| {
            events
                .iter()
                .map(|(e, more)| {
                    let mut p = proof_upload(e);
                    p.more = more.iter().map(proof_upload).collect();
                    for p in std::iter::once(&mut p.user).chain(p.more.iter_mut().map(|m| &mut m.user)) {
                        if user.is_none() && discreet.contains(p) {
                            p.clear();
                        }
                    }
                    let id = p.key.as_ref().and_then(|k| Self::lookup(v, k));
                    p.key = p.key.filter(|_| id.is_some());
                    if let Some(k) = &p.key {
                        let l = self.label_cached(v, k, "", "the start position");
                        (p.full, p.opening) = (l.full, l.opening);
                        p.fen = id.and_then(|id| v.fen(id));
                        let now = id.and_then(|id| v.core(id).mate()).map(|m| u64::from(m).div_ceil(2));
                        p.now = now.filter(|n| p.mate.is_some_and(|m| *n < m));
                    }
                    p
                })
                .collect()
        })
    }

    /// Projection: the open campaigns (proposed or paused), most voted first,
    /// then the newest (v1 `views.campaigns`), with the reach of each line (a
    /// capped walk of its subtree, measured off the request once a day: v1
    /// `proposed_campaigns`) and the proof numbers of its root.
    fn campaigns(&self) -> Vec<CampaignRow> {
        self.campaign_rows()
    }

    fn running_campaigns(&self) -> (Vec<CampaignCard>, Option<(CampaignRow, u64)>) {
        if self.meta.is_none() {
            return self.rest(|f| f.running_campaigns());
        }
        (self.campaign_cards(), self.campaign_trending(&self.campaigns()))
    }

    /// Projection (`MetaReader::notices`), each row labelled from its route
    /// or the canonical line (v1 `notifications.presented`).
    fn notices(&self, user_id: i64, username: &str, limit: usize) -> Notices {
        let Some(m) = &self.meta else { return self.rest(|f| f.notices(user_id, username, limit)) };
        let Ok(n) = m.notices(username, limit) else { return Notices::default() };
        let now = now_ms() / 1000;
        // A batch: the line its requests share, else its first one.
        let shared: Vec<Option<String>> = n.rows.iter().map(|r| r.key.is_empty().then(|| route_end(&r.route)).flatten()).collect();
        let places = n.rows.iter().zip(&shared).map(|(r, shared)| match shared {
            Some(end) => (end.as_str(), r.route.as_str()),
            None if r.key.is_empty() => (r.first.as_str(), ""),
            None => (r.key.as_str(), r.route.as_str()),
        });
        let places: Vec<(&str, &str)> = places.collect();
        self.label_ahead(&places.iter().copied().filter(|(at, _)| !at.is_empty()).collect::<Vec<_>>());
        let rows = self.reader.read(|v| {
            n.rows
                .iter()
                .zip(places.iter().zip(&shared))
                .map(|(r, (&(at, route), shared))| {
                    let ago = crate::time::ago(r.created / 1000, now);
                    let what = notice_text(r);
                    if at.is_empty() {
                        let workers = r.kind == "workers";
                        let update = workers && r.after.is_some_and(|a| a > 0);
                        return Notice { what, ago, seen: r.seen, workers, update, ..Default::default() };
                    }
                    let l = self.label_cached(v, at, route, "the start position");
                    let what = if r.key.is_empty() && shared.is_none() { format!("{what} (this is the first)") } else { what };
                    // A batch leads to the account's queue, solved positions to
                    // the line they share.
                    let key = if r.kind == "batch" { String::new() } else { at.to_string() };
                    let (play, san, full, opening) = (l.play, l.san, l.full, l.opening);
                    Notice { what, key, play, san, full, opening, ago, seen: r.seen, workers: false, update: false }
                })
                .collect()
        });
        Notices { unseen: n.unseen.min(u64::from(crate::read::UNSEEN_CAP)) as u32, rows }
    }

    fn batch_waiting(&self, user: &str, batch: u64) -> Vec<u64> {
        self.meta.as_ref().and_then(|m| m.batch_waiting(user, batch).ok()).unwrap_or_default()
    }

    /// Projection (`MetaReader::follows`), each with what it shows now.
    fn follows(&self, user: &str) -> Vec<Followed> {
        let Some(m) = &self.meta else { return self.rest(|f| f.follows(user)) };
        let rows = m.follows(user).unwrap_or_default();
        let now = now_ms() / 1000;
        self.reader.read(|v| {
            rows.iter()
                .filter_map(|r| {
                    let id = Self::lookup(v, &r.key)?;
                    let c = v.core(id);
                    let l = self.label_cached(v, &r.key, &r.route, "the start position");
                    let mate = av2_view::roots::mate_of(c.status(), Some(c.mate_in).filter(|&m| m != av2_model::record::NO_MATE));
                    Some(Followed {
                        key: r.key.clone(),
                        play: l.play,
                        full: l.full,
                        opening: l.opening,
                        fen: v.fen(id)?,
                        value: core_value(&c),
                        status: c.status().into(),
                        mate: mate.map(u32::from),
                        was: (r.value, status_word(&r.status)),
                        since: crate::time::ago(r.since / 1000, now),
                    })
                })
                .collect()
        })
    }

    fn takes_note(&self, key: &str) -> bool {
        self.note_here(key)
    }

    fn next_note(&self, after: &str, user: &str) -> Option<String> {
        self.note_after(after, user)
    }

    fn noted(&self, key: &str, account: &str) -> bool {
        self.meta.as_ref().and_then(|m| m.notes(Some(key)).ok()).is_some_and(|rows| rows.iter().any(|n| n.account == account))
    }

    fn note_flags(&self) -> Vec<(String, String)> {
        self.disagreements()
    }

    fn shown_value(&self, key: &str) -> Option<(Option<i32>, Status)> {
        self.reader.read(|v| {
            let c = v.core(Self::lookup(v, key)?);
            Some((core_value(&c), c.status().into()))
        })
    }

    fn unseen_at(&self, user_id: i64, username: &str, key: &str) -> bool {
        match &self.meta {
            Some(m) => m.unseen_at(username, key, 200).unwrap_or(false),
            None => self.rest(|f| f.unseen_at(user_id, username, key)),
        }
    }

    /// Projection (`MetaReader::account_queue` / `anonymous_queue`) worded as
    /// v1's `present_queue` / `present_anonymous`, the places in the queue
    /// from the queue copy.
    fn account_queue(&self, user: &str) -> Option<AccountQueue> {
        let Some(m) = &self.meta else { return self.rest(|f| f.account_queue(user)) };
        let now_ms = now_ms();
        let (lists, served_hour) = if user.is_empty() {
            (m.anonymous_queue(now_ms).ok()?, None)
        } else {
            if !m.has_activity(user).ok()? {
                return None;
            }
            let q = m.account_queue(user, now_ms).ok()?;
            (q.queue, Some(q.served_hour))
        };
        let (leased, pending, done) = self.present_lists(&lists, now_ms);
        let detail = |t: &ProfileTask, kind: u8| -> String {
            match kind {
                0 => {
                    let mut s = format!("{} nodes on {}", crate::format::human(t.budget), t.machine);
                    if !t.since.is_empty() {
                        s.push_str(&format!(" \u{b7} started {}", t.since));
                    }
                    if t.quiet {
                        s.push_str(" \u{b7} no recent heartbeat");
                    }
                    if let Some(left) = t.eta_secs {
                        s.push_str(&format!(" \u{b7} est. {} left", crate::format::eta(Some(left))));
                    }
                    s
                }
                1 => {
                    let mut s = format!("{} nodes", crate::format::human(t.budget));
                    if !t.when.is_empty() {
                        s.push_str(&format!(" \u{b7} asked {}", t.when));
                    }
                    if t.backers > 0 {
                        s.push_str(&format!(
                            " \u{b7} {} more {} asked for this",
                            t.backers,
                            if t.backers == 1 { "person" } else { "people" }
                        ));
                    }
                    if t.background {
                        s.push_str(" \u{b7} background");
                    }
                    s
                }
                _ => {
                    let when = if t.when.is_empty() { String::new() } else { format!(" \u{b7} {}", t.when) };
                    format!("{} nodes{when}", crate::format::human(t.nodes))
                }
            }
        };
        let own: Vec<u64> = leased.iter().chain(&pending).map(|t| t.task_id).collect();
        let batch_of = if user.is_empty() { Default::default() } else { m.batch_of(&own).unwrap_or_default() };
        let batches = if user.is_empty() { Vec::new() } else { m.batches(user, 20).unwrap_or_default() };
        let batches = self.reader.read(|v| {
            batches
                .iter()
                .map(|b| {
                    // The moves they all start with, or the first one's position.
                    let key = route_end(&b.route).unwrap_or_else(|| b.first.clone());
                    let l = self.label_cached(v, &key, &b.route, "the start position");
                    QueueBatch {
                        id: b.id,
                        fen: Self::lookup(v, &key).and_then(|id| v.fen(id)),
                        key,
                        play: l.play,
                        full: l.full,
                        opening: l.opening,
                        done: b.done,
                        running: b.running,
                        waiting: b.waiting,
                        when: crate::time::ago(b.last / 1000, now_ms / 1000),
                    }
                })
                .collect()
        });
        let item = |t: &ProfileTask, kind: u8| QueueItem {
            key: t.key.clone(),
            play: t.play.clone(),
            san: t.san.clone(),
            full: t.full.clone(),
            opening: t.opening.clone(),
            place: if kind == 1 { t.place } else { None },
            detail: detail(t, kind),
            batch: batch_of.get(&t.task_id).copied().filter(|_| kind != 2).unwrap_or(0),
        };
        let h = crate::format::human;
        Some(AccountQueue {
            user: user.to_string(),
            waiting: Some(h(lists.waiting_total())),
            running: Some(h(lists.running_total)),
            served_hour: served_hour.map(h),
            served_total: Some(h(lists.served_total())),
            leased: leased.iter().map(|t| item(t, 0)).collect(),
            pending: pending.iter().map(|t| item(t, 1)).collect(),
            done: done.iter().map(|t| item(t, 2)).collect(),
            batches,
            discreet: self.is_discreet(user),
        })
    }

    fn live_request(&self, key: &str) -> Option<LiveRequest> {
        self.explorer(key, &[])?.live
    }

    /// Projection (`MetaReader::contributor`, v1 `contributors.present`),
    /// labels from the graph (`av2_view::lineage`), places from the queue.
    fn contributor(&self, user: &str, every_worker: bool) -> Option<ContributorView> {
        let Some(m) = &self.meta else { return self.rest(|f| f.contributor(user, every_worker)) };
        if !m.has_activity(user).ok()? {
            return None;
        }
        let now_ms = now_ms();
        let now = now_ms / 1000;
        let c = m.contributor(user, now_ms, every_worker).ok()?;
        let (leased, pending, done) = self.present_lists(&c.queue, now_ms);
        let discreet = self.discreet_set();
        let (workers, suggestions) = self.reader.read(|v| {
            let workers = c
                .workers
                .iter()
                .map(|w| ProfileWorker {
                    machine: w.ping.machine.clone(),
                    threads: w.ping.threads,
                    hash_mb: w.ping.hash_mb,
                    os: w.ping.os.clone(),
                    build: w.ping.worker_build,
                    online: w.online,
                    seen: crate::time::ago(w.ping.last_seen / 1000, now),
                    nodes_24h: w.nodes_24h,
                    tasks_24h: w.tasks_24h,
                    nodes_all: w.nodes_all,
                    tasks_all: w.tasks_all,
                    nps: w.nps,
                    searches: w.searches,
                    searching: w.searching.as_ref().map(|t| {
                        // A discreet account's request: no line on anyone's
                        // profile, the worker owner's included.
                        if t.source == "USER" && discreet.contains(&t.requested_by) {
                            return Searching { budget: t.budget_nodes, private: true, ..Default::default() };
                        }
                        let l = self.label_cached(v, t.key.as_deref().unwrap_or(""), &t.route, "the start position");
                        Searching {
                            key: t.key.clone().unwrap_or_default(),
                            play: l.play,
                            san: l.san,
                            full: l.full,
                            budget: t.budget_nodes,
                            private: false,
                        }
                    }),
                })
                .collect::<Vec<_>>();
            let suggestions = c
                .suggestions
                .iter()
                .map(|s| {
                    // The moves it was sent with, as on the review page (new_life14).
                    let l = self.label_cached(v, &s.key, &s.line, "the start position");
                    ProfileSuggestion {
                        name: s.proposed_name.clone(),
                        previous: s.previous_name.clone(),
                        edit: s.kind == "EDIT",
                        status: s.status.to_lowercase(),
                        key: s.key.clone(),
                        play: l.play,
                        san: l.san,
                        full: l.full,
                        when: crate::time::ago(s.created / 1000, now),
                    }
                })
                .collect::<Vec<_>>();
            (workers, suggestions)
        });
        Some(ContributorView {
            user: c.username.clone(),
            requests_total: c.requests_total,
            running_total: c.queue.running_total,
            pending_more: c.queue.pending_more,
            done_more: c.queue.done_more,
            leased,
            pending,
            done,
            workers,
            workers_more: c.workers_more,
            workers_total: c.workers_total,
            nodes_24h: c.nodes_24h,
            nodes_all: c.nodes_all,
            tasks_all: c.tasks_all,
            fleet_nodes_24h: c.fleet_nodes_24h,
            fleet_nodes_all: c.fleet_nodes_all,
            fleet_share: c.fleet_share,
            rank_24h: c.rank_24h.map(|r| Rank { rank: r.rank, of: r.of }),
            rank_all: c.rank_all.map(|r| Rank { rank: r.rank, of: r.of }),
            suggestions,
            suggestions_more: c.suggestions_more,
            first_at: c.first_at.map(|t| t / 1000),
            spark: c.spark.iter().map(|&(day, n)| (day / 1000, n)).collect(),
            discreet: discreet.contains(&c.username),
            proofs: m.proof_upload_counts(&c.username).unwrap_or_default(),
        })
    }

    /// Projection (`account_names`): it was the fixture's only, so on
    /// production `user/torom/` was a 404 next to `user/Torom/`.
    fn account_named_any_case(&self, user: &str) -> Option<String> {
        let Some(m) = &self.meta else { return self.rest(|f| f.account_named_any_case(user)) };
        let hits: Vec<String> = m.account_names().ok()?.into_iter().filter(|n| n.eq_ignore_ascii_case(user)).collect();
        (hits.len() == 1).then(|| hits.into_iter().next()).flatten()
    }

    /// Projection (`account_names`), compared by [`crate::format::loose_name`].
    fn accounts_like(&self, q: &str) -> Vec<String> {
        let Some(m) = &self.meta else { return self.rest(|f| f.accounts_like(q)) };
        let want = crate::format::loose_name(q);
        if want.is_empty() {
            return Vec::new();
        }
        m.account_names().unwrap_or_default().into_iter().filter(|n| crate::format::loose_name(n) == want).collect()
    }

    /// Projection (`MetaReader::clubs`, v1 `contributors._measure_clubs`).
    fn clubs(&self) -> Vec<ClubView> {
        match self.meta.as_ref().map(|m| m.clubs(now_ms())) {
            Some(Ok(clubs)) => {
                clubs.into_iter().map(|c| ClubView { slug: c.slug, label: c.label.to_string(), members: c.members }).collect()
            }
            _ => self.rest(|f| f.clubs()),
        }
    }

    /// Queue copy (`Pref`, `Serving`, pings) + projection (`notify_ready`,
    /// the campaigns a worker can follow), v1 `notification_settings` GET.
    fn account_settings(&self, user: &str) -> AccountSettings {
        let (Some(m), Some(queue)) = (&self.meta, &self.queue) else { return self.rest(|f| f.account_settings(user)) };
        let Ok(q) = queue.read() else { return self.rest(|f| f.account_settings(user)) };
        let q = &q.state;
        let pref = q.pref(user);
        let now = now_ms();
        // `_worker_pings`: the account's machines (slot-free), most recently
        // seen first, at most 30; then configured machines not seen lately.
        let mut pings: Vec<(String, i64)> = q
            .pings()
            .filter(|((_, u), _)| u == user)
            .map(|((machine, _), p)| (av2_queue::machine_base(machine).to_string(), p.last_seen))
            .collect();
        pings.sort_by_key(|p| std::cmp::Reverse(p.1));
        let mut machines: Vec<(String, Option<i64>)> = Vec::new();
        for (base, seen) in pings {
            if !base.is_empty() && !machines.iter().any(|(m, _)| *m == base) && machines.len() < 30 {
                machines.push((base, Some(seen)));
            }
        }
        let mut configured: Vec<(String, av2_queue::Serving)> =
            q.servings().filter(|((a, _), _)| a == user).map(|((_, machine), s)| (machine.clone(), s.clone())).collect();
        configured.sort_by(|a, b| a.0.cmp(&b.0));
        for (machine, _) in &configured {
            if !machines.iter().any(|(m, _)| m == machine) {
                machines.push((machine.clone(), None));
            }
        }
        let recent_after = now - i64::from(crate::pages::settings::RECENT_DAYS) * 86_400_000;
        let workers = machines
            .into_iter()
            .map(|(machine, seen)| {
                let row = configured.iter().find(|(m, _)| *m == machine).map(|(_, s)| s);
                SettingsWorker {
                    mode: row.map(|s| s.mode.as_form()).unwrap_or_default().into(),
                    campaign: row.and_then(|s| s.campaign).map(|c| c.to_string()).unwrap_or_default(),
                    seen: seen.map(|t| crate::time::ago(t / 1000, now / 1000)).unwrap_or_default(),
                    recent: seen.is_some_and(|t| t >= recent_after),
                    share: crate::pages::settings::machine_share_text(row.and_then(|s| s.serve_for.as_deref())),
                    machine,
                }
            })
            .collect();
        // `_campaign_choices`: the open campaigns, most voted first (the
        // unsolved-root filter of v1 needs the graph's status of each root).
        let mut campaigns: Vec<av2_projection::query::Campaign> =
            ["ACTIVE", "PAUSED"].iter().filter_map(|st| m.campaigns(st).ok()).flatten().collect();
        campaigns.sort_by(|a, b| b.votes.cmp(&a.votes).then(a.id.cmp(&b.id)));
        campaigns.truncate(50);
        AccountSettings {
            user: user.to_string(),
            notices: notice_prefs(m.notice_prefs(user).unwrap_or_default()),
            lifo: pref.lifo_queue,
            serve_order: match pref.serve_order {
                av2_queue::ServeOrder::Queue => "queue".into(),
                av2_queue::ServeOrder::Others => "others".into(),
                av2_queue::ServeOrder::Own if pref.mine_before_shared => "mine".into(),
                av2_queue::ServeOrder::Own => "own".into(),
            },
            serve_for: pref.serve_for.join(", "),
            serve_campaign: pref.serve_campaign.filter(|&c| c > 0),
            campaigns: campaigns.into_iter().map(|c| (c.id as i64, c.name)).collect(),
            workers,
            unanalysed: m.request_default(user).ok().flatten(),
            names: m.account_names().unwrap_or_default(),
            discreet: m.discreet(user).unwrap_or(false),
        }
    }

    /// The signed-in parts of the explorer, from the queue copy, read in one
    /// store snapshot (the place in the queue reads the positions' status).
    fn viewer(&self, key: &str, user: &str, is_staff: bool) -> ViewerExplorer {
        let following = self.meta.as_ref().is_some_and(|m| m.is_following(user, key).unwrap_or(false));
        let Some(queue) = self.queue.as_ref() else { return ViewerExplorer { may_choose: is_staff, following, ..Default::default() } };
        let now = now_ms();
        self.reader
            .read(|v| {
                let id = Self::lookup(v, key)?;
                let ext = av2_rules::read::ext_of(v, id);
                let q = queue.read().ok()?;
                let q = &q.state;
                let completed_max = q.completed_max_budget(id.0, &ExtLadder(&ext));
                // v1 `request_ladder_state`: the first rung above what this
                // position completed.
                let due = match completed_max {
                    None => v.fen(id).map_or(LADDER[0], |f| first_search_of(&f)),
                    Some(c) => LADDER[..4].iter().copied().find(|&r| r > c).unwrap_or(LADDER[3]),
                };
                // The cheap lookup first (the position's live rows, an index
                // read): the place is only looked up when the visitor has a
                // waiting request here, and then from the shared cache (one
                // merge of the service order per 20 s at most).
                let live = q.live_tasks_of(id.0);
                let first = live.first().map(|t| (t.id, t.state));
                let own =
                    live.iter().find(|t| t.state == TState::Pending && t.source == av2_queue::Source::User && t.asked_by(user)).map(|t| {
                        let said = first == Some((t.id, TState::Pending));
                        let env = av2_queue::GraphEnv::new(v);
                        let places = self.places.get(now, || q.queue_places(now, &env));
                        let ahead = places.as_ref().and_then(|p| p.ahead(t.id, p.served_since(q, now)));
                        let place = if said { None } else { ahead.map(|a| a as u32 + 1) };
                        OwnRequest {
                            task_id: t.id,
                            can_move: q.site_can_move(t.id, user),
                            place,
                            backers: t.also.len() as u32,
                            joined: t.requested_by != user,
                            pace: (t.effective_account() == user).then(|| {
                                let started = q.starts_by_account(now).get(user).copied().unwrap_or(0);
                                (started as u64, q.user_pending_of(user) as u64)
                            }),
                        }
                    });
                Some(ViewerExplorer {
                    // `Profile.enabled` is the accounts' half of v1 `may_choose`
                    // (`depth.may_choose`): not checked here yet.
                    may_choose: is_staff || q.ran_a_worker(user, now),
                    due,
                    improve: q.improve_budget(id.0, &av2_queue::GraphEnv::new(v)),
                    completed_max,
                    small: av2_queue::budget::small_first().is_some(),
                    own,
                    suggestion: None,
                    description: None,
                    unanalysed: None,
                    following,
                })
            })
            .map(|mut out| {
                out.suggestion = self.pending_suggestion(key, user);
                out.description = self
                    .meta
                    .as_ref()
                    .and_then(|m| m.waiting_description(key, user).ok().flatten())
                    .map(|d| OpeningDescription { text: d.text, link: d.link });
                out.unanalysed = self.meta.as_ref().and_then(|m| m.request_default(user).ok().flatten());
                out
            })
            .unwrap_or_default()
    }

    /// Projection (`pending_suggestions_count`); the fixture's without one.
    fn suggestions_pending(&self) -> u64 {
        match &self.meta {
            Some(m) => m.pending_suggestions_count().unwrap_or(0) + m.pending_descriptions_count().unwrap_or(0),
            None => self.rest(|f| f.suggestions().pending_total),
        }
    }

    /// Projection (the people door's name tables, #430): v1 `views.suggestions`
    /// with `name_vote_views.flags_context`, `hidden_context` and
    /// `routes_context`.  Names read through `with_names` (catalogue and
    /// community layer); line labels from the graph.
    fn suggestions(&self) -> SuggestionsView {
        let Some(m) = &self.meta else { return self.rest(|f| f.suggestions()) };
        self.moderation(m).unwrap_or_default()
    }

    /// Projection (`name_tallies`, `name_votes_of`, `open_flag_rows`).
    fn name_votes(&self, voter: Option<&str>) -> NameVotes {
        self.meta
            .as_ref()
            .and_then(|m| self.name_votes_from(m, voter))
            .unwrap_or(NameVotes { min_votes: self.min_votes, ..NameVotes::default() })
    }

    fn validated_play(&self, key: &str, raw: &str) -> Option<Vec<String>> {
        if raw.is_empty() {
            return None;
        }
        self.reader.read(|v| av2_view::lineage::validated_route(v, raw, key)).map(|(steps, _)| steps.into_iter().map(|s| s.uci).collect())
    }

    fn play_as_line(&self, key: &str, raw: &str) -> Option<String> {
        route_line(key, &self.validated_play(key, raw)?)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use av2_model::{Core, Edge, Fingerprint, GraphWrite, Move, Status as MStatus};

    /// The line to mate: the winner's shortest move, the longest reply, and
    /// where the tree ends the line that solved the position.
    #[test]
    fn the_line_to_mate() {
        let (mut s, dir) = store();
        let reader = s.reader();
        let (root, k) = kids(&reader);
        let mut b = s.batch();
        let won = |c: &mut Core, plies: u16| {
            c.set_status(MStatus::WhiteWin, av2_model::Closure::Minimax, av2_model::Proof::Engine);
            c.mate_in = plies;
        };
        for (id, plies) in [(root, 5), (kid(&k, "g1f3"), 4), (kid(&k, "e2e4"), 6)] {
            let mut c = b.core(id);
            won(&mut c, plies);
            b.put_core(id, c).unwrap();
        }
        let nf3 = b.fen(kid(&k, "g1f3")).unwrap();
        let mut edges = Vec::new();
        for (uci, plies) in [("a7a6", 1), ("b7b6", 3), ("e7e5", 0)] {
            let fen = av2_chess::canonical_fen(&av2_chess::apply_move(&nf3, uci).unwrap());
            let mut c = Core::default();
            if plies > 0 {
                won(&mut c, plies);
            }
            let id = b.create(av2_chess::key_of(&fen).fingerprint(), Some(&fen), c).unwrap();
            if uci == "b7b6" {
                let line = b.put_blob(b"f3e5 a7a6 e5f7").unwrap();
                b.put_ext(id, av2_model::Ext { won_line: line, ..Default::default() }).unwrap();
            }
            edges.push(Edge { child: id, mv: Move::parse(uci).unwrap() });
        }
        b.set_children(kid(&k, "g1f3"), &edges).unwrap();
        s.commit(b, &[]).unwrap();
        let site = StoreSite::new(s.reader(), None, None);
        let line = site.mate_line(&site.root_key(), "");
        assert_eq!(line.iter().map(|l| l.uci.as_str()).collect::<Vec<_>>(), ["g1f3", "b7b6", "f3e5", "a7a6", "e5f7"]);
        assert_eq!(line.iter().map(|l| l.num.as_str()).collect::<Vec<_>>(), ["1.", "", "2.", "", "3."]);
        assert_eq!(line[1].url, format!("/atomicdb/explore/{}/?play=g1f3%2Cb7b6", line[1].key));
        // The tree doesn't have the last three: moves to read, not links to a page that isn't there.
        assert!(line[2..].iter().all(|l| l.key.is_empty() && l.url.is_empty() && !l.san.is_empty()));
        // From inside the line, with and without the moves that lead there.
        let nf3 = key_hex(&reader, kid(&k, "g1f3"));
        let after = site.mate_line(&nf3, "g1f3");
        assert_eq!((after.len(), after[0].num.as_str(), after[0].san.as_str()), (4, "1...", "b6"));
        assert_eq!(site.mate_line(&nf3, "")[0].url, format!("/atomicdb/explore/{}/", after[0].key));
        // The mate below hasn't reached the start yet: the same line.
        let mut b = s.batch();
        let mut c = b.core(root);
        c.mate_in = av2_model::record::NO_MATE;
        b.put_core(root, c).unwrap();
        s.commit(b, &[]).unwrap();
        assert_eq!(site.mate_line(&site.root_key(), "").len(), 5);
        // Nothing to show on an open position or on one nobody knows.
        assert!(site.mate_line(&key_hex(&reader, kid(&k, "e2e3")), "").is_empty() && site.mate_line(&"0".repeat(64), "").is_empty());
        done((site, reader), s, dir);
    }

    /// The page's moves are a line only when a declared one could be them.
    #[test]
    fn the_moves_of_a_page_as_a_line() {
        let moves = |s: &str| s.split(',').map(str::to_string).collect::<Vec<_>>();
        let key = |m: &[String]| {
            let fen = m.iter().fold(av2_chess::start_fen(), |f, u| av2_chess::apply_move(&f, u).unwrap());
            av2_chess::key_of(&fen).to_hex()
        };
        let (a, b) = (moves("b1c3,f7f6,g1f3"), moves("g1f3,f7f6,b1c3"));
        assert_eq!(key(&a), key(&b), "one position");
        assert_eq!(route_line(&key(&a), &a).as_deref(), Some("b1c3,f7f6,g1f3"), "in the order played");
        assert_eq!(route_line(&key(&a), &b).as_deref(), Some("g1f3,f7f6,b1c3"));
        assert_eq!(route_line(&av2_chess::root_key().to_hex(), &a), None, "another position");
        let there_and_back = moves("g1f3,g8f6,f3g1,f6g8,e2e3");
        assert_eq!(route_line(&key(&there_and_back), &there_and_back), None, "repeats a position");
    }

    #[test]
    fn a_route_ends_on_its_position() {
        assert_eq!(route_end(""), None);
        assert_eq!(route_end("e2e5"), None);
        let nf3 = av2_chess::apply_move(&av2_chess::start_fen(), "g1f3").unwrap();
        assert_eq!(route_end("g1f3"), Some(av2_chess::key_of(&nf3).to_hex()));
    }

    /// A store with the start position and its children, two of them valued.
    pub(crate) fn store() -> (av2_store::Store, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "av2-web-store-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let cfg = av2_store::Config { durable: false, ..Default::default() };
        let mut s = av2_store::Store::create(&dir, cfg).unwrap();
        let mut b = s.batch();
        let root_fen = av2_chess::start_fen();
        let fp = |fen: &str| -> Fingerprint { av2_chess::key_of(fen).fingerprint() };
        let mut rc = Core { eval_cp: 545, best_move: Move::parse("g1f3").unwrap(), ..Default::default() };
        rc.set_flag(av2_model::record::F_EXPANDED, true);
        let root = b.create(fp(&root_fen), Some(&av2_chess::canonical_fen(&root_fen)), rc).unwrap();
        let mut edges = Vec::new();
        for (i, c) in av2_chess::expansion(&root_fen).unwrap().into_iter().enumerate() {
            let mut cc = Core::default();
            cc.set_flag(av2_model::record::F_BLACK_TO_MOVE, true);
            match c.uci.as_str() {
                "g1f3" => cc.eval_cp = 541,
                "e2e3" => cc.eval_cp = 412,
                _ => {}
            }
            if i == 19 {
                cc.set_status(MStatus::Draw, av2_model::Closure::Minimax, av2_model::record::Proof::None);
            }
            let id = b.create(fp(&c.fen), Some(&c.fen), cc).unwrap();
            edges.push(Edge { child: id, mv: Move::parse(&c.uci).unwrap() });
        }
        b.set_children(root, &edges).unwrap();
        s.commit(b, &[]).unwrap();
        (s, dir)
    }

    #[test]
    fn explorer_from_the_store() {
        let (s, dir) = store();
        let site = StoreSite::new(s.reader(), None, None).with_fixture(FixtureSite::load().unwrap());
        let root = site.root_key();
        let e = site.explorer(&root, &[]).expect("root");
        assert_eq!(e.legal.len(), 20);
        assert_eq!(e.rows.len(), 20);
        assert_eq!((e.rows[0].uci.as_str(), e.rows[0].san.as_str(), e.rows[0].score), ("g1f3", "Nf3", Some(541)));
        assert_eq!(e.rows[1].uci, "e2e3");
        assert_eq!(e.pos.score, Some(545));
        assert_eq!(e.pos.best_move.as_deref(), Some("g1f3"));
        assert!(e.line_from_root && e.line.is_empty());
        let nf3 = e.rows[0].key.clone();
        let child = site.explorer(&nf3, &["g1f3".into()]).expect("child");
        assert_eq!(child.line.len(), 1);
        assert_eq!(child.line[0].san, "Nf3");
        assert_eq!(child.parents.len(), 1);
        assert!(child.legal.iter().any(|m| m.san == "Nf6"));
        // Versions: a commit that does not touch the page keeps its version.
        let v1 = site.page_version(PageKind::Explorer, Some(&root));
        assert_eq!(v1, site.page_version(PageKind::Explorer, Some(&root)));
        assert!(site.explorer(&"0".repeat(64), &[]).is_none());
        done(site, s, dir);
    }

    /// jean_heibig and Max, 29-Dec-2026: a move nobody searched shows what a
    /// quick look saw, the best one first, and never over a real score.
    #[test]
    fn a_move_nobody_searched_shows_its_quick_look() {
        use av2_store::looks::{Look, Looks};
        let (s, dir) = store();
        let looks = Arc::new(Looks::create(&dir.join("looks.bin"), 100).unwrap());
        let site = StoreSite::new(s.reader(), None, None).with_quick_looks(looks.clone());
        let root = site.root_key();
        let plain = site.explorer(&root, &[]).unwrap();
        assert!(plain.rows.iter().all(|r| r.look.is_none()));
        let v0 = site.page_version(PageKind::Explorer, Some(&root));
        let id = |uci: &str| {
            let key = &plain.rows.iter().find(|r| r.uci == uci).unwrap().key;
            s.reader().read(|v| StoreSite::lookup(v, key).unwrap().0)
        };
        // Every child has Black to move; the looks are from White's side.
        for (uci, look) in [
            ("g1f3", Look::Eval(999)),
            ("b1c3", Look::Eval(-80)),
            ("d2d4", Look::Eval(310)),
            ("a2a3", Look::Mate(-3)),
            ("e2e4", Look::Mate(4)),
        ] {
            assert!(looks.put(id(uci), look));
        }
        let e = site.explorer(&root, &[]).unwrap();
        assert_eq!((e.rows[0].uci.as_str(), e.rows[0].score, e.rows[0].look), ("g1f3", Some(541), None), "a search counts more");
        let seen: Vec<(&str, i32)> = e.rows.iter().filter_map(|r| Some((r.uci.as_str(), r.look?))).collect();
        // The move itself is one of White's moves to the mate.
        assert_eq!(seen, [("e2e4", 9_995), ("d2d4", 310), ("b1c3", -80), ("a2a3", -9_997)]);
        let first = e.rows.iter().position(|r| r.look.is_some()).unwrap();
        assert_eq!(
            first,
            plain.rows.iter().position(|r| r.score.is_none() && !r.status.is_closed()).unwrap(),
            "the group stays where it was"
        );
        assert_eq!(e.rows.len(), 20);
        assert_ne!(v0, site.page_version(PageKind::Explorer, Some(&root)), "a new look rebuilds the page");
        done(site, s, dir);
    }

    /// BKD-4.4 on the page (math_god, 23-Dec-2026): his position after
    /// 10.Ne5, +12.61 with a best reply at +12.83 and 27 replies unsearched.
    #[test]
    fn with_the_plain_minimax_a_reply_without_a_number_can_hold_either_side() {
        use crate::read::Held;
        let white = Core { backed_eval: 299, ..Default::default() };
        let mut black = white;
        black.set_flag(av2_model::record::F_BLACK_TO_MOVE, true);
        // White: every move known gives less than the ones with no number.
        assert_eq!(held_plain(&white, &[Some(120), None, Some(-50)]), Some(Held { replies: 1, best: Some(120) }));
        assert_eq!(held_plain(&white, &[Some(299), None]), None, "the best move known gives the eval");
        assert_eq!(held_plain(&white, &[Some(120)]), None, "every move has a number");
        // Black: they give White more.
        assert_eq!(held_plain(&black, &[Some(700), None, None]), Some(Held { replies: 2, best: Some(-700) }));
        assert_eq!(held_plain(&black, &[Some(10_000), None]), Some(Held { replies: 1, best: None }));
        assert_eq!(held_plain(&black, &[Some(100), None]), None);
        assert_eq!(held_plain(&Core::default(), &[Some(1), None]), None, "its own search");
    }

    #[test]
    fn a_held_value_says_what_holds_it() {
        let mut core = Core { backed_eval: 1261, ..Default::default() };
        core.set_flag(av2_model::record::F_BLACK_TO_MOVE, true);
        let lines = || Some(br#"[{"move":"g5g4","eval_cp":1056},{"move":"c8e6","eval_cp":1261}]"#.to_vec());
        let replies = [Some(1283), Some(1370), None, None];
        assert_eq!(held_by(&core, false, lines, &replies), Some(crate::read::Held { replies: 2, best: Some(-1283) }));
        // Every known reply loses: no eval to name.
        assert_eq!(held_by(&core, false, lines, &[Some(10_000), None]), Some(crate::read::Held { replies: 1, best: None }));
        // All replies known, or the best reply is the value: nothing holds it.
        assert_eq!(held_by(&core, false, lines, &replies[..2]), None);
        assert_eq!(held_by(&core, false, lines, &[Some(1261), None]), None);
        // A value that is not the last line's is not this rule's.
        assert_eq!(held_by(&Core { backed_eval: 1250, ..core }, false, lines, &replies), None);
        // With the three rules it is held at its own search's number.
        let own = Core { eval_cp: 1056, backed_eval: 1056, ..core };
        assert_eq!(held_by(&own, false, lines, &replies), None);
        assert_eq!(held_by(&own, true, lines, &replies), Some(crate::read::Held { replies: 2, best: Some(-1283) }));
        // White to move is never held.
        assert_eq!(held_by(&Core { backed_eval: 1261, ..Default::default() }, false, lines, &replies), None);
    }

    /// The moves without a value: no better than the last line, for the side
    /// to move; nothing with one line, a mate line or a solved position.
    #[test]
    fn the_last_line_limits_the_other_moves() {
        let two = br#"[{"move":"g5g4","eval_cp":1056},{"move":"c8e6","eval_cp":1261}]"#;
        let mut black = Core::default();
        black.set_flag(av2_model::record::F_BLACK_TO_MOVE, true);
        let want = |cp| Some(crate::read::Limit { cp, lines: vec!["g5g4".into(), "c8e6".into()] });
        assert_eq!(limit_of(&black, Some(two)), want(-1261));
        assert_eq!(limit_of(&Core::default(), Some(two)), want(1261));
        assert_eq!(limit_of(&black, Some(br#"[{"move":"g5g4","eval_cp":1056}]"#)), None);
        assert_eq!(limit_of(&black, Some(br#"[{"move":"g5g4","eval_cp":1056},{"move":"c8e6","mate":5}]"#)), None);
        // A last line that loses is a limit, one that wins is not.
        let mate = br#"[{"move":"g5g4","eval_cp":1056},{"move":"c8e6","eval_cp":9990}]"#;
        assert_eq!(limit_of(&black, Some(mate)), want(-9990));
        assert_eq!(limit_of(&Core::default(), Some(mate)), None);
        use crate::pages::explore as page;
        use av2_rules::bands;
        assert_eq!((page::MATE_BASE, page::TB_LOW, page::TB_TOP), (bands::MATE_BASE, bands::TB_LOW, bands::TB_TOP));
        assert_eq!(limit_of(&black, None), None);
        let mut solved = black;
        solved.set_status(av2_model::Status::WhiteWin, av2_model::Closure::Tb, av2_model::Proof::None);
        assert_eq!(limit_of(&solved, Some(two)), None);
    }

    /// The mark in the table of the position above, from the store.
    #[test]
    fn the_row_of_a_held_position_is_marked() {
        let (mut s, dir) = store();
        let site = StoreSite::new(s.reader(), None, None).with_fixture(FixtureSite::load().unwrap());
        let root = site.root_key();
        let nf3 = site.explorer(&root, &[]).unwrap().rows[0].key.clone();
        let id = s.reader().read(|v| StoreSite::lookup(v, &nf3)).unwrap();
        let fen = s.reader().read(|v| v.fen(id)).unwrap();
        let mut b = s.batch();
        let mut edges = Vec::new();
        for c in av2_chess::expansion(&fen).unwrap() {
            let cc = Core { eval_cp: if c.uci == "e7e5" { 700 } else { av2_model::record::NO_CP }, ..Default::default() };
            let child = b.create(av2_chess::key_of(&c.fen).fingerprint(), Some(&c.fen), cc).unwrap();
            edges.push(Edge { child, mv: Move::parse(&c.uci).unwrap() });
        }
        b.set_children(id, &edges).unwrap();
        let blob = b.put_blob(br#"[{"move":"e7e5","eval_cp":500},{"move":"g8f6","eval_cp":600}]"#).unwrap();
        b.put_core(id, Core { backed_eval: 600, backed_plies: 1, ..b.core(id) }).unwrap();
        b.put_ext(id, av2_model::Ext { analysis: blob, nodes_invested: 128_000_000, ..Default::default() }).unwrap();
        s.commit(b, &[]).unwrap();
        let above = site.explorer(&root, &[]).unwrap();
        let row = above.rows.iter().find(|r| r.key == nf3).unwrap();
        assert_eq!(row.held, Some(crate::read::Held { replies: edges.len() as u32 - 1, best: Some(-700) }));
        assert!(above.pos.held.is_none() && above.rows.iter().filter(|r| r.held.is_some()).count() == 1);
        let page = site.explorer(&nf3, &["g1f3".into()]).unwrap();
        assert_eq!(page.pos.held, row.held);
        // Every reply without a value shows the last line, but not the one
        // that heads it.
        let html = crate::pages::explore::render(page, &["g1f3".into()]).body;
        assert_eq!(html.matches("data-orig=\"&lt;-600\"").count() + html.matches("data-orig=\"<-600\"").count(), edges.len() - 2, "{html}");
        assert!(crate::pages::explore::render(above, &[]).body.contains("leftover"));
        done(site, s, dir);
    }

    /// math_god, 18-Dec-2026: a position spawned by FEN has no line from the
    /// start, and the moves played from it are still shown, after "…", as
    /// v1 did; each step opens its position without a route.
    #[test]
    fn a_line_that_misses_the_start_is_shown_after_an_ellipsis() {
        let (mut s, dir) = store();
        let fp = |fen: &str| -> Fingerprint { av2_chess::key_of(fen).fingerprint() };
        let spawn_fen = "rnbqkbnr/pppp1ppp/8/4p3/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 1";
        let mut b = s.batch();
        let spawned = b.create(fp(spawn_fen), Some(&av2_chess::canonical_fen(spawn_fen)), Core::default()).unwrap();
        let next = av2_chess::expansion(spawn_fen).unwrap().into_iter().find(|c| c.uci == "g1f3").unwrap();
        let mut cc = Core::default();
        cc.set_flag(av2_model::record::F_BLACK_TO_MOVE, true);
        let child = b.create(fp(&next.fen), Some(&next.fen), cc).unwrap();
        b.set_children(spawned, &[Edge { child, mv: Move::parse("g1f3").unwrap() }]).unwrap();
        s.commit(b, &[]).unwrap();
        let site = StoreSite::new(s.reader(), None, None).with_fixture(FixtureSite::load().unwrap());
        let top = av2_chess::key_of(spawn_fen).to_hex();
        let e = site.explorer(&top, &[]).expect("the spawned position");
        assert!(e.line.is_empty() && !e.line_from_root, "nothing above it: move order unknown");
        let k = av2_chess::key_of(&next.fen).to_hex();
        let e = site.explorer(&k, &[]).expect("its child");
        assert!(!e.line_from_root);
        assert_eq!(e.line_top_key.as_deref(), Some(top.as_str()));
        assert_eq!(e.line.iter().map(|s| (s.num.as_str(), s.san.as_str())).collect::<Vec<_>>(), [("", "Nf3")]);
        assert_eq!(e.line[0].url, format!("/atomicdb/explore/{k}/"));
        let page = crate::pages::explore::render(e, &[]);
        assert!(page.body.contains(&format!("href=\"/atomicdb/explore/{top}/\"")) && page.body.contains("Earlier moves"), "the … link");
        done(site, s, dir);
    }

    #[test]
    fn pages_render_over_the_store() {
        let (s, dir) = store();
        let site: Arc<dyn SiteRead> = Arc::new(StoreSite::new(s.reader(), None, None).with_fixture(FixtureSite::load().unwrap()));
        let e = site.explorer(&site.root_key(), &[]).unwrap();
        let page = crate::pages::explore::render(e, &[]);
        assert!(page.body.contains("<strong data-uci=\"g1f3\" title=\"g1f3\">Nf3</strong>"));
        assert!(site.home().total.unwrap() >= 21);
        done(site, s, dir);
    }

    /// Without the fixture (production) a page with no source yet is empty,
    /// never sample rows; the explorer and the queue's backlog box still come
    /// from the store and the queue copy.
    #[test]
    fn no_sample_rows_without_the_fixture() {
        let (s, dir) = store();
        let queue: SharedQueue = Arc::new(av2_queue::Published::new(QueueCopy::default()));
        let site = StoreSite::new(s.reader(), None, Some(queue));
        assert!(site.explorer(&site.root_key(), &[]).is_some());
        assert!(site.roots().openings.is_empty() && site.roots().positions.is_empty());
        assert!(site.workers().workers.is_empty());
        assert!(site.milestones().is_empty() && site.campaigns().is_empty());
        assert_eq!(site.suggestions(), SuggestionsView::default());
        assert!(site.contributor("Torom", false).is_none() && site.account_queue("Torom").is_none());
        let q = site.queue();
        assert!(q.rows.is_empty());
        assert_eq!(
            q.backlog.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(),
            ["lost-lines", "shallow", "clear-wins", "deep-wins", "best-line", "held-replies"]
        );
        assert!(q.backlog.iter().all(|b| b.open == 0 && !b.fully_adopted));
        let page = crate::pages::queue::render(q, None, BacklogViewer::default(), Default::default());
        assert!(page.body.contains("Community backlog") && page.body.contains("Lost lines") && !page.body.contains("Deep wins"));
        assert_eq!(site.backlog_viewer("eve"), BacklogViewer { places: 500.0, ..Default::default() });
        assert!(crate::pages::milestones::render(site.roots(), site.milestones(), "").body.contains("Nothing solved yet."));
        done(site, s, dir);
    }

    /// jean_heibig, 29-Dec-2026: a note climbs beside the evals, and the page
    /// above it changes; without the switch nothing does.
    #[test]
    fn a_note_shows_on_the_page_above() {
        use av2_facts::meta::{Meta, MetaOp};
        let (s, dir) = store();
        let db = dir.join("meta.sqlite");
        let mut p = av2_projection::Projector::open(&db, Box::new(av2_projection::NoResolver)).unwrap();
        let site = |on: bool| {
            let site = StoreSite::new(s.reader(), None, None).with_meta(Arc::new(MetaReader::open(&db).unwrap())).inline_snapshots();
            if on { site.with_notes(NoteRules { first: ["jean".to_string()].into(), next: vec![] }) } else { site }
        };
        let start = site(true).root_key();
        let below = site(true).explorer(&start, &[]).unwrap().rows.iter().find(|r| r.uci == "e2e4").unwrap().key.clone();
        let version = |on: bool| site(on).page_version(PageKind::Explorer, Some(&start));
        let (off, before) = (version(false), version(true));
        // bob and eve differ, and jean settles it.
        for (seq, who, result) in [(1, "bob", "DRAW"), (2, "eve", "WHITE_WIN"), (3, "jean", "WHITE_WIN")] {
            let op = MetaOp::Note { account: who.into(), key: below.clone(), result: result.into(), sure: 2, tags: vec![], why: "".into() };
            p.apply_frame(seq, &[Meta::new(1, op).to_fact()]).unwrap();
            p.commit().unwrap();
            let shown = site(true).explorer(&start, &[]).unwrap();
            let want = (who == "jean").then_some([Status::Unknown, Status::WhiteWin, Status::WhiteWin]);
            assert_eq!(shown.notes.and_then(|n| n.levels), want);
            assert_eq!(shown.pos.score, Some(545), "the eval stays");
            assert_eq!(version(true) != before, who == "jean");
            let flags = site(true).note_flags();
            assert_eq!(flags.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(), if who == "eve" { vec![below.as_str()] } else { vec![] });
        }
        // The first click is an intuition; what jean says next shows on the
        // same site at once, and so does taking it back.
        let kept = site(true);
        for (seq, sure, want) in [
            (4, 1, [Status::Unknown, Status::Unknown, Status::WhiteWin]),
            (5, 3, [Status::WhiteWin, Status::WhiteWin, Status::WhiteWin]),
            (6, 2, [Status::Unknown, Status::WhiteWin, Status::WhiteWin]),
        ] {
            let op = MetaOp::Note {
                account: "jean".into(),
                key: below.clone(),
                result: "WHITE_WIN".into(),
                sure,
                tags: vec![],
                why: "".into(),
            };
            p.apply_frame(seq, &[Meta::new(seq as i64, op).to_fact()]).unwrap();
            p.commit().unwrap();
            assert_eq!(kept.explorer(&start, &[]).unwrap().notes.and_then(|n| n.levels), Some(want));
        }
        // bob's record: a note of theirs on a position that is solved.
        let e = site(true).explorer(&start, &[]).unwrap();
        let solved = e.rows.iter().find(|r| r.status == Status::Draw).unwrap().key.clone();
        let of = |k: &str| site(true).page_version(PageKind::Explorer, Some(k));
        let below_before = of(&below);
        let op = MetaOp::Note { account: "bob".into(), key: solved, result: "DRAW".into(), sure: 1, tags: vec![], why: "".into() };
        p.apply_frame(7, &[Meta::new(7, op).to_fact()]).unwrap();
        p.commit().unwrap();
        assert_ne!(of(&below), below_before, "a page with a note of bob's shows the new record");
        // Too many men for a note of its own; and the switch off.
        let (page, below) = (site(true).explorer(&start, &[]).unwrap().notes.unwrap(), site(true).takes_note(&below));
        assert!(!page.ask && page.rows.is_empty() && page.ending.is_empty() && !below);
        assert!(site(false).explorer(&start, &[]).unwrap().notes.is_none());
        assert_eq!(version(false), off);
        done(p, s, dir);
    }

    #[test]
    fn relational_pages_from_the_projection() {
        let (s, dir) = store();
        let db = dir.join("meta.sqlite");
        // An empty projection: the schema, no rows.
        drop(av2_projection::Projector::open(&db, Box::new(av2_projection::NoResolver)).unwrap());
        let meta = Arc::new(MetaReader::open(&db).unwrap());
        let site = StoreSite::new(s.reader(), None, None).with_fixture(FixtureSite::load().unwrap()).with_meta(meta).inline_snapshots();
        // The fixture has boards and club members; the empty projection none.
        let lb = site.leaderboard();
        assert!(lb.last_24h.is_empty() && lb.week.is_empty() && lb.all_time.is_empty());
        let clubs = site.clubs();
        assert_eq!(clubs.iter().map(|c| c.slug.as_str()).collect::<Vec<_>>(), ["100t", "10t", "1t", "100b", "10b", "1b"]);
        assert!(clubs.iter().all(|c| c.members.is_empty()));
        let page = crate::pages::clubs::render(clubs, Some("1t")).unwrap();
        assert!(page.body.contains("Nobody has reached the 1T club yet."));
        // The people pages: nobody has activity, no notice, no campaign.
        assert!(site.contributor("Torom", false).is_none());
        assert!(site.account_queue("Torom").is_none());
        let anon = site.account_queue("").unwrap();
        assert!(anon.leased.is_empty() && anon.pending.is_empty() && anon.done.is_empty());
        assert_eq!(site.notices(1, "Torom", 10), Notices::default());
        assert!(site.campaigns().is_empty());
        done(site, s, dir);
    }

    /// seaside_cliff, 23-Dec-2026: the uploaded proofs, everybody's and one
    /// account's; a discreet account has no name on the shared list; a
    /// position outside the tree has no link.
    #[test]
    fn proof_uploads_are_listed() {
        let (s, dir) = store();
        let reader = s.reader();
        let (_, k) = kids(&reader);
        let (nf3, e3) = (key_hex(&reader, kid(&k, "g1f3")), key_hex(&reader, kid(&k, "e2e3")));
        let root_key = av2_chess::root_key().to_hex();
        let (db, c) = meta_db(&dir);
        let put = |ts: i64, kind: &str, key: &str, payload: serde_json::Value| {
            c.execute("INSERT INTO db_event(ts, kind, key, payload) VALUES (?1, ?2, ?3, ?4)", (ts, kind, key, payload.to_string()))
                .unwrap();
        };
        let ok = |account: &str, outcome: &str, tb: u32, moves: u32, size: u32| serde_json::json!({"account": account, "outcome": outcome, "attacker": "WHITE", "moves": moves, "tablebases": tb, "positions": size});
        put(1_000, "PROVARI_ACCEPTED", &nf3, ok("eve", "closed", 0, 16, 2_365_055));
        put(2_000, "PROVARI_ACCEPTED", &e3, ok("Bob", "unchanged", 6, 40, 900));
        put(
            3_000,
            "PROVARI_REJECTED",
            &"ab".repeat(32),
            serde_json::json!({"account": "eve", "reason": "a <b>bad</b> move", "stage": "check", "moves": 99, "positions": 9_999_999}),
        );
        put(4_000, "NODE_CLOSED", &nf3, serde_json::json!({"account": "eve"}));
        c.execute("INSERT INTO discreet_account (account, since) VALUES ('Bob', 1)", []).unwrap();
        drop(c);
        let site = StoreSite::new(s.reader(), None, None).with_meta(Arc::new(MetaReader::open(&db).unwrap()));
        let all = site.proofs(None, "", 0);
        assert_eq!(
            all.iter().map(|p| (p.ts, p.user.as_str(), p.accepted)).collect::<Vec<_>>(),
            [(3, "eve", false), (2, "", true), (1, "eve", true)]
        );
        assert!(all[0].key.is_none() && all[0].text == "a <b>bad</b> move");
        assert_eq!(all[1].text, "Correct (White wins, with the tablebases), but the position already had a result that is as good.");
        assert_eq!((all[2].key.as_deref(), all[2].full.as_str()), (Some(nf3.as_str()), "1. Nf3"));
        assert!(all[2].fen.as_deref().is_some_and(|f| f.contains("5N2")) && all[0].fen.is_none());
        assert_eq!(
            all.iter().map(|p| (p.mate, p.size)).collect::<Vec<_>>(),
            [(None, None), (None, Some(900)), (Some(16), Some(2_365_055))]
        );
        assert_eq!(all[2].text, "The position closed: White wins, mate in at most 16 moves.");
        assert_eq!(site.proofs(Some("eve"), "", 0).len(), 2);
        assert_eq!(site.proofs(Some("Bob"), "", 0)[0].user, "Bob");
        assert!(site.proofs(Some("amy"), "", 0).is_empty() && site.proofs(None, "", 1).is_empty());
        let meta = site.meta.as_ref().unwrap();
        // The pages after the first (Moky, 29-Dec-2026), and the columns:
        // what shows no number (a refused proof, a mate through the
        // tablebases) is last both ways.
        let ts =
            |account, sort: &str, skip, n| meta.proof_uploads(account, sort, skip, n).unwrap().iter().map(|e| e.0.ts).collect::<Vec<_>>();
        assert_eq!((ts(None, "", 1, 9), ts(None, "", 1, 1), ts(Some("eve"), "", 1, 9)), (vec![2_000, 1_000], vec![2_000], vec![1_000]));
        assert_eq!((ts(None, "size", 0, 9), ts(None, "-size", 0, 9)), (vec![1_000, 2_000, 3_000], vec![2_000, 1_000, 3_000]));
        assert_eq!((ts(None, "mate", 0, 9), ts(None, "-mate", 0, 1)), (vec![1_000, 3_000, 2_000], vec![1_000]));
        assert_eq!(meta.proof_upload_counts("eve").unwrap(), (1, 2));
        assert_eq!((meta.proof_upload_counts("eve").unwrap(), meta.proof_upload_counts("Bob").unwrap()), ((1, 2), (1, 1)), "each once");
        // The operator's proofs and the workers' come by the ten thousand: on
        // the account's own page only.
        let c = av2_projection::rusqlite::Connection::open(&db).unwrap();
        let add = "INSERT INTO db_event(ts, kind, key, source, payload) VALUES (7000, 'PROVARI_ACCEPTED', ?1, ?2, ?3)";
        for (key, source) in [(&nf3, "operator"), (&root_key, "worker")] {
            c.execute(add, (key, source, ok("AtomicDB", "closed", 0, 9, 5).to_string())).unwrap();
        }
        assert_eq!((ts(None, "", 0, 9), ts(Some("AtomicDB"), "", 0, 9)), (vec![3_000, 2_000, 1_000], vec![7_000, 7_000]));
        assert_eq!(
            (meta.proof_upload_counts("AtomicDB").unwrap(), meta.proof_upload_counts("eve").unwrap()),
            ((2, 2), (1, 2)),
            "the new ones"
        );
        assert!(meta.proof_uploads(None, "size", 0, 9).unwrap().iter().all(|(_, more)| more.is_empty()));
        drop(c);
        assert_eq!(meta.proof_upload_counts("amy").unwrap(), (0, 0));
        let page = crate::pages::feeds::proofs(all, None, "size", 1).body;
        assert!(page.contains(">private<") && page.contains("a &lt;b&gt;bad&lt;/b&gt; move"), "{page}");
        assert!(page.contains("2,365,055") && page.contains("href=\"?sort=-size\"") && page.contains("href=\"?sort=mate\""), "{page}");
        assert!(page.contains("class=\"mini-board\"") && !page.contains("rel=\"next\""), "{page}");
        assert!(page.contains(&format!("href=\"/atomicdb/explore/{nf3}/\"")) && page.contains("not in the tree"), "{page}");
        assert!(!page.contains("proof-rest"), "one proof each: {page}");
        // Several proofs of one position are one row, the smallest (Max,
        // 29-Dec-2026): it comes first when the last of them is the newest.
        let c = av2_projection::rusqlite::Connection::open(&db).unwrap();
        for (ts, who, moves, size) in [(5_000, "amy", 16, 900_000), (6_000, "Bob", 20, 1_500_000)] {
            c.execute(
                "INSERT INTO db_event(ts, kind, key, payload) VALUES (?1, 'PROVARI_ACCEPTED', ?2, ?3)",
                (ts, &nf3, ok(who, "unchanged", 0, moves, size).to_string()),
            )
            .unwrap();
        }
        drop(c);
        let all = site.proofs(None, "", 0);
        assert_eq!(all.iter().map(|p| (p.ts, p.more.len())).collect::<Vec<_>>(), [(5, 2), (3, 0), (2, 0)]);
        let rest: Vec<_> = all[0].more.iter().map(|p| (p.ts, p.user.as_str(), p.size)).collect();
        assert_eq!(rest, [(6, "", Some(1_500_000)), (1, "eve", Some(2_365_055))]);
        assert_eq!(site.proofs(Some("eve"), "size", 0)[0].ts, 1, "of one account: its own");
        let page = crate::pages::feeds::proofs(all, None, "", 1).body;
        assert!(page.contains(">2 more<") && page.matches("class=\"proof-more\"").count() == 2, "{page}");
        assert!(page.contains(&format!("href=\"/atomicdb/api/proof?key={nf3}&amp;upload=7\"")), "{page}");
        done((site, reader), s, dir);
    }

    /// math_god, 25-Dec-2026: the page of a position that an uploaded proof
    /// decides offers the file, the list too; an open position does not.
    #[test]
    fn the_page_offers_the_uploaded_proof() {
        let (s, dir) = store();
        let reader = s.reader();
        let (_, k) = kids(&reader);
        let shut = k.iter().find(|(_, id)| reader.read(|v| !v.core(*id).is_open())).map(|(_, id)| key_hex(&reader, *id)).unwrap();
        let open = key_hex(&reader, kid(&k, "g1f3"));
        let (db, c) = meta_db(&dir);
        for key in [&shut, &open] {
            let payload = serde_json::json!({"account": "amy", "outcome": "closed", "bytes": 2_367_000, "positions": 2_365_055});
            c.execute("INSERT INTO db_event(ts, kind, key, payload) VALUES (1, 'PROVARI_ACCEPTED', ?1, ?2)", (key, payload.to_string()))
                .unwrap();
        }
        drop(c);
        let site = StoreSite::new(s.reader(), None, None).with_meta(Arc::new(MetaReader::open(&db).unwrap()));
        let file = |key: &str| site.explorer(key, &[]).unwrap().proof_file;
        assert_eq!(file(&shut), Some(ProofFile { bytes: 2_367_000, positions: 2_365_055, opens: false }));
        assert_eq!(file(&open), None);
        assert_eq!(file(&site.root_key()), None);
        let page = crate::pages::feeds::proofs(site.proofs(None, "", 0), None, "", 1).body;
        assert!(page.contains(&format!("href=\"/atomicdb/api/proof?key={shut}&amp;upload=1\"")), "{page}");
        done((site, reader), s, dir);
    }

    /// Max, 30-Dec-2026: what each account's searches solved, the mate as the
    /// tree has it now; a discreet account shows the number only.
    #[test]
    fn solved_positions_of_the_contributors() {
        let (mut s, dir) = store();
        let reader = s.reader();
        let (_, k) = kids(&reader);
        let (nf3, e3) = (kid(&k, "g1f3"), kid(&k, "e2e3"));
        let mut b = s.batch();
        let mut c = b.core(nf3);
        c.set_status(av2_model::Status::WhiteWin, av2_model::Closure::MatePv, av2_model::Proof::Engine);
        c.mate_in = 41;
        b.put_core(nf3, c).unwrap();
        s.commit(b, &[]).unwrap();
        let (db, c) = meta_db(&dir);
        let hour = now_ms() / 3_600_000;
        for (who, ago, n, mate, id) in
            [("eve", 0, 6, 55, e3), ("eve", 1, 1, 49, nf3), ("eve", 90, 5, 3, e3), ("bob", 1, 2, 49, nf3), ("amy", 2, 1, 9, e3)]
        {
            let key = av2_projection::closing::key_bytes(&key_hex(&reader, id)).unwrap();
            c.execute("INSERT INTO solved_hour VALUES (?1, ?2, ?3, ?4, ?5)", (who, hour - ago, n, mate, key)).unwrap();
        }
        c.execute("INSERT INTO discreet_account (account, since) VALUES ('bob', 1)", []).unwrap();
        drop(c);
        let site = StoreSite::new(s.reader(), None, None).with_meta(Arc::new(MetaReader::open(&db).unwrap()));
        let day = site.solved("");
        let best = BestSolve { key: key_hex(&reader, nf3), name: "1. Nf3".into(), mate: 21 };
        assert_eq!(day.by["eve"], SolvedRow { n: 7, best: Some(best) }, "1. e3 is open again: the next one, as long as it is now");
        assert_eq!(day.by["bob"], SolvedRow { n: 2, best: None }, "discreet");
        assert_eq!(day.by["amy"], SolvedRow { n: 1, best: None }, "open again");
        assert_eq!(day.note, None);
        let all = site.solved("all");
        assert_eq!(all.by["eve"].n, 12);
        assert!(all.note.is_some_and(|n| n.starts_with("Solved positions are counted since ") && n.ends_with('.')));
        done((site, reader), s, dir);
    }

    /// math_god, 29-Dec-2026: a position inside a proof finds the one it was
    /// uploaded for, through the winner's best moves only.
    #[test]
    fn a_position_inside_a_proof_finds_it() {
        use av2_model::{Closure, Status, record::Proof};
        let (mut s, dir) = store();
        let reader = s.reader();
        let (root, k) = kids(&reader);
        let (nf3, e3) = (kid(&k, "g1f3"), kid(&k, "e2e3"));
        let mut b = s.batch();
        for id in [root, nf3, e3] {
            let mut c = b.core(id);
            c.set_status(Status::WhiteWin, Closure::Solve, Proof::Provari);
            b.put_core(id, c).unwrap();
        }
        s.commit(b, &[]).unwrap();
        let (db, c) = meta_db(&dir);
        let start = key_hex(&reader, root);
        let payload = serde_json::json!({"account": "amy", "outcome": "closed", "bytes": 1_240, "positions": 9});
        let site = StoreSite::new(s.reader(), None, None).with_meta(Arc::new(MetaReader::open(&db).unwrap()));
        let above = |id: PosId| site.explorer(&key_hex(&reader, id), &[]).unwrap().proof_above;
        let add = "INSERT INTO db_event(ts, kind, key, payload) VALUES (1, 'PROVARI_ACCEPTED', ?1, ?2)";
        c.execute(add, (&key_hex(&reader, e3), payload.to_string())).unwrap();
        assert_eq!(above(nf3), None, "no proof goes through it");
        // A proof that comes after the first look at the list is found too.
        c.execute(add, (&start, payload.to_string())).unwrap();
        drop(c);
        assert_eq!(above(nf3), Some(ProofAbove { key: start, plies: 1, file: ProofFile { bytes: 1_240, positions: 9, opens: false } }));
        assert_eq!(above(e3), None, "White's proof goes through 1. Nf3");
        assert_eq!(above(root), None, "it has its own");
        done((site, reader), s, dir);
    }

    /// The end of a store test: everything that maps the store (`held`: the
    /// site, readers) first, then the store, then its directory, which must
    /// be gone (Windows cannot delete a mapped file, so a leftover reader
    /// used to leave the directory in %TEMP%).
    fn done(held: impl Sized, s: av2_store::Store, dir: std::path::PathBuf) {
        drop(held);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!dir.exists(), "{} left behind", dir.display());
    }

    /// The start position's id and its children `(uci, id)`.
    fn kids(r: &av2_store::Reader) -> (PosId, Vec<(String, PosId)>) {
        r.read(|v| {
            let root = StoreSite::lookup(v, &av2_chess::root_key().to_hex()).unwrap();
            let mut e = Vec::new();
            v.children(root, &mut e);
            (root, e.iter().map(|e| (e.mv.to_uci(), e.child)).collect())
        })
    }

    fn kid(k: &[(String, PosId)], uci: &str) -> PosId {
        k.iter().find(|(u, _)| u == uci).unwrap().1
    }

    fn key_hex(r: &av2_store::Reader, id: PosId) -> String {
        r.read(|v| Key::of_canonical_fen(&v.fen(id).unwrap()).to_hex())
    }

    /// An empty projection to fill with SQL.
    fn meta_db(dir: &std::path::Path) -> (std::path::PathBuf, rusqlite::Connection) {
        let db = dir.join("meta.sqlite");
        drop(av2_projection::Projector::open(&db, Box::new(av2_projection::NoResolver)).unwrap());
        let c = rusqlite::Connection::open(&db).unwrap();
        (db, c)
    }

    /// math_god and jean_heibig, 31-Dec-2026: an uploaded proof opens in the
    /// proof cache, and the page then has every move of it, the longest first,
    /// also the ones the tree does not have.
    #[test]
    fn an_open_proof_shows_all_its_moves() {
        let (mut s, dir) = store();
        let file = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../av2-prepare/tests/fixtures/provari/turned-v3.pvr")).unwrap();
        let head: serde_json::Value = serde_json::from_slice(file.split(|b| *b == b'\n').next().unwrap()).unwrap();
        let fen = av2_chess::canonical_fen(head["root"].as_str().unwrap());
        let won = |black: bool, mate: u16| {
            let mut c = av2_model::Core { mate_in: mate, ..Default::default() };
            c.set_flag(av2_model::record::F_BLACK_TO_MOVE, black);
            c.set_status(av2_model::Status::WhiteWin, av2_model::Closure::Solve, av2_model::record::Proof::Provari);
            c
        };
        // The proof's move, and one reply to it that the tree has.
        let w = av2_prepare::provari_walk::walk(&file, None, 1_000).unwrap();
        let first = w.see(&fen).unwrap().moves.remove(0);
        let replies = w.see(&first.fen).unwrap().moves;
        assert!(replies.len() > 2, "{replies:?}");
        let mut b = s.batch();
        let mut add = |fen: &str, core| {
            let fen = av2_chess::canonical_fen(fen);
            (b.create(av2_chess::key_of(&fen).fingerprint(), Some(&fen), core).unwrap(), fen)
        };
        let (root, fen) = add(&fen, won(false, 15));
        let (after, after_fen) = add(&first.fen, won(true, 14));
        let (known, _) = add(&replies[1].fen, won(false, (2 * replies[1].length - 1) as u16));
        let edge = |uci: &str, child| av2_model::Edge { child, mv: av2_model::Move::parse(uci).unwrap() };
        b.set_children(root, &[edge(&first.uci, after)]).unwrap();
        b.set_children(after, &[edge(&replies[1].uci, known)]).unwrap();
        let blob = b.put_blob(&file).unwrap();
        s.commit(b, &[]).unwrap();

        let key = |fen: &str| Key::of_canonical_fen(fen).to_hex();
        let (db, c) = meta_db(&dir);
        let mut payload = serde_json::json!({"account": "amy", "outcome": "closed", "attacker": "WHITE", "moves": 8, "tablebases": 0,
                                             "positions": 249, "proof_blob": blob.0});
        let add = "INSERT INTO db_event(ts, kind, key, payload) VALUES (1, 'PROVARI_ACCEPTED', ?1, ?2)";
        c.execute(add, (&key(&fen), payload.to_string())).unwrap();
        let site = |on: bool| {
            let site = StoreSite::new(s.reader(), None, None).with_meta(Arc::new(MetaReader::open(&db).unwrap()));
            if on { site.with_proof_cache(Arc::new(Packs::new(&dir.join("cache"), 1 << 20, 1_000).unwrap()), None) } else { site }
        };
        let off = site(false);
        assert!(matches!(off.open_proof(&key(&fen)), ProofOpen::No(_)));
        assert!(!off.explorer(&key(&fen), &[]).unwrap().proof_file.unwrap().opens);

        let site = site(true);
        let page = |fen: &str| site.explorer(&key(fen), &[]).unwrap();
        let version = |fen: &str| site.page_version(PageKind::Explorer, Some(&key(fen)));
        assert!(page(&fen).proof_file.unwrap().opens);
        assert_eq!(page(&after_fen).rows.len(), 1);
        let before = version(&after_fen);
        assert!(matches!(site.open_proof(&key(&after_fen)), ProofOpen::No(_)), "it has no proof of its own");
        while site.open_proof(&key(&fen)) == ProofOpen::Soon {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(site.open_proof(&key(&fen)), ProofOpen::Open);
        assert_ne!(version(&after_fen), before);
        let e = page(&after_fen);
        assert_eq!(e.rows.len(), replies.len());
        assert_eq!(e.rows.iter().filter(|r| r.outside).count(), replies.len() - 1);
        let mates: Vec<u32> = e.rows.iter().map(|r| r.mate_plies.unwrap()).collect();
        assert!(mates.is_sorted_by(|a, b| a >= b), "{mates:?}");
        for r in &e.rows {
            let m = replies.iter().find(|m| m.uci == r.uci).unwrap();
            assert_eq!((r.status, r.mate_plies, r.key.is_empty()), (Status::WhiteWin, Some(2 * m.length - 1), r.outside), "{}", r.uci);
        }
        assert!(!page(&fen).proof_file.unwrap().opens, "it is open");
        assert_eq!(page(&fen).rows.len(), 1, "the tree has the winner's move");

        // One that is too large, or ends in tables Syzygy does not have.
        for (k, v, why) in [("won_positions", 1_000_001, "too large"), ("tablebases", 9, "our own tables")] {
            payload[k] = v.into();
            c.execute(add, (&key(&fen), payload.to_string())).unwrap();
            assert!(matches!(site.open_proof(&key(&fen)), ProofOpen::No(w) if w.contains(why)), "{why}");
            payload[k] = 9.min(v).into();
            payload["tablebases"] = 0.into();
        }
        drop(c);
        done((site, off), s, dir);
    }

    /// The workers page and the home's feeds from the queue copy: v1's
    /// ordering, the exact task before the tokenless fallback, stale leases
    /// left out, quiet slots, the requester words.
    #[test]
    fn workers_from_the_queue_copy() {
        use av2_queue::{Ping, Source, Task};
        let (s, dir) = store();
        let reader = s.reader();
        let (_, k) = kids(&reader);
        let now = now_ms();
        let mut q = QueueState::default();
        let ping = |threads: u32, ago: i64, task: Option<u64>| Ping {
            threads,
            hash_mb: 512,
            os: "Linux".into(),
            last_seen: now - ago,
            current_task: task,
            worker_build: Some(2026112501),
            ..Default::default()
        };
        q.import_ping("box#2", "eve", ping(1, 1000, Some(10)));
        q.import_ping("box#10", "eve", ping(1, 2000, None));
        q.import_ping("box#3", "eve", ping(1, 3_600_000, None));
        q.import_ping("old", "Bob", ping(2000, 5000, None));
        q.import_ping("gone", "zed", ping(1, 3 * 86_400_000, None));
        let leased = |id: u64, pos: PosId, machine: &str, token: &str, beat: Option<i64>| {
            let mut t = Task::new(id, pos.0, 0, 512_000_000, now - 600_000);
            t.state = TState::Leased;
            t.machine = machine.into();
            t.leased_at = Some(now - 120_000);
            t.heartbeat_at = beat;
            t.token = token.into();
            t
        };
        let mut t = leased(10, kid(&k, "g1f3"), "box#2", "tok", Some(now - 5000));
        t.source = Source::User;
        t.requested_by = "eve".into();
        t.also = vec!["amy".into()];
        t.route = "g1f3".into();
        q.import_task(t);
        let mut t = leased(11, kid(&k, "e2e3"), "old", "", None);
        t.arm = "repair".into();
        t.budget = 128_000_000;
        q.import_task(t);
        // A token lease silent for ten minutes is not current.
        q.import_task(leased(12, kid(&k, "d2d4"), "box#10", "x", Some(now - 600_000)));
        let queue: SharedQueue = Arc::new(av2_queue::Published::new(QueueCopy { state: q, generation: 1 }));
        let site = StoreSite::new(reader.clone(), None, Some(queue)).inline_snapshots();
        let w = site.workers();
        let rows: Vec<(&str, &str)> = w.workers.iter().map(|w| (w.owner.as_str(), w.machine.as_str())).collect();
        assert_eq!(rows, [("Bob", "old"), ("eve", "box#2"), ("eve", "box#10")]);
        assert_eq!(w.workers[0].threads, 1024, "capped like the home's cores");
        let t = w.workers[0].task.as_ref().expect("the tokenless lease of its machine");
        assert_eq!((t.requester.as_str(), t.reason.as_str(), t.source.as_str(), t.play.as_str()), ("server", "repair", "AUTO", ""));
        let t = w.workers[1].task.as_ref().expect("the exact task");
        assert_eq!((t.requester.as_str(), t.requested_by.as_str(), t.more), ("account", "eve", 1));
        assert_eq!((t.play.as_str(), t.san.as_str(), t.budget), ("g1f3", "1. Nf3", 512_000_000));
        assert_eq!(t.since, "2\u{a0}minutes ago");
        assert!(w.workers[2].task.is_none(), "a stale lease is not searching");
        assert_eq!(w.quiet, [QuietPing { owner: "eve".into(), machine: "box#3".into(), seen: (now - 3_600_000) / 1000 }]);
        let page = crate::pages::workers::render(w);
        assert!(page.body.contains("3 workers from 2 accounts"), "{}", page.body);
        // The explorer's live line names the account the same way.
        let live = site.live_request(&key_hex(&reader, kid(&k, "g1f3"))).expect("a live request");
        assert!(live.text.starts_with("Searching now on box#2 (eve) \u{b7} 512.0M nodes"), "{}", live.text);
        // jean_heibig, 21-Dec-2026: with eve discreet, her request shows no
        // line next to her machine and no name; the server's repair is as before.
        let (db, c) = meta_db(&dir);
        c.execute("INSERT INTO discreet_account (account, since) VALUES ('eve', 1)", []).unwrap();
        drop(c);
        let site = site.with_meta(Arc::new(MetaReader::open(&db).unwrap()));
        let w = site.workers();
        let t = w.workers[1].task.as_ref().expect("still searching");
        assert!(t.private, "{t:?}");
        assert_eq!((t.key.as_str(), t.san.as_str(), t.play.as_str(), t.requested_by.as_str()), ("", "", "", ""));
        assert_eq!((t.budget, t.more, t.since.as_str()), (512_000_000, 1, "2\u{a0}minutes ago"));
        assert!(!w.workers[0].task.as_ref().unwrap().private, "the server's own work");
        let live = site.live_request(&key_hex(&reader, kid(&k, "g1f3"))).expect("a live request");
        assert!(live.text.starts_with("Searching now \u{b7} 512.0M nodes"), "no machine: {}", live.text);
        done((site, reader), s, dir);
    }

    /// The lines of a list are looked up ahead, each of them once.
    #[test]
    fn a_long_list_is_labelled_ahead() {
        let (s, dir) = store();
        let reader = s.reader();
        let site = StoreSite::new(reader.clone(), None, None).inline_snapshots();
        let keys: Vec<String> = kids(&reader).1.iter().map(|k| key_hex(&reader, k.1)).collect();
        let lines: Vec<(&str, &str)> = keys.iter().chain(&keys).map(|k| (k.as_str(), "")).collect();
        site.label_ahead(&[]);
        site.label_ahead(&lines);
        assert_eq!(site.labels_kept(), keys.len());
        done(site, s, dir);
    }

    /// torom, 1-Dec-2026: `workers/` took 18 to 50 s to render on production,
    /// nearly all of it in the lineage walk behind each live worker's task
    /// label.  With 300 live workers on 20 positions, a render computes each
    /// position's label once, and the next render computes none (a label
    /// planted in the cache is what the page shows).
    #[test]
    fn worker_labels_are_computed_once() {
        use av2_queue::{Ping, Task};
        let (s, dir) = store();
        let reader = s.reader();
        let (_, k) = kids(&reader);
        let now = now_ms();
        let mut q = QueueState::default();
        for i in 0..300u64 {
            let machine = format!("box#{i}");
            let pos = k[(i as usize) % k.len()].1;
            q.import_ping(
                &machine,
                &format!("user{}", i % 37),
                Ping { threads: 8, last_seen: now - 1000, current_task: Some(1000 + i), ..Default::default() },
            );
            let mut t = Task::new(1000 + i, pos.0, 0, 128_000_000, now - 600_000);
            t.state = TState::Leased;
            t.machine = machine;
            t.leased_at = Some(now - 60_000);
            t.heartbeat_at = Some(now - 1000);
            t.token = "tok".into();
            q.import_task(t);
        }
        let queue: SharedQueue = Arc::new(av2_queue::Published::new(QueueCopy { state: q, generation: 1 }));
        let site = StoreSite::new(reader.clone(), None, Some(queue)).inline_snapshots();
        let t0 = std::time::Instant::now();
        let w = site.workers();
        let first = t0.elapsed();
        assert_eq!(w.workers.len(), 300);
        assert!(w.workers.iter().all(|w| w.task.is_some()));
        assert_eq!(site.labels_kept(), k.len(), "one label per position, not per worker");
        // Plant a label: the next render reads the cache, it walks no line.
        let nf3 = key_hex(&reader, kid(&k, "g1f3"));
        for (key, (_, l)) in site.labels.lock().unwrap().iter_mut() {
            if key.0 == nf3 {
                l.san = "planted".into();
            }
        }
        let t0 = std::time::Instant::now();
        let w = site.workers();
        let second = t0.elapsed();
        let planted = w.workers.iter().filter_map(|w| w.task.as_ref()).filter(|t| t.key == nf3).collect::<Vec<_>>();
        assert!(!planted.is_empty() && planted.iter().all(|t| t.san == "planted"));
        eprintln!("workers/ with 300 live workers: first render {first:?}, second {second:?}");
        done((site, reader), s, dir);
    }

    /// The roots page from the projection and the graph.
    #[test]
    fn roots_from_the_projection() {
        let (s, dir) = store();
        let reader = s.reader();
        let (_, k) = kids(&reader);
        let (start, nf3, e3) = (av2_chess::root_key().to_hex(), key_hex(&reader, kid(&k, "g1f3")), key_hex(&reader, kid(&k, "e2e3")));
        let (db, c) = meta_db(&dir);
        let now = now_ms();
        let hour = now - now.rem_euclid(3_600_000);
        for (key, source) in [(start.as_str(), "ROOT"), (nf3.as_str(), "ROOT"), (e3.as_str(), "OPENING"), ("cc", "COMMUNITY")] {
            c.execute("INSERT INTO watched_key (key, source, added) VALUES (?1, ?2, 1)", [key, source]).unwrap();
        }
        c.execute(
            "INSERT INTO root_extreme VALUES (?1, 40, 'UNKNOWN', 1795852360000, -12, 'UNKNOWN', 1795852000000, 30, 'UNKNOWN', 0, 7, 1795800000000)",
            [&start],
        )
        .unwrap();
        c.execute(
            "INSERT INTO root_extreme VALUES (?1, 10000, 'WHITE_WIN', 1795852360000, 300, 'UNKNOWN', 1795852000000, 10000, 'WHITE_WIN', 0, 1, 1795800000000)",
            [&nf3],
        )
        .unwrap();
        c.execute("INSERT INTO root_mate VALUES (?1, 53, 1795852360000, 61, 1795852000000, 59)", [&nf3]).unwrap();
        c.execute(
            "INSERT INTO main_line_snapshot (bucket_start, captured_at, value, status, plies, moves, san, end_key, end_reason)
             VALUES (?1, ?1, 545, 'UNKNOWN', 1, 'g1f3', 'Nf3', ?2, 'NO_MOVE'), (?3, ?3, 500, 'UNKNOWN', 0, '', '', '', 'NO_MOVE')",
            rusqlite::params![hour, nf3, hour - 40 * 86_400_000],
        )
        .unwrap();
        c.execute(
            "INSERT INTO root_record (key, value, status, at) VALUES (?1, 30, 'UNKNOWN', ?2), (?1, 40, 'UNKNOWN', ?3)",
            rusqlite::params![start, hour - 7_200_000, hour - 3_600_000],
        )
        .unwrap();
        for (i, n) in [(2, 100_i64), (1, 150)] {
            let row = format!(r#"{{"bucket_start": {}, "engine_nodes_total": {n}}}"#, hour - i * 3_600_000);
            c.execute("INSERT INTO progress_snapshot (bucket_start, row) VALUES (?1, ?2)", rusqlite::params![hour - i * 3_600_000, row])
                .unwrap();
        }
        c.execute(
            "INSERT INTO name_vote (key, voter, name, value) VALUES (?1, 'a', 'Zed Opening', 1), (?1, 'b', 'Zed Opening', -1)",
            [&e3],
        )
        .unwrap();
        c.execute("INSERT INTO opening_route (key, line) VALUES (?1, 'e2e3')", [&e3]).unwrap();
        drop(c);
        let site = StoreSite::new(reader.clone(), None, None)
            .with_meta(Arc::new(MetaReader::open(&db).unwrap()))
            .with_catalogue(vec![CatalogueEntry {
                key: e3.clone(),
                name: "Zed Opening".into(),
                line: vec!["e2e3".into()],
                line_san: "1. e3".into(),
            }])
            .inline_snapshots();
        let r = site.roots();
        assert_eq!(r.positions.len(), 24);
        let first = &r.positions[0];
        assert_eq!((first.kind.as_str(), first.value, first.best_value, first.changes), ("start", Some(545), Some(40), Some(7)));
        assert_eq!(first.best_at.as_deref(), Some("2026-11-28T07:52:40+00:00"));
        assert_eq!(r.positions[1].label, "1. Nf3", "best first move first");
        // A solved position shows its mates, not the values before the proof.
        let solved = &r.positions[1];
        assert_eq!((solved.best_mate, solved.worst_mate, first.best_mate), (Some(53), Some(61), None));
        assert_eq!((solved.worst_value, solved.worst_status), (Some(10_000), Some(crate::read::Status::WhiteWin)));
        assert_eq!((first.worst_value, first.worst_status), (Some(-12), Some(crate::read::Status::Unknown)));
        let replies: Vec<&str> = r.positions[2..5].iter().map(|p| p.label.as_str()).collect();
        assert_eq!(replies, ["1... f6", "1... e5", "1... d6"]);
        assert!(r.since.as_deref().unwrap().starts_with("2026-11-27T"));
        let openings: Vec<(&str, bool, Option<u32>)> = r.openings.iter().map(|o| (o.label.as_str(), o.present, o.votes_up)).collect();
        assert_eq!(openings, [("Unnamed position", false, None), ("Zed Opening", true, Some(1))]);
        let zed = &r.openings[1];
        assert_eq!((zed.route.as_slice(), zed.route_san.as_deref(), zed.votes_down), (&["e2e3".to_string()][..], Some("1. e3"), Some(1)));
        let line = r.main_line.as_ref().unwrap();
        assert_eq!((line.san.as_str(), line.end_play.as_str(), line.value), ("1. Nf3", "g1f3", Some(545)));
        assert_eq!(line.end_text.as_deref(), Some("ends at a position not analysed yet"));
        assert_eq!(r.history.len(), 1, "the day 40 days ago is outside the window");
        let chart = r.chart.as_ref().unwrap();
        assert_eq!((chart.records.len(), chart.nodes.len()), (2, 2), "the captures from the first record on");
        let page = crate::pages::roots::render(r, "");
        assert!(page.body.contains("Zed Opening</a><div class=\"dim contrib-spec\">1. e3</div>"), "{}", page.body);
        assert!(page.body.contains("<a href=\"/atomicdb/explore/cc/\">Unnamed position</a>"), "{}", page.body);
        assert!(page.body.contains("?play=g1f3\">Open the last position of the line"), "{}", page.body);
        done((site, reader), s, dir);
    }

    /// bmanbj / Torom, 30-Nov-2026: v1 names every page of an opening after
    /// the deepest named position of its route (`_navigation_opening`), not
    /// only the named position itself; the inherited name links to the
    /// position that bears it, along the route (`_opening_name_url`).
    #[test]
    fn the_opening_name_is_inherited_along_the_route() {
        let (mut s, dir) = store();
        let reader = s.reader();
        let (_, k) = kids(&reader);
        let e3 = kid(&k, "e2e3");
        let e3_fen = reader.read(|v| v.fen(e3).unwrap());
        let reply = av2_chess::expansion(&e3_fen).unwrap().into_iter().find(|c| c.uci == "e7e5").unwrap();
        let mut b = s.batch();
        let e5 = b.create(av2_chess::key_of(&reply.fen).fingerprint(), Some(&reply.fen), Core::default()).unwrap();
        b.set_children(e3, &[Edge { child: e5, mv: Move::parse("e7e5").unwrap() }]).unwrap();
        s.commit(b, &[]).unwrap();
        let (e3k, e5k) = (key_hex(&reader, e3), key_hex(&reader, e5));
        let mut cat = av2_view::openings::Catalog::default();
        cat.names.insert(e3k.clone(), "Zed Opening".into());
        let cat = Arc::new(cat);
        let names = cat.clone();
        let site = StoreSite::new(reader.clone(), None, None).with_names(Arc::new(move || names.clone()));
        // On the named position: its own name, linked to the roots page.
        let own = site.explorer(&e3k, &["e2e3".into()]).unwrap().opening.unwrap();
        assert_eq!((own.name.as_str(), own.position_key.as_deref(), own.url.as_deref()), ("Zed Opening", Some(e3k.as_str()), None));
        // One move later, along `?play=` and along the canonical line alike.
        let want = format!("/atomicdb/explore/{e3k}/?play=e2e3");
        for route in [vec!["e2e3".to_string(), "e7e5".to_string()], vec![]] {
            let e = site.explorer(&e5k, &route).unwrap();
            let o = e.opening.clone().unwrap_or_else(|| panic!("no inherited name with route {route:?}"));
            assert_eq!(
                (o.name.as_str(), o.position_key.as_deref(), o.url.as_deref()),
                ("Zed Opening", Some(e3k.as_str()), Some(want.as_str()))
            );
            let page = crate::pages::explore::render(e, &route);
            assert!(
                page.body.contains(&format!(
                    "<a href=\"{want}\" title=\"Open the position this name belongs to\">Zed Opening</a>"
                )),
                "{}",
                page.body
            );
            assert!(page.meta.title.starts_with("Zed Opening \u{b7} "), "{}", page.meta.title);
            // The suggestion box names this position, which has no name of its own.
            assert!(!page.body.contains("Suggest correction"), "{}", page.body);
        }
        // Its description stays on the named position.
        let (db, c) = meta_db(&dir);
        c.execute("INSERT INTO opening_description (id, key, text, created, status) VALUES (1, ?1, 'About e3.', 0, 'APPROVED')", [&e3k])
            .unwrap();
        drop(c);
        let names = cat.clone();
        let told = StoreSite::new(reader.clone(), None, None)
            .with_names(Arc::new(move || names.clone()))
            .with_meta(Arc::new(MetaReader::open(&db).unwrap()));
        let about = |key: &str, route: &[&str]| {
            let route: Vec<String> = route.iter().map(|u| u.to_string()).collect();
            told.explorer(key, &route).unwrap().description.map(|d| d.text)
        };
        assert_eq!(about(&e3k, &["e2e3"]).as_deref(), Some("About e3."));
        assert_eq!(about(&e5k, &["e2e3", "e7e5"]), None);
        // The start position has no name and no route to inherit one from.
        assert!(site.explorer(&site.root_key(), &[]).unwrap().opening.is_none());
        done((site, told, reader, cat), s, dir);
    }

    /// The opening over the big board goes by its own name, the small boards
    /// by the short one (torom, 29-Dec-2026).
    #[test]
    fn the_best_opening_has_its_full_name() {
        let (s, dir) = store();
        let reader = s.reader();
        let (_, k) = kids(&reader);
        let mut cat = av2_view::openings::Catalog::default();
        for uci in ["d2d4", "e2e4"] {
            cat.names.insert(key_hex(&reader, kid(&k, uci)), format!("The {uci}"));
        }
        let cat = Arc::new(cat);
        let names = cat.clone();
        let site = StoreSite::new(reader.clone(), None, None).with_names(Arc::new(move || names.clone()));
        let rows = site.main_openings();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, format!("The {}", rows[0].play));
        assert_eq!(rows[1].name, &rows[1].play[2..]);
        assert!(StoreSite::new(reader.clone(), None, None).main_openings().iter().all(|o| o.name.len() == 2));
        done((site, reader, cat), s, dir);
    }
    /// The home's counters, progress, proof health, attribution and running
    /// campaign card; the census and a campaign's reach.
    #[test]
    fn home_sections_and_reach() {
        let (mut s, dir) = store();
        let reader = s.reader();
        let (root, k) = kids(&reader);
        let nf3 = kid(&k, "g1f3");
        let mut b = s.batch();
        b.put_ext(nf3, av2_model::Ext { campaign: 3, nodes_invested: 10, ..Default::default() }).unwrap();
        s.commit(b, &[]).unwrap();
        let (db, c) = meta_db(&dir);
        let now = now_ms();
        let bucket = now - 600_000;
        let row = format!(
            r#"{{"bucket_start": {bucket}, "positions_total": 1000, "positions_closed": 250, "engine_nodes_total": 5000000000,
                "frontier_and_nodes": 227, "frontier_dn_median": 76, "frontier_dn_thin": 48, "frontier_saturated": 0,
                "human_close_median_seconds": 3198, "human_close_samples": 501}}"#
        );
        c.execute("INSERT INTO progress_snapshot (bucket_start, row) VALUES (?1, ?2)", rusqlite::params![bucket, row]).unwrap();
        for source in ["USER", "USER", "NONE"] {
            c.execute("INSERT INTO db_event (ts, kind, source) VALUES (?1, 'NODE_CLOSED', ?2)", rusqlite::params![now - 3_600_000, source])
                .unwrap();
        }
        c.execute(
            "INSERT INTO campaign (id, name, root_key, line_san, state, votes) VALUES (3, 'Nf3 line', ?1, '1. Nf3', 'ACTIVE', 5),
                 (4, 'e3', ?2, 'e3', 'PROPOSED', 1)",
            [key_hex(&reader, nf3), key_hex(&reader, kid(&k, "e2e3"))],
        )
        .unwrap();
        drop(c);
        let site = StoreSite::new(reader.clone(), None, None).with_meta(Arc::new(MetaReader::open(&db).unwrap())).inline_snapshots();
        let h = site.home();
        assert_eq!((h.total, h.closed, h.nodes), (Some(1000), Some(250), Some(5_000_000_000)), "the recent hourly capture");
        assert_eq!(h.counters_at, Some(crate::time::ymd_hm(bucket / 1000)));
        let p = h.progress.clone().unwrap();
        assert_eq!((p.solved_first, p.n_first, p.solved_pct, p.closed_24h), (1, 20, 25.0, 3));
        let x = h.health.clone().unwrap();
        assert_eq!((x.dn_median, x.and_nodes, x.thin_pct, x.human_close.as_deref()), (Some(76), 227, 21.1, Some("53.3m")));
        let a = h.attribution.clone().unwrap();
        let shares: Vec<(&str, f64, u64)> = a.rows_24h.iter().map(|r| (r.source.as_str(), r.pct, r.count)).collect();
        assert_eq!(shares[0], ("USER", 66.7, 2));
        assert_eq!(shares[4], ("NONE", 33.3, 1));
        assert_eq!(h.campaign_cards.len(), 1);
        let card = &h.campaign_cards[0];
        assert_eq!(
            (card.total, card.explored, card.resolved, card.line_shown.as_str(), card.proposed_by.as_str()),
            (1, 1, 0, "1. Nf3", "anonymous")
        );
        // The proposed one: its line is its title, so no subtitle.
        assert_eq!(h.campaigns_proposed[0].line_shown, "");
        let page = crate::pages::home::render(h);
        assert!(page.body.contains("<strong>1,000</strong>") && page.body.contains("<strong>250</strong>"), "{}", page.body);
        assert!(page.body.contains("median disproof number on the AND frontier: <b>76</b>"));
        assert!(page.body.contains("close in <b>53.3m</b> (median of 501)"));
        // The big board: its position and moves for home-board.js, and a link
        // for a browser without scripts.
        assert_eq!(page.scripts, ["home-board.js"]);
        if let Some(at) = page.body.find("class=\"home-best\"") {
            let tag = &page.body[page.body[..at].rfind('<').unwrap()..at + page.body[at..].find('>').unwrap()];
            assert!(tag.contains("data-fen=\"") && tag.contains("data-play=\"") && tag.contains("href=\"/atomicdb/explore/"), "{tag}");
        }
        // The census and the reach walk.
        let census = measure_census(&reader);
        assert_eq!((census.total, census.closed, census.campaigns.get(&3).copied()), (21, 1, Some((1, 1, 0))));
        let r = measure_reach(&reader, root, REACH_CAP_TEST);
        assert_eq!((r.total, r.explored, r.resolved, r.capped), (21, 1, 1, false));
        let r = measure_reach(&reader, root, 5);
        assert_eq!((r.total, r.capped), (5, true));
        let rows = site.campaigns();
        let reach = rows[0].reach.as_ref().expect("measured inline in tests");
        assert_eq!((reach.total, reach.capped, reach.measured_ago.as_deref()), (1, false, Some("0\u{a0}minutes")));
        done((site, reader), s, dir);
    }

    const REACH_CAP_TEST: usize = 300_000;

    /// Campaign rows come from the projection, most voted first.
    #[test]
    fn campaigns_from_the_projection() {
        use av2_facts::meta::{Meta, MetaOp};
        let (s, dir) = store();
        let db = dir.join("meta.sqlite");
        let mut p = av2_projection::Projector::open(&db, Box::new(av2_projection::NoResolver)).unwrap();
        let root = av2_chess::root_key().to_hex();
        let t0 = 1_795_856_400_000_i64;
        let propose = |id: u64, name: &str| {
            Meta::new(
                t0,
                MetaOp::CampaignPropose {
                    id,
                    name: name.into(),
                    root: root.clone(),
                    line_san: "1.Nf3".into(),
                    state: "PROPOSED".into(),
                    proposed_by: "eve".into(),
                    proposed_token: "tok".into(),
                    proposed_ip: String::new(),
                },
            )
            .to_fact()
        };
        let vote =
            |c: u64, tok: &str| Meta::new(t0 + 1, MetaOp::CampaignVote { campaign: c, token: tok.into(), name: String::new() }).to_fact();
        p.apply_frame(1, &[propose(7, "Nf3 line"), propose(8, "Nc3 line")]).unwrap();
        p.apply_frame(2, &[vote(8, "a"), vote(8, "b"), vote(7, "a")]).unwrap();
        p.commit().unwrap();
        drop(p);
        let site = StoreSite::new(s.reader(), None, None)
            .with_fixture(FixtureSite::load().unwrap())
            .with_meta(Arc::new(MetaReader::open(&db).unwrap()))
            .inline_snapshots();
        let rows = site.campaigns();
        assert_eq!(rows.iter().map(|c| (c.id, c.title.as_str(), c.votes)).collect::<Vec<_>>(), [(8, "Nc3 line", 2), (7, "Nf3 line", 1)]);
        assert_eq!((rows[0].root_key.as_str(), rows[0].line_shown.as_str(), rows[0].proposed_by.as_str()), (root.as_str(), "1.Nf3", "eve"));
        done(site, s, dir);
    }

    /// The moderation page's rows come from the projection (#430's name
    /// tables): pending oldest first with a drifted name, the history, a
    /// flag with the shown name's tallies, a hidden name and a declared line.
    #[test]
    fn moderation_rows_from_the_projection() {
        use av2_facts::meta::{Meta, MetaOp};
        let (s, dir) = store();
        let db = dir.join("meta.sqlite");
        let mut p = av2_projection::Projector::open(&db, Box::new(av2_projection::NoResolver)).unwrap();
        let key = |u: &str| av2_chess::key_of(&av2_chess::apply_move(&av2_chess::start_fen(), u).unwrap()).to_hex();
        let (nf3, e3, h3) = (key("g1f3"), key("e2e3"), key("h2h3"));
        let t0 = 1_795_856_400_000_i64;
        let suggest = |id: u64, k: &str, name: &str, kind: &str, previous: &str, line: &str| {
            Meta::new(
                t0 + id as i64 * 1000,
                MetaOp::NameSuggest {
                    id: Some(id),
                    key: k.into(),
                    proposed_name: name.into(),
                    kind: kind.into(),
                    previous_name: previous.into(),
                    comment: "why".into(),
                    suggested_by: "dagger".into(),
                    ip: "10.0.0.7".into(),
                    line: line.into(),
                },
            )
            .to_fact()
        };
        let resolve = |id: u64| {
            Meta::new(
                t0 + 10_000 + id as i64,
                MetaOp::NameResolve { id, status: "APPROVED".into(), resolved_by: "boss".into(), kind: None },
            )
            .to_fact()
        };
        p.apply_frame(
            1,
            &[
                suggest(1, &e3, "Test Opening", "NEW", "", ""),
                suggest(2, &h3, "", "HIDE", "Old Name", ""),
                suggest(3, &nf3, "Zukertort", "EDIT", "Reti", "g1f3"),
                suggest(4, &e3, "Newer Name", "NEW", "", ""),
            ],
        )
        .unwrap();
        p.apply_frame(
            2,
            &[
                resolve(1),
                resolve(2),
                Meta::new(
                    t0 + 20_000,
                    MetaOp::RouteSet { key: e3.clone(), line: "e2e3".into(), line_san: "1. e3".into(), set_by: "boss".into() },
                )
                .to_fact(),
                Meta::new(
                    t0 + 21_000,
                    MetaOp::NameVote {
                        key: e3.clone(),
                        voter: "t:x".into(),
                        name: "Test Opening".into(),
                        value: -1,
                        ip: None,
                        minted: false,
                    },
                )
                .to_fact(),
                Meta::new(
                    t0 + 22_000,
                    MetaOp::NameFlag {
                        id: Some(9),
                        key: e3.clone(),
                        name: "Test Opening".into(),
                        catalogue_name: String::new(),
                        named_by: "lesha".into(),
                        community: true,
                        up: 0,
                        down: 1,
                    },
                )
                .to_fact(),
            ],
        )
        .unwrap();
        p.commit().unwrap();
        drop(p);
        let site = StoreSite::new(s.reader(), None, None).with_meta(Arc::new(MetaReader::open(&db).unwrap()));
        let v = site.suggestions();
        assert_eq!(v.pending.iter().map(|r| r.id).collect::<Vec<_>>(), [3, 4], "oldest first");
        assert_eq!(v.pending_total, 2);
        let z = &v.pending[0];
        assert_eq!((z.ip.as_str(), z.created, z.line_san.as_str()), ("10.0.0.7", (t0 + 3000) / 1000, "1. Nf3"));
        assert_eq!(z.drifted, "(no name)", "proposed against Reti, the position shows no name now");
        assert_eq!((z.san.as_str(), z.url.as_str()), ("1. Nf3", format!("/atomicdb/explore/{nf3}/?play=g1f3").as_str()));
        // Without moves of its own: those of the links to the name, else the tree's.
        assert_eq!((v.pending[1].san.as_str(), v.pending[1].line_san.as_str()), ("1. e3", ""));
        assert_eq!(v.pending[1].url, format!("/atomicdb/explore/{e3}/?play=e2e3"));
        assert!(v.history[0].url.is_empty() && v.history[0].san.contains("h3"), "{}", v.history[0].san);
        assert_eq!(v.history.iter().map(|r| r.id).collect::<Vec<_>>(), [2, 1], "most recently resolved first");
        assert_eq!(v.flags.len(), 1);
        let f = &v.flags[0];
        assert_eq!((f.id, f.down, f.up, f.community, f.can_remove, f.can_hide, f.can_restore), (9, 1, 0, true, true, true, false));
        assert_eq!((f.named_by.as_str(), f.url.as_str()), ("lesha", format!("/atomicdb/explore/{e3}/?play=e2e3").as_str()));
        assert_eq!(
            v.hidden.iter().map(|h| (h.key.as_str(), h.name.as_str(), h.by.as_str())).collect::<Vec<_>>(),
            [(h3.as_str(), "Old Name", "boss")]
        );
        assert_eq!(v.routes.len(), 1);
        assert_eq!((v.routes[0].name.as_str(), v.routes[0].line_san.as_str()), ("Test Opening", "1. e3"));
        // On the page of who sent it: with its own moves, else the tree's.
        let c = site.contributor("dagger", false).unwrap();
        let own = |name: &str| c.suggestions.iter().find(|s| s.name == name).map(|s| (s.san.as_str(), s.play.as_str())).unwrap();
        assert_eq!((own("Zukertort"), own("Newer Name")), (("1. Nf3", "g1f3"), ("1. e3", "")));
        // The page renders them.
        let page = crate::pages::suggestions::render(v, &std::collections::HashMap::new());
        assert!(page.body.contains("Zukertort") && page.body.contains("Test Opening") && page.body.contains("Old Name"));
        let at = |s: &str| page.body.find(s).unwrap_or_else(|| panic!("{s}"));
        assert!(at("Pending ") < at("Names under review ") && at("Zukertort") < at("Names under review "), "what waits comes first");
        assert_eq!(site.suggestions_pending(), 2);
        // The descriptions: the one shown on its own position, those that wait.
        let mut p = av2_projection::Projector::open(&db, Box::new(av2_projection::NoResolver)).unwrap();
        let about = |id: u64, text: &str| {
            let op = MetaOp::DescriptionSuggest {
                id,
                key: e3.clone(),
                text: text.into(),
                link: "https://lichess.org/abcd1234".into(),
                suggested_by: "eve".into(),
                ip: "10.0.0.8".into(),
            };
            Meta::new(t0 + 30_000 + id as i64, op).to_fact()
        };
        let approve = MetaOp::DescriptionResolve { id: 1, status: "APPROVED".into(), resolved_by: "boss".into() };
        p.apply_frame(3, &[about(1, "Shown words."), Meta::new(t0 + 40_000, approve).to_fact(), about(2, "Waiting words.")]).unwrap();
        p.commit().unwrap();
        drop(p);
        assert_eq!(site.suggestions_pending(), 3, "the approvers' number counts them");
        assert_eq!(site.explorer(&nf3, &[]).unwrap().description, None, "a position without a name shows none");
        let v = site.suggestions();
        let row = |d: &DescriptionItem| (d.id, d.name.clone(), d.replaces.clone(), d.by.clone());
        assert_eq!(v.descriptions.iter().map(row).collect::<Vec<_>>(), [(2, "Test Opening".into(), "Shown words.".into(), "".into())]);
        assert_eq!(v.described.iter().map(row).collect::<Vec<_>>(), [(1, "Test Opening".into(), "".into(), "boss".into())]);
        let page = crate::pages::suggestions::render(v, &std::collections::HashMap::new()).body;
        assert!(page.contains("now: Shown words.") && page.contains("value=\"remove\""), "{page}");
        // `names/votes/`: the tally of the name shown, the voter's own vote, the review.
        let nv = site.name_votes(Some("t:x"));
        assert_eq!(nv.votes.get(&e3), Some(&(0, 1)));
        assert_eq!(nv.mine.get(&e3).map(String::as_str), Some("down"));
        assert_eq!(nv.under_review.get(&e3).map(String::as_str), Some(""));
        assert!(site.name_votes(None).mine.is_empty());
        assert_eq!(nv.min_votes, 4);
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_notice_says_that_a_worker_is_too_old() {
        let of = |name: &str, count, after| {
            let (kind, status) = ("workers".into(), name.into());
            notice_text(&av2_projection::query::Notice { kind, status, count, after, ..Default::default() })
        };
        assert_eq!(of("box", 1, None), "Your workers on box stopped");
        assert_eq!(of("", 3, Some(0)), "Your workers on 3 computers stopped");
        assert_eq!(of("box", 1, Some(1)), "Your workers on box stopped: please update them");
        assert_eq!(of("box", 1, Some(2)), "Your workers on box stopped. On a Mac, use the browser for now");
        let n = Notice { workers: true, update: true, ..Default::default() };
        assert_eq!(n.href(), "/atomicdb/docs/contributing/");
    }

    #[test]
    fn a_sweep_notice_says_how_it_ended() {
        let of = |state: &str, count, solved| {
            let (kind, status) = ("sweep".into(), state.into());
            notice_text(&av2_projection::query::Notice { kind, status, count, after: Some(solved), ..Default::default() })
        };
        assert_eq!(of("finished", 1480, 163), "Sweep done: 1,480 searches, 163 solved");
        assert_eq!(of("cap", 1, 0), "Sweep used all its requests: 1 search, 0 solved");
        assert_eq!(of("solved", 12, 3), "Sweep done, the position is solved");
    }

    /// A name decision moves the version of the pages that show names (v1
    /// `invalidate_names`): explorer, home, roots; not the workers page.
    #[test]
    fn the_names_epoch_moves_the_name_pages() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let (s, dir) = store();
        let epoch = Arc::new(AtomicU64::new(1));
        let e = epoch.clone();
        let site = StoreSite::new(s.reader(), None, None).with_names_epoch(Arc::new(move || e.load(Ordering::Relaxed))).with_min_votes(0);
        let root = site.root_key();
        let before: Vec<u64> = [PageKind::Explorer, PageKind::Home, PageKind::Roots, PageKind::Workers]
            .iter()
            .map(|k| site.page_version(*k, Some(&root)))
            .collect();
        epoch.store(2, Ordering::Relaxed);
        let after: Vec<u64> = [PageKind::Explorer, PageKind::Home, PageKind::Roots, PageKind::Workers]
            .iter()
            .map(|k| site.page_version(*k, Some(&root)))
            .collect();
        assert!(before[0] != after[0] && before[1] != after[1] && before[2] != after[2], "{before:?} {after:?}");
        assert_eq!(before[3], after[3]);
        assert_eq!(site.name_votes(None).min_votes, 1, "at least 1");
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }
}
