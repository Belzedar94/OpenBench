//! Every constant of the queue rules, with the v1 name and rule id.
//!
//! Times are milliseconds (`Ms`, Unix epoch).  Budgets are engine nodes.

/// Milliseconds since the Unix epoch.  Every input carries its own `now`;
/// the rules never read a clock (plan 2.2, OQ-10).
pub type Ms = i64;

pub const SECOND: Ms = 1_000;
pub const MINUTE: Ms = 60 * SECOND;
pub const HOUR: Ms = 60 * MINUTE;
pub const DAY: Ms = 24 * HOUR;

/// Waiting requests one "Clear my queue" input withdraws at most (v2 only:
/// v1 cleared in one transaction).  A withdrawn request logs about 600
/// bytes of deltas and events (a 40,000-request clear made a 24.5 MB
/// record, over the 16 MB a log frame holds), so 2,000 stay near 1.2 MB:
/// more than ten times under the frame even for rows several times larger.
pub const CLEAR_CHUNK: usize = 2_000;

// ------------------------------------------------------------ lease (Q-2)

/// `views.LEASE_MINUTES` (Q-2.5): a token lease silent this long is recycled.
pub const LEASE_MINUTES: Ms = 4 * MINUTE;
/// `views.RESTART_RECYCLE_MINUTES` (Q-2.11, Q-2.55).
pub const RESTART_RECYCLE_MINUTES: Ms = 3 * MINUTE;
/// `views.LEASE_TOKEN_BUILD` (Q-2.4).  Owner decision D8: builds below it are
/// refused at the lease (no tokenless leases are handed out any more).
pub const LEASE_TOKEN_BUILD: i64 = 2026072203;
/// `views.LEASES_PER_MACHINE` (Q-2.13).
pub const LEASES_PER_MACHINE: usize = 32;
/// The most searches one lease gives (Max, 29-Dec-2026): around a search
/// the worker loses about 0.3 s, a third of what the small ones take.
pub const LEASE_BATCH_MAX: usize = 8;
/// The largest search that comes together with others.
pub const LEASE_BATCH_NODES: u64 = 8_000_000;
/// `views.RELEASE_MAX_LEASES` (Q-2.47), for slots that hold a batch each.
pub const RELEASE_MAX_LEASES: usize = LEASES_PER_MACHINE * LEASE_BATCH_MAX + 1;
/// `views.TASK_REFILL_COUNT` (Q-2.28).
pub const TASK_REFILL_COUNT: usize = 8;
/// `views.DEEP_TASK_NODES` (Q-2.24).
pub const DEEP_TASK_NODES: u64 = 10_000_000_000;
/// `views.DEEP_LEASES_POOL_SHARE` (Q-2.24).
pub const DEEP_LEASES_POOL_SHARE: usize = 3;
/// `views.DEEP_LEASES_FLOOR` (Q-2.24).
pub const DEEP_LEASES_FLOOR: usize = 1;
/// `metrics.LIVE_SECONDS` (Q-1.20, Q-2.24).
pub const LIVE_WINDOW: Ms = 180 * SECOND;
/// `views.MAX_REPORTED_THREADS` (Q-2.3).
pub const MAX_REPORTED_THREADS: u32 = 1024;
/// `views.MAX_WORKER_BUILD` (Q-2.3).
pub const MAX_WORKER_BUILD: i64 = 2_147_483_647;
/// `views.MAX_REPORTED_NPS` (Q-2.32, Q-2.45).
pub const MAX_REPORTED_NPS: u64 = 1_000_000_000_000;
/// `idle_repair.REPAIR_MAX_THREADS` (Q-2.25).
pub const REPAIR_MAX_THREADS: u32 = 8;
/// `views.HOUSE_ACCOUNTS` (Q-2.15).
pub const HOUSE_ACCOUNTS: &[&str] = &["codex_local_worker"];
/// `views.LEGACY_MAX_BUDGET` (Q-2.23).  Unused under D8; kept for reference.
pub const LEGACY_MAX_BUDGET: u64 = 128_000_000;

