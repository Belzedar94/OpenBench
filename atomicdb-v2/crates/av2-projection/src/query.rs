//! What the site and the API read from the projection.
//!
//! [`MetaReader`] is `Send + Sync` and cheap to share (`Arc`): it keeps a
//! small pool of read-only connections to `meta.sqlite` (WAL: readers never
//! block the projector).  Every helper ports one v1 function and names it;
//! the records are raw data (counts, Unix milliseconds, keys).  Wording
//! (`human`, "3 minutes ago"), SAN labels and the live queue (`ahead`, what
//! is charged now) are the caller's: the labels come from the graph and the
//! move generator, the live queue from the writer's in-memory state.
//!
//! Times are passed in (`now_ms`) rather than read, so a page and a test see
//! the same numbers.

use crate::closing::{self, NODE_CLOSED};
use crate::schema;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub type Result<T> = std::result::Result<T, rusqlite::Error>;

pub const MINUTE_MS: i64 = 60_000;
pub const HOUR_MS: i64 = 60 * MINUTE_MS;
pub const DAY_MS: i64 = 24 * HOUR_MS;

// ------------------------------------------------------------- constants
// v1 `contributors.py`.
pub const ONLINE_SECONDS: i64 = 240;
pub const SPEED_MINUTES: i64 = 60;
pub const QUEUE_ROWS: usize = 20;
pub const SUGGESTION_ROWS: usize = 20;
pub const SPARK_DAYS: i64 = 14;
pub const LEADERBOARD_ROWS: usize = 10;
pub const HOME_LEADERBOARD_ROWS: usize = 5;
pub const FULL_LEADERBOARD_ROWS: usize = 500;
pub const WORKER_ROWS: usize = 10;
/// `contributors.FLEET_CACHE_SECONDS`.
pub const FLEET_CACHE_SECONDS: i64 = 60;
/// How old the totals behind an account's page may be: they read every
/// analysis of the last day, 1 to 9 seconds, and the contributors page, kept
/// ready every two minutes, measures them for the others.
const FLEET_PAGE_SECONDS: i64 = 300;
/// `contributors.MILESTONES`, highest first.
pub const CLUBS: [(u64, &str); 6] = [
    (100_000_000_000_000, "100T club"),
    (10_000_000_000_000, "10T club"),
    (1_000_000_000_000, "1T club"),
    (100_000_000_000, "100B club"),
    (10_000_000_000, "10B club"),
    (1_000_000_000, "1B club"),
];
/// `views.MAX_REPORTED_NPS`.
pub const MAX_REPORTED_NPS: f64 = 1e12;
/// `views.LEASE_MINUTES`.
pub const LEASE_MINUTES: i64 = av2_queue::consts::LEASE_MINUTES / MINUTE_MS;
// v1 `metrics.py`.
pub const LIVE_SECONDS: i64 = 180;
pub const RATE_MINUTES: i64 = 10;
/// `metrics.HUMAN_CLOSE_WINDOW_DAYS`.
pub const HUMAN_CLOSE_WINDOW_DAYS: i64 = 7;
/// `metrics.HUMAN_CLOSE_MAX_EVENTS`.
pub const HUMAN_CLOSE_MAX_EVENTS: i64 = 5_000;
// v1 `notifications.py`.
pub const DROPDOWN_ROWS: usize = 10;
/// The unseen count stops here: an account can have millions of unseen
/// notices (jean_heibig, 22-Dec-2026: 8.2 million, 0.5 s for every count, and
/// each click counted twice), and the badge says "99+" above 99.
pub const UNSEEN_CAP: u64 = 1_000;
pub const PAGE_ROWS: usize = 50;
pub const BADGE_CAP: u32 = 99;
// v1 `views.py`.
pub const MILESTONES_SHOWN: usize = 50;
/// The kinds of record the milestones feed shows.
pub const MILESTONE_KINDS: &[&str] = &["NODE_CLOSED", "CAMPAIGN_CLOSED"];
/// `ingest.CLOSURE_SOURCES`.
pub const CLOSURE_SOURCES: [&str; 5] = ["USER", "FILL", "AUTO", "SOLVE", "NONE"];

/// `contributors.MEDALS`.
pub fn medal(rank: usize) -> &'static str {
    match rank {
        1 => "first",
        2 => "second",
        3 => "third",
        _ => "",
    }
}

/// `contributors.club_slug`: `"1T club"` -> `"1t"`.
pub fn club_slug(label: &str) -> String {
    label.split(' ').next().unwrap_or("").to_lowercase()
}

/// UTC midnight of the day `now_ms` falls in.
pub fn utc_midnight(now_ms: i64) -> i64 {
    now_ms.div_euclid(DAY_MS) * DAY_MS
}

// ------------------------------------------------------------- records

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Totals {
    pub nodes: u64,
    pub tasks: u64,
    pub seconds: f64,
}

/// `contributors.measure_fleet`: totals by machine and by account, all time
/// and the last 24 hours, plus today (UTC) by account.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Fleet {
    pub machines_all: HashMap<String, Totals>,
    pub machines_24h: HashMap<String, Totals>,
    pub users_all: HashMap<String, Totals>,
    pub users_24h: HashMap<String, Totals>,
    pub users_today: HashMap<String, Totals>,
    /// The last seven days: today (UTC) and the six before.
    pub users_week: HashMap<String, Totals>,
    pub nodes_all: u64,
    pub nodes_24h: u64,
    pub nodes_today: u64,
    pub nodes_week: u64,
    pub measured_at: i64,
}

/// One row of a leaderboard (`contributors._standings`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Standing {
    pub rank: usize,
    pub medal: &'static str,
    pub name: String,
    pub nodes: u64,
    pub tasks: u64,
    /// Percent of the whole fleet, one decimal (0.0 renders as "<0.1").
    pub share: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Board {
    /// `Today (UTC)`, `Last 24 hours`, `Last 7 days`, `All time`.
    pub window: &'static str,
    pub empty: &'static str,
    pub rows: Vec<Standing>,
    /// Accounts with nodes left out of `rows`.
    pub more: usize,
    pub accounts: usize,
    pub fleet_nodes: u64,
    /// Nodes no account can claim (0: none).
    pub unclaimed: u64,
}

/// How many of the longest mates of an account are given: a mate gets shorter
/// when somebody improves it, and then the next one is the longest.
const LONGEST_KEPT: usize = 12;

/// What the searches of an account closed since some time.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SolvedSince {
    pub n: u64,
    /// The longest mates when they were found, in plies, the longest first
    /// (one an hour), with their positions.
    pub longest: Vec<(u64, String)>,
}

/// `contributors._rank`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Rank {
    pub rank: usize,
    pub of: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Club {
    pub slug: String,
    pub label: &'static str,
    /// `"1T"`.
    pub threshold_label: String,
    pub threshold: u64,
    /// `(nodes, tasks, name)`, most nodes first, then by name.
    pub members: Vec<(u64, u64, String)>,
}

/// One task row, as the queue lists and the history show it.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TaskRow {
    pub id: u64,
    pub key: Option<String>,
    pub pos_id: Option<u64>,
    pub state: String,
    pub source: String,
    pub arm: String,
    pub generation: i64,
    pub budget_nodes: u64,
    pub multipv: u32,
    pub route: String,
    pub requested_by: String,
    pub backers: u32,
    pub background: bool,
    pub machine: String,
    pub delivered_by: String,
    pub nodes_searched: u64,
    pub elapsed_seconds: f64,
    pub leased_at: Option<i64>,
    pub lease_heartbeat_at: Option<i64>,
    pub created: i64,
    pub requested_at: Option<i64>,
    pub completed: Option<i64>,
}

impl TaskRow {
    /// `AnalysisTask.request_time`.
    pub fn request_time(&self) -> i64 {
        self.requested_at.unwrap_or(self.created)
    }
    /// The profile's "quiet" flag of a leased row: no heartbeat within the
    /// lease window.
    pub fn quiet(&self, now_ms: i64) -> bool {
        match self.lease_heartbeat_at.or(self.leased_at) {
            None => true,
            Some(beat) => beat < now_ms - LEASE_MINUTES * MINUTE_MS,
        }
    }
}

const TASK_COLS: &str = "id, key, pos_id, state, source, arm, generation, budget_nodes, multipv, route, requested_by, backers, \
     background, machine, delivered_by, nodes_searched, elapsed_seconds, leased_at, lease_heartbeat_at, created, requested_at, completed";

fn task_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRow> {
    Ok(TaskRow {
        id: r.get::<_, i64>(0)? as u64,
        key: r.get(1)?,
        pos_id: r.get::<_, Option<i64>>(2)?.map(|x| x as u64),
        state: r.get(3)?,
        source: r.get(4)?,
        arm: r.get(5)?,
        generation: r.get(6)?,
        budget_nodes: r.get::<_, i64>(7)?.max(0) as u64,
        multipv: r.get::<_, i64>(8)?.max(0) as u32,
        route: r.get(9)?,
        requested_by: r.get(10)?,
        backers: r.get::<_, i64>(11)?.max(0) as u32,
        background: r.get::<_, i64>(12)? != 0,
        machine: r.get(13)?,
        delivered_by: r.get(14)?,
        nodes_searched: r.get::<_, i64>(15)?.max(0) as u64,
        elapsed_seconds: r.get(16)?,
        leased_at: r.get(17)?,
        lease_heartbeat_at: r.get(18)?,
        created: r.get(19)?,
        requested_at: r.get(20)?,
        completed: r.get(21)?,
    })
}

/// The three lists of an account's queue (`contributors._queue_rows`) with
/// their full totals.  Rows come in v1's order; `pending` has at most
/// `QUEUE_ROWS` rows (its place in the queue is the live queue's).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct QueueLists {
    pub pending: Vec<TaskRow>,
    pub pending_more: u64,
    pub leased: Vec<TaskRow>,
    pub running_total: u64,
    pub done: Vec<TaskRow>,
    pub done_more: u64,
}

impl QueueLists {
    pub fn waiting_total(&self) -> u64 {
        self.pending.len() as u64 + self.pending_more
    }
    pub fn served_total(&self) -> u64 {
        self.done.len() as u64 + self.done_more
    }
}

/// `WorkerPing`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Ping {
    pub machine: String,
    pub user: String,
    pub threads: u32,
    pub hash_mb: u64,
    pub os: String,
    pub tasks_done: u64,
    pub current_task_id: Option<u64>,
    pub last_nps: u64,
    pub nps_updated: Option<i64>,
    pub last_seen: i64,
    pub last_result_at: Option<i64>,
    pub worker_build: Option<i64>,
}

const PING_COLS: &str =
    "machine, user, threads, hash_mb, os, tasks_done, current_task_id, last_nps, nps_updated, last_seen, last_result_at, worker_build";

fn ping_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Ping> {
    Ok(Ping {
        machine: r.get(0)?,
        user: r.get(1)?,
        threads: r.get::<_, i64>(2)?.max(0) as u32,
        hash_mb: r.get::<_, i64>(3)?.max(0) as u64,
        os: r.get(4)?,
        tasks_done: r.get::<_, i64>(5)?.max(0) as u64,
        current_task_id: r.get::<_, Option<i64>>(6)?.map(|x| x as u64),
        last_nps: r.get::<_, i64>(7)?.max(0) as u64,
        nps_updated: r.get(8)?,
        last_seen: r.get(9)?,
        last_result_at: r.get(10)?,
        worker_build: r.get(11)?,
    })
}

/// One row of a contributor's workers table (`contributors._worker_rows`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct WorkerRow {
    pub ping: Ping,
    pub online: bool,
    pub nodes_24h: u64,
    pub tasks_24h: u64,
    pub nodes_all: u64,
    pub tasks_all: u64,
    /// Nodes per second over the last `SPEED_MINUTES`, rounded.
    pub nps: u64,
    pub searches: u64,
    /// What it searches now.
    pub searching: Option<TaskRow>,
}

/// A suggestion as the profile lists it.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SuggestionRow {
    pub id: u64,
    pub key: String,
    pub proposed_name: String,
    pub kind: String,
    pub previous_name: String,
    pub comment: String,
    pub suggested_by: String,
    pub created: i64,
    pub status: String,
    pub resolved_by: String,
    pub resolved_at: Option<i64>,
    pub line: String,
}

const SUGGESTION_COLS: &str =
    "id, key, proposed_name, kind, previous_name, comment, suggested_by, created, status, resolved_by, resolved_at, line";

fn suggestion_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SuggestionRow> {
    Ok(SuggestionRow {
        id: r.get::<_, i64>(0)? as u64,
        key: r.get(1)?,
        proposed_name: r.get(2)?,
        kind: r.get(3)?,
        previous_name: r.get(4)?,
        comment: r.get(5)?,
        suggested_by: r.get(6)?,
        created: r.get(7)?,
        status: r.get(8)?,
        resolved_by: r.get(9)?,
        resolved_at: r.get(10)?,
        line: r.get(11)?,
    })
}

/// A description of an opening, waiting or in force.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DescriptionRow {
    pub id: u64,
    pub key: String,
    pub text: String,
    pub link: String,
    pub suggested_by: String,
    pub created: i64,
    pub status: String,
    pub resolved_by: String,
    pub resolved_at: Option<i64>,
}

const DESCRIPTION_COLS: &str = "id, key, text, link, suggested_by, created, status, resolved_by, resolved_at, ip";

fn description_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(DescriptionRow, String)> {
    let row = DescriptionRow {
        id: r.get::<_, i64>(0)? as u64,
        key: r.get(1)?,
        text: r.get(2)?,
        link: r.get(3)?,
        suggested_by: r.get(4)?,
        created: r.get(5)?,
        status: r.get(6)?,
        resolved_by: r.get(7)?,
        resolved_at: r.get(8)?,
    };
    Ok((row, r.get(9)?))
}

/// Everything of a contributor's page that comes from the projection
/// (`contributors.present`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Contributor {
    pub username: String,
    pub requests_total: u64,
    pub queue: QueueLists,
    pub workers: Vec<WorkerRow>,
    pub workers_more: usize,
    pub workers_total: usize,
    pub nodes_24h: u64,
    pub tasks_24h: u64,
    pub nodes_all: u64,
    pub tasks_all: u64,
    pub fleet_nodes_24h: u64,
    /// Nodes the whole fleet searched, all time (the denominator of each
    /// worker's all-time share on the profile).
    pub fleet_nodes_all: u64,
    /// Percent of the fleet's last 24 hours, one decimal.
    pub fleet_share: f64,
    pub rank_24h: Option<Rank>,
    pub rank_all: Option<Rank>,
    /// The highest club reached (`_badges`), at most one.
    pub badges: Vec<&'static str>,
    pub suggestions: Vec<SuggestionRow>,
    pub suggestions_more: u64,
    pub first_at: Option<i64>,
    /// Nodes per UTC day of the last `SPARK_DAYS` days, oldest first:
    /// `(day start ms, nodes)`.  Empty when the account has no machine.
    pub spark: Vec<(i64, u64)>,
}

/// `contributors.present_queue`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AccountQueue {
    pub username: String,
    pub queue: QueueLists,
    pub served_hour: u64,
}

/// What the bell tells an account (Max and math_god, 27-Dec-2026).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoticePrefs {
    pub mate: bool,
    pub eval: bool,
    pub eval_cp: u32,
    pub batch: bool,
    pub single: bool,
    /// All the workers of one of its computers stopped.
    pub workers: bool,
    /// The shortest mate worth a notice, in moves; 0 is every one.
    pub mate_min: u32,
}

impl NoticePrefs {
    /// Is a solved position news for it?  `mate` is the length in plies; a
    /// draw, or a win without a known length, has none and is told.
    pub fn wants_mate(&self, mate: Option<u16>) -> bool {
        self.mate && mate.is_none_or(|plies| u32::from(plies).div_ceil(2) >= self.mate_min)
    }
}

