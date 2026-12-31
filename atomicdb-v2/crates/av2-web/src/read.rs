//! What the pages read: the `SiteRead` trait and the records it returns.
//!
//! The pages never see the store.  They ask `SiteRead` for page-shaped
//! records whose fields are already decided by the rules (a row's score,
//! whether its value is backed, borrowed or a repetition) and only format
//! them.  The store implements `SiteRead` on top of `av2_model::GraphRead`
//! (positions, edges) plus the queue, the projection (contributors, openings,
//! snapshots) and the move generator (legal moves and SAN); until it lands,
//! [`crate::fixture::FixtureSite`] implements it from sample data taken from
//! production's public API.
//!
//! Every field names the v1 source it ports (`views._child_moves`,
//! `roots.roots_page`, ...).  Values are from the side to move of the
//! position that owns them unless said otherwise, as in v1.
//!
//! The trait is object safe and `Send + Sync`: the HTTP handlers hold an
//! `Arc<dyn SiteRead>` and call it from many threads at once.

use serde::{Deserialize, Serialize};

/// v1 `Position.status`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum Status {
    #[default]
    #[serde(rename = "UNKNOWN")]
    Unknown,
    #[serde(rename = "WHITE_WIN")]
    WhiteWin,
    #[serde(rename = "BLACK_WIN")]
    BlackWin,
    #[serde(rename = "DRAW")]
    Draw,
}

impl Status {
    pub fn v1(self) -> &'static str {
        match self {
            Status::Unknown => "UNKNOWN",
            Status::WhiteWin => "WHITE_WIN",
            Status::BlackWin => "BLACK_WIN",
            Status::Draw => "DRAW",
        }
    }
    /// The status that means "the side to move wins" for a side.
    pub fn win_for(white: bool) -> Status {
        if white { Status::WhiteWin } else { Status::BlackWin }
    }
    pub fn is_closed(self) -> bool {
        self != Status::Unknown
    }
}

impl From<av2_model::Status> for Status {
    fn from(s: av2_model::Status) -> Status {
        match s {
            av2_model::Status::Unknown => Status::Unknown,
            av2_model::Status::WhiteWin => Status::WhiteWin,
            av2_model::Status::BlackWin => Status::BlackWin,
            av2_model::Status::Draw => Status::Draw,
        }
    }
}

/// How a value is backed (v1 `backed_plies` and the "walked" light variant).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Backed {
    /// v1 `Position.backed_plies`: plies below where the value comes from.
    pub plies: u32,
    /// v1 `backed_light`: carried up a line a visitor walked, no search yet.
    pub light: bool,
}

/// A search with several lines says that every other move is no better than
/// its last line.  The rows with no value show it (math_god, 23-Dec-2026).
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct Limit {
    /// The last line's eval, for the side to move.
    pub cp: i32,
    /// The moves that head a line, by UCI: they have their own eval.
    pub lines: Vec<String>,
}

/// The value of a position is held at the last line of its own search,
/// because some Black replies were never searched (BKD-4.4).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Held {
    /// Replies with no value yet.
    pub replies: u32,
    /// What the best reply searched so far gives, for the side to move;
    /// `None` when every one of them loses.
    pub best: Option<i32>,
}

/// One line of the raw engine output under the board (v1
/// `_analysis_lines_for_display`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct RawLine {
    pub raw: String,
    /// From the earlier, wider pass (`prior_pass`).
    pub prior: bool,
    /// The net the pass ran with, when it is known (`crate::nets`).
    #[serde(default)]
    pub net: Option<String>,
    /// 120: its evals count divided by 1.2 here (`av2_store::old_net`).
    #[serde(default)]
    pub divided: Option<i32>,
}

impl RawLine {
    /// What a number of this line counts as.
    pub fn counts(&self, v: i64) -> i64 {
        let v16 = i16::try_from(v).ok().zip(self.divided);
        v16.map_or(v, |(v, p)| av2_model::nets::counts(p, v).into())
    }
}

/// The position a page is about (v1 `explore` context, `pos` and the
/// header values).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct PositionView {
    /// `sha256(canonical_fen)`, 64 hex characters.
    pub key: String,
    /// Canonical FEN.
    pub fen: String,
    pub status: Status,
    /// v1 `Position.closure` text (`TB`, `MATE_PV`, `MINIMAX`, `TERMINAL`,
    /// `SOLVE`), `None` while open.
    pub closure: Option<String>,
    /// `api/query`'s `trust` (`av2_view::query::trust_of`: `VERIFIED`,
    /// `ANDOR`, `ENGINE`, `TB_LINE`, ...), `None` while open.  Shown after a
    /// MINIMAX closure only.
    #[serde(default)]
    pub trust: Option<String>,
    /// v1 `ingest.best_known_eval(pos)` flipped to the side to move; `None`
    /// when closed or never valued.
    pub score: Option<i32>,
    pub backed: Option<Backed>,
    /// Why the eval is not the best move's (math_god, 23-Dec-2026).
    #[serde(default)]
    pub held: Option<Held>,
    /// What the last search here says of the moves outside its lines.
    #[serde(default)]
    pub limit: Option<Limit>,
    /// v1 `_walked_value`: the value came up a walked line, no search here.
    pub walked: bool,
    /// v1 `Position.mate_in` (plies), closed positions only.
    pub mate_in: Option<u32>,
    /// v1 `Position.won_line` (UCI) and its SAN.
    pub won_line: Vec<String>,
    pub won_line_san: String,
    /// v1 `_arrow_move`: the move the board's arrow shows.
    pub best_move: Option<String>,
    pub visits: u64,
    pub nodes_invested: u64,
    pub time_invested: f64,
    pub analysis: Vec<RawLine>,
    /// v1 `_moves_summary`, without its "Moves here: " prefix.
    pub moves_summary: String,
}

impl PositionView {
    pub fn white_to_move(&self) -> bool {
        self.fen.split(' ').nth(1) != Some("b")
    }
}

/// The score of one engine line (a `multipv` info string) for the side to
/// move, in centipawns; a mate counts beyond every eval, the shorter the more.
pub fn line_score(raw: &str) -> Option<i64> {
    let mut words = raw.split(" score ").nth(1)?.split(' ');
    let kind = words.next()?;
    let n: i64 = words.next()?.parse().ok()?;
    match kind {
        "cp" => Some(n),
        "mate" => Some(if n > 0 { 1_000_000 - n } else { -1_000_000 - n }),
        _ => None,
    }
}

/// `(number, centipawns behind the first line)` of a position's current
/// engine lines, numbered as [`RequestState::pv_verify_lines`].
pub fn line_losses<'a>(raws: impl Iterator<Item = &'a str>) -> Vec<(u32, i64)> {
    let scores: Vec<Option<i64>> = raws.map(line_score).collect();
    let Some(Some(best)) = scores.first().copied() else { return vec![] };
    scores.iter().enumerate().filter_map(|(i, s)| Some((i as u32 + 1, (best - (*s)?).max(0)))).collect()
}

/// What a request on a position would buy (v1 `ingest.request_ladder_state`
/// and the explorer's request row).
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct RequestState {
    /// Label of the next rung, e.g. `"128M"`.
    pub due_label: String,
    /// v1 `frontier_exhausted`: the ladder is spent; the button queues the
    /// subtree instead.
    pub frontier_exhausted: bool,
    /// v1 `SUBTREE_TASK_CAP` as applied to this position.
    pub subtree_cap: u32,
    /// v1 `ingest.unexplored_children` count.
    pub unexplored_count: u32,
    /// v1 `_pv_verify_lines`: `(index, label)` candidates of "Verify PV".
    pub pv_verify_lines: Vec<(u32, String)>,
    /// What each of those lines gives away against the first one, in
    /// centipawns for the side to move ([`line_losses`]).
    #[serde(default)]
    pub pv_verify_losses: Vec<(u32, i64)>,
}

/// The live request of a position (v1 `live_request.context` /
/// `api/live-request`): the server composes the whole sentence.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct LiveRequest {
    pub text: String,
    /// `cold` (waiting) or `hot` (running).
    pub chip: String,
}

/// A queued or running mark on a row (v1 `_with_pending_marks`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Pending {
    /// `writing`, `running` or `queued`.
    pub label: String,
    pub tip: String,
}