// ------------------------------------------------------------ submit (Q-2.35..)

/// `views.MAX_SUBMIT_LINES_BYTES`.
pub const MAX_SUBMIT_LINES_BYTES: usize = 512 * 1024;
/// `views.MAX_SUBMIT_PV_PLIES`.
pub const MAX_SUBMIT_PV_PLIES: usize = 512;
///
/// 32 in v1; since 23-Dec-2026 room for every legal move (no position has 256).
pub const MAX_SUBMIT_LINES: usize = 256;
pub const MAX_SUBMIT_MOVE_LEN: usize = 16;
pub const MAX_SUBMIT_RAW_LEN: usize = 65_536;
/// Q-2.36: elapsed is clamped to one day.
pub const MAX_ELAPSED_SECONDS: f64 = 86_400.0;
/// Q-2.36: |tb_dtz| above this is dropped.
pub const MAX_TB_DTZ: i64 = 1024;

// ------------------------------------------------------------ solve (Q-2.52.., SOL-5)

/// `ingest.SOLVE_LEASE_MINUTES` (SOL-5.1).
pub const SOLVE_LEASE_MINUTES: Ms = 20 * MINUTE;

// ------------------------------------------------------------ service order (Q-5)

/// `live_request.STARVED_AFTER` (Q-2.17).
pub const STARVED_AFTER: Ms = 24 * HOUR;
/// `live_request.SERVED_WINDOW` (Q-2.19).
pub const SERVED_WINDOW: Ms = HOUR;
/// A withdrawn request can be put back this long (Q-6.21), then it leaves
/// memory.
pub const KEEP_CANCELLED: Ms = 7 * DAY;
/// Old rows that one `Input::Tick` asks the graph about, and drops, at most.
pub const PRUNE_STEP: usize = 5_000;
/// `lanes.CONTRIBUTOR_WINDOW_DAYS` (Q-5.1).
pub const CONTRIBUTOR_WINDOW: Ms = 7 * DAY;
/// `views.REQUEST_QUEUE_MAX` (Q-5.10).
pub const REQUEST_QUEUE_MAX: usize = 10_000;
/// The cap of an account on v1's `TrustedAccount` list (owner, 1-Dec-2026:
/// trusted crawler operators keep enough queued while their crawlers are
/// down).  Read through `QueueEnv::request_queue_cap`.
pub const TRUSTED_REQUEST_QUEUE_MAX: usize = 50_000;
/// `views.LANE_CAP_RECEIPT_WINDOW` (Q-5.11).
pub const LANE_CAP_RECEIPT_WINDOW: Ms = MINUTE;
/// `views.QUEUE_FULL_RETRY_AFTER` seconds (Q-5.11).
pub const QUEUE_FULL_RETRY_AFTER_SECONDS: u32 = 300;

// ------------------------------------------------------------ budgets (PRI-5)