impl Default for NoticePrefs {
    fn default() -> NoticePrefs {
        NoticePrefs { mate: true, eval: true, eval_cp: 100, batch: true, single: false, workers: true, mate_min: 0 }
    }
}

/// The account's choice; without one, the defaults, or nothing at all for
/// an account that had turned the old "ready" notices off.
pub(crate) fn notice_prefs_of(c: &Connection, account: &str) -> Result<NoticePrefs> {
    let own = c
        .prepare_cached("SELECT mate, eval, eval_cp, batch, single, workers, mate_min FROM notice_pref WHERE account = ?1")?
        .query_row([account], |r| {
            Ok(NoticePrefs {
                mate: r.get(0)?,
                eval: r.get(1)?,
                eval_cp: r.get(2)?,
                batch: r.get(3)?,
                single: r.get(4)?,
                workers: r.get(5)?,
                mate_min: r.get(6)?,
            })
        })
        .optional()?;
    if let Some(p) = own {
        return Ok(p);
    }
    let off: Option<bool> = c
        .prepare_cached("SELECT notify_ready = 0 FROM contributor_pref WHERE account = ?1")?
        .query_row([account], |r| r.get(0))
        .optional()?;
    Ok(match off {
        Some(true) => NoticePrefs { mate: false, eval: false, batch: false, workers: false, ..Default::default() },
        _ => NoticePrefs::default(),
    })
}

/// Is a followed position's change, from what the bell told last to now
/// (value, status), worth the bell of an account that asked for `least`
/// centipawns?
pub fn worth_telling(told: (Option<i32>, &str), now: (Option<i32>, &str), least: u32) -> bool {
    match (now.1 == "UNKNOWN", told.1 == now.1) {
        (_, false) => true,
        (false, true) => false,
        (true, true) => match (told.0, now.0) {
            (Some(x), Some(y)) => x.abs_diff(y) >= least.max(1),
            (None, Some(_)) => true,
            (_, None) => false,
        },
    }
}

/// A batch of an account's requests, not finished yet (a row of `batch`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Batch {
    pub id: u64,
    /// Its last request.
    pub last: i64,
    pub done: u64,
    pub running: u64,
    pub waiting: u64,
    /// The position of its first request, and the moves they all start with.
    pub first: String,
    pub route: String,
}

/// A position an account follows (a row of `follow`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Follow {
    pub key: String,
    pub route: String,
    pub since: i64,
    /// What the page showed then.
    pub value: Option<i32>,
    pub status: String,
}

/// What a player says of an endgame (a row of `note`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub key: String,
    pub account: String,
    pub result: String,
    pub sure: u8,
    pub tags: Vec<String>,
    pub why: String,
    pub updated: i64,
}

/// What one account was last told about a position it follows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Told {
    pub key: String,
    pub value: Option<i32>,
    pub status: String,
    /// How far the eval has to move for this account, in centipawns.
    pub least: u32,
}

/// A notice of the bell (a row of `news`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Notice {
    pub id: u64,
    /// `mate`, `eval`, `batch`, `single`, `workers` or `sweep` (its state in
    /// `status`, its solved positions in `after`).
    pub kind: String,
    /// Empty for a batch, and for more than one mate, eval or analysis.
    pub key: String,
    /// Without `key`: the position of the first one, and in `route` the
    /// moves they all start with (empty: none known).
    pub first: String,
    pub route: String,
    pub status: String,
    pub before: Option<i32>,
    pub after: Option<i32>,
    /// How many analyses it tells of.
    pub count: u64,
    pub created: i64,
    pub seen: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Notices {
    pub unseen: u64,
    pub rows: Vec<Notice>,
}

impl Notices {
    /// `notifications.badge`.
    pub fn badge(&self) -> String {
        match self.unseen {
            0 => String::new(),
            n if n > BADGE_CAP as u64 => format!("{BADGE_CAP}+"),
            n => n.to_string(),
        }
    }
}

/// A `DBEvent`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Event {
    pub id: u64,
    pub ts: i64,
    pub kind: String,
    pub key: Option<String>,
    pub payload: serde_json::Value,
}

/// The newest `limit` of the events of both tables.
fn newest(mut all: Vec<Event>, limit: usize) -> Vec<Event> {
    all.sort_by_key(|e| std::cmp::Reverse((e.ts, e.id)));
    all.truncate(limit);
    all
}

type BySource = HashMap<Option<String>, u64>;

/// The closings since `from`, and since `late` among them, by source.
fn closed_by_source(c: &Connection, from: i64, late: i64) -> Result<(BySource, BySource)> {
    let mut st = c.prepare_cached(
        "SELECT source, COUNT(*), SUM(ts >= ?2) FROM db_event WHERE kind = 'NODE_CLOSED' AND ts >= ?1 GROUP BY source
         UNION ALL
         SELECT k.source, n, m FROM (SELECT kind, COUNT(*) AS n, SUM(ts >= ?2) AS m FROM closing WHERE ts >= ?1 GROUP BY kind) c
         CROSS JOIN closing_kind k ON k.id = c.kind",
    )?;
    let rows = st.query_map([from, late], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))?;
    let (mut all, mut since) = (BySource::new(), BySource::new());
    for row in rows {
        let (source, n, m) = row?;
        *all.entry(source.clone()).or_default() += n as u64;
        *since.entry(source).or_default() += m as u64;
    }
    Ok((all, since))
}

fn event_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Event> {
    let payload: String = r.get(4)?;
    Ok(Event {
        id: r.get::<_, i64>(0)? as u64,
        ts: r.get(1)?,
        kind: r.get(2)?,
        key: r.get(3)?,
        payload: serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null),
    })
}

/// `metrics._compute` (the home page's live fleet meters).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct WorkerMetrics {
    pub workers: u64,
    pub cores: u64,
    /// Delivered nodes per second over the last `RATE_MINUTES`.
    pub nps: u64,
    pub nps_reported: u64,
    pub positions_per_minute: f64,
}

/// `metrics._measure_activity` minus `requested`, which needs the live queue
/// and the graph (pending USER rows on open positions: see
/// [`MetaReader::pending_user_requests`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Activity {
    pub analyses: u64,
    pub closed_24h: u64,
    pub nodes_24h: u64,
}

/// `metrics._window`: closures by source over a window.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AttributionWindow {
    pub hours: u32,
    /// `(source, closures)` in `CLOSURE_SOURCES` order.
    pub sources: Vec<(&'static str, u64)>,
    pub stamped: u64,
    pub total: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Attribution {
    pub day: AttributionWindow,
    pub week: AttributionWindow,
}

/// `Campaign`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Campaign {
    pub id: u64,
    pub name: String,
    pub root_key: String,
    pub line_san: String,
    pub state: String,
    pub votes: u64,
    pub proposed_by: String,
    pub activated_at: Option<i64>,
    pub created: i64,
}

const CAMPAIGN_COLS: &str = "id, name, root_key, line_san, state, votes, proposed_by, activated_at, created";

fn campaign_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Campaign> {
    Ok(Campaign {
        id: r.get::<_, i64>(0)? as u64,
        name: r.get(1)?,
        root_key: r.get(2)?,
        line_san: r.get(3)?,
        state: r.get(4)?,
        votes: r.get::<_, i64>(5)?.max(0) as u64,
        proposed_by: r.get(6)?,
        activated_at: r.get(7)?,
        created: r.get(8)?,
    })
}

/// The community name in force on a position (`community_names._load`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NameEntry {
    pub name: String,
    pub kind: String,
    /// The name it corrects (`previous_name`).
    pub corrects: String,
    pub approved_by: String,
    pub approved_at: Option<i64>,
    pub suggested_by: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HiddenEntry {
    pub previous: String,
    pub approved_by: String,
    pub approved_at: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct CommunityNames {
    pub names: HashMap<String, NameEntry>,
    pub hidden: HashMap<String, HiddenEntry>,
}

/// An open `OpeningNameFlag`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Flag {
    pub id: u64,
    pub key: String,
    pub name: String,
    pub up: i64,
    pub down: i64,
}

/// An open `OpeningNameFlag` as the moderation page lists it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FlagRow {
    pub id: u64,
    pub key: String,
    pub name: String,
    pub catalogue_name: String,
    pub named_by: String,
    pub community: bool,
    pub up: i64,
    pub down: i64,
    pub flagged_at: i64,
    pub discord_message_id: String,
    pub post_attempts: i64,
    pub post_error: String,
}

/// `OpeningRoute`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Route {
    pub key: String,
    pub line: String,
    pub line_san: String,
    pub set_by: String,
    pub set_at: i64,
}

/// One backlog's counts (the queue page's backlog box).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct BacklogCounts {
    pub backlog: String,
    pub open: u64,
    pub held: u64,
    pub adopted: u64,
    pub dropped: u64,
    /// Distinct accounts that adopted from it.
    pub adopters: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Subscription {
    pub username: String,
    pub backlog: String,
    pub batch_size: u32,
    pub active: bool,
    pub created: i64,
    pub checked_at: Option<i64>,
    pub last_status: String,
    pub adopted_total: u64,
}

/// `ClosureProvenance`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Provenance {
    pub key: String,
    pub closed_at: i64,
    pub status: String,
    pub closure: String,
    pub proof: String,
    pub source: String,
    pub task_id: Option<u64>,
    pub account: String,
    pub engine_sha: String,
}

/// `PendingClaim`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Claim {
    pub id: u64,
    pub position_key: String,
    pub parent_key: String,
    pub task_id: Option<u64>,
    pub account: String,
    pub engine_sha: String,
    pub kind: String,
    pub winner: String,
    pub pv: String,
    pub created: i64,
    pub resolved: Option<i64>,
    pub resolution: String,
}

/// `MainLineSnapshot`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct MainLineRow {
    pub bucket_start: i64,
    pub captured_at: i64,
    pub value: Option<i64>,
    pub status: String,
    pub plies: i64,
    pub moves: String,
    pub san: String,
    pub end_key: String,
    pub end_value: Option<i64>,
    pub end_status: String,
    pub end_reason: String,
}

const MAIN_LINE_COLS: &str = "bucket_start, captured_at, value, status, plies, moves, san, end_key, end_value, end_status, end_reason";

fn main_line_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<MainLineRow> {
    Ok(MainLineRow {
        bucket_start: r.get(0)?,
        captured_at: r.get(1)?,
        value: r.get(2)?,
        status: r.get(3)?,
        plies: r.get(4)?,
        moves: r.get(5)?,
        san: r.get(6)?,
        end_key: r.get(7)?,
        end_value: r.get(8)?,
        end_status: r.get(9)?,
        end_reason: r.get(10)?,
    })
}

/// The `AnalysisTask` columns of `ProgressSnapshot` ([`MetaReader::task_totals`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TaskTotals {
    pub engine_nodes_total: i64,
    pub engine_seconds_total: f64,
    pub analyses_completed: i64,
    pub tasks_pending: i64,
    pub tasks_leased: i64,
    pub tasks_retried: i64,
    pub lease_retries_total: i64,
}

/// `RootExtreme`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Extreme {
    pub key: String,
    pub best_value: i64,
    pub best_status: String,
    pub best_at: i64,
    pub worst_value: i64,
    pub worst_status: String,
    pub worst_at: i64,
    pub last_value: i64,
    pub last_status: String,
    pub changed_at: i64,
    pub changes: i64,
    pub since: i64,
    /// Of a solved position (`root_mate`): the shortest and the longest mate
    /// recorded, in plies, when each was first reached, and the last one
    /// seen.  `None` when no length is known.
    pub short_mate: Option<i64>,
    pub short_at: i64,
    pub long_mate: Option<i64>,
    pub long_at: i64,
    pub last_mate: Option<i64>,
}

// -------------------------------------------------------------- reader

/// Shared read access to `meta.sqlite`.
pub struct MetaReader {
    path: PathBuf,
    pool: Mutex<Vec<Connection>>,
    /// The shared fleet snapshot (`contributors.fleet`: fresh for
    /// `FLEET_CACHE_SECONDS`).
    fleet_cache: Mutex<Option<Arc<Fleet>>>,
    /// The proof uploads counted so far (`proof_upload_counts`).
    uploads: Mutex<Uploads>,
}

/// The proof uploads of each account, up to an event.
#[derive(Default)]
struct Uploads {
    /// The last event counted, and the latest time of one.
    id: i64,
    ts: i64,
    /// Accepted ones and all.
    by: HashMap<String, (u64, u64)>,
}

impl MetaReader {
    pub fn open(path: &Path) -> Result<MetaReader> {
        let r =
            MetaReader { path: path.to_path_buf(), pool: Mutex::new(Vec::new()), fleet_cache: Mutex::new(None), uploads: Mutex::default() };
        let c = r.connect()?;
        r.pool.lock().unwrap().push(c);
        Ok(r)
    }

    fn connect(&self) -> Result<Connection> {
        let c = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        schema::prepare_reader(&c)?;
        Ok(c)
    }

    /// Run `f` on a pooled connection (inside one read transaction, so all
    /// its statements see the same snapshot).
    pub fn with<R>(&self, f: impl FnOnce(&Connection) -> Result<R>) -> Result<R> {
        let c = match self.pool.lock().unwrap().pop() {
            Some(c) => c,
            None => self.connect()?,
        };
        c.execute_batch("BEGIN")?;
        let r = f(&c);
        let _ = c.execute_batch("COMMIT");
        let mut p = self.pool.lock().unwrap();
        if p.len() < 16 {
            p.push(c);
        }
        r
    }

    /// The last frame the projection applied: the version of every page
    /// built from it (`SiteRead::page_version`).
    pub fn applied_seq(&self) -> Result<u64> {
        self.with(|c| Ok(schema::get_u64(c, "applied_seq")?.unwrap_or(0)))
    }

    /// The projection's log clock (Unix ms of the last frame applied).
    pub fn clock_ms(&self) -> Result<i64> {
        self.with(|c| Ok(schema::get_u64(c, "clock_ms")?.unwrap_or(0) as i64))
    }

    // ------------------------------------------------------------ fleet

    /// `contributors.fleet(now)`: the shared snapshot, measured again when
    /// it is `FLEET_CACHE_SECONDS` old (or from the future of `now_ms`).
    pub fn fleet(&self, now_ms: i64) -> Result<Arc<Fleet>> {
        self.with(|c| self.fleet_within(c, now_ms, FLEET_CACHE_SECONDS))
    }

    /// `contributors.measure_fleet(now)`, uncached.
    pub fn measure_fleet(&self, now_ms: i64) -> Result<Fleet> {
        self.with(|c| fleet(c, now_ms))
    }

    fn fleet_snapshot(&self, c: &Connection, now_ms: i64) -> Result<Arc<Fleet>> {
        self.fleet_within(c, now_ms, FLEET_PAGE_SECONDS)
    }

    fn fleet_within(&self, c: &Connection, now_ms: i64, seconds: i64) -> Result<Arc<Fleet>> {
        if let Some(f) = self.fleet_cache.lock().unwrap().as_ref()
            && now_ms >= f.measured_at
            && now_ms < f.measured_at + seconds * 1000
        {
            return Ok(f.clone());
        }
        let f = Arc::new(fleet(c, now_ms)?);
        *self.fleet_cache.lock().unwrap() = Some(f.clone());
        Ok(f)
    }

    /// Forget the fleet snapshot (tests, after an import).
    pub fn reset_fleet(&self) {
        *self.fleet_cache.lock().unwrap() = None;
    }