/// One row of the move table (v1 `_child_moves` + `_with_search_depth` +
/// `_with_pending_marks`).  Rows come in display order.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct ChildRow {
    pub uci: String,
    pub san: String,
    pub key: String,
    pub status: Status,
    pub closure: Option<String>,
    /// The child's own `trust` (as its page's `api/query`), `None` while
    /// open.  Shown after a MINIMAX closure only.
    #[serde(default)]
    pub trust: Option<String>,
    /// v1 `unexplored`: no engine has looked at this move ("unexplored"
    /// rather than "unsolved").
    pub unexplored: bool,
    /// v1 `score`, from the parent's side to move.
    pub score: Option<i32>,
    /// Plies to the end from the parent, for proven rows (v1 `mate`).
    pub mate_plies: Option<u32>,
    pub backed: Option<Backed>,
    /// Why the value is not the best reply's (Black to move there).
    #[serde(default)]
    pub held: Option<Held>,
    pub borrowed: bool,
    /// v1 `claim`: an unconfirmed claim shown in italics.
    pub claim: Option<String>,
    /// The number comes from a very short last search here; the page sets it.
    #[serde(default)]
    pub shallow: bool,
    /// Only a quick look of a few thousand nodes saw this move (jean_heibig
    /// and Max, 29-Dec-2026): its eval or its mate, from the parent's side to
    /// move.  Never next to a `score`.
    #[serde(default)]
    pub look: Option<i32>,
    pub repetition: bool,
    /// v1 `blocked`: the move repeats a position of the route.
    pub blocked: bool,
    pub returns: bool,
    /// v1 `own_search`: `(cp, nodes)` of this position's own search, shown in
    /// the backed chip's tooltip.
    pub own_search: Option<(i32, u64)>,
    /// v1 `ProofNode` `(pn, dn)` of the active campaign.
    pub proof: Option<(u64, u64)>,
    /// Display-only proof entropy of the child in bits (`+inf` where no
    /// proof is expected, `None` without a campaign); the "est. proof" cell
    /// converts it at render time (`format::est_proof_nodes`).
    #[serde(default)]
    pub est_bits: Option<f64>,
    /// `est_bits` is an estimate from an eval (the move's, the child's own,
    /// or the defender's fallback) rather than combined from the child's
    /// moves.  Shown apart ("~", muted italic).
    #[serde(default)]
    pub est_estimate: bool,
    /// v1 `searched_nodes`: the deepest search of the child.
    pub searched_nodes: Option<u64>,
    pub visits: u64,
    pub pending: Option<Pending>,
    /// v1 `enters_opening`.
    pub enters_opening: Option<String>,
    /// v1 `line_value`: the value on the route of a repetition (0) or
    /// returning row, from the parent's side to move.
    #[serde(default)]
    pub line_value: Option<i32>,
    /// v1 `returning`: where a returning row's line comes back.
    #[serde(default)]
    pub returning: Option<ReturningChip>,
    /// v1 `claim_mark`: `(label, tooltip)` of an unconfirmed closing line.
    #[serde(default)]
    pub claim_mark: Option<(String, String)>,
    /// The row's move is the board's arrow (v1 `m.uci == best_move`).
    #[serde(default)]
    pub arrow: bool,
}

/// The words of a returning row's chip (v1 `views._returning_lines`).
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct ReturningChip {
    /// `"…"` when the line starts with Black to move.
    pub lead: String,
    pub short_san: String,
    pub short_uci: String,
    pub full_san: String,
    pub plies: u32,
    /// `(side, SAN, pawns)` of whoever leaves the loop.
    pub exit: Option<(String, String, String)>,
}

/// A move of the route above the board (v1 `_numbered_line`).
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct LineStep {
    /// `"1."`, `"1..."` or empty.
    pub num: String,
    pub san: String,
    pub uci: String,
    pub key: String,
    pub url: String,
}

/// The opening name of a position (v1 `opening` context).
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct Opening {
    pub name: String,
    /// The catalogue name a community name replaced.
    pub catalog_name: Option<String>,
    /// Key of the position the name belongs to (link to the roots page).
    pub position_key: Option<String>,
    pub reference_line_san: Option<String>,
    pub community: bool,
    pub named_by: Option<String>,
    /// v1 `opening_url`: a name inherited from a position up the route
    /// links to that position (along the route up to its ply); `None` on
    /// the named position itself.
    #[serde(default)]
    pub url: Option<String>,
}

/// A transposition: another parent of the position.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ParentLink {
    pub key: String,
    pub uci: String,
    pub san: String,
}

/// A legal move with its SAN (from the move generator).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct LegalMove {
    pub uci: String,
    pub san: String,
}

/// Everything the explorer page of one position needs.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct ExplorerView {
    pub pos: PositionView,
    pub rows: Vec<ChildRow>,
    /// Legal moves (empty for a terminal position).
    pub legal: Vec<LegalMove>,
    pub line: Vec<LineStep>,
    /// The line starts at the start position.
    pub line_from_root: bool,
    pub line_top_key: Option<String>,
    pub opening: Option<Opening>,
    pub parents: Vec<ParentLink>,
    pub request: RequestState,
    pub live: Option<LiveRequest>,
    /// The active campaign's target side is to move here (the attacker):
    /// the "sort by entropy" order (ascending for the attacker, descending
    /// for the defender).  `None` without a campaign (ascending).
    pub entropy_attacker: Option<bool>,
    /// The uploaded proof of the position (`api/proof?key=` serves it).
    pub proof_file: Option<ProofFile>,
    /// Without one: the uploaded proof that this position is part of.
    pub proof_above: Option<ProofAbove>,
    /// The description of the opening, on the position its name belongs to.
    pub description: Option<OpeningDescription>,
    /// The moves that follow the board's arrow down the tree.
    pub best_line: Vec<LineStep>,
    /// What players say of the endgame; `None` while the notes are off.
    pub notes: Option<NotesView>,
}

/// The notes of players on a position (`pages::notes`).
#[derive(Clone, PartialEq, Debug, Default)]
pub struct NotesView {
    /// The position takes notes.
    pub ask: bool,
    /// There is a list of positions that wait for one.
    pub next: bool,
    /// Its men and the tags of the board, when they are few.
    pub ending: String,
    pub tags: Vec<String>,
    /// The result with the provable notes, with the confident ones too, and
    /// with all of them.
    pub levels: Option<[Status; 3]>,
    /// Two notes of the group that speaks differ.
    pub flag: bool,
    /// How many visitors without an account say White, draw and Black.
    pub visitors: [u32; 3],
    pub rows: Vec<NoteRow>,
}

/// One player's note.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct NoteRow {
    pub account: String,
    pub result: Status,
    /// 3 provable, 2 confident, 1 intuition.
    pub sure: u8,
    pub tags: Vec<String>,
    pub why: String,
    /// The player's notes on positions solved since, and the right ones.
    pub right: Option<(u32, u32)>,
}

/// A description of an opening: its text, and a link or `''`.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct OpeningDescription {
    pub text: String,
    pub link: String,
}

/// An uploaded proof that the page offers for download.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct ProofFile {
    pub bytes: u64,
    /// The positions it covers.
    pub positions: u64,
    /// The site can open it (`proof/<key>/`).
    pub opens: bool,
}

/// The nearest position above with an uploaded proof that goes through this
/// one (math_god, 29-Dec-2026).
#[derive(Clone, PartialEq, Debug, Default)]
pub struct ProofAbove {
    pub key: String,
    pub plies: u32,
    pub file: ProofFile,
}

/// The most positions with the winner to move that a proof reaches, for the
/// site to open it (jean_heibig: "at least for small proof sizes under 1M"):
/// all but one in 1,000.  Each costs about 15 microseconds at the first click.
pub const PROOF_OPENS_MOST: u64 = 1_000_000;

/// An uploaded proof, for the page that clicks through it.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct ProofHead {
    pub fen: String,
    pub white_wins: bool,
    /// Moves to mate; without a meaning when lines end in the tablebases.
    pub moves: u64,
    pub tables: bool,
    pub positions: u64,
    /// Why the site cannot open it.
    pub closed: Option<&'static str>,
}

/// What a proof plays after some moves.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct ProofSeen {
    pub fen: String,
    pub winner_to_move: bool,
    /// Moves of the winner to the end, at most.
    pub length: u32,
    /// The proof ends here: the tablebases say who wins.
    pub table: bool,
    /// The moves that led here (SAN).
    pub line: Vec<String>,
    /// The winner's move, or every reply, the longest first.
    pub moves: Vec<ProofMove>,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct ProofMove {
    pub uci: String,
    pub san: String,
    /// Moves of the winner to the end after it.
    pub length: u32,
}

