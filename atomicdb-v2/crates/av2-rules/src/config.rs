//! The constants and switches of the value rules (spec section 1.4).
//!
//! Defaults are v1's, including the size guards.  v1's noise cut
//! (`BACKED_EPSILON_CP`, BKD-8.1) is gone: owner decision D2, applied
//! 30-Nov-2026 (see `ascent.rs`).

/// `ingest.CASCADE_GUARD_LIMIT`.
pub const CASCADE_GUARD_LIMIT: u64 = 100_000;
/// `ingest.CASCADE_REWRITE_LIMIT`.
pub const CASCADE_REWRITE_LIMIT: u32 = 32;
/// `ingest.BACKED_MAX_PLIES`.
pub const BACKED_MAX_PLIES: u64 = 64;
/// `ingest.BACKED_MAX_REVISITS` (= the level bound).
pub const BACKED_MAX_REVISITS: u32 = BACKED_MAX_PLIES as u32;
/// `ingest.BACKED_MAX_NODES`.
pub const BACKED_MAX_NODES: u64 = 50_000;
/// `ingest.BACKED_EPSILON_CP`: v1's noise cut (BKD-8.1).  No rule of v2
/// reads it since D2 (30-Nov-2026); kept only as the value v1's tests import
/// through the shim.
pub const BACKED_EPSILON_CP: i32 = 10;
/// `ingest.BACKED_ECHO_PLIES` (= 4 x 64).
pub const BACKED_ECHO_PLIES: u16 = 4 * BACKED_MAX_PLIES as u16;
/// `ingest.BACKED_GUARD_KEYS`.
pub const BACKED_GUARD_KEYS: usize = 2_000;
/// `ingest.CARRY_MAX_KEYS` (BKD-9.2, read by whoever carries a cut on).
pub const CARRY_MAX_KEYS: usize = 64;