    /// `contributors.leaderboard(now, limit, all_time_limit, with_today)`:
    /// the boards of the home page (`HOME_LEADERBOARD_ROWS`, no today) and
    /// of the contributors page (`LEADERBOARD_ROWS`, all time up to
    /// `FULL_LEADERBOARD_ROWS`, with today).
    pub fn leaderboard(&self, now_ms: i64, limit: usize, all_time_limit: Option<usize>, with_today: bool) -> Result<Vec<Board>> {
        let f = self.fleet(now_ms)?;
        Ok(leaderboard_of(&f, now_ms, limit, all_time_limit, with_today))
    }

    /// The same from totals up to five minutes old, for a page that a person
    /// waits for.
    pub fn leaderboard_at_hand(&self, now_ms: i64, limit: usize) -> Result<Vec<Board>> {
        let f = self.with(|c| self.fleet_snapshot(c, now_ms))?;
        Ok(leaderboard_of(&f, now_ms, limit, Some(limit), true))
    }

    /// What the searches of each account closed since `from_ms`, in whole
    /// hours, and the hour (Unix ms) of the first closing counted at all.
    pub fn solved(&self, from_ms: i64) -> Result<(HashMap<String, SolvedSince>, Option<i64>)> {
        self.with(|c| {
            let first: Option<i64> = c.query_row("SELECT MIN(hour) FROM solved_hour", [], |r| r.get(0))?;
            let mut st =
                c.prepare_cached("SELECT account, n, mate, key FROM solved_hour WHERE hour >= ?1 ORDER BY mate DESC, hour DESC")?;
            let mut rows = st.query([(from_ms + HOUR_MS - 1).div_euclid(HOUR_MS)])?;
            let mut out: HashMap<String, SolvedSince> = HashMap::new();
            while let Some(r) = rows.next()? {
                let account = r.get_ref(0)?.as_str()?;
                if !out.contains_key(account) {
                    out.insert(account.to_string(), SolvedSince::default());
                }
                let of = out.get_mut(account).expect("just added");
                of.n += r.get::<_, i64>(1)? as u64;
                let mate = r.get::<_, i64>(2)? as u64;
                if mate > 0 && of.longest.len() < LONGEST_KEPT {
                    let key = hex::encode(r.get::<_, [u8; 32]>(3)?);
                    if of.longest.iter().all(|(_, k)| *k != key) {
                        of.longest.push((mate, key));
                    }
                }
            }
            Ok((out, first.map(|h| h * HOUR_MS)))
        })
    }

    /// `contributors.clubs` (each account in its highest club only).
    pub fn clubs(&self, now_ms: i64) -> Result<Vec<Club>> {
        self.with(|c| {
            let f = self.fleet_snapshot(c, now_ms)?;
            let totals = account_totals_by_pings(c, &f)?;
            Ok(clubs_of(&totals))
        })
    }

    // ------------------------------------------------------- contributor

    /// `contributors.has_activity`: workers, requests or names.
    pub fn has_activity(&self, username: &str) -> Result<bool> {
        if username.is_empty() {
            return Ok(false);
        }
        self.with(|c| {
            let q = |sql: &str| -> Result<bool> { Ok(c.prepare_cached(sql)?.query_row([username], |_| Ok(())).optional()?.is_some()) };
            Ok(q("SELECT 1 FROM worker_ping WHERE user = ?1 LIMIT 1")?
                || q("SELECT 1 FROM task WHERE requested_by = ?1 AND source = 'USER' AND state != 'CANCELLED' LIMIT 1")?
                || q("SELECT 1 FROM name_suggestion WHERE suggested_by = ?1 LIMIT 1")?)
        })
    }

    /// `contributors.present(username, now, every_worker)`.
    pub fn contributor(&self, username: &str, now_ms: i64, every_worker: bool) -> Result<Contributor> {
        self.with(|c| {
            let f = self.fleet_snapshot(c, now_ms)?;
            let pings: Vec<Ping> = c
                .prepare_cached(&format!("SELECT {PING_COLS} FROM worker_ping WHERE user = ?1 ORDER BY last_seen DESC, machine"))?
                .query_map([username], ping_row)?
                .collect::<Result<_>>()?;
            let mut machines: Vec<String> = pings.iter().map(|p| p.machine.clone()).collect();
            machines.sort();
            let queue = queue_lists(c, username, true)?;
            let (mut nodes_24h, mut tasks_24h, mut nodes_all, mut tasks_all) = (0, 0, 0, 0);
            for p in &pings {
                let day = f.machines_24h.get(&p.machine).copied().unwrap_or_default();
                let life = f.machines_all.get(&p.machine).copied().unwrap_or_default();
                nodes_24h += day.nodes;
                tasks_24h += day.tasks;
                nodes_all += life.nodes;
                tasks_all += life.tasks;
            }
            let shown: Vec<Ping> = if every_worker { pings.clone() } else { pings.iter().take(WORKER_ROWS).cloned().collect() };
            let workers = worker_rows(c, &shown, &f, now_ms)?;
            let suggestions: Vec<SuggestionRow> = c
                .prepare_cached(&format!(
                    "SELECT {SUGGESTION_COLS} FROM name_suggestion WHERE suggested_by = ?1 ORDER BY created DESC, id DESC LIMIT ?2"
                ))?
                .query_map(params![username, (SUGGESTION_ROWS + 1) as i64], suggestion_row)?
                .collect::<Result<_>>()?;
            let (suggestions, suggestions_more) = if suggestions.len() > SUGGESTION_ROWS {
                let n: i64 = c
                    .prepare_cached("SELECT COUNT(*) FROM name_suggestion WHERE suggested_by = ?1")?
                    .query_row([username], |r| r.get(0))?;
                (suggestions[..SUGGESTION_ROWS].to_vec(), (n as u64).saturating_sub(SUGGESTION_ROWS as u64))
            } else {
                (suggestions, 0)
            };
            let totals = request_totals(c, username)?;
            let share = if f.nodes_24h > 0 { round1(100.0 * nodes_24h as f64 / f.nodes_24h as f64) } else { 0.0 };
            Ok(Contributor {
                username: username.to_string(),
                requests_total: totals.asked,
                queue,
                workers_more: pings.len() - shown.len(),
                workers_total: pings.len(),
                workers,
                nodes_24h,
                tasks_24h,
                nodes_all,
                tasks_all,
                fleet_nodes_24h: f.nodes_24h,
                fleet_nodes_all: f.nodes_all,
                fleet_share: share,
                rank_24h: rank_of(&f.users_24h, username),
                rank_all: rank_of(&f.users_all, username),
                badges: badges(nodes_all),
                suggestions,
                suggestions_more,
                first_at: first_contribution(c, username, &machines, totals.first)?,
                spark: spark(c, &machines, now_ms)?,
            })
        })
    }

    /// `contributors.present_queue(username, now, live)`: the three lists
    /// and the requests served in the last hour.
    pub fn account_queue(&self, username: &str, now_ms: i64) -> Result<AccountQueue> {
        self.with(|c| {
            let queue = queue_lists(c, username, true)?;
            let served_hour: i64 = c
                .prepare_cached(
                    "SELECT COUNT(*) FROM task WHERE requested_by = ?1 AND source = 'USER' AND state = 'COMPLETED' AND completed >= ?2",
                )?
                .query_row(params![username, now_ms - HOUR_MS], |r| r.get(0))?;
            Ok(AccountQueue { username: username.to_string(), queue, served_hour: served_hour as u64 })
        })
    }

    /// `contributors.present_anonymous(now)`: anonymous requests; served is
    /// the last 24 hours only (every AUTO row is anonymous too).
    pub fn anonymous_queue(&self, now_ms: i64) -> Result<QueueLists> {
        self.with(|c| {
            let mut q = queue_lists(c, "", false)?;
            q.done = c
                .prepare_cached(&format!(
                    "SELECT {TASK_COLS} FROM task WHERE state = 'COMPLETED' AND completed >= ?1 AND source = 'USER' AND requested_by = ''
                     ORDER BY completed DESC, id DESC LIMIT ?2"
                ))?
                .query_map(params![now_ms - DAY_MS, QUEUE_ROWS as i64], task_row)?
                .collect::<Result<_>>()?;
            q.done_more = 0;
            Ok(q)
        })
    }

    /// `contributors.all_workers` / `my_workers`: every worker of the account.
    pub fn workers_of(&self, username: &str, now_ms: i64) -> Result<Vec<WorkerRow>> {
        self.with(|c| {
            let f = self.fleet_snapshot(c, now_ms)?;
            let pings: Vec<Ping> = c
                .prepare_cached(&format!("SELECT {PING_COLS} FROM worker_ping WHERE user = ?1"))?
                .query_map([username], ping_row)?
                .collect::<Result<_>>()?;
            worker_rows(c, &pings, &f, now_ms)
        })
    }

    /// `contributors.speeds(pings, now)`: `{(account, machine): (nps,
    /// searches)}` over the searches finished in the last `SPEED_MINUTES` on
    /// `machines` (the workers page).
    pub fn speeds(&self, machines: &[String], now_ms: i64) -> Result<HashMap<(String, String), (f64, u64)>> {
        self.with(|c| speeds(c, machines, now_ms))
    }

    /// Live workers (seen within `seconds`), most recently seen first.
    pub fn live_pings(&self, now_ms: i64, seconds: i64) -> Result<Vec<Ping>> {
        self.with(|c| {
            c.prepare_cached(&format!("SELECT {PING_COLS} FROM worker_ping WHERE last_seen >= ?1 ORDER BY last_seen DESC, machine"))?
                .query_map([now_ms - seconds * 1000], ping_row)?
                .collect()
        })
    }