/// The answer to one click in a proof.
#[derive(Clone, PartialEq, Debug)]
pub enum ProofLook {
    Seen(ProofSeen),
    /// The proof is being unpacked: ask again.
    Soon,
    No(String),
}

// ---------------------------------------------------------------- roots

/// One row of the roots page and of `api/roots` (v1 `roots.API_FIELDS`).
/// Values are from White's side.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct RootRow {
    pub key: String,
    pub label: String,
    /// `start`, `move` or `opening`.
    pub kind: String,
    #[serde(default)]
    pub line_san: String,
    #[serde(default)]
    pub community: bool,
    #[serde(default)]
    pub named_by: Option<String>,
    #[serde(default)]
    pub present: bool,
    pub value: Option<i32>,
    pub status: Option<Status>,
    pub best_value: Option<i32>,
    pub best_status: Option<Status>,
    pub best_at: Option<String>,
    pub worst_value: Option<i32>,
    pub worst_status: Option<Status>,
    pub worst_at: Option<String>,
    /// Plies to mate of the value now, the best and the worst, when that
    /// value is a win and its length is known.
    #[serde(default)]
    pub mate: Option<u32>,
    #[serde(default)]
    pub best_mate: Option<u32>,
    #[serde(default)]
    pub worst_mate: Option<u32>,
    pub changes: Option<u64>,
    /// The value by day, oldest first: days before today (0 is today) and
    /// the value.  A day without a change has no point.
    #[serde(default)]
    pub days: Vec<(u32, i32)>,
    #[serde(default)]
    pub route: Vec<String>,
    #[serde(default)]
    pub route_san: Option<String>,
    #[serde(default)]
    pub votes_up: Option<u32>,
    #[serde(default)]
    pub votes_down: Option<u32>,
    #[serde(default)]
    pub under_review: Option<bool>,
    /// The position, for the small board.
    #[serde(default)]
    pub fen: Option<String>,
    /// When a solved opening was solved (unix seconds).
    #[serde(default)]
    pub solved_at: Option<i64>,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct MainLine {
    pub value: Option<i32>,
    pub status: Option<Status>,
    pub plies: u32,
    pub san: String,
    pub end_text: Option<String>,
    pub end_key: Option<String>,
    /// The line's UCI moves joined by commas when it is short enough to be
    /// a `?play=` (v1 `PLAY_LINK_MAX_PLIES`), else empty.
    pub end_play: String,
    pub at: String,
}

/// The start position's best-record history for the roots chart (v1`RootRecord` and `ProgressSnapshot`), raw: the page computes the
/// geometry (`pages::root_chart`).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct RootChartData {
    /// `(unix seconds, value from White's side, status)`, oldest first.
    pub records: Vec<(i64, i32, Status)>,
    /// `(unix seconds, cumulative engine nodes)`, oldest first.
    pub nodes: Vec<(i64, u64)>,
    /// When the chart was measured (its right edge).
    pub end: i64,
    /// `(unix seconds, words)` of what makes the values before and after hard
    /// to compare: a line across the chart (celierra, 29-Dec-2026).
    #[serde(default)]
    pub marks: Vec<(i64, String)>,
    #[serde(default)]
    pub second: Option<SecondRecord>,
}

/// The record since the new net with the old evals divided by 1.2, each point
/// `(unix seconds, value)`: `before` was worked out afterwards from the saved
/// main lines, `after` is what the site showed (celierra, 29-Dec-2026).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct SecondRecord {
    pub before: Vec<(i64, i32)>,
    pub since: i64,
    pub after: Vec<(i64, i32)>,
}

/// One day of `Main line by day` (v1 `MainLineSnapshot`, last of each day).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct HistoryDay {
    pub day: String,
    pub value: Option<i32>,
    #[serde(default)]
    pub status: Option<Status>,
    pub plies: u32,
    pub san: String,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct RootsView {
    /// ISO time the best/worst tracking started.
    pub since: Option<String>,
    pub chart: Option<RootChartData>,
    pub history: Vec<HistoryDay>,
    pub history_days: u32,
    /// The start position first, then its moves.
    pub positions: Vec<RootRow>,
    pub openings: Vec<RootRow>,
    pub main_line: Option<MainLine>,
    pub max_plies: u32,
    pub name_min_votes: u32,
}

// ---------------------------------------------------------------- queue

/// One account's row of the queue page (v1 `lanes.queue_table`).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct QueueRow {
    /// Empty for anonymous visitors.
    pub user: String,
    pub waiting: u64,
    /// Its requests that workers started in the last hour.
    #[serde(default)]
    pub started: u64,
    pub running: u64,
    /// Nodes asked for (sum of budgets).
    pub nodes: u64,
    /// Nodes served in the last hour.
    pub served: u64,
    /// Age of the oldest waiting request, in seconds.
    pub oldest_seconds: Option<u64>,
    /// Share of the fleet in the last hour, percent.
    pub share: f64,
}

/// One community backlog (v1 `backlog.BACKLOGS` with its counts).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct BacklogRow {
    pub name: String,
    pub title: String,
    pub about: String,
    /// Positions left to adopt.
    pub open: u64,
    /// Kept for a later round.
    #[serde(default)]
    pub held: u64,
    pub adopted: u64,
    #[serde(default)]
    pub adopters: u64,
    /// Batch sizes offered (v1 `sizes_of`).
    pub sizes: Vec<u32>,
    /// Nothing left: shown folded under `Show N fully adopted backlogs`.
    #[serde(default)]
    pub fully_adopted: bool,
}

/// One of the account's backlog subscriptions (v1 `BacklogSubscription`).
#[derive(Clone, PartialEq, Debug, Default)]
pub struct BacklogSub {
    pub backlog: String,
    pub active: bool,
    pub batch_size: i64,
    /// What the last top-up found (`adopted`, `enough`, `empty`, ...).
    pub last_status: String,
}

/// The signed-in visitor's part of the backlog box: the subscriptions and
/// the places its waiting adopted requests take (`adopted_waiting`).
#[derive(Clone, PartialEq, Debug, Default)]
pub struct BacklogViewer {
    pub subs: Vec<BacklogSub>,
    pub waiting_adopted: f64,
    /// The places the account has (`adopt_places`); 0 when not known.
    pub places: f64,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct QueueView {
    pub rows: Vec<QueueRow>,
    pub backlog: Vec<BacklogRow>,
    pub ingest_pending: u64,
    pub ingest_oldest_seconds: Option<u64>,
    pub propagation_backlog: u64,
    pub fleet_nodes_last_hour: u64,
    /// Mates the quick look after a search found today (Max, 28-Dec-2026).
    pub looked_mates: u64,
    /// The visitor queue's pace (`av2_queue::eta`); `None` without a queue.
    pub pace: Option<QueuePace>,
}

/// How fast the visitor queue moves, for the estimate on the queue page.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct QueuePace {
    /// Visitor requests started in the last `eta::WAIT_RATE_WINDOW`.
    pub starts: u64,
    /// Visitor requests waiting.
    pub waiting: u64,
}

/// A batch of requests on the account's own queue page (Max, 27-Dec-2026).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct QueueBatch {
    pub id: u64,
    pub key: String,
    pub play: String,
    pub full: String,
    pub opening: String,
    pub done: u64,
    pub running: u64,
    pub waiting: u64,
    /// The position, for the small board.
    #[serde(default)]
    pub fen: Option<String>,
    /// Already worded (`5 minutes ago`).
    pub when: String,
}

/// One request on an account's queue page (v1 `contributors.present_queue`
/// rows), its detail already worded by the source.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct QueueItem {
    pub key: String,
    #[serde(default)]
    pub play: String,
    pub san: String,
    pub full: String,
    /// The last named opening on the line, or empty.
    #[serde(default)]
    pub opening: String,
    /// Place in the visitor queue (waiting rows).
    pub place: Option<u32>,
    /// `128.0M nodes on <machine> · started …`, `… · asked 2 minutes ago`.
    pub detail: String,
    /// Its batch, 0 without one (running and waiting rows).
    #[serde(default)]
    pub batch: u64,
}