static THREE_RULES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The three rules (jean's design of 23-Dec-2026, from Torom's "plain
/// minimax"; off until the whole tree has been compared).  They replace
/// BKD-1.4, BKD-3, BKD-4 and BKD-5.2 to BKD-5.4, the same for both colours:
///
/// 1. A position is worth its own search until **every** legal move has a
///    number, and nothing when it has no search.
/// 2. From then on it is worth its best move, whatever its own search says.
/// 3. Proven results are exact, and a repetition is a draw.
///
/// The server reads `AV2_THREE_RULES` (`1` turns them on) once at startup.
pub fn three_rules() -> bool {
    THREE_RULES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set [`three_rules`] (server startup only).
pub fn set_three_rules(on: bool) {
    THREE_RULES.store(on, std::sync::atomic::Ordering::Relaxed)
}

static LEFTOVER_CAP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// math_god's leftover-replies rule (BKD-4.4, adopted by poll 16-Dec-2026):
/// at a position with Black to move whose replies are not all informed, the
/// replies nobody informed count at the bound of its multipv showcase, so the
/// backed value never goes above (better for White than) its worst line.
/// On by default; the server reads `AV2_LEFTOVER_CAP` (`0` turns it off) once
/// at startup.  A process-wide switch because the decision is a pure
/// function called from several walks that carry no [`RulesConfig`].
pub fn leftover_cap() -> bool {
    LEFTOVER_CAP.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set [`leftover_cap`] (server startup only).
pub fn set_leftover_cap(on: bool) {
    LEFTOVER_CAP.store(on, std::sync::atomic::Ordering::Relaxed)
}

static COMPLETE_DISCREPANCIES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// MoKy's idea, approved by jean on 20-Dec-2026 (BKD-5.6, v2 only): a branch
/// with complete coverage records the discrepancy a partial one records (the
/// best child, lighter than the parent's own search by the quality tolerance,
/// claims more for the mover than that search), so the quality arm can buy
/// the child the parent's depth.  Only a purchase: the value is unchanged.
/// On by default; the server reads `AV2_COMPLETE_DISCREPANCIES` (`0` turns it
/// off) once at startup.
pub fn complete_discrepancies() -> bool {
    COMPLETE_DISCREPANCIES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set [`complete_discrepancies`] (server startup only).
pub fn set_complete_discrepancies(on: bool) {
    COMPLETE_DISCREPANCIES.store(on, std::sync::atomic::Ordering::Relaxed)
}

static WALKED_ONE_PLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Eclipsia's complaint, approved by jean on 20-Dec-2026 (BKD-1.4, v2 only):
/// a value with no engine node behind it ("walked N" on the site) counts for
/// one ply; carried further it stops feeding the parent until the position
/// it sits on is searched.  On by default; the server reads
/// `AV2_WALKED_ONE_PLY` (`0` turns it off) once at startup.
pub fn walked_one_ply() -> bool {
    WALKED_ONE_PLY.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set [`walked_one_ply`] (server startup only).
pub fn set_walked_one_ply(on: bool) {
    WALKED_ONE_PLY.store(on, std::sync::atomic::Ordering::Relaxed)
}

static LINE_STANDS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// math_god's and Eclipsia's cases, approved by jean on 20-Dec-2026 (BKD-1.5,
/// v2 only): a move heading one of the parent's current lines is valued at
/// that line while the child's own search is shallower than the line by more
/// than one ply (`backed::lines_stand`), and the child is bought a deeper
/// search.  Off since 23-Dec-2026 (Belzedar, asked by math_god: it kept the
/// old value of a move after new searches below it); the server reads
/// `AV2_LINE_STANDS` (`1` turns it on) once at startup.
pub fn line_stands() -> bool {
    LINE_STANDS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set [`line_stands`] (server startup only).
pub fn set_line_stands(on: bool) {
    LINE_STANDS.store(on, std::sync::atomic::Ordering::Relaxed)
}

static REPLIES_SEARCHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// jean, 22-Dec-2026 (BKD-3.5, v2 only): "as soon as all replies are searched,
/// take the value from them".  A Black position nobody searched whose every
/// reply is searched or proven counts as searched: its value is no floor, and
/// the quality arm does not buy it a search (`backed::replies_searched`).  On
/// by default; the server reads `AV2_REPLIES_SEARCHED` (`0` turns it off) once
/// at startup.
pub fn replies_searched() -> bool {
    REPLIES_SEARCHED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set [`replies_searched`] (server startup only).
pub fn set_replies_searched(on: bool) {
    REPLIES_SEARCHED.store(on, std::sync::atomic::Ordering::Relaxed)
}

static SUPPORTING_WINNERS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Finding 1 of the 20-Dec-2026 second opinion (CAS-1.3, CAS-3.1, DTM-1, v2
/// only), approved by jean on 21-Dec-2026: a MINIMAX win takes its grade,
/// witness, slack and mate distance only from the winning children that
/// support it under the fresh-context rule (CAS-1.2), the children its status
/// was decided from.  v1 reads every winning child, so a verified child that
/// cannot hold the win up (a quiet move into no clock margin) lends the parent
/// its ANDOR grade, its move and its distance.  On by default; the server
/// reads `AV2_SUPPORTING_WINNERS` (`0` turns it off) once at startup.
pub fn supporting_winners() -> bool {
    SUPPORTING_WINNERS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set [`supporting_winners`] (server startup only).
pub fn set_supporting_winners(on: bool) {
    SUPPORTING_WINNERS.store(on, std::sync::atomic::Ordering::Relaxed)
}

static TABLE_LENGTHS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The mate length of a `TB` closure of at most [`TABLE_LENGTH_MEN`] men is
/// the tables' own (`av2_tb::dtm`; jean, 27-Dec-2026): its children do not
/// change it.  Off by default; the server turns it on with the tables
/// (`AV2_DTM_DIR`).
pub fn table_lengths() -> bool {
    TABLE_LENGTHS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set [`table_lengths`] (server startup only).
pub fn set_table_lengths(on: bool) {
    TABLE_LENGTHS.store(on, std::sync::atomic::Ordering::Relaxed)
}

/// The largest endings with mate length tables.
pub const TABLE_LENGTH_MEN: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RulesConfig {
    /// `ATOMICDB_FRESH_CONTEXT` (CAS-1.2), default on.
    pub fresh_context: bool,
    /// `ATOMICDB_AUTO_INTERIOR_DEEP_RUNGS` (queue file; read by BKD-11.1),
    /// default off.
    pub auto_interior_deep_rungs: bool,
    /// CAS-5.1.
    pub cascade_guard_limit: u64,
    /// CAS-5.2.
    pub cascade_rewrite_limit: u32,
    /// DTM-3.1 `MATE_SUPPORT_HOPS`.
    pub mate_support_hops: usize,
    /// BKD-7.1 `max_plies`.
    pub backed_max_plies: u64,
    /// BKD-7.4.
    pub backed_max_revisits: u32,
    /// BKD-7.5.
    pub backed_max_nodes: u64,
    /// BKD-7.3 rows that wait: on (v1).  Off only reproduces the v1 tests
    /// that mock `_rows_that_wait` out (the shim passes it through).
    pub waiting: bool,
    /// BKD-1.3 `ingest.BACKED_ECHO_PLIES`: a backed value carried further
    /// than this many plies is read as the child's own eval.  The loop rules
    /// read the same cut from `LoopCosts::echo_plies`.
    pub echo_plies: u16,
    /// `ascent::loop_echo_child`: a borrowed child whose pointer chain loops
    /// is read as an echo (BKD-1.3) as soon as the loop is seen, instead of
    /// after its distance has crept past the cut (v2, 1-Dec-2026).  Off
    /// reproduces the creep (the replay probe compares both).  Off since
    /// 1-Dec-2026: it depends on the row's stored distance, and on production
    /// it fed a value oscillation (the replay: 7,056 echoes, twice the
    /// writes, rows at the revisit cap).
    pub early_loop_echo: bool,
    /// `ascent::sticky_tie`: keep the stored move on a distance-only tie of
    /// two borrowed chains longer than the repetition walk (#484).
    pub sticky_long_ties: bool,
    /// In one ascent, a row whose decided value is one it already left in
    /// that ascent keeps what it stores: the climb is going round a cycle of
    /// values.  Without v1's noise cut (D2) a few-cp oscillation in a loop
    /// the loop rules do not catch rewrote its rows up to the revisit cap,
    /// 64 times each (production, 1-Dec 04:41).  The next ascent may write
    /// the row again: at most one lap of the cycle per ascent.
    pub hold_oscillations: bool,
}

impl Default for RulesConfig {
    fn default() -> Self {
        RulesConfig {
            fresh_context: true,
            auto_interior_deep_rungs: false,
            cascade_guard_limit: CASCADE_GUARD_LIMIT,
            cascade_rewrite_limit: CASCADE_REWRITE_LIMIT,
            mate_support_hops: crate::distance::MATE_SUPPORT_HOPS,
            backed_max_plies: BACKED_MAX_PLIES,
            backed_max_revisits: BACKED_MAX_REVISITS,
            backed_max_nodes: BACKED_MAX_NODES,
            waiting: true,
            echo_plies: BACKED_ECHO_PLIES,
            early_loop_echo: false,
            sticky_long_ties: true,
            hold_oscillations: true,
        }
    }
}