    /// `metrics._compute(now)`.
    pub fn worker_metrics(&self, now_ms: i64) -> Result<WorkerMetrics> {
        self.with(|c| {
            let live = now_ms - LIVE_SECONDS * 1000;
            let mut st =
                c.prepare_cached("SELECT threads, current_task_id, last_nps, nps_updated FROM worker_ping WHERE last_seen >= ?1")?;
            let (mut workers, mut cores, mut nps_reported) = (0u64, 0u64, 0u64);
            let rows = st.query_map([live], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<i64>>(3)?))
            })?;
            for row in rows {
                let (threads, current, nps, updated) = row?;
                workers += 1;
                cores += threads.clamp(0, 1024) as u64;
                if current.is_some() && updated.is_some_and(|u| u >= live) {
                    nps_reported += nps.max(0) as u64;
                }
            }
            let (done, nodes): (i64, Option<i64>) = c
                .prepare_cached("SELECT COUNT(*), SUM(nodes_searched) FROM task WHERE state = 'COMPLETED' AND completed >= ?1")?
                .query_row([now_ms - RATE_MINUTES * MINUTE_MS], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(WorkerMetrics {
                workers,
                cores,
                nps: py_round(nodes.unwrap_or(0) as f64 / (RATE_MINUTES * 60) as f64) as u64,
                nps_reported,
                positions_per_minute: done as f64 / RATE_MINUTES as f64,
            })
        })
    }

    /// `metrics._measure_activity` (see [`Activity`]).
    pub fn activity(&self, now_ms: i64) -> Result<Activity> {
        self.with(|c| {
            let analyses: i64 = c.query_row("SELECT COALESCE(SUM(tasks), 0) FROM contrib_total", [], |r| r.get(0))?;
            let closed: i64 = c
                .prepare_cached(
                    "SELECT (SELECT COUNT(*) FROM db_event WHERE kind = 'NODE_CLOSED' AND ts >= ?1)
                          + (SELECT COUNT(*) FROM closing WHERE ts >= ?1)",
                )?
                .query_row([now_ms - DAY_MS], |r| r.get(0))?;
            let nodes: i64 = c
                .prepare_cached("SELECT COALESCE(SUM(nodes_searched), 0) FROM task WHERE state = 'COMPLETED' AND completed >= ?1")?
                .query_row([now_ms - DAY_MS], |r| r.get(0))?;
            Ok(Activity { analyses: analyses as u64, closed_24h: closed as u64, nodes_24h: nodes as u64 })
        })
    }

    /// PENDING USER rows `(task id, key)`: `metrics`' `requested` is the
    /// count of those whose position is still open (the caller asks the
    /// graph).
    pub fn pending_user_requests(&self) -> Result<Vec<(u64, Option<String>)>> {
        self.with(|c| {
            c.prepare_cached("SELECT id, key FROM task WHERE state = 'PENDING' AND source = 'USER'")?
                .query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?)))?
                .collect()
        })
    }

    /// `metrics.attribution_windows`: closures by source, last 24 hours and
    /// last 7 days.
    pub fn attribution(&self, now_ms: i64) -> Result<Attribution> {
        self.with(|c| {
            let (week, day) = closed_by_source(c, now_ms - 7 * DAY_MS, now_ms - DAY_MS)?;
            Ok(Attribution { day: window(24, &day), week: window(24 * 7, &week) })
        })
    }

    /// `lanes._served_by_requester`: nodes delivered per requesting account
    /// (USER rows) in the last hour.
    pub fn served_by_requester(&self, now_ms: i64) -> Result<BTreeMap<String, u64>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT requested_by, COALESCE(SUM(nodes_searched), 0) FROM task
                 WHERE state = 'COMPLETED' AND completed >= ?1 AND source = 'USER' GROUP BY requested_by",
            )?
            .query_map([now_ms - HOUR_MS], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.max(0) as u64)))?
            .collect()
        })
    }

    /// `lanes.fleet_nodes_last_hour`.
    pub fn fleet_nodes_last_hour(&self, now_ms: i64) -> Result<u64> {
        self.with(|c| {
            let n: i64 = c
                .prepare_cached("SELECT COALESCE(SUM(nodes_searched), 0) FROM task WHERE state = 'COMPLETED' AND completed >= ?1")?
                .query_row([now_ms - HOUR_MS], |r| r.get(0))?;
            Ok(n.max(0) as u64)
        })
    }

    // -------------------------------------------------------- history

    /// Every task of a position, newest first (the queue history).
    pub fn task_history(&self, key: &str, limit: usize) -> Result<Vec<TaskRow>> {
        self.with(|c| {
            c.prepare_cached(&format!("SELECT {TASK_COLS} FROM task WHERE key = ?1 ORDER BY id DESC LIMIT ?2"))?
                .query_map(params![key, limit as i64], task_row)?
                .collect()
        })
    }

    /// The nodes and the engine of a position's finished searches, newest
    /// first, also those imported from v1, which have a key and no id.
    pub fn searches_of(&self, key: &str) -> Result<Vec<(u64, String)>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT nodes_searched, engine_sha FROM task WHERE key = ?1 AND state = 'COMPLETED' ORDER BY id DESC LIMIT 200",
            )?
            .query_map([key], |r| Ok((r.get::<_, i64>(0)?.max(0) as u64, r.get(1)?)))?
            .collect()
        })
    }

    pub fn task(&self, id: u64) -> Result<Option<TaskRow>> {
        self.with(|c| c.prepare_cached(&format!("SELECT {TASK_COLS} FROM task WHERE id = ?1"))?.query_row([id as i64], task_row).optional())
    }

    /// The requests of an account that ended at `from` or later, its own and
    /// the ones it shares with others, in the order the log has them: the
    /// frames after `after`, up to `upto`.  Also the last frame the list
    /// covers, before `upto` when there are more than `limit`.  The requests
    /// of one frame are never split.
    pub fn finished_of(&self, account: &str, from: i64, after: u64, upto: u64, limit: usize) -> Result<(Vec<TaskRow>, u64)> {
        self.with(|c| {
            let mut q = c.prepare_cached(&format!(
                "SELECT {TASK_COLS}, seq FROM task
                 WHERE state = 'COMPLETED' AND completed >= ?2 AND seq > ?3 AND seq <= ?4 AND source = 'USER'
                   AND (requested_by = ?1 OR (backers > 0 AND EXISTS (SELECT 1 FROM json_each(also_requested_by) WHERE value = ?1)))
                 ORDER BY seq, id LIMIT ?5"
            ))?;
            let mut ask = |after: u64, upto: u64, limit: i64| -> Result<Vec<(TaskRow, u64)>> {
                q.query_map(params![account, from, after as i64, upto as i64, limit], |r| Ok((task_row(r)?, r.get::<_, i64>(22)? as u64)))?
                    .collect()
            };
            let mut rows = ask(after, upto, limit as i64 + 1)?;
            let end = match rows.get(limit).map(|r| r.1) {
                None => upto,
                Some(cut) if rows[0].1 == cut => {
                    rows = ask(cut - 1, cut, -1)?;
                    cut
                }
                Some(cut) => {
                    rows.retain(|r| r.1 < cut);
                    cut - 1
                }
            };
            Ok((rows.into_iter().map(|r| r.0).collect(), end))
        })
    }

    /// The events that name a position, newest first.
    pub fn events_of(&self, key: &str, limit: usize) -> Result<Vec<Event>> {
        self.with(|c| {
            let mut all: Vec<Event> = c
                .prepare_cached("SELECT id, ts, kind, key, payload FROM db_event WHERE key = ?1 ORDER BY ts DESC, id DESC LIMIT ?2")?
                .query_map(params![key, limit as i64], event_row)?
                .collect::<Result<_>>()?;
            all.extend(closing::of_key(c, key, limit)?);
            Ok(newest(all, limit))
        })
    }

    /// The milestones feed: the latest solved positions and campaigns,
    /// newest first.  Named kinds only (celierra, 26-Dec-2026: with "all but
    /// the internal kinds", every new kind of record flooded the page), and
    /// one query per kind, which the index on (kind, ts) answers at once.
    pub fn milestones(&self, limit: usize) -> Result<Vec<Event>> {
        let mut all = Vec::new();
        for kind in MILESTONE_KINDS {
            all.extend(self.events(&[kind], limit)?);
        }
        Ok(newest(all, limit))
    }

    /// The latest events of some kinds, newest first.
    pub fn events(&self, kinds: &[&str], limit: usize) -> Result<Vec<Event>> {
        self.with(|c| {
            let ks = kinds.iter().map(|k| format!("'{}'", k.replace('\'', "''"))).collect::<Vec<_>>().join(",");
            let mut all: Vec<Event> = c
                .prepare(&format!(
                    "SELECT id, ts, kind, key, payload FROM db_event WHERE kind IN ({ks}) ORDER BY ts DESC, id DESC LIMIT ?1"
                ))?
                .query_map([limit as i64], event_row)?
                .collect::<Result<_>>()?;
            if kinds.contains(&NODE_CLOSED) {
                all.extend(closing::latest(c, limit)?);
            }
            Ok(newest(all, limit))
        })
    }

    /// The checked proof uploads (`PROVARI_ACCEPTED`, `PROVARI_REJECTED`) of
    /// one account, or of everybody but the operator and the workers
    /// (`source`, in the index: theirs are not read), `limit` positions after the first
    /// `skip`.  A position with several proofs is there once, with the
    /// smallest one, and the others beside it, the smallest first (Max,
    /// 29-Dec-2026).  `sort`: `size` (positions in the proof) or `mate` (its length), the
    /// largest first, or with a `-` before it the smallest; else by the last
    /// upload, the newest first.  Those without the number come last: the refused ones, and for
    /// `mate` the proofs that end in the tablebases, which bound no mate.
    pub fn proof_uploads(&self, account: Option<&str>, sort: &str, skip: usize, limit: usize) -> Result<Vec<(Event, Vec<Event>)>> {
        const SIZE: &str = "NULLIF(json_extract(payload, '$.positions'), 0)";
        let number = match sort.trim_start_matches('-') {
            "size" => "CASE WHEN kind = 'PROVARI_ACCEPTED' THEN NULLIF(json_extract(payload, '$.positions'), 0) END",
            "mate" => {
                "CASE WHEN kind = 'PROVARI_ACCEPTED' AND COALESCE(json_extract(payload, '$.tablebases'), 0) = 0
                 THEN NULLIF(json_extract(payload, '$.moves'), 0) END"
            }
            _ => "NULL",
        };
        let way = if sort.starts_with('-') { "ASC" } else { "DESC" };
        self.with(|c| {
            let rows: Vec<(Event, u64)> = c
                .prepare_cached(&format!(
                    "SELECT id, ts, kind, key, payload, proofs FROM (
                       SELECT id, ts, kind, key, payload, {number} AS number, COUNT(*) OVER same AS proofs, MAX(ts) OVER same AS latest,
                              ROW_NUMBER() OVER (PARTITION BY {one} ORDER BY {SIZE} IS NULL, {SIZE}, id DESC) AS place
                       FROM db_event WHERE kind IN ('PROVARI_ACCEPTED', 'PROVARI_REJECTED')
                       AND (?1 IS NOT NULL OR COALESCE(source, '') NOT IN ('operator', 'worker'))
                       AND (?1 IS NULL OR json_extract(payload, '$.account') = ?1)
                       WINDOW same AS (PARTITION BY {one}))
                     WHERE place = 1 ORDER BY number IS NULL, number {way}, latest DESC, id DESC LIMIT ?2 OFFSET ?3",
                    // A refused proof stands on its own.
                    one = "CASE kind WHEN 'PROVARI_ACCEPTED' THEN key ELSE id END"
                ))?
                .query_map(params![account, limit as i64, skip as i64], |r| Ok((event_row(r)?, r.get::<_, i64>(5)? as u64)))?
                .collect::<rusqlite::Result<_>>()?;
            let mut others = c.prepare_cached(&format!(
                "SELECT id, ts, kind, key, payload FROM db_event WHERE key = ?1 AND +kind = 'PROVARI_ACCEPTED' AND id <> ?2
                 AND (?3 IS NOT NULL OR COALESCE(source, '') NOT IN ('operator', 'worker'))
                 AND (?3 IS NULL OR json_extract(payload, '$.account') = ?3) ORDER BY {SIZE} IS NULL, {SIZE}, id DESC"
            ))?;
            rows.into_iter()
                .map(|(e, proofs)| {
                    let more = match proofs {
                        0 | 1 => Vec::new(),
                        _ => others.query_map(params![e.key, e.id as i64, account], event_row)?.collect::<rusqlite::Result<_>>()?,
                    };
                    Ok((e, more))
                })
                .collect()
        })
    }

    /// The accepted proof upload of a position: the last one that closed it
    /// or shortened its mate, else the last one.  `+kind`: SQLite looks the
    /// position up (`event_key`), it does not walk every proof.
    pub fn accepted_proof(&self, key: &str) -> Result<Option<Event>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT id, ts, kind, key, payload FROM db_event WHERE key = ?1 AND +kind = 'PROVARI_ACCEPTED'
                 ORDER BY json_extract(payload, '$.outcome') = 'unchanged', id DESC LIMIT 1",
            )?
            .query_row([key], event_row)
            .optional()
        })
    }

    /// One accepted proof upload of a position, by its number.
    pub fn proof_upload(&self, key: &str, id: i64) -> Result<Option<Event>> {
        self.with(|c| {
            c.prepare_cached("SELECT id, ts, kind, key, payload FROM db_event WHERE id = ?1 AND key = ?2 AND kind = 'PROVARI_ACCEPTED'")?
                .query_row(params![id, key], event_row)
                .optional()
        })
    }

    /// The positions of the accepted proof uploads after event `after`, with
    /// their events.
    pub fn accepted_proof_keys(&self, after: i64) -> Result<Vec<(i64, String)>> {
        self.with(|c| {
            c.prepare_cached("SELECT id, key FROM db_event WHERE kind = 'PROVARI_ACCEPTED' AND +id > ?1 AND key IS NOT NULL")?
                .query_map([after], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })
    }

    /// How many proofs an account uploaded: `(accepted, all)`.
    ///
    /// The count is kept and each call reads only the events since the last
    /// one: they come by the ten thousand, and every person's page waited one
    /// to seven seconds for all of them (30-Dec-2026).
    pub fn proof_upload_counts(&self, account: &str) -> Result<(u64, u64)> {
        let mut up = self.uploads.lock().unwrap();
        // Numbers only go up; times may step back a little, never a day.
        let new: Vec<(i64, i64, bool, Option<String>)> = self.with(|c| {
            c.prepare_cached(
                "SELECT id, ts, kind = 'PROVARI_ACCEPTED', json_extract(payload, '$.account') FROM db_event
                 WHERE kind IN ('PROVARI_ACCEPTED', 'PROVARI_REJECTED') AND ts >= ?1 AND id > ?2",
            )?
            .query_map([up.ts - DAY_MS, up.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect()
        })?;
        for (id, ts, accepted, who) in new {
            (up.id, up.ts) = (up.id.max(id), up.ts.max(ts));
            let n = up.by.entry(who.unwrap_or_default()).or_default();
            (n.0, n.1) = (n.0 + u64::from(accepted), n.1 + 1);
        }
        Ok(up.by.get(account).copied().unwrap_or_default())
    }

    /// Who closed a position last.
    pub fn provenance(&self, key: &str) -> Result<Option<Provenance>> {
        self.with(|c| {
            let new = closing::provenance(c, key)?;
            let old = c
                .prepare_cached(
                "SELECT key, closed_at, status, closure, proof, source, task_id, account, engine_sha FROM closure_provenance WHERE key = ?1",
            )?
            .query_row([key], |r| {
                Ok(Provenance {
                    key: r.get(0)?,
                    closed_at: r.get(1)?,
                    status: r.get(2)?,
                    closure: r.get(3)?,
                    proof: r.get(4)?,
                    source: r.get(5)?,
                    task_id: r.get::<_, Option<i64>>(6)?.map(|x| x as u64),
                    account: r.get(7)?,
                    engine_sha: r.get(8)?,
                })
            })
            .optional()?;
            // `compact` leaves a provenance it finds no closing for in the old
            // table, and those closings without one.
            let blank = |p: &Provenance| p.task_id.is_none() && p.proof.is_empty() && p.account.is_empty() && p.engine_sha.is_empty();
            Ok(match (new, old) {
                (Some(new), Some(old)) if blank(&new) && old.closed_at >= new.closed_at => Some(old),
                (new, old) => new.or(old),
            })
        })
    }

    /// The claims on a position, newest first (open ones have `resolved`
    /// None).
    pub fn claims(&self, key: &str) -> Result<Vec<Claim>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT id, position_key, parent_key, task_id, account, engine_sha, kind, winner, pv, created, resolved, resolution
                 FROM pending_claim WHERE position_key = ?1 ORDER BY created DESC, id DESC",
            )?
            .query_map([key], |r| {
                Ok(Claim {
                    id: r.get::<_, i64>(0)? as u64,
                    position_key: r.get(1)?,
                    parent_key: r.get(2)?,
                    task_id: r.get::<_, Option<i64>>(3)?.map(|x| x as u64),
                    account: r.get(4)?,
                    engine_sha: r.get(5)?,
                    kind: r.get(6)?,
                    winner: r.get(7)?,
                    pv: r.get(8)?,
                    created: r.get(9)?,
                    resolved: r.get(10)?,
                    resolution: r.get(11)?,
                })
            })?
            .collect()
        })
    }

    pub fn trusted(&self) -> Result<Vec<String>> {
        self.with(|c| c.prepare_cached("SELECT username FROM trusted_account ORDER BY username")?.query_map([], |r| r.get(0))?.collect())
    }

    /// The rest of the trust state, as `(name, value)` rows of `trust_setting`:
    /// `gate` (`0`/`1`), `tb_trusted` (JSON list), `staff:<username>`.
    pub fn trust_settings(&self) -> Result<Vec<(String, String)>> {
        self.with(|c| {
            c.prepare_cached("SELECT name, value FROM trust_setting ORDER BY name")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })
    }

    // ---------------------------------------------------- notifications

    /// `notifications._rows` + `unseen_count`: unseen first, newest first
    /// inside each group.  The count stops at [`UNSEEN_CAP`].
    pub fn notices(&self, username: &str, limit: usize) -> Result<Notices> {
        if username.is_empty() {
            return Ok(Notices::default());
        }
        self.with(|c| {
            let unseen: i64 = c
                .prepare_cached("SELECT COUNT(*) FROM (SELECT 1 FROM news WHERE username = ?1 AND seen = 0 LIMIT ?2)")?
                .query_row(params![username, UNSEEN_CAP as i64], |r| r.get(0))?;
            let rows = c
                .prepare_cached(
                    "SELECT id, key, route, created, seen, kind, status, before, after, count, first FROM news
                     WHERE username = ?1 ORDER BY seen, created DESC, id DESC LIMIT ?2",
                )?
                .query_map(params![username, limit as i64], |r| {
                    Ok(Notice {
                        id: r.get::<_, i64>(0)? as u64,
                        key: r.get(1)?,
                        route: r.get(2)?,
                        created: r.get(3)?,
                        seen: r.get::<_, i64>(4)? != 0,
                        kind: r.get(5)?,
                        status: r.get(6)?,
                        before: r.get(7)?,
                        after: r.get(8)?,
                        count: r.get::<_, i64>(9)? as u64,
                        first: r.get(10)?,
                    })
                })?
                .collect::<Result<_>>()?;
            Ok(Notices { unseen: unseen as u64, rows })
        })
    }

    /// The account's unfinished batches of two requests or more, the latest
    /// first (Max, 27-Dec-2026).
    pub fn batches(&self, account: &str, limit: usize) -> Result<Vec<Batch>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT b.id, b.last, b.done, SUM(t.state = 'LEASED'), SUM(t.state = 'PENDING'), b.first, b.route
                 FROM batch b JOIN batch_task bt ON bt.batch = b.id JOIN task t ON t.id = bt.task
                 WHERE b.account = ?1 AND b.open + b.done > 1 GROUP BY b.id ORDER BY b.last DESC LIMIT ?2",
            )?
            .query_map(params![account, limit as i64], |r| {
                let n = |i: usize| r.get::<_, i64>(i).map(|x| x.max(0) as u64);
                Ok(Batch { id: n(0)?, last: r.get(1)?, done: n(2)?, running: n(3)?, waiting: n(4)?, first: r.get(5)?, route: r.get(6)? })
            })?
            .collect()
        })
    }

    /// The waiting requests of one of the account's batches, as asked.
    pub fn batch_waiting(&self, account: &str, batch: u64) -> Result<Vec<u64>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT t.id FROM batch b JOIN batch_task bt ON bt.batch = b.id JOIN task t ON t.id = bt.task
                 WHERE b.id = ?1 AND b.account = ?2 AND t.state = 'PENDING' ORDER BY t.id",
            )?
            .query_map(params![batch as i64, account], |r| r.get::<_, i64>(0).map(|x| x as u64))?
            .collect()
        })
    }

    /// The batch of each of these requests that is in one.
    pub fn batch_of(&self, tasks: &[u64]) -> Result<HashMap<u64, u64>> {
        self.with(|c| {
            let mut st = c.prepare_cached("SELECT batch FROM batch_task WHERE task = ?1")?;
            let mut out = HashMap::new();
            for &t in tasks {
                if let Some(b) = st.query_row([t as i64], |r| r.get::<_, i64>(0)).optional()? {
                    out.insert(t, b as u64);
                }
            }
            Ok(out)
        })
    }

    /// The positions the account follows, the latest first.
    pub fn follows(&self, account: &str) -> Result<Vec<Follow>> {
        self.with(|c| {
            c.prepare_cached("SELECT key, route, since, value, status FROM follow WHERE account = ?1 ORDER BY since DESC, key")?
                .query_map([account], |r| {
                    Ok(Follow { key: r.get(0)?, route: r.get(1)?, since: r.get(2)?, value: r.get(3)?, status: r.get(4)? })
                })?
                .collect()
        })
    }

    pub fn is_following(&self, account: &str, key: &str) -> Result<bool> {
        self.with(|c| {
            c.prepare_cached("SELECT EXISTS(SELECT 1 FROM follow WHERE account = ?1 AND key = ?2)")?.query_row([account, key], |r| r.get(0))
        })
    }

    /// The notes on one position (`None`: every note), the oldest first.
    pub fn notes(&self, key: Option<&str>) -> Result<Vec<Note>> {
        self.with(|c| {
            // Two statements: the notes of one position come from the index.
            let one = if key.is_some() { "WHERE key = ?1" } else { "" };
            let sql = format!("SELECT key, account, result, sure, tags, why, updated FROM note {one} ORDER BY created, account");
            c.prepare_cached(&sql)?
                .query_map(rusqlite::params_from_iter(key), |r| {
                    let tags: String = r.get(4)?;
                    Ok(Note {
                        key: r.get(0)?,
                        account: r.get(1)?,
                        result: r.get(2)?,
                        sure: r.get(3)?,
                        tags: tags.split(',').filter(|t| !t.is_empty()).map(str::to_string).collect(),
                        why: r.get(5)?,
                        updated: r.get(6)?,
                    })
                })?
                .collect()
        })
    }

    /// How many notes there are and when the last one changed: another pair
    /// when a note came, changed or went.
    pub fn notes_stamp(&self) -> Result<(i64, i64)> {
        self.with(|c| {
            c.prepare_cached("SELECT count(*), coalesce(max(updated), 0) FROM note")?.query_row([], |r| Ok((r.get(0)?, r.get(1)?)))
        })
    }

    /// What every follower was last told, by position.
    pub fn told(&self) -> Result<Vec<Told>> {
        self.with(|c| {
            let mut rows = c
                .prepare_cached("SELECT key, told_value, told_status, account FROM follow ORDER BY key")?
                .query_map([], |r| Ok((Told { key: r.get(0)?, value: r.get(1)?, status: r.get(2)?, least: 0 }, r.get::<_, String>(3)?)))?
                .collect::<Result<Vec<_>>>()?;
            let mut least: HashMap<String, u32> = HashMap::new();
            for (t, account) in &mut rows {
                t.least = match least.get(account) {
                    Some(l) => *l,
                    None => {
                        let l = notice_prefs_of(c, account)?.eval_cp;
                        least.insert(account.clone(), l);
                        l
                    }
                };
            }
            Ok(rows.into_iter().map(|(t, _)| t).collect())
        })
    }

    /// Is `key` among the account's `latest` newest unseen notices?
    pub fn unseen_at(&self, username: &str, key: &str, latest: usize) -> Result<bool> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM (SELECT key FROM news WHERE username = ?1 AND seen = 0
                     ORDER BY created DESC, id DESC LIMIT ?3) WHERE key = ?2)",
            )?
            .query_row(params![username, key, latest as i64], |r| r.get(0))
        })
    }

    /// Does the account want "ready" notices (`ContributorPref.notify_ready`,
    /// on without a row)?
    pub fn notify_ready(&self, account: &str) -> Result<bool> {
        self.with(|c| {
            Ok(c.prepare_cached("SELECT notify_ready FROM contributor_pref WHERE account = ?1")?
                .query_row([account], |r| r.get::<_, i64>(0))
                .optional()?
                .map(|v| v != 0)
                .unwrap_or(true))
        })
    }

    /// What the bell tells the account.
    pub fn notice_prefs(&self, account: &str) -> Result<NoticePrefs> {
        self.with(|c| notice_prefs_of(c, account))
    }

    /// The account's default for "Request N unanalysed" (seaside_cliff,
    /// 9-Dec-2026): `None` asks for every reply, up to the button's cap.
    pub fn request_default(&self, account: &str) -> Result<Option<u32>> {
        self.with(|c| {
            Ok(c.prepare_cached("SELECT unanalysed FROM request_pref WHERE account = ?1")?
                .query_row([account], |r| r.get::<_, Option<i64>>(0))
                .optional()?
                .flatten()
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0))
        })
    }

    /// The accounts with "Discreet requests" on (jean_heibig, 21-Dec-2026).
    pub fn discreet_accounts(&self) -> Result<HashSet<String>> {
        self.with(|c| c.prepare_cached("SELECT account FROM discreet_account")?.query_map([], |r| r.get::<_, String>(0))?.collect())
    }

    /// Has `account` turned "Discreet requests" on?
    pub fn discreet(&self, account: &str) -> Result<bool> {
        self.with(|c| {
            Ok(c.prepare_cached("SELECT 1 FROM discreet_account WHERE account = ?1")?
                .query_row([account], |_| Ok(()))
                .optional()?
                .is_some())
        })
    }

    /// The account names a share field may complete to (seaside_cliff,
    /// 9-Dec-2026): everyone who has requested an analysis or run a worker,
    /// sorted without case.  Distinct requesters are walked on the
    /// `task_requester` index one name at a time (about 70 lookups today).
    pub fn account_names(&self) -> Result<Vec<String>> {
        self.with(|c| {
            let mut names: Vec<String> = Vec::new();
            let mut next = c.prepare_cached("SELECT MIN(requested_by) FROM task WHERE requested_by > ?1")?;
            let mut last = String::new();
            while let Some(name) = next.query_row([&last], |r| r.get::<_, Option<String>>(0))? {
                if names.len() >= 5000 {
                    break;
                }
                names.push(name.clone());
                last = name;
            }
            let mut users = c.prepare_cached("SELECT DISTINCT user FROM worker_ping")?;
            for user in users.query_map([], |r| r.get::<_, String>(0))? {
                names.push(user?);
            }
            names.retain(|n| !n.trim().is_empty());
            names.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then(a.cmp(b)));
            names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
            Ok(names)
        })
    }

    // -------------------------------------------------------- campaigns

    /// Campaigns in `state`, most voted first, then oldest first.
    pub fn campaigns(&self, state: &str) -> Result<Vec<Campaign>> {
        self.with(|c| {
            c.prepare_cached(&format!("SELECT {CAMPAIGN_COLS} FROM campaign WHERE state = ?1 ORDER BY votes DESC, created, id"))?
                .query_map([state], campaign_row)?
                .collect()
        })
    }

    pub fn campaign(&self, id: u64) -> Result<Option<Campaign>> {
        self.with(|c| {
            c.prepare_cached(&format!("SELECT {CAMPAIGN_COLS} FROM campaign WHERE id = ?1"))?
                .query_row([id as i64], campaign_row)
                .optional()
        })
    }

    /// The open campaign (`PROPOSED`, `ACTIVE`, `PAUSED`) rooted at `key`:
    /// proposing it again returns this one (`Campaign.OPEN_STATES`).
    pub fn open_campaign_at(&self, key: &str) -> Result<Option<Campaign>> {
        self.with(|c| {
            c.prepare_cached(&format!(
                "SELECT {CAMPAIGN_COLS} FROM campaign WHERE root_key = ?1 AND state IN ('PROPOSED', 'ACTIVE', 'PAUSED') ORDER BY id LIMIT 1"
            ))?
            .query_row([key], campaign_row)
            .optional()
        })
    }

    /// Every `(campaign, voter token)` pair (the writer's campaign state at
    /// startup, `av2_server::people::PeopleState::load`).
    pub fn campaign_tokens(&self) -> Result<Vec<(u64, String)>> {
        self.with(|c| {
            c.prepare_cached("SELECT campaign_id, token FROM campaign_vote ORDER BY campaign_id, id")?
                .query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?)))?
                .collect()
        })
    }

    /// `(id, proposed_token, proposed_ip, created)` of every campaign (the
    /// writer's proposal caps at startup).
    pub fn campaign_proposals(&self) -> Result<Vec<(u64, String, String, i64)>> {
        self.with(|c| {
            c.prepare_cached("SELECT id, proposed_token, proposed_ip, created FROM campaign ORDER BY id")?
                .query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect()
        })
    }

    /// Every `OpeningNameSuggestion` row with its address (the writer's
    /// moderation state at startup), in id order.
    pub fn all_suggestions(&self) -> Result<Vec<(SuggestionRow, String)>> {
        self.with(|c| {
            c.prepare_cached(&format!("SELECT {SUGGESTION_COLS}, ip FROM name_suggestion ORDER BY id"))?
                .query_map([], |r| Ok((suggestion_row(r)?, r.get(12)?)))?
                .collect()
        })
    }

    /// Every description with its address, in id order (the writer's state
    /// at startup, and the approvers' page).
    pub fn all_descriptions(&self) -> Result<Vec<(DescriptionRow, String)>> {
        self.with(|c| {
            c.prepare_cached(&format!("SELECT {DESCRIPTION_COLS} FROM opening_description ORDER BY id"))?
                .query_map([], description_row)?
                .collect()
        })
    }

    /// The description a position shows.
    pub fn description(&self, key: &str) -> Result<Option<DescriptionRow>> {
        self.with(|c| {
            c.prepare_cached(&format!("SELECT {DESCRIPTION_COLS} FROM opening_description WHERE key = ?1 AND status = 'APPROVED'"))?
                .query_row([key], |r| Ok(description_row(r)?.0))
                .optional()
        })
    }

    /// The account's own description waiting for review on a position.
    pub fn waiting_description(&self, key: &str, account: &str) -> Result<Option<DescriptionRow>> {
        self.with(|c| {
            c.prepare_cached(&format!(
                "SELECT {DESCRIPTION_COLS} FROM opening_description
                 WHERE key = ?1 AND status = 'PENDING' AND suggested_by = ?2 ORDER BY id DESC LIMIT 1"
            ))?
            .query_row([key, account], |r| Ok(description_row(r)?.0))
            .optional()
        })
    }

    /// Every `OpeningNameFlag` row: `(id, key, name, catalogue_name,
    /// named_by, community, up, down, flagged_at, resolution, resolved_by,
    /// resolved_at)`.
    #[allow(clippy::type_complexity)]
    pub fn all_flags(&self) -> Result<Vec<(u64, String, String, String, String, bool, i64, i64, i64, String, String, Option<i64>)>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT id, key, name, catalogue_name, named_by, community, up, down, flagged_at, resolution, resolved_by, resolved_at
                 FROM name_flag ORDER BY id",
            )?
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)? as u64,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get::<_, i64>(5)? != 0,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                ))
            })?
            .collect()
        })
    }

    /// Every `OpeningNameVote` row: `(key, voter, name, value, ip, minted,
    /// created, updated)`.
    #[allow(clippy::type_complexity)]
    pub fn all_name_votes(&self) -> Result<Vec<(String, String, String, i64, Option<String>, bool, i64, i64)>> {
        self.with(|c| {
            c.prepare_cached("SELECT key, voter, name, value, ip, minted, created, updated FROM name_vote ORDER BY key, voter")?
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get::<_, i64>(5)? != 0, r.get(6)?, r.get(7)?))
                })?
                .collect()
        })
    }

    /// How many votes every campaign got since `since` (ms).
    pub fn campaign_votes_since(&self, since: i64) -> Result<HashMap<u64, u64>> {
        self.with(|c| {
            c.prepare_cached("SELECT campaign_id, COUNT(*) FROM campaign_vote WHERE created >= ?1 GROUP BY campaign_id")?
                .query_map([since], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)))?
                .collect()
        })
    }

    /// The campaigns this voter token voted for.
    pub fn votes_of(&self, token: &str) -> Result<HashSet<u64>> {
        self.with(|c| {
            c.prepare_cached("SELECT campaign_id FROM campaign_vote WHERE token = ?1")?
                .query_map([token], |r| Ok(r.get::<_, i64>(0)? as u64))?
                .collect()
        })
    }

    /// Proposals made with this voter token, or (`by_ip`) from this address
    /// without a token: the per-visitor proposal cap counts these.
    pub fn proposals_by(&self, token: &str, ip: &str) -> Result<(u64, u64)> {
        self.with(|c| {
            let t: i64 = if token.is_empty() {
                0
            } else {
                c.prepare_cached("SELECT COUNT(*) FROM campaign WHERE proposed_token = ?1")?.query_row([token], |r| r.get(0))?
            };
            let i: i64 = if ip.is_empty() {
                0
            } else {
                c.prepare_cached("SELECT COUNT(*) FROM campaign WHERE proposed_ip = ?1")?.query_row([ip], |r| r.get(0))?
            };
            Ok((t as u64, i as u64))
        })
    }

    // ------------------------------------------------------------ names

    /// `community_names._load`: the approved names in force and the hidden
    /// positions (latest approval wins, ordered by `resolved_at`, then id).
    pub fn community_names(&self) -> Result<CommunityNames> {
        self.with(|c| {
            let mut out = CommunityNames::default();
            let mut st = c.prepare_cached(
                "SELECT key, proposed_name, resolved_by, resolved_at, kind, previous_name, suggested_by FROM name_suggestion
                 WHERE status = 'APPROVED' ORDER BY resolved_at IS NULL, resolved_at, id",
            )?;
            let rows = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                ))
            })?;
            for row in rows {
                let (key, name, by, at, kind, previous, suggested_by) = row?;
                if kind == "HIDE" {
                    out.names.remove(&key);
                    out.hidden.insert(key, HiddenEntry { previous, approved_by: by, approved_at: at });
                    continue;
                }
                out.hidden.remove(&key);
                if kind == "DEL" {
                    out.names.remove(&key);
                    continue;
                }
                out.names.insert(key, NameEntry { name, kind, corrects: previous, approved_by: by, approved_at: at, suggested_by });
            }
            Ok(out)
        })
    }

    /// `(up, down)` votes on the name a position shows now (`name_votes`:
    /// only rows about that very name count).
    pub fn name_tally(&self, key: &str, name: &str) -> Result<(u64, u64)> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT COALESCE(SUM(CASE WHEN value > 0 THEN 1 ELSE 0 END), 0), COALESCE(SUM(CASE WHEN value < 0 THEN 1 ELSE 0 END), 0)
                 FROM name_vote WHERE key = ?1 AND name = ?2",
            )?
            .query_row(params![key, name], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)))
        })
    }

    /// Every tally at once: `{(key, name): (up, down)}` (the roots page).
    pub fn name_tallies(&self) -> Result<HashMap<(String, String), (u64, u64)>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT key, name, SUM(CASE WHEN value > 0 THEN 1 ELSE 0 END), SUM(CASE WHEN value < 0 THEN 1 ELSE 0 END)
                 FROM name_vote GROUP BY key, name",
            )?
            .query_map([], |r| Ok(((r.get(0)?, r.get(1)?), (r.get::<_, i64>(2)? as u64, r.get::<_, i64>(3)? as u64))))?
            .collect()
        })
    }

    /// A voter's vote on a position: `(name, value)`.
    pub fn name_vote_of(&self, key: &str, voter: &str) -> Result<Option<(String, i64)>> {
        self.with(|c| {
            c.prepare_cached("SELECT name, value FROM name_vote WHERE key = ?1 AND voter = ?2")?
                .query_row(params![key, voter], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()
        })
    }

    /// Open flags (under review), oldest first.
    pub fn open_flags(&self) -> Result<Vec<Flag>> {
        self.with(|c| {
            c.prepare_cached("SELECT id, key, name, up, down FROM name_flag WHERE resolution = '' ORDER BY flagged_at, id")?
                .query_map([], |r| {
                    Ok(Flag { id: r.get::<_, i64>(0)? as u64, key: r.get(1)?, name: r.get(2)?, up: r.get(3)?, down: r.get(4)? })
                })?
                .collect()
        })
    }

    /// Suggestions in `status`, newest first (the moderation page lists
    /// `PENDING` oldest first: pass `oldest_first`).
    pub fn suggestions(&self, status: &str, limit: usize, oldest_first: bool) -> Result<Vec<SuggestionRow>> {
        let order = if oldest_first { "created, id" } else { "COALESCE(resolved_at, created) DESC, id DESC" };
        self.with(|c| {
            c.prepare(&format!("SELECT {SUGGESTION_COLS} FROM name_suggestion WHERE status = ?1 ORDER BY {order} LIMIT ?2"))?
                .query_map(params![status, limit as i64], suggestion_row)?
                .collect()
        })
    }

    pub fn pending_suggestions_count(&self) -> Result<u64> {
        self.with(|c| Ok(c.query_row("SELECT COUNT(*) FROM name_suggestion WHERE status = 'PENDING'", [], |r| r.get::<_, i64>(0))? as u64))
    }

    pub fn pending_descriptions_count(&self) -> Result<u64> {
        self.with(|c| {
            Ok(c.query_row("SELECT COUNT(*) FROM opening_description WHERE status = 'PENDING'", [], |r| r.get::<_, i64>(0))? as u64)
        })
    }

    /// The moderation page's suggestions (v1 `views.suggestions`): the
    /// PENDING rows oldest first (at most `pending`), and the resolved ones
    /// most recently resolved first (at most `history`), each with its
    /// address.
    #[allow(clippy::type_complexity)]
    pub fn moderation_suggestions(
        &self,
        pending: usize,
        history: usize,
    ) -> Result<(Vec<(SuggestionRow, String)>, Vec<(SuggestionRow, String)>)> {
        self.with(|c| {
            let rows = |sql: &str, limit: usize| -> Result<Vec<(SuggestionRow, String)>> {
                c.prepare_cached(&format!("SELECT {SUGGESTION_COLS}, ip FROM name_suggestion WHERE {sql} LIMIT ?1"))?
                    .query_map(params![limit as i64], |r| Ok((suggestion_row(r)?, r.get(12)?)))?
                    .collect()
            };
            // Postgres sorts NULLs first in a descending order (v1 `-resolved_at`).
            Ok((
                rows("status = 'PENDING' ORDER BY created, id", pending)?,
                rows("status <> 'PENDING' ORDER BY resolved_at IS NOT NULL, resolved_at DESC, id DESC", history)?,
            ))
        })
    }

    /// A number that changes whenever the names in force or the declared
    /// lines change: the approved suggestions (an approval is how a name,
    /// a hide or a removal lands), the descriptions decided and the routes,
    /// counted and dated.  The
    /// pages that show names fold it into their version (v1
    /// `name_votes.invalidate_names`).
    pub fn names_epoch(&self) -> Result<u64> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT (SELECT COUNT(*) FROM name_suggestion WHERE status = 'APPROVED'),
                        (SELECT COALESCE(MAX(resolved_at), 0) FROM name_suggestion WHERE status = 'APPROVED'),
                        (SELECT COUNT(*) FROM opening_route),
                        (SELECT COALESCE(MAX(set_at), 0) FROM opening_route),
                        (SELECT COUNT(*) FROM opening_description WHERE status <> 'PENDING'),
                        (SELECT COALESCE(MAX(resolved_at), 0) FROM opening_description)",
            )?
            .query_row([], |r| {
                let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                for i in 0..6 {
                    h = (h ^ r.get::<_, i64>(i)? as u64).wrapping_mul(0x0100_0000_01b3);
                }
                Ok(h)
            })
        })
    }

    /// One voter's votes: `(key, name, value)` (v1 `name_votes.votes_of`).
    pub fn name_votes_of(&self, voter: &str) -> Result<Vec<(String, String, i64)>> {
        self.with(|c| {
            c.prepare_cached("SELECT key, name, value FROM name_vote WHERE voter = ?1 ORDER BY key")?
                .query_map(params![voter], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect()
        })
    }

    /// The open flags with what the moderation page shows of them, oldest
    /// first (v1 `name_votes.open_flags`).
    pub fn open_flag_rows(&self) -> Result<Vec<FlagRow>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT id, key, name, catalogue_name, named_by, community, up, down, flagged_at, discord_message_id, post_attempts, post_error
                 FROM name_flag WHERE resolved_at IS NULL ORDER BY flagged_at, id",
            )?
            .query_map([], |r| {
                Ok(FlagRow {
                    id: r.get::<_, i64>(0)? as u64,
                    key: r.get(1)?,
                    name: r.get(2)?,
                    catalogue_name: r.get(3)?,
                    named_by: r.get(4)?,
                    community: r.get::<_, i64>(5)? != 0,
                    up: r.get(6)?,
                    down: r.get(7)?,
                    flagged_at: r.get(8)?,
                    discord_message_id: r.get(9)?,
                    post_attempts: r.get(10)?,
                    post_error: r.get(11)?,
                })
            })?
            .collect()
        })
    }

    pub fn routes(&self) -> Result<Vec<Route>> {
        self.with(|c| {
            c.prepare_cached("SELECT key, line, line_san, set_by, set_at FROM opening_route ORDER BY key")?
                .query_map([], |r| {
                    Ok(Route { key: r.get(0)?, line: r.get(1)?, line_san: r.get(2)?, set_by: r.get(3)?, set_at: r.get(4)? })
                })?
                .collect()
        })
    }

    // ---------------------------------------------------------- backlog

    pub fn backlogs(&self) -> Result<Vec<BacklogCounts>> {
        self.with(|c| {
            let mut out: BTreeMap<String, BacklogCounts> = BTreeMap::new();
            let mut st = c.prepare_cached("SELECT backlog, state, COUNT(*) FROM backlog_item GROUP BY backlog, state")?;
            for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? as u64)))? {
                let (bl, state, n) = row?;
                let e = out.entry(bl.clone()).or_insert_with(|| BacklogCounts { backlog: bl, ..Default::default() });
                match state.as_str() {
                    "open" => e.open += n,
                    "held" => e.held += n,
                    "adopted" => e.adopted += n,
                    "dropped" => e.dropped += n,
                    _ => {}
                }
            }
            let mut st = c.prepare_cached(
                "SELECT backlog, COUNT(DISTINCT adopted_by) FROM backlog_item WHERE state = 'adopted' AND adopted_by != '' GROUP BY backlog",
            )?;
            for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)))? {
                let (bl, n) = row?;
                if let Some(e) = out.get_mut(&bl) {
                    e.adopters = n;
                }
            }
            Ok(out.into_values().collect())
        })
    }

    /// The next `n` open items of a backlog, in id order.
    pub fn backlog_open(&self, backlog: &str, n: usize) -> Result<Vec<String>> {
        self.with(|c| {
            c.prepare_cached("SELECT key FROM backlog_item WHERE backlog = ?1 AND state = 'open' ORDER BY id LIMIT ?2")?
                .query_map(params![backlog, n as i64], |r| r.get(0))?
                .collect()
        })
    }

    pub fn subscriptions(&self, username: &str) -> Result<Vec<Subscription>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT username, backlog, batch_size, active, created, checked_at, last_status, adopted_total
                 FROM backlog_subscription WHERE username = ?1 ORDER BY backlog",
            )?
            .query_map([username], |r| {
                Ok(Subscription {
                    username: r.get(0)?,
                    backlog: r.get(1)?,
                    batch_size: r.get::<_, i64>(2)?.max(0) as u32,
                    active: r.get::<_, i64>(3)? != 0,
                    created: r.get(4)?,
                    checked_at: r.get(5)?,
                    last_status: r.get(6)?,
                    adopted_total: r.get::<_, i64>(7)?.max(0) as u64,
                })
            })?
            .collect()
        })
    }

    // -------------------------------------------------------- snapshots

    /// The newest `ProgressSnapshot` row (every v1 column, as JSON).
    pub fn progress_latest(&self) -> Result<Option<serde_json::Value>> {
        self.with(|c| {
            Ok(c.query_row("SELECT row FROM progress_snapshot ORDER BY bucket_start DESC LIMIT 1", [], |r| r.get::<_, String>(0))
                .optional()?
                .and_then(|s| serde_json::from_str(&s).ok()))
        })
    }

    /// `ProgressSnapshot` rows since `ms`, oldest first.
    pub fn progress_since(&self, ms: i64) -> Result<Vec<serde_json::Value>> {
        self.with(|c| {
            let rows: Vec<String> = c
                .prepare_cached("SELECT row FROM progress_snapshot WHERE bucket_start >= ?1 ORDER BY bucket_start")?
                .query_map([ms], |r| r.get(0))?
                .collect::<Result<_>>()?;
            Ok(rows.iter().filter_map(|s| serde_json::from_str(s).ok()).collect())
        })
    }

    /// Is there a `ProgressSnapshot` for `bucket` (the hourly capture's
    /// "an hour already captured is not rewritten")?
    pub fn progress_at(&self, bucket: i64) -> Result<bool> {
        self.with(|c| c.prepare_cached("SELECT 1 FROM progress_snapshot WHERE bucket_start = ?1")?.exists([bucket]))
    }

    /// `capture_atomicdb_progress.needs_full_breakdown`'s question: did a
    /// capture strictly between `after` and `before` measure the breakdown
    /// (`positions_expanded` not NULL)?
    pub fn progress_breakdown_between(&self, after: i64, before: i64) -> Result<bool> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT 1 FROM progress_snapshot WHERE bucket_start > ?1 AND bucket_start < ?2
                     AND json_extract(row, '$.positions_expanded') IS NOT NULL",
            )?
            .exists([after, before])
        })
    }

    /// Is there a `MainLineSnapshot` for `bucket`?
    pub fn main_line_at(&self, bucket: i64) -> Result<bool> {
        self.with(|c| c.prepare_cached("SELECT 1 FROM main_line_snapshot WHERE bucket_start = ?1")?.exists([bucket]))
    }

    /// The `AnalysisTask` aggregate of the hourly capture
    /// (`capture_atomicdb_progress._other_values`), over the whole history up
    /// to the searches that completed before `to`: every row is read.
    pub fn task_totals(&self, to: i64) -> Result<TaskTotals> {
        self.with(|c| {
            c.query_row(
                "SELECT COALESCE(SUM(CASE WHEN state = 'COMPLETED' AND COALESCE(completed, 0) < ?1 THEN nodes_searched END), 0),
                        COALESCE(SUM(CASE WHEN state = 'COMPLETED' AND COALESCE(completed, 0) < ?1 THEN elapsed_seconds END), 0.0),
                        COUNT(CASE WHEN state = 'COMPLETED' AND COALESCE(completed, 0) < ?1 THEN 1 END),
                        COUNT(CASE WHEN state = 'PENDING' THEN 1 END),
                        COUNT(CASE WHEN state = 'LEASED' THEN 1 END),
                        COUNT(CASE WHEN attempts > 1 THEN 1 END),
                        COALESCE(SUM(CASE WHEN attempts > 1 THEN attempts - 1 ELSE 0 END), 0)
                 FROM task",
                [to],
                |r| {
                    Ok(TaskTotals {
                        engine_nodes_total: r.get(0)?,
                        engine_seconds_total: r.get(1)?,
                        analyses_completed: r.get(2)?,
                        tasks_pending: r.get(3)?,
                        tasks_leased: r.get(4)?,
                        tasks_retried: r.get(5)?,
                        lease_retries_total: r.get(6)?,
                    })
                },
            )
        })
    }

    /// The searches that completed in `from..to`, and the queue as it is now:
    /// what [`MetaReader::task_totals`] needs every row for (the retries) is
    /// zero here.
    pub fn task_totals_between(&self, from: i64, to: i64) -> Result<TaskTotals> {
        self.with(|c| {
            let (nodes, seconds, done) = c
                .prepare_cached(
                    "SELECT COALESCE(SUM(nodes_searched), 0), COALESCE(SUM(elapsed_seconds), 0.0), COUNT(*)
                     FROM task WHERE state = 'COMPLETED' AND completed >= ?1 AND completed < ?2",
                )?
                .query_row([from, to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            let mut in_state = c.prepare_cached("SELECT COUNT(*) FROM task WHERE state = ?1")?;
            let mut count = |s: &str| in_state.query_row([s], |r| r.get::<_, i64>(0));
            Ok(TaskTotals {
                engine_nodes_total: nodes,
                engine_seconds_total: seconds,
                analyses_completed: done,
                tasks_pending: count("PENDING")?,
                tasks_leased: count("LEASED")?,
                ..TaskTotals::default()
            })
        })
    }

    /// `DBEvent.objects.filter(kind=kind).count()`.
    pub fn event_count(&self, kind: &str) -> Result<u64> {
        self.with(|c| {
            let n: i64 = c.prepare_cached("SELECT COUNT(*) FROM db_event WHERE kind = ?1")?.query_row([kind], |r| r.get(0))?;
            let packed: i64 = match kind {
                NODE_CLOSED => c.query_row("SELECT COUNT(*) FROM closing", [], |r| r.get(0))?,
                _ => 0,
            };
            Ok((n + packed) as u64)
        })
    }

    /// `metrics._source_groups(None)[0]`: the `NODE_CLOSED` of `from..to` by
    /// their `payload.source` (`None`: no source).
    pub fn closures_by_source(&self, from: i64, to: i64) -> Result<HashMap<Option<String>, u64>> {
        self.with(|c| {
            let (mut all, later) = closed_by_source(c, from, to)?;
            for (source, n) in later {
                *all.entry(source).or_default() -= n;
            }
            Ok(all)
        })
    }

    /// `metrics.human_close_latency(now)`: the median of the seconds from the
    /// first request of a position to its closure, over the closures of the
    /// last [`HUMAN_CLOSE_WINDOW_DAYS`] (the newest
    /// [`HUMAN_CLOSE_MAX_EVENTS`], each position at its oldest closure among
    /// them); a position first requested after it closed does not count.
    /// `(median_seconds, samples)`, `(0, 0)` without a sample.
    pub fn human_close_latency(&self, now_ms: i64) -> Result<(i64, u64)> {
        self.with(|c| {
            let mut closed: HashMap<String, i64> = HashMap::new();
            {
                let mut st = c.prepare_cached(
                    "SELECT * FROM (SELECT key, ts, id FROM db_event WHERE kind = 'NODE_CLOSED' AND ts >= ?1 ORDER BY ts DESC, id DESC LIMIT ?2)
                     UNION ALL
                     SELECT * FROM (SELECT lower(hex(key)), ts, id FROM closing WHERE ts >= ?1 ORDER BY ts DESC, id DESC LIMIT ?2)
                     ORDER BY ts DESC, id DESC LIMIT ?2",
                )?;
                let rows = st.query_map(params![now_ms - HUMAN_CLOSE_WINDOW_DAYS * DAY_MS, HUMAN_CLOSE_MAX_EVENTS], |r| {
                    Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?))
                })?;
                for row in rows {
                    let (key, ts) = row?;
                    // Newest first: the last one seen is the oldest closure.
                    if let Some(k) = key.filter(|k| !k.is_empty()) {
                        closed.insert(k, ts);
                    }
                }
            }
            let mut deltas: Vec<i64> = Vec::new();
            let mut st = c.prepare_cached("SELECT first FROM request_first WHERE key = ?1")?;
            for (key, ts) in &closed {
                if let Some(first) = st.query_row([key], |r| r.get::<_, i64>(0)).optional()?
                    && *ts >= first
                {
                    // `int(timedelta.total_seconds())`: truncated.
                    deltas.push((ts - first) / 1000);
                }
            }
            if deltas.is_empty() {
                return Ok((0, 0));
            }
            deltas.sort_unstable();
            let m = deltas.len() / 2;
            let median = if deltas.len() % 2 == 1 { deltas[m] } else { (deltas[m - 1] + deltas[m]).div_euclid(2) };
            Ok((median, deltas.len() as u64))
        })
    }

    pub fn main_line_latest(&self) -> Result<Option<MainLineRow>> {
        self.with(|c| {
            c.query_row(&format!("SELECT {MAIN_LINE_COLS} FROM main_line_snapshot ORDER BY bucket_start DESC LIMIT 1"), [], main_line_row)
                .optional()
        })
    }

    /// `(ms, value)` of the saved main lines from `since_ms` on that end in a
    /// position still open, oldest first.
    pub fn main_line_values_since(&self, since_ms: i64) -> Result<Vec<(i64, i64)>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT bucket_start, value FROM main_line_snapshot
                 WHERE bucket_start >= ?1 AND status = 'UNKNOWN' AND value IS NOT NULL ORDER BY bucket_start",
            )?
            .query_map([since_ms], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
        })
    }

    /// The last snapshot of each UTC day, newest day first, `days` days.
    pub fn main_line_by_day(&self, days: usize) -> Result<Vec<MainLineRow>> {
        self.with(|c| {
            c.prepare_cached(&format!(
                "SELECT {MAIN_LINE_COLS} FROM main_line_snapshot WHERE bucket_start IN (
                     SELECT MAX(bucket_start) FROM main_line_snapshot GROUP BY bucket_start / 86400000)
                 ORDER BY bucket_start DESC LIMIT ?1"
            ))?
            .query_map([days as i64], main_line_row)?
            .collect()
        })
    }

    pub fn root_extremes(&self) -> Result<HashMap<String, Extreme>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT e.key, best_value, best_status, best_at, worst_value, worst_status, worst_at, last_value, last_status, changed_at,
                     changes, since, short_mate, COALESCE(short_at, 0), long_mate, COALESCE(long_at, 0), last_mate
                 FROM root_extreme e LEFT JOIN root_mate m ON m.key = e.key",
            )?
            .query_map([], |r| {
                Ok(Extreme {
                    key: r.get(0)?,
                    best_value: r.get(1)?,
                    best_status: r.get(2)?,
                    best_at: r.get(3)?,
                    worst_value: r.get(4)?,
                    worst_status: r.get(5)?,
                    worst_at: r.get(6)?,
                    last_value: r.get(7)?,
                    last_status: r.get(8)?,
                    changed_at: r.get(9)?,
                    changes: r.get(10)?,
                    since: r.get(11)?,
                    short_mate: r.get(12)?,
                    short_at: r.get(13)?,
                    long_mate: r.get(14)?,
                    long_at: r.get(15)?,
                    last_mate: r.get(16)?,
                })
            })?
            .map(|e| e.map(|e| (e.key.clone(), e)))
            .collect()
        })
    }

    /// The days each watched position's value changed, from `since` (days
    /// since 1970) on and the last one before it, oldest first: `(day,
    /// value, status)`.
    #[allow(clippy::type_complexity)]
    pub fn root_days(&self, since: i64) -> Result<HashMap<String, Vec<(i64, i64, String)>>> {
        self.with(|c| {
            let mut st = c.prepare_cached(
                "SELECT key, day, value, status FROM root_day d
                 WHERE day >= COALESCE((SELECT MAX(day) FROM root_day WHERE key = d.key AND day <= ?1), ?1) ORDER BY key, day",
            )?;
            let mut out: HashMap<String, Vec<(i64, i64, String)>> = HashMap::new();
            for r in st.query_map([since], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))? {
                let (key, day) = r?;
                out.entry(key).or_default().push(day);
            }
            Ok(out)
        })
    }

    /// `RootRecord` rows of a key, oldest first: `(at, value, status)`.
    pub fn root_records(&self, key: &str) -> Result<Vec<(i64, i64, String)>> {
        self.with(|c| {
            c.prepare_cached("SELECT at, value, status FROM root_record WHERE key = ?1 ORDER BY at, id")?
                .query_map([key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect()
        })
    }

    pub fn watched_keys(&self) -> Result<Vec<(String, String, i64)>> {
        self.with(|c| {
            c.prepare_cached("SELECT key, source, added FROM watched_key ORDER BY added, key")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect()
        })
    }

    /// Every `AliceGame` row (the Alice Atomic games, Fun side quests), as the
    /// `alice_game` meta op carries it (v1 column names, booleans as
    /// booleans): the writer reloads its games from these at startup.
    pub fn alice_games(&self) -> Result<Vec<serde_json::Map<String, serde_json::Value>>> {
        use serde_json::Value;
        self.with(|c| {
            c.prepare_cached(
                "SELECT id, white_token, black_token, white_name, black_name, white_joined, black_joined, state, afen, moves,
                        ply, seen, result, reason, draw_offer, version, creator_ip, created, updated
                 FROM alice_game ORDER BY id",
            )?
            .query_map([], |r| {
                let mut m = serde_json::Map::new();
                m.insert("id".into(), Value::from(r.get::<_, i64>(0)?));
                for (i, name) in [(1, "white_token"), (2, "black_token"), (3, "white_name"), (4, "black_name")] {
                    m.insert(name.into(), Value::from(r.get::<_, String>(i)?));
                }
                m.insert("white_joined".into(), Value::from(r.get::<_, i64>(5)? != 0));
                m.insert("black_joined".into(), Value::from(r.get::<_, i64>(6)? != 0));
                for (i, name) in [(7, "state"), (8, "afen"), (9, "moves")] {
                    m.insert(name.into(), Value::from(r.get::<_, String>(i)?));
                }
                m.insert("ply".into(), Value::from(r.get::<_, i64>(10)?));
                for (i, name) in [(11, "seen"), (12, "result"), (13, "reason"), (14, "draw_offer")] {
                    m.insert(name.into(), Value::from(r.get::<_, String>(i)?));
                }
                m.insert("version".into(), Value::from(r.get::<_, i64>(15)?));
                m.insert("creator_ip".into(), r.get::<_, Option<String>>(16)?.map(Value::from).unwrap_or(Value::Null));
                m.insert("created".into(), Value::from(r.get::<_, i64>(17)?));
                m.insert("updated".into(), Value::from(r.get::<_, i64>(18)?));
                Ok(m)
            })?
            .collect()
        })
    }
    /// What the projector skipped: `(name, count, last seq)`.
    pub fn skipped(&self) -> Result<Vec<(String, u64, u64)>> {
        self.with(|c| {
            c.prepare_cached("SELECT name, count, last_seq FROM skipped ORDER BY name")?
                .query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64)))?
                .collect()
        })
    }
}