/// One account's queue page, or the anonymous one (`user` empty).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct AccountQueue {
    pub user: String,
    pub waiting: Option<String>,
    pub running: Option<String>,
    pub served_hour: Option<String>,
    pub served_total: Option<String>,
    pub leased: Vec<QueueItem>,
    pub pending: Vec<QueueItem>,
    pub done: Vec<QueueItem>,
    /// The unfinished batches, the latest first (the account's own copy
    /// shows them).
    #[serde(default)]
    pub batches: Vec<QueueBatch>,
    /// "Discreet requests" is on: only the account itself sees this page.
    #[serde(default)]
    pub discreet: bool,
}
// ---------------------------------------------------------------- people

/// One row of the contributors leaderboard (v1 `contributors.leaderboard`).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct ContributorRow {
    pub user: String,
    pub nodes: u64,
    pub tasks: u64,
    pub machines: u32,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Leaderboard {
    pub last_24h: Vec<ContributorRow>,
    pub week: Vec<ContributorRow>,
    pub all_time: Vec<ContributorRow>,
}

/// What the searches of an account solved (Max, 30-Dec-2026).
#[derive(Clone, PartialEq, Debug, Default)]
pub struct SolvedRow {
    /// Positions closed.
    pub n: u64,
    /// The longest mate among them; none for an account with "Discreet
    /// requests" on.
    pub best: Option<BestSolve>,
}

#[derive(Clone, PartialEq, Debug)]
pub struct BestSolve {
    pub key: String,
    /// The opening's name, or the line without one.
    pub name: String,
    /// In moves.
    pub mate: u64,
}

/// [`SolvedRow`] by account, for one of the times of the contributors page.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct SolvedBoard {
    pub by: std::collections::HashMap<String, SolvedRow>,
    /// Said under the table when the count began within that time.
    pub note: Option<String>,
}

/// What a live worker is searching (v1 `active_workers._task_rows`): the
/// line already readable.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct FleetTask {
    pub key: String,
    /// The declared route when it still holds (`?play=`), else empty.
    #[serde(default)]
    pub play: String,
    pub san: String,
    pub full: String,
    pub budget: u64,
    /// `USER`, `AUTO`, `FILL` (shown title-cased).
    pub source: String,
    /// When it was leased, worded (`3 minutes ago`).
    #[serde(default)]
    pub since: String,
    /// `account`, `anonymous` or `server` (v1 `_requester`).
    pub requester: String,
    #[serde(default)]
    pub requested_by: String,
    /// Other accounts that joined the request (a count, never names).
    #[serde(default)]
    pub more: u32,
    /// For `server`: `repair`, `sweep` or empty.
    #[serde(default)]
    pub reason: String,
    /// A request of a discreet account (jean_heibig, 21-Dec-2026): the page
    /// shows neither its line nor its requester.
    #[serde(default)]
    pub private: bool,
}

/// One live worker (`WorkerPing` heard in the last `LIVE_SECONDS`), in v1
/// `active_workers.live_pings` order: account (case-folded), then machine in
/// natural order.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct FleetWorker {
    pub machine: String,
    pub owner: String,
    /// Already capped at `MAX_REPORTED_THREADS`.
    pub threads: u32,
    #[serde(default)]
    pub hash_mb: u64,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub build: Option<i64>,
    #[serde(default)]
    pub task: Option<FleetTask>,
    /// Nodes per second over the searches finished in the last hour
    /// (`contributors.speeds`), rounded; 0 when none finished.
    #[serde(default)]
    pub nps: u64,
    #[serde(default)]
    pub searches: u64,
}

/// A slot of the same accounts heard in the last day but not in the live
/// window (v1 `active_workers.quiet_pings`).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct QuietPing {
    pub owner: String,
    pub machine: String,
    /// Last heartbeat, Unix seconds.
    pub seen: i64,
}

/// The raw inputs of the workers page; the grouping by account and server
/// (`active_workers._groups`, `_servers`) is `pages::workers`'s.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct WorkersView {
    pub workers: Vec<FleetWorker>,
    pub quiet: Vec<QuietPing>,
    /// When it was measured (Unix seconds): the "last heard" words.
    pub now: i64,
}

// ---------------------------------------------------------------- profile

/// A request on a contributor's page (v1 `contributors._presented` plus the
/// list's own fields).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct ProfileTask {
    pub key: String,
    #[serde(default)]
    pub play: String,
    pub san: String,
    pub full: String,
    /// The opening of the line (waiting rows only).
    #[serde(default)]
    pub opening: String,
    pub budget: u64,
    // running rows
    #[serde(default)]
    pub machine: String,
    #[serde(default)]
    pub since: String,
    #[serde(default)]
    pub quiet: bool,
    // waiting rows
    #[serde(default)]
    pub place: Option<u32>,
    #[serde(default)]
    pub when: String,
    #[serde(default)]
    pub task_id: u64,
    #[serde(default)]
    pub backers: u32,
    #[serde(default)]
    pub background: bool,
    /// A running row's time left (`av2_queue::eta`); `None` without a fresh
    /// speed.
    #[serde(default)]
    pub eta_secs: Option<u64>,
    // served rows
    #[serde(default)]
    pub nodes: u64,
}

/// What a contributor's worker searches now.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Searching {
    pub key: String,
    #[serde(default)]
    pub play: String,
    pub san: String,
    pub full: String,
    pub budget: u64,
    /// A discreet account's request: shown only on the worker owner's own
    /// view of the page.
    #[serde(default)]
    pub private: bool,
}

/// One row of a contributor's workers table (v1 `contributors._worker_rows`),
/// in v1's order: online first, then most nodes, then machine.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct ProfileWorker {
    pub machine: String,
    pub threads: u32,
    #[serde(default)]
    pub hash_mb: u64,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub build: Option<i64>,
    pub online: bool,
    /// Last heartbeat, worded.
    pub seen: String,
    pub nodes_24h: u64,
    pub tasks_24h: u64,
    pub nodes_all: u64,
    pub tasks_all: u64,
    pub nps: u64,
    pub searches: u64,
    #[serde(default)]
    pub searching: Option<Searching>,
}

/// An opening name the account proposed.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct ProfileSuggestion {
    pub name: String,
    #[serde(default)]
    pub previous: String,
    #[serde(default)]
    pub edit: bool,
    /// `approved`, `rejected`, `pending`.
    pub status: String,
    pub key: String,
    /// The moves it was sent with; empty shows the tree's own line.
    #[serde(default)]
    pub play: String,
    pub san: String,
    pub full: String,
    pub when: String,
}

/// `contributors._rank`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct Rank {
    pub rank: usize,
    pub of: usize,
}

/// A contributor's page (v1 `contributors.present`).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct ContributorView {
    pub user: String,
    pub requests_total: u64,
    #[serde(default)]
    pub leased: Vec<ProfileTask>,
    #[serde(default)]
    pub running_total: u64,
    #[serde(default)]
    pub pending: Vec<ProfileTask>,
    #[serde(default)]
    pub pending_more: u64,
    #[serde(default)]
    pub done: Vec<ProfileTask>,
    #[serde(default)]
    pub done_more: u64,
    #[serde(default)]
    pub workers: Vec<ProfileWorker>,
    /// Workers left out of `workers` (the profile shows the ten most
    /// recently seen; `user/<u>/workers/` loads them all).
    #[serde(default)]
    pub workers_more: usize,
    #[serde(default)]
    pub workers_total: usize,
    pub nodes_24h: u64,
    pub nodes_all: u64,
    pub tasks_all: u64,
    pub fleet_nodes_24h: u64,
    /// Nodes the whole fleet searched, all time: with `fleet_nodes_24h`,
    /// the denominators of each worker's share in the workers table
    /// (0 when unknown; the table then shows no share).
    #[serde(default)]
    pub fleet_nodes_all: u64,
    /// Percent of the fleet's last 24 hours, one decimal.
    pub fleet_share: f64,
    pub rank_24h: Option<Rank>,
    pub rank_all: Option<Rank>,
    #[serde(default)]
    pub suggestions: Vec<ProfileSuggestion>,
    #[serde(default)]
    pub suggestions_more: u64,
    /// First contribution, Unix seconds.
    pub first_at: Option<i64>,
    /// Nodes per UTC day of the last 14 days, oldest first: `(day start in
    /// Unix seconds, nodes)`; empty when the account has no machine.
    #[serde(default)]
    pub spark: Vec<(i64, u64)>,
    /// "Discreet requests" is on (jean_heibig, 21-Dec-2026): the queue lists
    /// are shown to the account itself only.
    #[serde(default)]
    pub discreet: bool,
    /// Proofs the account uploaded: `(accepted, all)`.
    #[serde(default)]
    pub proofs: (u64, u64),
}