/// The first search of a position.  128M in v1 and until 27-Dec-2026: the
/// net the community chose then takes nearly twice as long per node, and
/// 64M picks the same moves (poll in #polls).  What searches a position
/// AGAIN keeps its size.
pub const FIRST_SEARCH_NODES: u64 = 64_000_000;
/// The first search of the positions `AV2_SMALL_FIRST` names by their number
/// of pieces ([`crate::budget::first_search`]); none by default.
pub const SMALL_FIRST_NODES: u64 = BUDGET_LADDER[0];
/// `ingest.BUDGET_LADDER` (PRI-5.1), with the first search above.
pub const BUDGET_LADDER: [u64; 6] = [8_000_000, 32_000_000, FIRST_SEARCH_NODES, 128_000_000, 512_000_000, 2_000_000_000];
/// The automatic budget by visits (PRI-5.3).  [`crate::budget::past_searched`]
/// takes a second search past a first one of the same size.
pub const VISIT_LADDER: [u64; 5] = [8_000_000, 32_000_000, FIRST_SEARCH_NODES, 512_000_000, 2_000_000_000];
/// `ingest.REQUEST_BUDGET_LADDER` (PRI-5.2).
pub const REQUEST_BUDGET_LADDER: [u64; 4] = [FIRST_SEARCH_NODES, 128_000_000, 512_000_000, 2_000_000_000];
/// The rung after which a request goes to the lines below.
pub const TOP_REQUEST_BUDGET: u64 = REQUEST_BUDGET_LADDER[REQUEST_BUDGET_LADDER.len() - 1];
/// `ingest.SUBTREE_REQUEST_NODES`: a wire value, never a task budget.
pub const SUBTREE_REQUEST_NODES: u64 = 10_000_000_000;
pub const SUBTREE_SEARCH_NODES: u64 = FIRST_SEARCH_NODES;
/// v1: 10B / 128M.  The same number of searches, which take as long as then.
pub const SUBTREE_TASK_CAP: u64 = 78;
pub const NOTIFY_MIN_BUDGET: u64 = REQUEST_BUDGET_LADDER[0];
/// `ingest.SERVER_PICKED_MIN_NODES` (PRI-5.6).
pub const SERVER_PICKED_MIN_NODES: u64 = REQUEST_BUDGET_LADDER[0];
/// `ingest.AUTO_INTERIOR_MAX_NODES` (PRI-5.7).
pub const AUTO_INTERIOR_MAX_NODES: u64 = FIRST_SEARCH_NODES;
/// `ingest.DEPTH_BUDGET_THRESHOLD` (PRI-5.5).
pub const DEPTH_BUDGET_THRESHOLD: u64 = 512_000_000;
/// `ingest.DEPTH_MULTIPV` (PRI-5.5).
pub const DEPTH_MULTIPV: u32 = 2;
/// `budget::white_lines`: at most two lines from this budget on ...
pub const WHITE_TWO_LINES_FROM: u64 = 128_000_000;
/// ... and one from this one on.
pub const WHITE_ONE_LINE_FROM: u64 = 2_000_000_000;
/// `ingest.MATE_BAND` / `score_bands.BIG_LOW` (PRI-1.1), from av2-proof.
pub use av2_proof::gate::MATE_BAND;
/// `ingest.TB_CLAMP_CEILING` (PRI-5.4).
pub const TB_CLAMP_CEILING: i32 = 9500;
/// `ingest.MATE_CLAMP_PLIES` (PRI-5.4): M<=3 counting the defender's ply.
pub const MATE_CLAMP_PLIES: u32 = 6;
pub const MATE_CLAMP_MIN_NODES: u64 = 2_000_000;
pub const MATE_CLAMP_NODES_PER_PLY: u64 = 4_000_000;
pub const MATE_CLAMP_MAX_NODES: u64 = 32_000_000;
pub const MATE_CLAMP_MULTIPV: u32 = 1;
/// `ingest.RUNG_OVERSHOOT_TOLERANCE` (PRI-5.8).
pub const RUNG_OVERSHOOT_TOLERANCE: f64 = 0.01;

// ------------------------------------------------------------ selector (PRI-1..4)