// ---------------------------------------------------------- functions

/// Python's `round(x)`: Rust's fixed-precision formatting rounds the exact
/// binary value, ties to even, exactly as CPython's `round` does.
fn py_round(x: f64) -> f64 {
    format!("{x:.0}").parse().unwrap_or(x)
}

/// Python's `round(x, 1)` (`12.35` -> `12.3`: the double is below the tie).
fn round1(x: f64) -> f64 {
    format!("{x:.1}").parse().unwrap_or(x)
}

/// `contributors._owner_of_machine`: machine -> account where exactly one
/// account announces that machine.
fn owner_of_machine(c: &Connection) -> Result<HashMap<String, String>> {
    let mut claims: HashMap<String, HashSet<String>> = HashMap::new();
    let mut st = c.prepare_cached("SELECT machine, user FROM worker_ping")?;
    for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (m, u) = row?;
        claims.entry(m).or_default().insert(u);
    }
    Ok(claims.into_iter().filter(|(_, u)| u.len() == 1).map(|(m, u)| (m, u.into_iter().next().unwrap())).collect())
}

fn fold(users: &mut HashMap<String, Totals>, account: &str, nodes: u64, tasks: u64) {
    let e = users.entry(account.to_string()).or_default();
    e.nodes += nodes;
    e.tasks += tasks;
}