/// One node club (v1 `contributors._measure_clubs`): the accounts whose
/// highest club it is.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct ClubView {
    /// `1t`.
    pub slug: String,
    /// `1T club`.
    pub label: String,
    /// `(nodes, tasks, name)`, most nodes first, then by name.
    pub members: Vec<(u64, u64, String)>,
}

/// The tree's headline numbers (v1 `metrics.tree_totals` + `activity_totals`).
#[derive(Clone, PartialEq, Debug, Default)]
pub struct TreeTotals {
    pub positions: u64,
    pub closed: u64,
    pub nodes: u64,
    pub analyses_24h: u64,
    pub closed_24h: u64,
    pub workers: u32,
    pub cores: u32,
}

// ---------------------------------------------------------------- feeds

/// One notice of the bell and the notifications page (v1
/// `RequestNotification`, as `notifications.identity` words it).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Notice {
    /// Empty when the notice is not about one position (`what` says it all).
    pub key: String,
    #[serde(default)]
    pub play: String,
    pub san: String,
    pub full: String,
    /// The opening the line belongs to; empty when it has no name.
    #[serde(default)]
    pub opening: String,
    /// The news itself, worded: `White wins`, `+1.20 \u{2192} +3.45`,
    /// `38 analyses are ready`.
    #[serde(default)]
    pub what: String,
    /// Already worded (`3 hours ago`).
    pub ago: String,
    pub seen: bool,
    /// It is about the account's workers.
    #[serde(default)]
    pub workers: bool,
}

impl Notice {
    /// Which position, in few words: the opening and the last moves (Max,
    /// 27-Dec-2026).  Empty when the notice is about none.
    pub fn place(&self) -> String {
        let line = crate::format::unbroken(&crate::format::last_moves(&self.full, 4));
        match (self.opening.is_empty(), line.is_empty()) {
            (true, _) => line,
            (false, true) => self.opening.clone(),
            (false, false) => format!("{}, {line}", self.opening),
        }
    }

    /// Where it leads: its position, or the account's own queue page.
    pub fn href(&self) -> String {
        if self.workers {
            return "/atomicdb/workers/".into();
        }
        if self.key.is_empty() {
            return "/atomicdb/me/queue/".into();
        }
        let play = if self.play.is_empty() { String::new() } else { format!("?play={}", crate::format::query_value(&self.play)) };
        format!("/atomicdb/explore/{}/{play}", self.key)
    }
}

/// What the bell tells an account (Max and math_god, 27-Dec-2026).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct NoticePrefs {
    pub mate: bool,
    pub eval: bool,
    /// How far the eval has to move, in centipawns.
    pub eval_cp: u32,
    pub batch: bool,
    pub single: bool,
    /// All the workers of one of its computers stopped (Max, 28-Dec-2026).
    pub workers: bool,
    /// The shortest mate worth a notice, in moves; 0 is every one.
    #[serde(default)]
    pub mate_min: u32,
}

impl Default for NoticePrefs {
    fn default() -> NoticePrefs {
        NoticePrefs { mate: true, eval: true, eval_cp: 100, batch: true, single: false, workers: true, mate_min: 0 }
    }
}

/// How many positions an account may follow.
pub const FOLLOW_MAX: usize = 100;

/// A position the account follows (Max, 27-Dec-2026), from White's side.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Followed {
    pub key: String,
    pub play: String,
    pub full: String,
    pub opening: String,
    pub fen: String,
    pub value: Option<i32>,
    pub status: Status,
    /// Plies to mate, when it is solved and the length is known.
    pub mate: Option<u32>,
    /// The value and status when the account began to follow it.
    pub was: (Option<i32>, Status),
    /// Already worded (`3 days ago`).
    pub since: String,
}

/// The unseen count stops here ("1000+").
pub const UNSEEN_CAP: u32 = 1_000;

/// A signed-in account's notices: the unseen count (at most [`UNSEEN_CAP`])
/// and the latest rows.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Notices {
    pub unseen: u32,
    pub rows: Vec<Notice>,
}

/// One event of the milestones feed (v1 `DBEvent`).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Milestone {
    pub ts: i64,
    pub text: String,
    /// How the position was solved, in words, and the closure's own name
    /// for the tooltip (Max, 27-Dec-2026).
    #[serde(default)]
    pub how: Option<(String, String)>,
    pub san: Option<String>,
    pub full: Option<String>,
    pub key: Option<String>,
}

/// How many uploaded proofs a page of the list has.
pub const PROOFS_A_PAGE: usize = 50;

/// One row of the uploaded proofs (seaside_cliff, 23-Dec-2026).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct ProofUpload {
    /// Its number (`api/proof?key=&upload=`).
    pub id: u64,
    pub ts: i64,
    /// Who sent it; empty for an account with "Discreet requests" on (its
    /// own page has the name).
    pub user: String,
    /// The position, when it is in the tree (a rejected proof adds none).
    pub key: Option<String>,
    pub full: String,
    /// The last named opening on its line, else empty.
    pub opening: String,
    /// The position, for the board.
    pub fen: Option<String>,
    pub accepted: bool,
    /// The length of the mate, in moves; none with the tablebases.
    pub mate: Option<u64>,
    /// The position's mate as the tree has it now, when that is shorter.
    pub now: Option<u64>,
    /// How many positions the proof has.
    pub size: Option<u64>,
    /// What the proof did, or why it was rejected.
    pub text: String,
    /// The other proofs of the position, the smallest first.
    pub more: Vec<ProofUpload>,
}

/// How far a proposed campaign's line reaches (v1 `proposed_campaigns.stored`).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Reach {
    /// The count stopped at its cap: numbers are lower bounds.
    pub capped: bool,
    pub total: u64,
    pub explored: u64,
    pub resolved: u64,
    pub solved_pct: f64,
    /// Already worded (`4 hours, 14 minutes`).
    pub measured_ago: Option<String>,
}

/// Proof numbers of a proposed campaign's root.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct CampaignProof {
    pub proven: bool,
    pub refuted: bool,
    pub pn: Option<u64>,
    pub dn: Option<u64>,
}
// ---------------------------------------------------------------- home

/// A running community campaign (v1 `_campaign_context` cards).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct CampaignCard {
    #[serde(default)]
    pub id: u64,
    pub root_key: String,
    pub title: String,
    pub line_shown: String,
    pub votes: u64,
    pub explored: u64,
    pub total: u64,
    pub resolved: u64,
    pub solved_pct: f64,
    pub proposed_by: String,
    /// The position, for the small board.
    #[serde(default)]
    pub fen: Option<String>,
}

/// A proposed campaign waiting for votes.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct CampaignRow {
    pub id: u64,
    pub root_key: String,
    pub title: String,
    pub line_shown: String,
    pub proposed_by: String,
    pub votes: u64,
    #[serde(default)]
    pub reach: Option<Reach>,
    #[serde(default)]
    pub proof: Option<CampaignProof>,
    /// The position, for the small board.
    #[serde(default)]
    pub fen: Option<String>,
}

#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Progress {
    pub solved_first: u32,
    pub n_first: u32,
    pub solved_pct: f64,
    pub closed_24h: u64,
    pub nodes_24h: u64,
}

/// v1 `_proof_health`.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct ProofHealth {
    /// `None` when the snapshot did not measure it (shown `-`).
    pub dn_median: Option<u64>,
    pub and_nodes: u64,
    pub thin: u64,
    pub thin_pct: f64,
    pub dn_floor: u64,
    pub saturated: u64,
    /// Median time to close a visitor's request, already worded (`2.9h`).
    pub human_close: Option<String>,
    pub human_close_samples: u64,
    pub at: String,
}

#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Share {
    pub source: String,
    pub pct: f64,
    pub count: u64,
}

/// Closures by source (v1 `attribution_24h` / `_7d`).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Attribution {
    pub stamped_24h: u64,
    pub total_24h: u64,
    pub rows_24h: Vec<Share>,
    pub stamped_7d: u64,
    pub total_7d: u64,
    pub rows_7d: Vec<Share>,
}

/// An opening on the home page; the value is from White's side.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct MainOpening {
    pub key: String,
    #[serde(default)]
    pub fen: String,
    pub name: String,
    /// The moves from the start, comma separated.
    pub play: String,
    #[serde(default)]
    pub line: String,
    pub value: Option<i32>,
    pub status: Status,
}