/// The priority constants (PRI-1.1) are av2-proof's: `DEAD` is the v1
/// tombstone value (v2 keeps a boolean, OQ-26).
pub use av2_proof::priority::{
    CAMPAIGN_BONUS, DEAD, DISCONNECTED_REGRET, EVAL_PROXIMITY_CAP, FAR_REGRET, MATE_BAND_BONUS, REGRET_CAP, REGRET_WEIGHT,
    UNEXPANDED_BONUS, VISIT_WEIGHT,
};
/// `ingest.ANALYSIS_POOL_TARGET` (PRI-4.3).  Production passes 64 (OQ-28).
pub const ANALYSIS_POOL_TARGET: usize = 512;
/// `ingest.VALUE_SPINE_NODES` .. (PRI-4.8).
pub const VALUE_SPINE_NODES: u64 = REQUEST_BUDGET_LADDER[0];
pub const VALUE_BACKUP_NODES: u64 = BUDGET_LADDER[1];
pub const VALUE_EXPLORE_NODES: u64 = BUDGET_LADDER[0];
/// `ingest.VALUE_CASCADE_*` (PRI-4.9).
pub const VALUE_CASCADE_NODES: u64 = 8_000_000;
pub const VALUE_CASCADE_CAP: usize = 16;
/// `proof.OR_CLAMP_*` (PRI-4.6), from av2-proof.
pub use av2_proof::clamp::{OR_CLAMP_MULTIPV, OR_CLAMP_NODES};

// ------------------------------------------------------------ arms (Q-8)

pub const ARM_NONE: &str = "";
pub const ARM_CAMPAIGN: &str = "campaign";
pub const ARM_DESCEND: &str = "descend";
pub const ARM_CASCADE: &str = "cascade";
pub const ARM_COVERAGE: &str = "coverage";
pub const ARM_DN: &str = "dn";
pub const ARM_QUALITY: &str = "quality";
pub const ARM_REPAIR: &str = "repair";
pub const ARM_SWEEP16: &str = "sweep16";
pub const ARM_DEBT: &str = "debt";
pub const ARM_FRAGILE: &str = "fragile";
pub const ARM_AUTOSOLVE95: &str = "autosolve95";

/// `ingest.ARM_RATE_WINDOW` (Q-8.3).
pub const ARM_RATE_WINDOW: Ms = HOUR;
/// `ingest.ARM_RATE_RECEIPT_WINDOW` (Q-8.4).
pub const ARM_RATE_RECEIPT_WINDOW: Ms = 10 * MINUTE;
/// `ingest.ARM_RATE_SETTING` defaults (Q-8.2).
pub const ARM_RATE_DEFAULTS: &[(&str, u32)] =
    &[(ARM_SWEEP16, 1200), (ARM_CASCADE, 240), (ARM_QUALITY, 120), (ARM_DESCEND, 120), (ARM_REPAIR, 60), (ARM_AUTOSOLVE95, 60)];

pub const DEBT_STAGE_NODES: u64 = 2_000_000;
pub const DEBT_QUEUE_CAP: usize = 500;
pub const COVERAGE_QUEUE_CAP: usize = 100;
pub const COVERAGE_MISSING_MAX: usize = 3;
pub const COVERAGE_DECISIVE_CP: i32 = 800;
pub const COVERAGE_SCAN_ROWS: usize = 2000;
pub const COVERAGE_SEED_NODES: u64 = 8_000_000;
pub const DN_REPAIR_QUEUE_CAP: usize = 50;
pub const DN_REPAIR_FLOOR: u64 = 2;
pub const DN_REPAIR_REPLIES: usize = 3;
pub const DN_REPAIR_MAX_PER_CYCLE: usize = 24;
pub const DN_REPAIR_MAX_NODES: usize = 200;
pub const DN_REPAIR_SEED_NODES: u64 = 8_000_000;
pub const FRAGILE_QUEUE_CAP: usize = 50;
pub const FRAGILE_SCAN_ROWS: usize = 2000;
pub const FRAGILE_STAGE_NODES: u64 = 2_000_000;
pub const UNEXPLORED_CLICK_CAP: usize = 64;
pub const QUALITY_QUEUE_CAP: usize = 50;
/// At most this many PENDING `trusted_only` rows (the trusted re-searches of
/// pending claims, `Input::ClaimReanalysis`): a flood of unproven lines from
/// untrusted accounts cannot swamp the trusted workers.  Past it a claim
/// still waits for the next search of its position, as before.
pub const CLAIM_REANALYSIS_CAP: usize = 200;