fn fleet(c: &Connection, now_ms: i64) -> Result<Fleet> {
    let owner = owner_of_machine(c)?;
    let mut f = Fleet { measured_at: now_ms, ..Default::default() };
    // All time: the maintained totals (= the GROUP BY of the completed rows).
    let mut st =
        c.prepare_cached("SELECT machine, delivered_by, nodes, tasks, seconds FROM contrib_total WHERE tasks != 0 OR nodes != 0")?;
    for row in st.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, f64>(4)?))
    })? {
        let (machine, delivered, nodes, tasks, secs) = row?;
        let (nodes, tasks) = (nodes.max(0) as u64, tasks.max(0) as u64);
        let m = f.machines_all.entry(machine.clone()).or_default();
        m.nodes += nodes;
        m.tasks += tasks;
        m.seconds += secs;
        let user = if delivered.is_empty() { owner.get(&machine).cloned() } else { Some(delivered) };
        if let Some(u) = user {
            fold(&mut f.users_all, &u, nodes, tasks);
        }
    }
    // The last 24 hours, with today (UTC) as a tail of the same pass.
    let midnight = utc_midnight(now_ms);
    let mut st = c.prepare_cached(
        "SELECT machine, delivered_by, SUM(nodes_searched), COUNT(*), SUM(elapsed_seconds),
             SUM(CASE WHEN completed >= ?3 THEN nodes_searched ELSE 0 END), SUM(CASE WHEN completed >= ?3 THEN 1 ELSE 0 END)
         FROM task WHERE state = 'COMPLETED' AND completed >= ?1 AND completed <= ?2 GROUP BY machine, delivered_by",
    )?;
    let rows = st.query_map(params![now_ms - DAY_MS, now_ms, midnight], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<i64>>(2)?.unwrap_or(0),
            r.get::<_, i64>(3)?,
            r.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
            r.get::<_, Option<i64>>(5)?.unwrap_or(0),
            r.get::<_, Option<i64>>(6)?.unwrap_or(0),
        ))
    })?;
    for row in rows {
        let (machine, delivered, nodes, tasks, secs, tnodes, ttasks) = row?;
        let (nodes, tasks, tnodes, ttasks) = (nodes.max(0) as u64, tasks.max(0) as u64, tnodes.max(0) as u64, ttasks.max(0) as u64);
        let m = f.machines_24h.entry(machine.clone()).or_default();
        m.nodes += nodes;
        m.tasks += tasks;
        m.seconds += secs;
        let user = if delivered.is_empty() { owner.get(&machine).cloned() } else { Some(delivered) };
        if let Some(u) = &user {
            fold(&mut f.users_24h, u, nodes, tasks);
        }
        if ttasks > 0 {
            f.nodes_today += tnodes;
            if let Some(u) = &user {
                fold(&mut f.users_today, u, tnodes, ttasks);
            }
        }
    }
    // The week, from the totals kept per day.
    let mut st = c.prepare_cached(
        "SELECT machine, delivered_by, SUM(nodes), SUM(tasks) FROM contrib_day WHERE day >= ?1 GROUP BY machine, delivered_by",
    )?;
    let rows = st.query_map([midnight / DAY_MS - 6], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))
    })?;
    for row in rows {
        let (machine, delivered, nodes, tasks) = row?;
        let (nodes, tasks) = (nodes.max(0) as u64, tasks.max(0) as u64);
        f.nodes_week += nodes;
        let user = if delivered.is_empty() { owner.get(&machine).cloned() } else { Some(delivered) };
        if let Some(u) = &user {
            fold(&mut f.users_week, u, nodes, tasks);
        }
    }
    f.nodes_all = f.machines_all.values().map(|m| m.nodes).sum();
    f.nodes_24h = f.machines_24h.values().map(|m| m.nodes).sum();
    Ok(f)
}