/// The openings the home page picks its row from, with the names players use
/// (seaside_cliff, 27-Dec-2026).
pub const MAIN_OPENINGS: [(&str, &str, &str); 9] = [
    ("2N", "g1f3,f7f6,b1c3", "1. Nf3 f6 2. Nc3"),
    ("Nf3 e4", "g1f3,f7f6,e2e4", "1. Nf3 f6 2. e4"),
    ("Nf3 e3", "g1f3,f7f6,e2e3", "1. Nf3 f6 2. e3"),
    ("Nf3 d4", "g1f3,f7f6,d2d4", "1. Nf3 f6 2. d4"),
    ("Nh3 d4", "g1h3,h7h6,d2d4", "1. Nh3 h6 2. d4"),
    ("Nh3 e4", "g1h3,h7h6,e2e4", "1. Nh3 h6 2. e4"),
    ("e3 Nf3", "e2e3,e7e6,g1f3", "1. e3 e6 2. Nf3"),
    ("d4", "d2d4", "1. d4"),
    ("e4", "e2e4", "1. e4"),
];

/// The home page's own sections (v1 `views.home`); the board and the first
/// moves come from `explorer(root)`, the boards from `leaderboard()`.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct HomeView {
    /// The main openings, best for White first.
    #[serde(default)]
    pub main_lines: Vec<MainOpening>,
    /// Solved named openings, the longest mates first, and how many there
    /// are of each kind: `(solved, all)`.
    #[serde(default)]
    pub solved_openings: Vec<RootRow>,
    #[serde(default)]
    pub openings_count: (usize, usize),
    /// The biggest change of today.
    #[serde(default)]
    pub today: Option<TodayNews>,
    /// The accounts with the most nodes in the last 24 hours.
    #[serde(default)]
    pub top: Vec<ContributorRow>,
    /// `Y-m-d H:i` of the exact counters.
    pub counters_at: Option<String>,
    pub total: Option<u64>,
    pub closed: Option<u64>,
    pub nodes: Option<u64>,
    pub analyses: Option<u64>,
    pub requested: Option<u64>,
    pub workers: Option<u64>,
    pub cores: Option<u64>,
    pub nps: Option<u64>,
    /// Completed analyses per minute (v1 prints one decimal below 100).
    pub positions_pm: Option<f64>,
    pub root_pn: Option<u64>,
    pub root_dn: Option<u64>,
    #[serde(default)]
    pub campaign_cards: Vec<CampaignCard>,
    pub progress: Option<Progress>,
    pub health: Option<ProofHealth>,
    pub attribution: Option<Attribution>,
    #[serde(default)]
    pub campaigns_proposed: Vec<CampaignRow>,
    #[serde(default)]
    pub campaigns_proposed_total: usize,
    /// The proposal with the most votes of the last seven days, and how many.
    #[serde(default)]
    pub campaign_trending: Option<(CampaignRow, u64)>,
}

/// The biggest thing that happened to an opening today (Max, 28-Dec-2026):
/// how it stands, and its value when the day (UTC) began.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct TodayNews {
    pub opening: MainOpening,
    pub before: i32,
    #[serde(default)]
    pub mate: Option<u32>,
}

impl TodayNews {
    /// An opening solved today, the shortest line first; else the one whose
    /// chance of a win moved the most.  `None` when nothing moved.  The board
    /// is left to the caller.
    pub fn pick<'a>(rows: impl Iterator<Item = &'a RootRow>) -> Option<TodayNews> {
        let news = |r: &'a RootRow| {
            let (last, before) = (r.days.last()?, r.days.iter().rev().find(|d| d.0 > 0)?.1);
            let (now, solved) = (r.value?, r.status.is_some_and(Status::is_closed));
            // A verdict that was taken back is no eval to start from.
            if last.0 != 0 || before.abs() >= 10_000 {
                return None;
            }
            let moved = (crate::format::win_per_mille(f64::from(now)) - crate::format::win_per_mille(f64::from(before))).abs();
            let rank = if solved { 1e6 - r.route.len() as f64 } else { moved };
            (rank >= 1.0).then_some((rank, r, before))
        };
        let (_, r, before) = rows.filter_map(news).max_by(|a, b| a.0.total_cmp(&b.0))?;
        let opening = MainOpening {
            key: r.key.clone(),
            fen: r.fen.clone().unwrap_or_default(),
            name: r.label.clone(),
            play: r.route.join(","),
            line: r.route_san.clone().filter(|l| !l.is_empty()).unwrap_or_else(|| r.line_san.clone()),
            value: r.value,
            status: r.status.unwrap_or_default(),
        };
        Some(TodayNews { opening, before, mate: r.mate })
    }
}

/// Solved openings on the home page: one row of cards.
const HOME_SOLVED: usize = 4;
/// Accounts on the home page.
pub const HOME_TOP: usize = 5;

impl HomeView {
    pub fn set_solved(&mut self, openings: &[RootRow]) {
        let mut rows: Vec<RootRow> = openings.iter().filter(|r| r.status.is_some_and(Status::is_closed)).cloned().collect();
        self.openings_count = (rows.len(), openings.len());
        longest_mate_first(&mut rows);
        rows.truncate(HOME_SOLVED);
        self.solved_openings = rows;
    }
}

/// The hard ones first: the quick mates and the unknown lengths go last.
pub fn longest_mate_first(rows: &mut [RootRow]) {
    rows.sort_by_key(|r| (std::cmp::Reverse(r.mate), r.label.to_lowercase()));
}

// ---------------------------------------------------------------- settings

/// One machine of the settings page (v1 `preferences.notification_settings`
/// `workers`): its slot-free name and its own setting.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct SettingsWorker {
    pub machine: String,
    /// `''` (as the account), `server`, `personal` or `house`.
    #[serde(default)]
    pub mode: String,
    /// `''` follows the account, `0` is none, else a campaign id.
    #[serde(default)]
    pub campaign: String,
    /// Last heartbeat, worded; empty when never seen lately.
    #[serde(default)]
    pub seen: String,
    /// Seen in the last 30 days.
    #[serde(default)]
    pub recent: bool,
    /// The machine's own share list: `''` follows the account, `nobody`
    /// shares with nobody, else the names, comma separated.
    #[serde(default)]
    pub share: String,
}

/// An account's settings (v1 `ContributorPref`, `WorkerServing`).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct AccountSettings {
    pub user: String,
    #[serde(default)]
    pub notices: NoticePrefs,
    pub lifo: bool,
    /// `own`, `queue` or `others`.
    pub serve_order: String,
    pub serve_for: String,
    pub serve_campaign: Option<i64>,
    /// The campaigns a worker can follow (`_campaign_choices`): `(id, name)`.
    #[serde(default)]
    pub campaigns: Vec<(i64, String)>,
    #[serde(default)]
    pub workers: Vec<SettingsWorker>,
    /// The default of "Request N unanalysed" (seaside_cliff, 9-Dec-2026):
    /// `None` is every reply.
    #[serde(default)]
    pub unanalysed: Option<u32>,
    /// The names a share field completes to (`account_names`).
    #[serde(default)]
    pub names: Vec<String>,
    /// "Discreet requests" (jean_heibig, 21-Dec-2026).
    #[serde(default)]
    pub discreet: bool,
}

// ---------------------------------------------------------------- moderation

/// An opening-name suggestion as the moderation page lists it.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct SuggestionItem {
    pub id: u64,
    /// `NEW`, `EDIT`, `HIDE`, `DEL`.
    pub kind: String,
    #[serde(default)]
    pub proposed_name: String,
    #[serde(default)]
    pub previous_name: String,
    #[serde(default)]
    pub comment: String,
    #[serde(default)]
    pub suggested_by: String,
    #[serde(default)]
    pub ip: String,
    /// Unix seconds.
    pub created: i64,
    /// `PENDING`, `APPROVED`, `REJECTED`.
    pub status: String,
    #[serde(default)]
    pub resolved_by: String,
    #[serde(default)]
    pub resolved_at: Option<i64>,
    pub key: String,
    pub san: String,
    pub full: String,
    /// The name the position reads now, when it moved since the suggestion.
    #[serde(default)]
    pub drifted: String,
    /// The move order the suggestion carries, in SAN.
    #[serde(default)]
    pub line_san: String,
    /// The position's page by the moves shown; empty opens it by its key.
    #[serde(default)]
    pub url: String,
}