/// `contributors._rank`: shared places on ties, `None` without nodes.
pub fn rank_of(totals: &HashMap<String, Totals>, username: &str) -> Option<Rank> {
    let mine = totals.get(username).map(|t| t.nodes).unwrap_or(0);
    if mine == 0 {
        return None;
    }
    let mut ladder: Vec<u64> = totals.values().map(|t| t.nodes).filter(|&n| n > 0).collect();
    ladder.sort_unstable_by(|a, b| b.cmp(a));
    Some(Rank { rank: ladder.iter().position(|&n| n == mine).unwrap() + 1, of: ladder.len() })
}

/// `contributors._standings`.
pub fn standings(totals: &HashMap<String, Totals>, fleet_nodes: u64, limit: usize) -> (Vec<Standing>, usize, usize, u64) {
    let mut ladder: Vec<u64> = totals.values().map(|t| t.nodes).filter(|&n| n > 0).collect();
    ladder.sort_unstable_by(|a, b| b.cmp(a));
    let mut ranked: Vec<(u64, &String)> = totals.iter().filter(|(_, t)| t.nodes > 0).map(|(n, t)| (t.nodes, n)).collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    let rows: Vec<Standing> = ranked
        .iter()
        .take(limit)
        .map(|&(nodes, name)| {
            let rank = ladder.iter().position(|&n| n == nodes).unwrap() + 1;
            let share = if fleet_nodes > 0 { round1(100.0 * nodes as f64 / fleet_nodes as f64) } else { 0.0 };
            Standing { rank, medal: medal(rank), name: name.clone(), nodes, tasks: totals[name].tasks, share }
        })
        .collect();
    let claimed: u64 = totals.values().map(|t| t.nodes).sum();
    let more = ladder.len() - rows.len();
    (rows, more, ladder.len(), fleet_nodes.saturating_sub(claimed))
}

/// `contributors.leaderboard` on a measured fleet.
pub fn leaderboard_of(f: &Fleet, now_ms: i64, limit: usize, all_time_limit: Option<usize>, with_today: bool) -> Vec<Board> {
    let board = |window, empty, totals: &HashMap<String, Totals>, fleet_nodes, limit| {
        let (rows, more, accounts, unclaimed) = standings(totals, fleet_nodes, limit);
        Board { window, empty, rows, more, accounts, fleet_nodes, unclaimed }
    };
    let mut out = Vec::new();
    if with_today {
        // A snapshot measured before midnight holds yesterday: the new day
        // starts empty until it is measured again.
        let empty = HashMap::new();
        let (users, nodes) = if f.measured_at < utc_midnight(now_ms) { (&empty, 0) } else { (&f.users_today, f.nodes_today) };
        out.push(board("Today (UTC)", "No worker has searched anything since 00:00 UTC.", users, nodes, limit));
    }
    out.push(board("Last 24 hours", "No worker has searched anything in the last 24 hours.", &f.users_24h, f.nodes_24h, limit));
    if with_today {
        out.push(board("Last 7 days", "No worker has searched anything this week.", &f.users_week, f.nodes_week, limit));
    }
    out.push(board("All time", "No worker has searched anything yet.", &f.users_all, f.nodes_all, all_time_limit.unwrap_or(limit)));
    out
}

/// `contributors._account_totals`: every account's all-time totals summed
/// over the machines it has a ping for (what a profile shows).
fn account_totals_by_pings(c: &Connection, f: &Fleet) -> Result<HashMap<String, Totals>> {
    let mut totals = HashMap::new();
    let mut st = c.prepare_cached("SELECT machine, user FROM worker_ping")?;
    for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (m, u) = row?;
        if let Some(life) = f.machines_all.get(&m)
            && life.nodes > 0
        {
            fold(&mut totals, &u, life.nodes, life.tasks);
        }
    }
    Ok(totals)
}

/// `contributors._measure_clubs`.
pub fn clubs_of(totals: &HashMap<String, Totals>) -> Vec<Club> {
    let mut out = Vec::new();
    let mut ceiling: Option<u64> = None;
    for (threshold, label) in CLUBS {
        let mut members: Vec<(u64, u64, String)> = totals
            .iter()
            .filter(|(_, t)| t.nodes >= threshold && ceiling.is_none_or(|c| t.nodes < c))
            .map(|(n, t)| (t.nodes, t.tasks, n.clone()))
            .collect();
        members.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.cmp(&b.2)));
        out.push(Club {
            slug: club_slug(label),
            label,
            threshold_label: label.split(' ').next().unwrap_or("").to_string(),
            threshold,
            members,
        });
        ceiling = Some(threshold);
    }
    out
}