/// A name under review (`OpeningNameFlag` with its tallies).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct FlagItem {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub named_by: String,
    pub community: bool,
    #[serde(default)]
    pub catalogue: String,
    pub key: String,
    /// The name's link (its declared line when it has one).
    pub url: String,
    pub san: String,
    pub full: String,
    pub up: u64,
    pub down: u64,
    pub flagged_at: i64,
    #[serde(default)]
    pub poll_url: String,
    #[serde(default)]
    pub post_error: String,
    #[serde(default)]
    pub post_attempts: u32,
    pub can_restore: bool,
    pub can_remove: bool,
    pub can_hide: bool,
}

#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct HiddenItem {
    pub key: String,
    pub name: String,
    pub by: String,
    pub at: Option<i64>,
    pub san: String,
    pub full: String,
}

#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct RouteItem {
    pub key: String,
    pub name: String,
    pub line_san: String,
    pub url: String,
    pub by: String,
    pub at: Option<i64>,
}

/// The live name tallies of the Openings page (v1 `names/votes/`).
#[derive(Clone, PartialEq, Debug, Default)]
pub struct NameVotes {
    /// key -> (up, down), votes on the name shown now only.
    pub votes: std::collections::BTreeMap<String, (u64, u64)>,
    /// key -> `up` / `down`: the visitor's own votes on names still shown.
    pub mine: std::collections::BTreeMap<String, String>,
    /// key -> the Discord poll link (or `''`) of a name under review.
    pub under_review: std::collections::BTreeMap<String, String>,
    pub min_votes: u32,
}

/// A description of an opening, waiting for review or shown, as the
/// approvers' page lists it.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct DescriptionItem {
    pub id: u64,
    pub key: String,
    /// The name of the position now, or `''`.
    pub name: String,
    pub text: String,
    pub link: String,
    /// What the position shows now, when this one would replace it.
    pub replaces: String,
    pub suggested_by: String,
    pub ip: String,
    /// Unix seconds: when it was sent, or approved.
    pub at: i64,
    pub by: String,
}

/// The moderation page (v1 `views.suggestions`).
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct SuggestionsView {
    pub pending: Vec<SuggestionItem>,
    pub pending_total: u64,
    pub history: Vec<SuggestionItem>,
    pub flags: Vec<FlagItem>,
    pub flags_total: u64,
    pub flag_min_votes: u32,
    pub hidden: Vec<HiddenItem>,
    pub hidden_total: u64,
    pub routes: Vec<RouteItem>,
    pub routes_total: u64,
    /// v1 `SUGGESTION_NAME_MAX_CHARS`.
    pub name_max: u32,
    /// The descriptions waiting (oldest first) and shown (newest first).
    #[serde(default)]
    pub descriptions: Vec<DescriptionItem>,
    #[serde(default)]
    pub described: Vec<DescriptionItem>,
}

// ---------------------------------------------------------------- viewer

/// The visitor's own PENDING request on a position (v1
/// `live_request._own_pending`, with `bump_control` / `withdraw_control`).
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct OwnRequest {
    pub task_id: u64,
    /// It can move to the front of the account's queue
    /// (`ingest.front_of_own_queue` is not `None`).
    pub can_move: bool,
    /// Its place in the visitor queue; `None` when the live line above
    /// already says it, or the task is outside the band the workers serve.
    pub place: Option<u32>,
    /// Other people waiting for the same request.
    pub backers: u32,
    /// Somebody else asked first: the visitor can move it, not withdraw it.
    #[serde(default)]
    pub joined: bool,
    /// The visitor's requests that workers started in the last hour, and the
    /// ones still waiting (Max, 27-Dec-2026: counts, not an estimate).
    /// `None` when the request counts for another account.
    #[serde(default)]
    pub pace: Option<(u64, u64)>,
}

/// What the explorer shows a signed-in visitor on top of the shared page.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct ViewerExplorer {
    /// v1 `depth.may_choose`: staff, or an enabled account that ran a worker
    /// in the last seven days.
    pub may_choose: bool,
    /// The rung the button buys by default and the deepest completed search
    /// (`ingest.request_ladder_state`).
    pub due: u64,
    /// Nodes of the search "Improve mate distance" buys; 0 when unknown.
    #[serde(default)]
    pub improve: u64,
    pub completed_max: Option<u64>,
    /// A search of 8M nodes can be picked (`AV2_SMALL_FIRST`).
    #[serde(default)]
    pub small: bool,
    pub own: Option<OwnRequest>,
    /// v1 `_suggest_pending_context`: the account's own pending suggestion
    /// here, `(name, comment, move order in SAN)`.
    pub suggestion: Option<(String, String, String)>,
    /// The account's own description here that still waits for review.
    #[serde(default)]
    pub description: Option<OpeningDescription>,
    /// The account's default for "Request N unanalysed" (seaside_cliff,
    /// 9-Dec-2026): `None` asks for every reply.
    #[serde(default)]
    pub unanalysed: Option<u32>,
    /// The account follows this position.
    #[serde(default)]
    pub following: bool,
}

/// What a page depends on, for [`SiteRead::page_version`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PageKind {
    Explorer,
    Home,
    Roots,
    Queue,
    Contributors,
    Milestones,
    Proofs,
    Campaigns,
    AccountQueue,
    Workers,
    Contributor,
    Clubs,
    Endgames,
    /// Pages that change only with a deploy (docs).
    Static,
}