/// `contributors._badges`: the highest club reached.
pub fn badges(nodes_total: u64) -> Vec<&'static str> {
    CLUBS.iter().find(|(t, _)| nodes_total >= *t).map(|(_, l)| vec![*l]).unwrap_or_default()
}

/// with_done: read the served list too (the anonymous queue reads its own,
/// bounded to a day: every AUTO row is anonymous as well).
fn queue_lists(c: &Connection, username: &str, with_done: bool) -> Result<QueueLists> {
    let mine = "requested_by = ?1 AND source = 'USER'";
    let pending: Vec<TaskRow> = c
        .prepare_cached(&format!(
            "SELECT {TASK_COLS} FROM task WHERE {mine} AND state = 'PENDING' ORDER BY background, queue_seq, id LIMIT ?2"
        ))?
        .query_map(params![username, (QUEUE_ROWS + 1) as i64], task_row)?
        .collect::<Result<_>>()?;
    let count = |state: &str| -> Result<u64> {
        Ok(c.prepare_cached(&format!("SELECT COUNT(*) FROM task WHERE {mine} AND state = ?2"))?
            .query_row(params![username, state], |r| r.get::<_, i64>(0))? as u64)
    };
    let (pending, pending_more) =
        if pending.len() > QUEUE_ROWS { (pending[..QUEUE_ROWS].to_vec(), count("PENDING")? - QUEUE_ROWS as u64) } else { (pending, 0) };
    let leased: Vec<TaskRow> = c
        .prepare_cached(&format!(
            "SELECT {TASK_COLS} FROM task WHERE {mine} AND state = 'LEASED' ORDER BY leased_at DESC, id DESC LIMIT ?2"
        ))?
        .query_map(params![username, QUEUE_ROWS as i64], task_row)?
        .collect::<Result<_>>()?;
    let running_total = if leased.len() < QUEUE_ROWS { leased.len() as u64 } else { count("LEASED")? };
    if !with_done {
        return Ok(QueueLists { pending, pending_more, leased, running_total, done: Vec::new(), done_more: 0 });
    }
    let done: Vec<TaskRow> = c
        .prepare_cached(&format!(
            "SELECT {TASK_COLS} FROM task WHERE {mine} AND state = 'COMPLETED' ORDER BY completed DESC, id DESC LIMIT ?2"
        ))?
        .query_map(params![username, (QUEUE_ROWS + 1) as i64], task_row)?
        .collect::<Result<_>>()?;
    let (done, done_more) = if done.len() > QUEUE_ROWS {
        (done[..QUEUE_ROWS].to_vec(), request_totals(c, username)?.done.saturating_sub(QUEUE_ROWS as u64))
    } else {
        (done, 0)
    };
    Ok(QueueLists { pending, pending_more, leased, running_total, done, done_more })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct RequestTotals {
    asked: u64,
    done: u64,
    first: Option<i64>,
}

/// An account's requests: the row the triggers of `task` keep, or a count
/// when it has none.
fn request_totals(c: &Connection, username: &str) -> Result<RequestTotals> {
    let row = |r: &rusqlite::Row| {
        Ok(RequestTotals { asked: r.get::<_, i64>(0)?.max(0) as u64, done: r.get::<_, i64>(1)?.max(0) as u64, first: r.get(2)? })
    };
    if let Some(t) =
        c.prepare_cached("SELECT asked, done, first FROM request_total WHERE account = ?1")?.query_row([username], row).optional()?
    {
        return Ok(t);
    }
    c.prepare_cached(
        "SELECT COALESCE(SUM(state <> 'CANCELLED'), 0), COALESCE(SUM(state = 'COMPLETED'), 0), MIN(id) FROM task
         WHERE requested_by = ?1 AND source = 'USER'",
    )?
    .query_row([username], row)
}

/// `contributors.speeds`: `{(account, machine): (nps, searches)}` over the
/// last `SPEED_MINUTES`.
fn speeds(c: &Connection, machines: &[String], now_ms: i64) -> Result<HashMap<(String, String), (f64, u64)>> {
    let mut out = HashMap::new();
    if machines.is_empty() {
        return Ok(out);
    }
    let wanted: HashSet<&str> = machines.iter().map(String::as_str).collect();
    let mut st = c.prepare_cached(
        "SELECT delivered_by, machine, COUNT(*), SUM(nodes_searched), SUM(elapsed_seconds) FROM task
         WHERE state = 'COMPLETED' AND completed >= ?1 AND nodes_searched > 0 AND elapsed_seconds > 0 GROUP BY delivered_by, machine",
    )?;
    for row in st.query_map([now_ms - SPEED_MINUTES * MINUTE_MS], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, f64>(4)?))
    })? {
        let (d, m, n, nodes, secs) = row?;
        if wanted.contains(m.as_str()) && secs > 0.0 {
            out.insert((d, m), ((nodes as f64 / secs).min(MAX_REPORTED_NPS), n as u64));
        }
    }
    Ok(out)
}

/// `contributors._running_of`: what each ping is searching (its heartbeat's
/// task on that machine, else the machine's oldest lease when the name is
/// this account's alone).
fn running_of(c: &Connection, pings: &[Ping]) -> Result<Vec<Option<TaskRow>>> {
    let mut claims: HashMap<String, HashSet<String>> = HashMap::new();
    let mut st = c.prepare_cached("SELECT user FROM worker_ping WHERE machine = ?1")?;
    for p in pings {
        if !claims.contains_key(&p.machine) {
            let users: HashSet<String> = st.query_map([&p.machine], |r| r.get(0))?.collect::<Result<_>>()?;
            claims.insert(p.machine.clone(), users);
        }
    }
    let mut by_id: HashMap<u64, TaskRow> = HashMap::new();
    let mut by_machine: HashMap<String, TaskRow> = HashMap::new();
    let mut st_m =
        c.prepare_cached(&format!("SELECT {TASK_COLS} FROM task WHERE state = 'LEASED' AND machine = ?1 ORDER BY leased_at, id"))?;
    let mut st_i = c.prepare_cached(&format!("SELECT {TASK_COLS} FROM task WHERE state = 'LEASED' AND id = ?1"))?;
    let mut seen_m: HashSet<&str> = HashSet::new();
    for p in pings {
        if seen_m.insert(p.machine.as_str()) {
            for t in st_m.query_map([&p.machine], task_row)? {
                let t = t?;
                by_id.insert(t.id, t.clone());
                by_machine.entry(t.machine.clone()).or_insert(t);
            }
        }
        if let Some(id) = p.current_task_id
            && !by_id.contains_key(&id)
            && let Some(t) = st_i.query_row([id as i64], task_row).optional()?
        {
            by_id.insert(t.id, t);
        }
    }
    Ok(pings
        .iter()
        .map(|p| {
            let t = p.current_task_id.and_then(|id| by_id.get(&id)).filter(|t| t.machine == p.machine);
            match t {
                Some(t) => Some(t.clone()),
                None => {
                    let alone = claims.get(&p.machine).is_some_and(|u| u.len() == 1 && u.contains(&p.user));
                    if alone { by_machine.get(&p.machine).cloned() } else { None }
                }
            }
        })
        .collect())
}

/// `contributors._worker_rows`: live first, then most nodes, then machine.
fn worker_rows(c: &Connection, pings: &[Ping], f: &Fleet, now_ms: i64) -> Result<Vec<WorkerRow>> {
    let running = running_of(c, pings)?;
    let machines: Vec<String> = pings.iter().map(|p| p.machine.clone()).collect();
    let speed = speeds(c, &machines, now_ms)?;
    let online_cutoff = now_ms - ONLINE_SECONDS * 1000;
    let mut rows: Vec<WorkerRow> = pings
        .iter()
        .zip(running)
        .map(|(p, task)| {
            let day = f.machines_24h.get(&p.machine).copied().unwrap_or_default();
            let life = f.machines_all.get(&p.machine).copied().unwrap_or_default();
            let (nps, searches) = speed.get(&(p.user.clone(), p.machine.clone())).copied().unwrap_or((0.0, 0));
            WorkerRow {
                ping: p.clone(),
                online: p.last_seen >= online_cutoff,
                nodes_24h: day.nodes,
                tasks_24h: day.tasks,
                nodes_all: life.nodes,
                tasks_all: life.tasks,
                nps: py_round(nps) as u64,
                searches,
                searching: task,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        (!a.online).cmp(&!b.online).then_with(|| b.nodes_all.cmp(&a.nodes_all)).then_with(|| a.ping.machine.cmp(&b.ping.machine))
    });
    Ok(rows)
}

/// `contributors._first_contribution`.
fn first_contribution(c: &Connection, username: &str, machines: &[String], first_request: Option<i64>) -> Result<Option<i64>> {
    let mut stamps = Vec::new();
    if !machines.is_empty() {
        // contrib_day keeps the first completion of every (day, machine,
        // account): the first completion of any of the account's machines.
        let mut st = c.prepare_cached("SELECT MIN(first_completed) FROM contrib_day WHERE machine = ?1 AND tasks > 0")?;
        for m in machines {
            if let Some(t) = st.query_row([m], |r| r.get::<_, Option<i64>>(0))? {
                stamps.push(t);
            }
        }
    }
    if let Some(t) = c
        // Ids are given in creation order, so the first request is the lowest
        // id.
        .prepare_cached("SELECT created FROM task WHERE id = ?1")?
        .query_row([first_request], |r| r.get::<_, i64>(0))
        .optional()?
    {
        stamps.push(t);
    }
    if let Some(t) = c
        .prepare_cached("SELECT MIN(created) FROM name_suggestion WHERE suggested_by = ?1")?
        .query_row([username], |r| r.get::<_, Option<i64>>(0))?
    {
        stamps.push(t);
    }
    Ok(stamps.into_iter().min())
}

/// `contributors._spark` data: nodes per UTC day of the last `SPARK_DAYS`
/// days over the account's machines; empty when it has no machine or no
/// node in the window.
fn spark(c: &Connection, machines: &[String], now_ms: i64) -> Result<Vec<(i64, u64)>> {
    if machines.is_empty() {
        return Ok(Vec::new());
    }
    let today = now_ms.div_euclid(DAY_MS);
    let since = today - (SPARK_DAYS - 1);
    let mut by_day: HashMap<i64, u64> = HashMap::new();
    let mut st = c.prepare_cached("SELECT day, SUM(nodes) FROM contrib_day WHERE machine = ?1 AND day >= ?2 GROUP BY day")?;
    for m in machines {
        for row in st.query_map(params![m, since], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
            let (d, n) = row?;
            *by_day.entry(d).or_default() += n.max(0) as u64;
        }
    }
    let values: Vec<(i64, u64)> = (since..=today).map(|d| (d * DAY_MS, by_day.get(&d).copied().unwrap_or(0))).collect();
    if values.iter().all(|(_, n)| *n == 0) {
        return Ok(Vec::new());
    }
    Ok(values)
}

fn window(hours: u32, by: &HashMap<Option<String>, u64>) -> AttributionWindow {
    let sources: Vec<(&'static str, u64)> =
        CLOSURE_SOURCES.iter().map(|s| (*s, by.get(&Some(s.to_string())).copied().unwrap_or(0))).collect();
    let stamped = sources.iter().map(|(_, n)| n).sum();
    AttributionWindow { hours, sources, stamped, total: by.values().sum() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(n: u64) -> Totals {
        Totals { nodes: n, tasks: 1, seconds: 0.0 }
    }

    /// Whatever writes to `task`, the kept totals are the count over it.
    #[test]
    fn request_totals_are_the_count() {
        let c = Connection::open_in_memory().unwrap();
        crate::schema::migrate(&c).unwrap();
        let put = |id: i64, who: &str, source: &str, state: &str| {
            c.execute(
                "INSERT INTO task(id, pos_id, state, source, requested_by, created) VALUES (?1, ?1, ?4, ?3, ?2, ?1)
                 ON CONFLICT(id) DO UPDATE SET state = ?4, source = ?3, requested_by = ?2",
                params![id, who, source, state],
            )
            .unwrap();
        };
        let check = |want: &[(&str, u64, u64, Option<i64>)]| {
            for &(who, asked, done, first) in want {
                let t = RequestTotals { asked, done, first };
                assert_eq!(request_totals(&c, who).unwrap(), t, "kept, {who}");
                let kept: i64 = c.query_row("SELECT COUNT(*) FROM request_total WHERE account = ?1", [who], |r| r.get(0)).unwrap();
                assert_eq!(kept, 1, "{who} has a row");
                c.execute_batch("SAVEPOINT s; DELETE FROM request_total").unwrap();
                assert_eq!(request_totals(&c, who).unwrap(), t, "counted, {who}");
                c.execute_batch("ROLLBACK TO s; RELEASE s").unwrap();
            }
        };
        put(1, "ann", "USER", "PENDING");
        put(2, "ann", "USER", "PENDING");
        put(3, "ann", "USER", "CANCELLED");
        put(4, "", "AUTO", "PENDING");
        check(&[("ann", 2, 0, Some(1))]);
        put(2, "ann", "USER", "LEASED");
        put(2, "ann", "USER", "COMPLETED");
        check(&[("ann", 2, 1, Some(1))]);
        // An automatic search somebody asks for; a request that changes hands.
        put(4, "bob", "USER", "PENDING");
        put(1, "bob", "USER", "COMPLETED");
        check(&[("ann", 1, 1, Some(2)), ("bob", 2, 1, Some(1))]);
        // Withdrawn, and searched again after it was served.
        c.execute("DELETE FROM task WHERE id = 1", []).unwrap();
        put(2, "ann", "USER", "PENDING");
        check(&[("ann", 1, 0, Some(2)), ("bob", 1, 0, Some(4))]);
        // A file from before the table: one pass fills it.
        c.execute_batch("DELETE FROM request_total; DELETE FROM meta WHERE name = 'request_totals'").unwrap();
        crate::schema::migrate(&c).unwrap();
        check(&[("ann", 1, 0, Some(2)), ("bob", 1, 0, Some(4))]);
        assert_eq!(request_totals(&c, "nobody").unwrap(), RequestTotals { asked: 0, done: 0, first: None });
    }

    #[test]
    fn standings_share_places_on_ties() {
        let totals: HashMap<String, Totals> = [("b".into(), t(5)), ("a".into(), t(5)), ("c".into(), t(1)), ("z".into(), t(0))].into();
        let (rows, more, accounts, unclaimed) = standings(&totals, 20, 10);
        let got: Vec<(usize, &str)> = rows.iter().map(|r| (r.rank, r.name.as_str())).collect();
        assert_eq!(got, vec![(1, "a"), (1, "b"), (3, "c")]);
        assert_eq!((more, accounts, unclaimed), (0, 3, 9));
        assert_eq!(rows[0].share, 25.0);
        assert_eq!(rows[0].medal, "first");
        assert_eq!(rows[2].medal, "third");
        assert_eq!(rank_of(&totals, "c"), Some(Rank { rank: 3, of: 3 }));
        assert_eq!(rank_of(&totals, "z"), None);
    }

    #[test]
    fn clubs_are_exclusive() {
        let totals: HashMap<String, Totals> = [("x".into(), t(2_000_000_000_000)), ("y".into(), t(1_500_000_000))].into();
        let cl = clubs_of(&totals);
        assert_eq!(cl[2].slug, "1t");
        assert_eq!(cl[2].members.len(), 1);
        assert!(cl[3].members.is_empty());
        assert_eq!(cl[5].members[0].2, "y");
        assert_eq!(badges(2_000_000_000_000), vec!["1T club"]);
        assert!(badges(10).is_empty());
    }

    #[test]
    fn python_rounding() {
        assert_eq!(round1(12.25), 12.2);
        assert_eq!(round1(12.35), 12.3); // 123.49999.. in binary
        assert_eq!(py_round(2.5), 2.0);
        assert_eq!(py_round(3.5), 4.0);
    }
}