/// The read side of the site.
pub trait SiteRead: Send + Sync {
    /// The graph's commit epoch: changes whenever anything may have changed.
    fn epoch(&self) -> u64;
    /// The version of one page: the page cache and the HTTP `ETag` are keyed
    /// on it, so it must change whenever what the page shows may have
    /// changed, and should change as rarely as possible otherwise.  The
    /// store answers the explorer of `key` with the largest record version
    /// (`Core.version`, the batch sequence number of a record's last change)
    /// among the position, its children and its live request, and the global
    /// pages with the epoch of the snapshot they are built from (v1 rebuilds
    /// those every 15 to 60 s).  Committing elsewhere in the graph must not
    /// invalidate an explorer page.
    fn page_version(&self, kind: PageKind, _key: Option<&str>) -> u64 {
        if kind == PageKind::Static { 0 } else { self.epoch() }
    }
    /// The evals shown are the plain minimax of the tree
    /// (`GraphRead::plain_evals`): the guide explains that rule.
    fn plain_evals(&self) -> bool {
        false
    }
    /// The numbers of pieces whose first search is a small one
    /// (`av2_queue::budget::small_first`): the guide says so.
    fn small_first(&self) -> Option<(u32, u32)> {
        None
    }
    /// The start position's key.
    fn root_key(&self) -> String;
    /// The explorer page of `key` reached by `route` (UCI moves from the
    /// start position, v1 `?play=`); `None` when the position is unknown.
    fn explorer(&self, key: &str, route: &[String]) -> Option<ExplorerView>;
    /// The moves from a solved position to mate; empty when it has no mate
    /// length.  `play` is the `?play=` that leads to it.
    fn mate_line(&self, _key: &str, _play: &str) -> Vec<LineStep> {
        vec![]
    }
    /// The conquest map below a position (`conquest::MapView`).
    fn conquest(&self, _key: &str, _route: &[String]) -> Option<serde_json::Value> {
        None
    }
    /// The uploaded proof of a position, for its own page.
    fn proof_head(&self, _key: &str) -> Option<ProofHead> {
        None
    }
    /// What that proof plays after `play` (UCI moves from its position).
    fn proof_look(&self, _key: &str, _play: &[&str]) -> ProofLook {
        ProofLook::No("There is no proof of this position.".into())
    }
    /// The finished tables of endings.
    fn endings(&self) -> Option<&av2_tb::endings::Endings> {
        None
    }
    fn roots(&self) -> RootsView;
    fn queue(&self) -> QueueView;
    /// The signed-in account's part of the backlog box.  Default: nothing.
    fn backlog_viewer(&self, _user: &str) -> BacklogViewer {
        BacklogViewer::default()
    }
    fn leaderboard(&self) -> Leaderboard;
    /// The same with totals some minutes old, for a page somebody waits for.
    fn leaderboard_at_hand(&self) -> Leaderboard {
        self.leaderboard()
    }
    /// What each account's searches solved: `since` as in the page's address
    /// (`""` a day, `week`, `all`).  Default: nothing.
    fn solved(&self, _since: &str) -> SolvedBoard {
        SolvedBoard::default()
    }
    fn workers(&self) -> WorkersView;
    fn totals(&self) -> TreeTotals;
    fn home(&self) -> HomeView;
    /// The latest events, newest first (v1 shows 12).
    fn milestones(&self) -> Vec<Milestone>;
    /// Has `user` turned "Discreet requests" on?
    fn keeps_requests_private(&self, _user: &str) -> bool {
        false
    }
    /// A page (the first is 0) of the proof uploads of `user`, or of
    /// everybody; `sort` as `MetaReader::proof_uploads` takes it.
    fn proofs(&self, _user: Option<&str>, _sort: &str, _page: usize) -> Vec<ProofUpload> {
        Vec::new()
    }
    /// Every proposed campaign, most voted first.
    fn campaigns(&self) -> Vec<CampaignRow>;
    /// The campaigns the automatic queue works on, and the proposal with the
    /// most votes in the last seven days, with those votes.
    fn running_campaigns(&self) -> (Vec<CampaignCard>, Option<(CampaignRow, u64)>) {
        let h = self.home();
        (h.campaign_cards, h.campaign_trending)
    }
    /// The notices of account `user_id` (bell and notifications page).
    /// `limit`: the bell shows 10 rows, the notifications page 50 (v1`notifications.DROPDOWN_ROWS`, `PAGE_ROWS`).
    fn notices(&self, user_id: i64, username: &str, limit: usize) -> Notices;
    /// Is the position among the account's 50 newest unseen notices?  Every
    /// signed-in visit asks this, so it words no notice.
    fn unseen_at(&self, user_id: i64, username: &str, key: &str) -> bool {
        self.notices(user_id, username, 50).rows.iter().any(|n| n.key == key && !n.seen)
    }
    /// The waiting requests of a batch of `user`, as asked.
    fn batch_waiting(&self, _user: &str, _batch: u64) -> Vec<u64> {
        Vec::new()
    }
    /// The positions `user` follows, the latest first.
    fn follows(&self, _user: &str) -> Vec<Followed> {
        Vec::new()
    }
    /// The position takes the notes of players (`pages::notes`).
    fn takes_note(&self, _key: &str) -> bool {
        false
    }
    /// The next position of the notes' list, after `after`, for `user`.
    fn next_note(&self, _after: &str, _user: &str) -> Option<String> {
        None
    }
    /// `account` has a note on the position.
    fn noted(&self, _key: &str, _account: &str) -> bool {
        false
    }
    /// The positions where notes of one group differ: key and ending.
    fn note_flags(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// The value (White's side) and status a position shows; `None` when it
    /// is not in the tree.
    fn shown_value(&self, _key: &str) -> Option<(Option<i32>, Status)> {
        None
    }
    /// The queue page of `user` (empty for the anonymous visitors), or
    /// `None` for an account with no requests.
    fn account_queue(&self, user: &str) -> Option<AccountQueue>;
    /// The live request of a position, as `api/live-request` returns it.
    fn live_request(&self, key: &str) -> Option<LiveRequest>;
    /// The page of account `user` (v1 `contributors.present`), every worker
    /// when `every_worker`; `None` when the account has no activity (no
    /// worker, request or proposed name: v1 `contributors.has_activity`).
    fn contributor(&self, user: &str, every_worker: bool) -> Option<ContributorView>;
    /// The one account whose name matches `user` ignoring case, if exactly
    /// one does (v1 `views._account_named_any_case`).
    fn account_named_any_case(&self, _user: &str) -> Option<String> {
        None
    }
    /// The header search's accounts (Eclipsia, 18-Dec-2026): every account
    /// whose name matches `q` with case, spaces and punctuation ignored
    /// ([`crate::format::loose_name`]).
    fn accounts_like(&self, _q: &str) -> Vec<String> {
        Vec::new()
    }
    /// Every node club, highest first, with its members.
    fn clubs(&self) -> Vec<ClubView>;
    /// The settings of account `user` (every default without a row).
    fn account_settings(&self, user: &str) -> AccountSettings;
    /// The approvers' moderation page.
    fn suggestions(&self) -> SuggestionsView;
    /// The PENDING suggestions (the approvers' nav link, v1
    /// `_suggestions_badge`).
    fn suggestions_pending(&self) -> u64 {
        self.suggestions().pending_total
    }
    /// What the explorer of `key` shows the signed-in account `user` on top
    /// of the shared page (`is_staff` is the visitor's).  Default: nothing.
    fn viewer(&self, _key: &str, _user: &str, _is_staff: bool) -> ViewerExplorer {
        ViewerExplorer::default()
    }
    /// v1 `names/votes/` (`name_vote_views.votes`): every tally of the names
    /// shown now, and `voter`'s own votes (`u:<account>` or `t:<cookie>`).
    /// Default: nothing counted.
    fn name_votes(&self, _voter: Option<&str>) -> NameVotes {
        NameVotes { min_votes: 4, ..NameVotes::default() }
    }
    /// v1 `_validated_play_route(raw, key)` (`av2_view::lineage::validated_route`):
    /// the UCI moves of a `play` route that replays from the start position
    /// to `key` through positions of the tree; `None` where v1 raises, and
    /// for an empty route (v1 reads `''` as no route).  Default: `None`.
    fn validated_play(&self, _key: &str, _raw: &str) -> Option<Vec<String>> {
        None
    }
    /// The moves of a `play` route as a name's line (comma-separated UCI);
    /// `None` when they cannot be one (another position, a repeated one, too
    /// many moves).  Default: `None`.
    fn play_as_line(&self, _key: &str, _raw: &str) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::line_losses;

    #[test]
    fn a_line_is_measured_against_the_first_one() {
        let info = |n: u32, score: &str| format!("info depth 30 multipv {n} score {score} nodes 9 pv e2e4");
        let losses = |s: &[&str]| {
            let raws: Vec<String> = s.iter().enumerate().map(|(i, s)| info(i as u32 + 1, s)).collect();
            line_losses(raws.iter().map(String::as_str))
        };
        assert_eq!(losses(&["cp -731", "cp -743", "cp -1409"]), [(1, 0), (2, 12), (3, 678)]);
        assert_eq!(losses(&["mate 5", "mate 9", "cp 1200"])[..2], [(1, 0), (2, 4)], "a longer mate is close");
        assert!(losses(&["mate 5", "cp 1200"])[1].1 > 1000, "an eval is never close to a mate");
        assert!(losses(&["cp -731", "mate -2"])[1].1 > 1000, "nor is a lost line to an eval");
        assert_eq!(line_losses(["no score here"].into_iter()), []);
    }
}

#[cfg(test)]
mod today_tests {
    use super::*;

    fn row(name: &str, value: i32, status: Status, days: &[(u32, i32)], moves: usize) -> RootRow {
        RootRow {
            label: name.into(),
            value: Some(value),
            status: Some(status),
            days: days.to_vec(),
            route: vec!["e2e4".into(); moves],
            ..Default::default()
        }
    }

    fn name(rows: &[RootRow]) -> Option<(String, i32)> {
        TodayNews::pick(rows.iter()).map(|t| (t.opening.name, t.before))
    }

    #[test]
    fn news_of_the_day() {
        let quiet = row("quiet", 180, Status::Unknown, &[(9, 100), (3, 180)], 1);
        assert_eq!(name(std::slice::from_ref(&quiet)), None, "nothing changed today");
        // 2 pawns more between wins say less than half a pawn at the middle.
        let far = row("far", 2400, Status::Unknown, &[(1, 2200), (0, 2400)], 2);
        let near = row("near", 430, Status::Unknown, &[(4, 380), (0, 430)], 6);
        assert_eq!(name(&[quiet.clone(), far.clone(), near.clone()]), Some(("near".into(), 380)));
        // A new solve beats an eval; of two, the one closer to the start.
        let deep = row("deep", 10_000, Status::WhiteWin, &[(2, 900), (0, 10_000)], 9);
        let short = row("short", 10_000, Status::WhiteWin, &[(2, 1500), (0, 10_000)], 3);
        assert_eq!(name(&[near.clone(), deep, short]), Some(("short".into(), 1500)));
        // Its first value ever, and a verdict taken back, are not changes.
        let first = row("first", 900, Status::Unknown, &[(0, 900)], 2);
        let back = row("back", 900, Status::Unknown, &[(1, 10_000), (0, 900)], 2);
        assert_eq!(name(&[first, back]), None);
    }
}
