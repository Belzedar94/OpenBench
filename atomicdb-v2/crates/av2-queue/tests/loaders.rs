//! Filling the community backlogs (`backlog_load`): ports of the rule parts
//! of `test_backlog.py::ShallowScan`, `::ClearWins` (loader), `::ClearWinsTiers`
//! (loader, tier pass), `::DeepWinsLoader`, `::BestLineLoader`, and the
//! operator reset of the history walks (`reset_backlog_state`,
//! `test_idle_repair.py` / `test_autosolve.py::BacklogStateTests`).  v1's
//! command-line parts (state files, `--skip`, `--limit`, `--max-steps`,
//! `--dry-run`, output lines) are the caller's: each test names what it
//! covers.

mod common;
use av2_model::record::{F_BLACK_TO_MOVE, NO_CP};
use av2_model::{Core, Edge, Ext, Fingerprint, GraphRead, GraphWrite, Move, PosId, Status};
use av2_queue::arm_state::WalkArm;
use av2_queue::backlog::*;
use av2_queue::backlog_load::*;
use av2_queue::backlog_refill::{self as refill, RefillConfig, RefillIo, RefillState};
use av2_queue::consts::*;
use av2_queue::history_walk::{HistoryRow, WalkStep};
use av2_queue::sweep::{
    SweepOp, SweepPlan, TREE_MAX_NODES, TREE_MAX_PLIES, favoured_value, searched_once, walk_strategy_tree, walk_strategy_tree_by,
};
use av2_queue::*;
use av2_store::mem::MemGraph;
use common::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The five legal moves of `4k3/8/8/8/8/8/8/4K3 w - - 0 1`.
const MOVES: [&str; 5] = ["e1d1", "e1d2", "e1e2", "e1f2", "e1f1"];
const SEARCHED: u64 = 128_001_500;
const ONCE: u64 = 128_001_500;
const TWICE: u64 = 2 * ONCE;
const QUICK: u64 = 32_000_100;

fn raw(depth: u32, nodes: u64, uci: &str, score: i64) -> String {
    format!("info depth {depth} seldepth {} multipv 1 score cp {score} nodes {nodes} nps 6000000 time 21000 pv {uci}", depth + 9)
}

/// v1 `_lines(count, depth, nodes)`.
fn lines(count: usize, depth: u32, nodes: u64) -> Value {
    let mut v: Vec<Value> = MOVES[..count]
        .iter()
        .enumerate()
        .map(|(i, m)| json!({"move": m, "eval_cp": 30 - i as i64, "mate": null, "pv": [m], "raw": raw(depth, nodes, m, 30 - i as i64)}))
        .collect();
    v[0]["_budget"] = json!(nodes);
    Value::Array(v)
}

fn load(h: &mut H, backlog: &str, positions: &[u64]) -> (usize, usize) {
    match h.apply(Input::BacklogLoad { now: h.now, backlog: backlog.into(), positions: positions.to_vec() }).output {
        Output::Loaded { added, known } => (added, known),
        o => panic!("{o:?}"),
    }
}

fn listed(h: &H, backlog: &str) -> Vec<u64> {
    h.q.backlog_items().filter(|i| i.backlog == backlog).map(|i| i.pos).collect()
}

fn state_of(h: &H, backlog: &str, pos: u64) -> ItemState {
    h.q.backlog_items().find(|i| i.backlog == backlog && i.pos == pos).unwrap().state
}

// ------------------------------------------------------------ the shallow scan

struct Shallow {
    h: H,
    shallow: u64,
}

/// `ShallowScan.setUp`: shallow, deep, small, closed and repaired, each with
/// its COMPLETED search; a repair waiting on `repaired`.
fn shallow_setup() -> Shallow {
    let mut h = H::new();
    let pos = |h: &mut H, analysis: Value, visits: i32| {
        let p = h.pos();
        h.env.info(p).visits = visits;
        h.env.analysis.insert(p, analysis);
        p
    };
    let shallow = pos(&mut h, lines(5, 15, SEARCHED), 1);
    let deep = pos(&mut h, lines(5, 23, SEARCHED), 1);
    let small = pos(&mut h, lines(5, 12, 32_000_500), 1);
    let closed = pos(&mut h, lines(5, 15, SEARCHED), 1);
    h.env.close(closed, Status::WhiteWin);
    let repaired = pos(&mut h, lines(5, 15, SEARCHED), 2);
    let searched = |h: &mut H, p: u64, nodes: u64| {
        let g = h.env.info(p).visits - 1;
        h.row(B128, |t| {
            t.pos = p;
            t.generation = g;
            t.state = TState::Completed;
            t.nodes_searched = nodes;
            t.machine = "m1".into();
        });
    };
    for p in [shallow, deep, closed, repaired] {
        searched(&mut h, p, SEARCHED);
    }
    searched(&mut h, small, 32_000_500);
    h.row(128_640_000, |t| {
        t.pos = repaired;
        t.generation = 2;
        t.arm = ARM_REPAIR.into();
    });
    Shallow { h, shallow }
}

/// test_backlog.py::ShallowScan::test_the_scan_finds_the_shallow_showcases_only
/// ::test_dry_run_adds_nothing (the read: what it would add)
/// ::test_the_scan_resumes_from_its_state_file (the cursor a step returns; the file is the caller's)
#[test]
fn the_scan_finds_the_shallow_showcases_only() {
    let mut s = shallow_setup();
    let (cursor, steps, read, found) = scan_shallow(&s.h.q, &s.h.env, &[], None, 2, None, 0);
    assert_eq!((cursor, steps), (0, 4), "from 7 in steps of two: [5,7) [3,5) [1,3) [0,1)");
    assert_eq!(read, 4, "the four 128M searches' positions (the small one and the waiting repair are not read)");
    assert_eq!(found, vec![s.shallow]);
    // A dry run adds nothing: it is the read without its input.
    assert!(s.h.q.backlog_items().next().is_none());
    assert_eq!(load(&mut s.h, SHALLOW, &found), (1, 0));
    assert_eq!(listed(&s.h, SHALLOW), vec![s.shallow]);

    // Resuming: one step of one id leaves the cursor at the newest task.
    let s = shallow_setup();
    let top = s.h.q.max_task_id();
    let (cursor, steps, _, found) = scan_shallow(&s.h.q, &s.h.env, &[], None, 1, Some(1), 0);
    assert_eq!((cursor, steps, found.len()), (top, 1, 0), "the newest task is the repair: nothing yet");
    let (cursor, _, _, found) = scan_shallow(&s.h.q, &s.h.env, &[], Some(cursor), 1, None, 0);
    assert_eq!((cursor, found), (0, vec![s.shallow]));
}

/// v2: the scan reads the task history for the rows the queue folded out of
/// memory, and its own copy wins over the history's.
#[test]
fn the_scan_reads_the_history_too() {
    let mut s = shallow_setup();
    let top = s.h.q.max_task_id();
    // An older search the queue no longer holds, on a shallow showcase.
    let gone = s.h.pos();
    s.h.env.info(gone).visits = 1;
    s.h.env.analysis.insert(gone, lines(5, 14, SEARCHED));
    // The history also lists the shallow position's row as COMPLETED, but the
    // queue holds that id revived (PENDING): its copy wins, so the row is not read.
    let shallow_row = s.h.q.tasks().find(|t| t.pos == s.shallow).unwrap().clone();
    let mut revived = shallow_row.clone();
    revived.state = TState::Pending;
    s.h.q.import_task(revived);
    let history = vec![
        HistoryRow { id: 1_000, pos: gone, nodes_searched: SEARCHED },
        HistoryRow { id: shallow_row.id, pos: s.shallow, nodes_searched: SEARCHED },
    ];
    let (_, _, _, found) = scan_shallow(&s.h.q, &s.h.env, &history, Some(top + 1), SCAN_BATCH, None, 0);
    assert!(found.is_empty(), "row 1,000 is above the cursor");
    let (_, _, _, found) = scan_shallow(&s.h.q, &s.h.env, &history, Some(1_001), SCAN_BATCH, None, 0);
    assert_eq!(found, vec![gone]);
    // A tombstone is not open (`priority > DEAD/2`).
    s.h.q.import_dead(gone);
    let (_, _, _, found) = scan_shallow(&s.h.q, &s.h.env, &history, Some(1_001), SCAN_BATCH, None, 0);
    assert!(found.is_empty());
}

// ------------------------------------------------------------ clear wins

/// v1 `_win(name, **fields)`: searched once at 128M, White to move at +35.
fn win(h: &mut H, eval: i32, visits: i32) -> u64 {
    let p = h.pos();
    let i = h.env.info(p);
    i.visits = visits;
    i.nodes_invested = ONCE;
    i.eval_cp = Some(eval);
    h.env.analysis.insert(p, lines(1, 24, SEARCHED));
    h.env.legal_counts.insert(p, 5);
    p
}

fn save_plan(h: &mut H, keys: Vec<u64>) {
    let plan = SweepPlan { build_id: "b1".into(), keys, ..Default::default() };
    h.apply(Input::Sweep16 { now: h.now, sweep: SweepOp::plan(plan) });
}

/// The keys of the sweep's list as the loader reads them (`sweep.load_plan()`).
fn plan_keys(h: &H) -> Vec<u64> {
    h.q.arm_state().plan.as_ref().map(|p| p.0.keys.clone()).unwrap_or_default()
}

/// `load-clear-wins` over `keys`: `(added, already there, left out)`.
fn load_clear_wins(h: &mut H, keys: &[u64]) -> (usize, usize, usize) {
    let read = read_clear_wins(&h.env, keys);
    match h.apply(Input::BacklogLoadClearWins { now: h.now, rows: read.rows }).output {
        Output::Loaded { added, known } => (added, known, read.left_out),
        o => panic!("{o:?}"),
    }
}

/// test_backlog.py::ClearWins::test_the_loader_keeps_the_sweeps_order_and_is_idempotent
/// (`--limit 3` is the caller's slice of the list)
#[test]
fn the_clear_wins_loader_keeps_the_sweeps_order_and_is_idempotent() {
    let mut h = H::new();
    h.config(|c| {
        c.arm_rates.insert(ARM_SWEEP16.into(), 1000);
    });
    let keys: Vec<u64> = (0..4).map(|_| win(&mut h, 3500, 1)).collect();
    let stale = win(&mut h, 3500, 2);
    save_plan(&mut h, vec![keys[2], stale, keys[0], keys[3], keys[1]]);
    let plan = plan_keys(&h);
    assert_eq!(load_clear_wins(&mut h, &plan[..3]), (2, 0, 1));
    assert_eq!(load_clear_wins(&mut h, &plan), (2, 2, 1));
    assert_eq!(load_clear_wins(&mut h, &plan), (0, 4, 1));
    assert_eq!(listed(&h, CLEAR_WINS), vec![keys[2], keys[0], keys[3], keys[1]]);
    // A batch takes them in that order.
    let Output::Adoption(o) =
        h.apply(Input::BacklogAdopt { now: h.now, account: "moky".into(), backlog: CLEAR_WINS.into(), size: 25 }).output
    else {
        panic!()
    };
    let mut sorted = o.task_ids.clone();
    sorted.sort();
    assert_eq!(o.task_ids, sorted);
    let got: Vec<u64> = o.task_ids.iter().map(|id| h.t(*id).pos).collect();
    assert_eq!(got, vec![keys[2], keys[0], keys[3], keys[1]]);
}

/// test_backlog.py::ClearWinsTiers::test_the_loader_holds_what_is_under_the_floor
/// (the rule part; the page line is the projection's)
#[test]
fn the_clear_wins_loader_holds_what_is_under_the_floor() {
    let mut h = H::new();
    let high = win(&mut h, 3500, 1);
    let low = win(&mut h, 2500, 1);
    save_plan(&mut h, vec![high, low]);
    let plan = plan_keys(&h);
    assert_eq!(load_clear_wins(&mut h, &plan), (2, 0, 0));
    assert_eq!((state_of(&h, CLEAR_WINS, high), state_of(&h, CLEAR_WINS, low)), (ItemState::Open, ItemState::Held));
    let (open, _, _, held) = h.q.backlog_counts()[CLEAR_WINS];
    assert_eq!((open, held), (1, 1));
    // A row already there is left as it is, held or not.
    h.env.info(low).eval_cp = Some(5000);
    assert_eq!(load_clear_wins(&mut h, &plan), (0, 2, 0));
    assert_eq!(state_of(&h, CLEAR_WINS, low), ItemState::Held);
    // Unknown positions and duplicates.
    assert_eq!(load_clear_wins(&mut h, &[999, high, high]), (0, 1, 1));
}

fn tier(h: &mut H, moves: Vec<TierMove>) -> (usize, usize, usize) {
    match h.apply(Input::BacklogTier { now: h.now, moves }).output {
        Output::Tiered { held, opened, dropped } => (held, opened, dropped),
        o => panic!("{o:?}"),
    }
}

fn counts(moves: &[TierMove]) -> (usize, usize, usize) {
    let n = |to: ItemState, from: ItemState| moves.iter().filter(|m| m.to == to && m.from == from).count();
    (n(ItemState::Held, ItemState::Open), n(ItemState::Open, ItemState::Held), n(ItemState::Dropped, ItemState::Held))
}

/// test_backlog.py::ClearWinsTiers::test_tier_clear_wins_moves_rows_by_their_value_now
/// (`--dry-run` = the read without its input)
#[test]
fn tier_clear_wins_moves_rows_by_their_value_now() {
    let mut h = H::new();
    let fell = win(&mut h, 3500, 1);
    let rose = win(&mut h, 2500, 1);
    let gone = win(&mut h, 2500, 1);
    let stays = win(&mut h, 2500, 1);
    assert_eq!(load_clear_wins(&mut h, &[fell, rose, gone, stays]), (4, 0, 0));
    h.env.info(fell).eval_cp = Some(2000);
    h.env.info(rose).eval_cp = Some(4000);
    h.env.info(gone).visits = 2;
    let (moves, read) = tier_clear_wins(&h.q, &h.env, LOAD_CHUNK);
    assert_eq!((read, counts(&moves)), (4, (1, 1, 1)));
    assert_eq!(h.q.backlog_counts()[CLEAR_WINS].3, 3, "a dry run moves nothing");
    // The chunks read the list by id: same moves in steps of one.
    assert_eq!(tier_clear_wins(&h.q, &h.env, 1), (moves.clone(), 4));
    assert_eq!(tier(&mut h, moves), (1, 1, 1));
    let states: Vec<ItemState> = [fell, rose, gone, stays].iter().map(|p| state_of(&h, CLEAR_WINS, *p)).collect();
    assert_eq!(states, vec![ItemState::Held, ItemState::Open, ItemState::Dropped, ItemState::Held]);
    let gone_row = h.q.backlog_items().find(|i| i.pos == gone).unwrap();
    assert_eq!(gone_row.reason, DONE);
    // Run again: nothing moves.
    let (moves, read) = tier_clear_wins(&h.q, &h.env, LOAD_CHUNK);
    assert_eq!((read, moves.len()), (3, 0));
}

/// v1 `tier_clear_wins`: "every write is guarded by the state it read, so a
/// concurrent adoption wins".
#[test]
fn a_tier_move_yields_to_an_adoption() {
    let mut h = H::new();
    let p = win(&mut h, 3500, 1);
    assert_eq!(load_clear_wins(&mut h, &[p]), (1, 0, 0));
    h.env.info(p).eval_cp = Some(2000);
    let (moves, _) = tier_clear_wins(&h.q, &h.env, LOAD_CHUNK);
    assert_eq!(counts(&moves), (1, 0, 0));
    // The value climbs back and the row is adopted before the moves land.
    h.env.info(p).eval_cp = Some(3500);
    h.apply(Input::BacklogAdopt { now: h.now, account: "moky".into(), backlog: CLEAR_WINS.into(), size: 25 });
    assert_eq!(tier(&mut h, moves), (0, 0, 0));
    assert_eq!(state_of(&h, CLEAR_WINS, p), ItemState::Adopted);
    // Only the three moves of the pass, and only on clear wins.
    let lost = h.pos();
    load(&mut h, LOST_LINES, &[lost]);
    let item = h.q.backlog_items().find(|i| i.pos == lost).unwrap().id;
    assert_eq!(tier(&mut h, vec![TierMove { item, from: ItemState::Open, to: ItemState::Held }]), (0, 0, 0));
    assert_eq!(state_of(&h, LOST_LINES, lost), ItemState::Open);
}

// ------------------------------------------------------------ graphs (deep wins tree, best line)

#[derive(Default)]
struct P {
    black: bool,
    status: Option<Status>,
    eval: Option<i16>,
    backed_move: Option<&'static str>,
    visits: i32,
    nodes: u64,
    analysis: Option<Value>,
}

struct G {
    g: MemGraph,
}

impl G {
    fn new() -> G {
        // Id 0 stays unused so ids match the queue harness's (positions from 1).
        let mut g = G { g: MemGraph::new() };
        g.pos(P { status: Some(Status::Draw), ..Default::default() });
        g
    }
    fn pos(&mut self, p: P) -> u64 {
        let mut c = Core::default();
        c.set_status(p.status.unwrap_or(Status::Unknown), Default::default(), Default::default());
        c.set_flag(F_BLACK_TO_MOVE, p.black);
        c.eval_cp = p.eval.unwrap_or(NO_CP);
        c.backed_eval = NO_CP;
        c.backed_move = p.backed_move.map(|m| Move::parse(m).unwrap()).unwrap_or(Move::NONE);
        let fp = Fingerprint::from_hex(&format!("{:024x}", self.g.len() + 1)).unwrap();
        let id = self.g.create(fp, None, c).unwrap();
        let analysis = match p.analysis {
            Some(a) => self.g.put_blob(a.to_string().as_bytes()).unwrap(),
            None => Default::default(),
        };
        self.g.put_ext(id, Ext { visits: p.visits, nodes_invested: p.nodes, analysis, ..Ext::default() }).unwrap();
        id.0
    }
    fn edge(&mut self, parent: u64, mv: &str, child: u64) {
        let mut es = Vec::new();
        self.g.children(PosId(parent), &mut es);
        es.push(Edge { child: PosId(child), mv: Move::parse(mv).unwrap() });
        self.g.set_children(PosId(parent), &es).unwrap();
    }
}

/// COMPLETED searches of `pos`, one per generation below `visits` (v1
/// `DeepWinsLoader._searched`).
fn searched_gens(h: &mut H, pos: u64, visits: i32) {
    for g in 0..visits {
        h.row(B128, |t| {
            t.pos = pos;
            t.generation = g;
            t.state = TState::Completed;
            t.nodes_searched = ONCE;
            t.machine = "m1".into();
        });
    }
}

// ------------------------------------------------------------ deep wins

struct Deep {
    h: H,
    g: G,
    white: u64,
    black: u64,
    mate: u64,
}

/// `DeepWinsLoader.setUp`: white (+30), black (Black to move, -50), mate
/// (+98), small (+10), once (visits 1), closed; each searched `visits` times.
fn deep_setup() -> Deep {
    let mut g = G::new();
    let deep = |g: &mut G, black: bool, eval: i16, visits: i32, status: Option<Status>| {
        g.pos(P { black, eval: Some(eval), visits, nodes: TWICE, status, analysis: Some(lines(1, 24, SEARCHED)), ..Default::default() })
    };
    let white = deep(&mut g, false, 3000, 2, None);
    let black = deep(&mut g, true, -5000, 2, None);
    let mate = deep(&mut g, false, 9800, 2, None);
    let small = deep(&mut g, false, 1000, 2, None);
    let once = deep(&mut g, false, 3000, 1, None);
    let closed = deep(&mut g, false, 3000, 2, Some(Status::WhiteWin));
    let mut h = H::new();
    for (p, v) in [(white, 2), (black, 2), (mate, 2), (small, 2), (once, 1), (closed, 2)] {
        searched_gens(&mut h, p, v);
    }
    Deep { h, g, white, black, mate }
}

/// The scan from `cursor` (None = the top) in steps of `batch`, at most
/// `max_steps`: `(cursor, found)` with later finds winning, as the
/// command's `found.jsonl`.
fn deep_scan(d: &Deep, cursor: Option<u64>, batch: u64, max_steps: Option<usize>, found: &mut BTreeMap<u64, (i32, f64)>) -> u64 {
    let env = GraphEnv::new(&d.g.g);
    let mut cursor = cursor.unwrap_or_else(|| scan_start(&d.h.q));
    let mut steps = 0;
    while cursor > 0 && !max_steps.is_some_and(|m| steps >= m) {
        let s = scan_deep_step(&d.h.q, &env, &[], cursor, batch, 0);
        for f in s.found {
            found.insert(f.pos, (f.value, f.priority));
        }
        cursor = s.next;
        steps += 1;
    }
    cursor
}

/// test_backlog.py::DeepWinsLoader::test_it_resumes_then_loads_the_highest_value_first
/// ::test_dry_run_adds_nothing (the read)
#[test]
fn the_deep_scan_resumes_then_loads_the_highest_value_first() {
    let mut d = deep_setup();
    let mut found = BTreeMap::new();
    let cursor = deep_scan(&d, None, 1, Some(3), &mut found);
    assert_eq!(cursor, d.h.q.max_task_id() + 1 - 3, "stopped after three steps of one id");
    assert!(listed(&d.h, DEEP_WINS).is_empty());
    let cursor = deep_scan(&d, Some(cursor), 2, None, &mut found);
    assert_eq!((cursor, found.len()), (0, 3));
    let keys = order_deep_wins(&found, &[], false);
    assert_eq!(keys, vec![d.mate, d.black, d.white]);
    assert_eq!(load(&mut d.h, DEEP_WINS, &keys), (3, 0));
    assert_eq!(listed(&d.h, DEEP_WINS), vec![d.mate, d.black, d.white]);
    // A fresh scan adds nothing already there.
    let mut again = BTreeMap::new();
    deep_scan(&d, None, SCAN_BATCH, None, &mut again);
    assert_eq!(load(&mut d.h, DEEP_WINS, &order_deep_wins(&again, &[], false)), (0, 3));
    // A tombstone does not qualify (`priority > DEAD/2`).
    d.h.q.import_dead(d.black);
    let mut alive = BTreeMap::new();
    deep_scan(&d, None, SCAN_BATCH, None, &mut alive);
    assert_eq!(order_deep_wins(&alive, &[], false), vec![d.mate, d.white]);
}

/// test_backlog.py::DeepWinsLoader::test_below_mate_leaves_the_mate_band_out
#[test]
fn below_mate_leaves_the_mate_band_out() {
    let mut d = deep_setup();
    let mut found = BTreeMap::new();
    deep_scan(&d, None, SCAN_BATCH, None, &mut found);
    let keys = order_deep_wins(&found, &[], true);
    assert_eq!(load(&mut d.h, DEEP_WINS, &keys), (2, 0));
    assert_eq!(listed(&d.h, DEEP_WINS), vec![d.black, d.white]);
}

/// test_backlog.py::DeepWinsLoader::test_the_tree_comes_first
#[test]
fn the_deep_tree_comes_first() {
    let mut d = deep_setup();
    let root = d.g.pos(P { visits: 1, backed_move: Some("e1e2"), analysis: Some(lines(5, 24, SEARCHED)), ..Default::default() });
    let reply = d.g.pos(P { black: true, visits: 1, analysis: Some(lines(5, 24, SEARCHED)), ..Default::default() });
    d.g.edge(root, "e1e2", reply);
    d.g.edge(reply, "e8e7", d.white);
    let (tree, stats) = walk_deep_tree(&d.g.g, root, None, None);
    assert_eq!((tree.clone(), stats.stopped.as_str()), (vec![d.white], "exhausted"));
    let mut found = BTreeMap::new();
    deep_scan(&d, None, SCAN_BATCH, None, &mut found);
    let keys = order_deep_wins(&found, &tree, false);
    assert_eq!(keys.iter().filter(|k| tree.contains(k)).count(), 1, "tree_first=1");
    load(&mut d.h, DEEP_WINS, &keys);
    assert_eq!(listed(&d.h, DEEP_WINS), vec![d.white, d.mate, d.black]);
}

/// test_backlog.py::DeepWinsLoader::test_the_order_itself
#[test]
fn the_deep_order_itself() {
    let (a, b, c, dd, x) = (1, 2, 3, 4, 99);
    let found: BTreeMap<u64, (i32, f64)> = [(a, (3000, 1.0)), (b, (-4000, 0.0)), (c, (3000, 5.0)), (dd, (9500, 0.0))].into();
    assert_eq!(order_deep_wins(&found, &[], false), vec![dd, b, c, a]);
    assert_eq!(order_deep_wins(&found, &[a, x], false), vec![a, dd, b, c]);
    assert_eq!(order_deep_wins(&found, &[], true), vec![b, c, a]);
    // D3: the last tie by id (v1: by key).
    let tie: BTreeMap<u64, (i32, f64)> = [(7, (3000, 0.0)), (5, (-3000, 0.0))].into();
    assert_eq!(order_deep_wins(&tie, &[], false), vec![5, 7]);
    assert!(deep_tree_match(2, 0, Some(2500)) && !deep_tree_match(2, 0, Some(2499)) && !deep_tree_match(1, 0, Some(9000)));
}

// ------------------------------------------------------------ white's best line

struct Best {
    h: H,
    g: G,
    root: u64,
    reply: u64,
    a: u64,
    b: u64,
    c: u64,
}

/// v1 `_quick(name, depth=12, nodes=QUICK)`.
fn quick(g: &mut G, black: bool, depth: u32, nodes: u64, backed_move: Option<&'static str>) -> u64 {
    g.pos(P { black, visits: 1, backed_move, analysis: Some(lines(5, depth, nodes)), ..Default::default() })
}

/// `BestLineLoader.setUp`: root (White) -best-> reply (Black) -> a, b, c;
/// root -other-> off.
fn best_setup() -> Best {
    let mut g = G::new();
    let root = quick(&mut g, false, 12, SEARCHED, Some("e1e2"));
    let reply = quick(&mut g, true, 12, QUICK, None);
    let off = quick(&mut g, true, 12, QUICK, None);
    let a = quick(&mut g, false, 12, QUICK, None);
    let b = quick(&mut g, false, 12, SEARCHED, None);
    let c = quick(&mut g, false, 8, QUICK, None);
    g.edge(root, "e1e2", reply);
    g.edge(root, "e1d1", off);
    for (mv, child) in [("e8e7", a), ("e8d8", b), ("e8f8", c)] {
        g.edge(reply, mv, child);
    }
    Best { h: H::new(), g, root, reply, a, b, c }
}

/// The checks of the walk's positions in steps of `batch` from `checked`,
/// at most `max_steps`, each step loaded: `(checked, found, added)`.
fn best_check(b: &mut Best, keys: &[u64], mut checked: usize, batch: usize, max_steps: Option<usize>) -> (usize, usize, usize) {
    let (mut found, mut added, mut steps) = (0, 0, 0);
    while checked < keys.len() && !max_steps.is_some_and(|m| steps >= m) {
        let part = &keys[checked..(checked + batch).min(keys.len())];
        let ok = best_line_check(&b.h.q, &GraphEnv::new(&b.g.g), part);
        found += ok.len();
        if !ok.is_empty() {
            added += load(&mut b.h, BEST_LINE, &ok).0;
        }
        checked += part.len();
        steps += 1;
    }
    (checked, found, added)
}

/// test_backlog.py::BestLineLoader::test_it_walks_white_s_best_line_and_loads_in_its_order
/// ::test_dry_run_adds_nothing (the read)
#[test]
fn the_best_line_walk_loads_in_its_order() {
    let mut b = best_setup();
    let (keys, stats) = walk_best_line(&b.g.g, b.root, None, None);
    assert_eq!((keys.len(), stats.plies, stats.stopped.as_str()), (5, 2, "exhausted"), "tree walk: 5 positions");
    assert_eq!(best_check(&mut b, &keys, 0, LOAD_CHUNK, None), (5, 3, 3));
    // Both colours; the shallowest first; the move White does not play and
    // the 128M searches stay out.
    let listed = listed(&b.h, BEST_LINE);
    assert_eq!(listed[0], b.reply);
    let mut set = listed.clone();
    set.sort();
    assert_eq!(set, vec![b.reply, b.a, b.c]);
    // Closed and tombstoned positions are not open.
    let mut b = best_setup();
    let (keys, _) = walk_best_line(&b.g.g, b.root, None, None);
    b.h.q.import_dead(b.a);
    assert_eq!(best_line_check(&b.h.q, &GraphEnv::new(&b.g.g), &keys), vec![b.reply, b.c]);
    // The walk's position budget and ply cap (no deadline, D1).
    let (keys, stats) = walk_best_line(&b.g.g, b.root, Some(2), None);
    assert_eq!((keys, stats.stopped.as_str()), (vec![b.root, b.reply], "max_nodes"));
    let (keys, stats) = walk_best_line(&b.g.g, b.root, None, Some(0));
    assert_eq!((keys, stats.stopped.as_str()), (vec![b.root], "max_plies"));
    assert_eq!(BEST_LINE_MAX_NODES, 5_000_000);
}

/// test_backlog.py::BestLineLoader::test_it_resumes_and_finishes_once (the
/// walk's list is the caller's: a position added to the line after the walk
/// is not seen until it walks again)
#[test]
fn the_best_line_checks_resume_on_the_walked_list() {
    let mut b = best_setup();
    let (keys, _) = walk_best_line(&b.g.g, b.root, None, None);
    let (checked, found, added) = best_check(&mut b, &keys, 0, 2, Some(1));
    assert_eq!((checked, found, added), (2, 1, 1), "stopped at 2/5");
    let later = quick(&mut b.g, false, 12, QUICK, None);
    b.g.edge(b.reply, "e8d7", later);
    let (checked, more, added_more) = best_check(&mut b, &keys, checked, 2, None);
    assert_eq!((checked, found + more, added + added_more), (5, 3, 3));
    assert!(!listed(&b.h, BEST_LINE).contains(&later));
    let (keys, _) = walk_best_line(&b.g.g, b.root, None, None);
    assert_eq!(best_check(&mut b, &keys, 0, 2, None), (6, 4, 1), "found=4 added=1 already=3");
}

/// test_backlog.py::BestLineLoader::test_the_sweep_walk_is_unchanged
#[test]
fn the_sweep_walk_is_unchanged() {
    let b = best_setup();
    let mut levels: Vec<Vec<u64>> = Vec::new();
    let (found, _) = walk_strategy_tree_by(
        &b.g.g,
        b.root,
        TREE_MAX_NODES,
        TREE_MAX_PLIES,
        |v, n, value| searched_once(v, n) && favoured_value(true, value),
        |l| levels.push(l.to_vec()),
    );
    assert_eq!(found, walk_strategy_tree(&b.g.g, b.root, TREE_MAX_NODES, TREE_MAX_PLIES).0);
    assert_eq!(levels[0], vec![b.root]);
    assert_eq!(levels[1], vec![b.reply]);
    let mut third = levels[2].clone();
    third.sort();
    assert_eq!(third, vec![b.a, b.b, b.c]);
}

// ------------------------------------------------------------ reset_backlog_state

/// COMPLETED 128M searches on fresh positions without a showcase: the walks
/// read them and buy nothing.
fn completed(h: &mut H, n: usize) {
    for _ in 0..n {
        h.row(B128, |t| {
            t.state = TState::Completed;
            t.nodes_searched = SEARCHED;
            t.machine = "m1".into();
        });
    }
}

fn walk(h: &mut H, arm: WalkArm, scan: usize) {
    let mut step = WalkStep::new(&h.q, arm, vec![]);
    step.scan = scan;
    h.apply(Input::HistoryWalk { now: h.now, step });
}

/// test_idle_repair.py::BacklogStateTests::test_resetting_forgets_the_file
/// test_autosolve.py::BacklogStateTests::test_resetting_forgets_the_file
/// (the writer state, and a restart's replay of the log, forget it too)
#[test]
fn resetting_forgets_where_the_walk_stands() {
    let mut h = H::new();
    completed(&mut h, 7);
    walk(&mut h, WalkArm::Repair, 3);
    walk(&mut h, WalkArm::Autosolve, 3);
    let top = h.q.max_task_id();
    assert_eq!((h.q.arm_state().repair_cursor, h.q.arm_state().autosolve_cursor), (Some(top - 2), Some(top - 2)));
    let snapshot = h.q.snapshot();
    let a = h.apply(Input::ResetBacklogState { now: h.now, arm: WalkArm::Repair });
    assert_eq!(a.output, Output::Ok);
    assert_eq!(a.deltas.len(), 1);
    assert_eq!(h.q.arm_state().repair_cursor, None);
    assert_eq!(h.q.arm_state().autosolve_cursor, Some(top - 2), "one file per walk");
    assert_eq!(h.q.walk_window(WalkArm::Repair, 2_000).0, top + 1, "the next step starts from the newest search");
    // A restart: the snapshot before, then the logged fact.
    let mut restarted = QueueState::restore(&snapshot).unwrap();
    av2_queue::fact::replay(&mut restarted, [&av2_queue::fact::record(&Input::ResetBacklogState { now: h.now, arm: WalkArm::Repair }, &a)])
        .unwrap();
    assert_eq!(restarted.digest(), h.q.digest());
    // The other walk, and a reset with nothing to forget logs nothing.
    h.apply(Input::ResetBacklogState { now: h.now, arm: WalkArm::Autosolve });
    assert_eq!(h.q.arm_state().autosolve_cursor, None);
    let again = h.apply(Input::ResetBacklogState { now: h.now, arm: WalkArm::Autosolve });
    assert!(again.deltas.is_empty());
    // The walk starts over: the newest three again.
    walk(&mut h, WalkArm::Repair, 3);
    assert_eq!(h.q.arm_state().repair_cursor, Some(top - 2));
}

// ------------------------------------------------------------ the scheduled refill (backlog_refill)

/// The refill's reads and writes over the queue harness: the queue copy is a
/// clone, the graph the harness's environment (or a `MemGraph`), every input
/// through `H::apply`.
struct HIo<'a> {
    h: &'a mut H,
    graph: Option<&'a MemGraph>,
    hold: Option<String>,
    quick: Vec<u64>,
    last: Vec<u64>,
    checkpoints: usize,
}

impl<'a> HIo<'a> {
    fn new(h: &'a mut H) -> HIo<'a> {
        HIo { h, graph: None, hold: None, quick: Vec::new(), last: Vec::new(), checkpoints: 0 }
    }
}

impl RefillIo for HIo<'_> {
    fn queue(&mut self) -> Result<QueueState, String> {
        Ok(self.h.q.clone())
    }
    fn read(&mut self, f: &mut dyn FnMut(&dyn QueueEnv)) {
        match self.graph {
            Some(g) => f(&GraphEnv::new(g)),
            None => f(&self.h.env),
        }
    }
    fn graph(&mut self, f: &mut dyn FnMut(&dyn GraphRead)) {
        if let Some(g) = self.graph {
            f(g);
        }
    }
    fn quick(&mut self) -> std::collections::HashSet<u64> {
        self.quick.iter().copied().collect()
    }

    fn last(&mut self) -> Vec<(u32, u64)> {
        (0..).zip(self.last.iter().copied()).filter(|(_, pos)| *pos != 0).collect()
    }
    fn history(&mut self, _floor: u64, _cursor: u64) -> Result<Vec<HistoryRow>, String> {
        Ok(Vec::new())
    }
    fn submit(&mut self, input: Input) -> Result<Output, String> {
        Ok(self.h.apply(input).output)
    }
    fn now(&self) -> Ms {
        self.h.now
    }
    fn hold(&self) -> Option<String> {
        self.hold.clone()
    }
    fn checkpoint(&mut self, _state: &RefillState) {
        self.checkpoints += 1;
    }
}

fn refill_run(h: &mut H, cfg: &RefillConfig, state: &mut RefillState) -> refill::RefillReport {
    refill::run(cfg, state, &mut HIo::new(h)).unwrap()
}

/// The held clear wins whose value climbed to the floor come back OPEN on the
/// next run (the tier pass), the rest as `tier_clear_wins` moves them; a dry
/// run counts the same moves and writes nothing.
#[test]
fn the_refill_opens_the_held_clear_wins_that_climbed() {
    let mut h = H::new();
    let fell = win(&mut h, 3500, 1);
    let rose = win(&mut h, 2500, 1);
    let gone = win(&mut h, 2500, 1);
    let stays = win(&mut h, 2500, 1);
    assert_eq!(load_clear_wins(&mut h, &[fell, rose, gone, stays]), (4, 0, 0));
    let (open, _, _, held) = h.q.backlog_counts()[CLEAR_WINS];
    assert_eq!((open, held), (1, 3));
    h.env.info(fell).eval_cp = Some(2000);
    h.env.info(rose).eval_cp = Some(4000);
    h.env.info(gone).visits = 2;

    let cfg = RefillConfig::default();
    let mut state = RefillState::default();
    let mut copy = state.clone();
    let dry = refill_run(&mut h, &RefillConfig { dry_run: true, ..cfg.clone() }, &mut copy);
    assert_eq!((dry.tier_read, dry.tier_held, dry.tier_opened, dry.tier_dropped, dry.written), (4, 1, 1, 1, 3));
    assert_eq!(h.q.backlog_counts()[CLEAR_WINS].3, 3, "a dry run moves nothing");

    let rep = refill_run(&mut h, &cfg, &mut state);
    assert_eq!((rep.tier_held, rep.tier_opened, rep.tier_dropped, rep.stopped.clone()), (1, 1, 1, None));
    assert_eq!(state_of(&h, CLEAR_WINS, rose), ItemState::Open);
    assert_eq!(state_of(&h, CLEAR_WINS, fell), ItemState::Held);
    assert_eq!(state_of(&h, CLEAR_WINS, gone), ItemState::Dropped);
    assert_eq!(state_of(&h, CLEAR_WINS, stays), ItemState::Held);
    // The OPEN row is what the box offers: a batch adopts it.
    let Output::Adoption(o) =
        h.apply(Input::BacklogAdopt { now: h.now, account: "moky".into(), backlog: CLEAR_WINS.into(), size: 25 }).output
    else {
        panic!()
    };
    assert_eq!(o.task_ids.iter().map(|id| h.t(*id).pos).collect::<Vec<_>>(), vec![rose]);
    // The next run moves nothing.
    let rep = refill_run(&mut h, &cfg, &mut state);
    assert_eq!((rep.tier_read, rep.written), (2, 0));
}

/// The per-run cap and the holds (quiet window, stopping): the run stops
/// before the input that would pass them, and the next run goes on.
#[test]
fn the_refill_keeps_its_cap_and_its_holds() {
    let mut h = H::new();
    let ps: Vec<u64> = (0..3).map(|_| win(&mut h, 2500, 1)).collect();
    load_clear_wins(&mut h, &ps);
    for &p in &ps {
        h.env.info(p).eval_cp = Some(4000);
    }
    let mut state = RefillState::default();
    // A hold sends nothing.
    let mut io = HIo::new(&mut h);
    io.hold = Some("quiet window".into());
    let rep = refill::run(&RefillConfig::default(), &mut state, &mut io).unwrap();
    assert_eq!((rep.written, rep.stopped.as_deref()), (0, Some("quiet window")));
    assert_eq!(h.q.backlog_counts()[CLEAR_WINS].0, 0);
    // A cap of one row, one row per input: one move per run.
    let cfg = RefillConfig { max_writes: 1, chunk: 1, ..Default::default() };
    let rep = refill_run(&mut h, &cfg, &mut state);
    assert_eq!((rep.tier_opened, rep.stopped.as_deref()), (1, Some("cap")));
    assert_eq!(h.q.backlog_counts()[CLEAR_WINS].0, 1);
    refill_run(&mut h, &cfg, &mut state);
    refill_run(&mut h, &cfg, &mut state);
    assert_eq!(h.q.backlog_counts()[CLEAR_WINS].0, 3);
}

/// The sweep's list is loaded once per build (`load-clear-wins`), a key
/// under the floor added held.
#[test]
fn the_refill_loads_the_sweep_list_once_per_build() {
    let mut h = H::new();
    let high = win(&mut h, 3500, 1);
    let low = win(&mut h, 2500, 1);
    save_plan(&mut h, vec![high, low]);
    let mut state = RefillState::default();
    let rep = refill_run(&mut h, &RefillConfig::default(), &mut state);
    assert_eq!((rep.plan_read, rep.plan_added), (2, 2));
    assert_eq!((state_of(&h, CLEAR_WINS, high), state_of(&h, CLEAR_WINS, low)), (ItemState::Open, ItemState::Held));
    assert_eq!(state.clear_wins_plan.as_deref(), Some("b1"));
    let rep = refill_run(&mut h, &RefillConfig::default(), &mut state);
    assert_eq!(rep.plan_read, 0, "the same build is not read again");
}

/// The shallow scan adds the shallow showcases OPEN, in laps: the first lap
/// reads every search, the next one only the searches since.
#[test]
fn the_refill_scans_the_shallow_showcases_in_laps() {
    let mut s = shallow_setup();
    let top = s.h.q.max_task_id();
    let cfg = RefillConfig { batch: 2, ..Default::default() };
    let mut state = RefillState::default();
    let mut io = HIo::new(&mut s.h);
    let rep = refill::run(&cfg, &mut state, &mut io).unwrap();
    assert!(io.checkpoints >= 4, "a checkpoint after every step");
    assert_eq!((rep.shallow_steps, rep.shallow_read, rep.shallow_added, rep.shallow_laps), (4, 4, 1, 1));
    assert_eq!(listed(&s.h, SHALLOW), vec![s.shallow]);
    assert_eq!(state_of(&s.h, SHALLOW, s.shallow), ItemState::Open);
    assert_eq!((state.shallow.done_below, state.shallow.top), (top + 1, None));

    // Nothing new: no step.
    let rep = refill_run(&mut s.h, &cfg, &mut state);
    assert_eq!((rep.shallow_steps, rep.shallow_added), (0, 0));

    // A new shallow search: the next lap reads it, and only it.
    let fresh = s.h.pos();
    s.h.env.info(fresh).visits = 1;
    s.h.env.analysis.insert(fresh, lines(5, 15, SEARCHED));
    s.h.row(B128, |t| {
        t.pos = fresh;
        t.state = TState::Completed;
        t.nodes_searched = SEARCHED;
        t.machine = "m1".into();
    });
    let rep = refill_run(&mut s.h, &cfg, &mut state);
    assert_eq!((rep.shallow_steps, rep.shallow_read, rep.shallow_added, rep.shallow_laps), (1, 1, 1, 2));
    assert_eq!(listed(&s.h, SHALLOW), vec![s.shallow, fresh]);
    assert_eq!(state_of(&s.h, SHALLOW, fresh), ItemState::Open);

    // A step budget cuts a lap; the next run resumes it.
    let mut s = shallow_setup();
    let mut state = RefillState::default();
    let cut = RefillConfig { batch: 1, scan_steps: 2, ..Default::default() };
    let rep = refill_run(&mut s.h, &cut, &mut state);
    assert_eq!((rep.shallow_steps, rep.shallow_laps), (2, 0));
    assert!(state.shallow.top.is_some());
    while state.shallow.top.is_some() {
        refill_run(&mut s.h, &cut, &mut state);
    }
    assert_eq!(listed(&s.h, SHALLOW), vec![s.shallow]);
}

/// The deep scan keeps its finds until the lap reaches the oldest search,
/// then loads them OPEN, the highest value first (`load-deep-wins`).
#[test]
fn the_refill_loads_the_deep_wins_when_the_lap_ends() {
    let mut d = deep_setup();
    let cfg = RefillConfig { batch: 1, scan_steps: 3, ..Default::default() };
    let mut state = RefillState::default();
    let run = |d: &mut Deep, state: &mut RefillState| {
        let mut io = HIo { graph: Some(&d.g.g), ..HIo::new(&mut d.h) };
        refill::run(&cfg, state, &mut io).unwrap()
    };
    let rep = run(&mut d, &mut state);
    assert_eq!((rep.deep_steps, rep.deep_added, rep.deep_laps), (3, 0, 0));
    assert!(listed(&d.h, DEEP_WINS).is_empty(), "nothing loaded before the lap ends");
    let mut added = 0;
    while state.deep.laps == 0 {
        added += run(&mut d, &mut state).deep_added;
    }
    assert_eq!(added, 3);
    assert_eq!(listed(&d.h, DEEP_WINS), vec![d.mate, d.black, d.white]);
    for p in [d.mate, d.black, d.white] {
        assert_eq!(state_of(&d.h, DEEP_WINS, p), ItemState::Open);
    }
    assert!(state.deep_found.is_empty() && state.deep_pending.is_empty());
    // The state survives a round trip through its file.
    let back: RefillState = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
    assert_eq!(back, state);
}

// ------------------------------------------------------------ the replies that hold evals back (held)

/// Three positions with Black to move that White's best moves reach:
/// `near` (searched, its best reply searched, two replies not), `far` (the
/// same shape, reached by a reply 100 worse for Black) and `new` (never
/// searched).  `root` (White) -best-> `fork` (Black) -> three White
/// positions, each -best-> one of them.
struct HeldTree {
    g: G,
    root: u64,
    near: [u64; 2],
    far: [u64; 2],
    new: u64,
}

fn held_position(g: &mut G, value: i16) -> (u64, [u64; 2]) {
    // The last line of its search says `value`; the best reply known, +100 on it.
    let analysis = json!([
        {"move": "e8d8", "eval_cp": value - 20, "pv": ["e8d8"]},
        {"move": "e8d7", "eval_cp": value, "pv": ["e8d7"]},
    ]);
    let p = g.pos(P { black: true, eval: Some(value - 20), visits: 1, nodes: ONCE, analysis: Some(analysis), ..Default::default() });
    let mut c = g.g.core(PosId(p));
    c.backed_eval = value;
    c.best_move = Move::parse("e8d8").unwrap();
    c.set_flag(av2_model::record::F_EXPANDED, true);
    g.g.put_core(PosId(p), c).unwrap();
    let liked = g.pos(P { eval: Some(value + 100), visits: 1, nodes: ONCE, ..Default::default() });
    let missing = [g.pos(P::default()), g.pos(P::default())];
    for (mv, child) in [("e8d8", liked), ("e8e7", missing[0]), ("e8f7", missing[1])] {
        g.edge(p, mv, child);
    }
    (p, missing)
}

fn held_tree() -> HeldTree {
    let mut g = G::new();
    let root = g.pos(P { backed_move: Some("e1e2"), visits: 1, nodes: ONCE, ..Default::default() });
    let fork = g.pos(P { black: true, visits: 1, nodes: ONCE, ..Default::default() });
    g.edge(root, "e1e2", fork);
    // A move White does not play leads to a held position that is not listed.
    let off = held_position(&mut g, 700).0;
    g.edge(root, "e1d1", off);
    let (far, far_missing) = held_position(&mut g, 600);
    let (near, near_missing) = held_position(&mut g, 500);
    let new = g.pos(P { black: true, eval: Some(550), ..Default::default() });
    let mut c = g.g.core(PosId(new));
    c.backed_eval = 550;
    g.g.put_core(PosId(new), c).unwrap();
    let answer = g.pos(P { eval: Some(900), visits: 1, nodes: ONCE, ..Default::default() });
    g.edge(new, "e8d8", answer);
    for (mv, value, target) in [("e8d8", 600, far), ("e8e7", 500, near), ("e8f7", 550, new)] {
        let w = g.pos(P { eval: Some(value), backed_move: Some("e1e2"), visits: 1, nodes: ONCE, ..Default::default() });
        g.edge(fork, mv, w);
        g.edge(w, "e1e2", target);
    }
    HeldTree { g, root, near: near_missing, far: far_missing, new }
}

fn held_run(h: &mut H, g: &MemGraph, cfg: &RefillConfig, state: &mut RefillState) -> refill::RefillReport {
    held_run_quick(h, g, cfg, state, &[])
}

fn held_run_quick(h: &mut H, g: &MemGraph, cfg: &RefillConfig, state: &mut RefillState, quick: &[u64]) -> refill::RefillReport {
    held_run_with(h, g, cfg, state, quick, &[])
}

fn held_run_with(
    h: &mut H,
    g: &MemGraph,
    cfg: &RefillConfig,
    state: &mut RefillState,
    quick: &[u64],
    last: &[u64],
) -> refill::RefillReport {
    // The queue's own reads (adoption) see the same positions.
    for id in 0..g.len() {
        let (c, x) = (g.core(PosId(id)), g.ext(PosId(id)).unwrap_or_default());
        h.env.add(id);
        let i = h.env.info(id);
        (i.status, i.visits) = (c.status(), x.visits);
    }
    let mut io = HIo { graph: Some(g), quick: quick.to_vec(), last: last.to_vec(), ..HIo::new(h) };
    refill::run(cfg, state, &mut io).unwrap()
}

/// The list: where Black lost least first, then the positions nobody
/// searched; a batch takes it in that order, as plain first searches at 64M.
#[test]
fn the_held_list_offers_the_replies_that_free_an_eval() {
    let t = held_tree();
    let mut h = H::new();
    let cfg = RefillConfig { held_root: Some(t.root), ..Default::default() };
    let mut state = RefillState::default();
    let dry = held_run(&mut h, &t.g.g, &RefillConfig { dry_run: true, ..cfg.clone() }, &mut state.clone());
    assert_eq!((dry.held_positions, dry.held_listed, dry.held_written), (3, 5, 5));
    assert_eq!(h.q.backlog_counts()[HELD_REPLIES].0, 0, "a dry run writes nothing");
    let rep = held_run(&mut h, &t.g.g, &cfg, &mut state);
    assert_eq!((rep.held_positions, rep.held_listed, rep.held_written, rep.held_gone), (3, 5, 5, 0));
    let Output::Adoption(o) =
        h.apply(Input::BacklogAdopt { now: h.now, account: "eclipsia".into(), backlog: HELD_REPLIES.into(), size: 25 }).output
    else {
        panic!()
    };
    let tasks: Vec<_> = o.task_ids.iter().map(|id| h.t(*id).clone()).collect();
    let order = [&t.near[..], &t.far[..], &[t.new]].concat();
    assert_eq!(tasks.iter().map(|t| t.pos).collect::<Vec<_>>(), order);
    assert!(tasks.iter().all(|t| t.budget == B64 && t.arm == HELD_REPLIES_ARM && t.source == Source::User));
    h.q.check_invariants().unwrap();
    // The next walk waits for its hour.
    assert_eq!(held_run(&mut h, &t.g.g, &cfg, &mut state).held_walked, 0);
}

/// A position a short search solved goes to the front, also when the list
/// has it already; without the file every row goes back to its place.
#[test]
fn the_held_list_offers_the_quick_mates_first() {
    let t = held_tree();
    let mut h = H::new();
    let cfg = RefillConfig { held_root: Some(t.root), held_every: 1, ..Default::default() };
    let mut state = RefillState::default();
    held_run(&mut h, &t.g.g, &cfg, &mut state);
    let quick = [t.new, t.far[1], 999_999];
    let mut moved = |h: &mut H, quick: &[u64]| {
        h.now += 1;
        let rep = held_run_quick(h, &t.g.g, &cfg, &mut state, quick);
        assert_eq!((rep.held_listed, rep.held_gone), (5, 0));
        rep.held_written
    };
    assert_eq!(moved(&mut h, &quick), 2, "two rows move");
    assert_eq!(moved(&mut h, &quick), 0, "they are there already");
    assert_eq!(moved(&mut h, &[]), 2, "and back");
    assert_eq!(moved(&mut h, &quick), 2);
    let adopt = Input::BacklogAdopt { now: h.now, account: "max".into(), backlog: HELD_REPLIES.into(), size: 25 };
    let Output::Adoption(o) = h.apply(adopt).output else { panic!() };
    let got: Vec<u64> = o.task_ids.iter().map(|id| h.t(*id).pos).collect();
    // The two of `near` lost nothing, so they share the first place.
    assert_eq!(got.len(), 5);
    assert!(got[..4].contains(&t.new) && got[..4].contains(&t.far[1]), "{got:?}");
    assert_eq!(got[4], t.far[0], "the last is the plain one where Black lost most");
}

/// The last open replies of positions elsewhere come after the list's own, in
/// their order, each once; a quick mate among them goes to the front too, and
/// without them their rows leave.
#[test]
fn the_held_list_ends_with_the_last_open_replies() {
    let mut t = held_tree();
    let more: Vec<u64> = (0..3).map(|_| t.g.pos(P { eval: Some(900), ..Default::default() })).collect();
    let mut h = H::new();
    let cfg = RefillConfig { held_root: Some(t.root), held_every: 1, ..Default::default() };
    let mut state = RefillState::default();
    let last = [more[2], t.near[0], more[0], more[1]];
    let rep = held_run_with(&mut h, &t.g.g, &cfg, &mut state, &[more[1]], &last);
    assert_eq!((rep.held_listed, rep.held_last, rep.held_written), (8, 3, 8));
    h.now += 1;
    assert_eq!(held_run_with(&mut h, &t.g.g, &cfg, &mut state, &[more[1]], &last).held_written, 0);
    let adopt = Input::BacklogAdopt { now: h.now, account: "max".into(), backlog: HELD_REPLIES.into(), size: 25 };
    let Output::Adoption(o) = h.apply(adopt).output else { panic!() };
    let got: Vec<u64> = o.task_ids.iter().map(|id| h.t(*id).pos).collect();
    assert_eq!(got.len(), 8);
    assert!(got[..3].contains(&more[1]), "the quick mate is with the first: {got:?}");
    assert_eq!(got[5..], [t.new, more[2], more[0]]);
    // Without the file they leave the list.
    let mut h = H::new();
    let mut state = RefillState::default();
    held_run_with(&mut h, &t.g.g, &cfg, &mut state, &[], &last);
    h.now += 1;
    assert_eq!(held_run(&mut h, &t.g.g, &cfg, &mut state).held_gone, 3);
}

/// A last open reply that leaves the file's list does not move those after it;
/// and the held list is written whole, whatever the main lines wrote before.
#[test]
fn the_held_list_is_written_once() {
    let mut t = held_tree();
    let more: Vec<u64> = (0..30).map(|_| t.g.pos(P { eval: Some(900), ..Default::default() })).collect();
    let mut h = H::new();
    let cfg = RefillConfig { held_root: Some(t.root), held_every: 1, ..Default::default() };
    let mut state = RefillState::default();
    held_run_with(&mut h, &t.g.g, &cfg, &mut state, &[], &more);
    // The first one is done (0: the file's place is kept, the position is not there).
    let left: Vec<u64> = [0].into_iter().chain(more[1..].iter().copied()).collect();
    h.now += 1;
    let rep = held_run_with(&mut h, &t.g.g, &cfg, &mut state, &[], &left);
    assert_eq!((rep.held_last, rep.held_written, rep.held_gone), (29, 0, 1));
    // Room for 5 + 30 rows in all, and 5 of the main lines go first.
    let m = main_tree();
    let mut h = H::new();
    let mut state = RefillState::default();
    let cfg = RefillConfig { held_root: Some(m.root), held_every: HOUR, main_every: HOUR, main_total: 150, max_writes: 5, chunk: 1, ..cfg };
    let mut io = HIo { graph: Some(&m.g.g), last: vec![m.quiet, m.wide, m.blank], ..HIo::new(&mut h) };
    let rep = refill::run(&cfg, &mut state, &mut io).unwrap();
    assert_eq!((rep.main_written, rep.held_last, rep.held_written, rep.stopped.as_deref()), (5, 3, rep.held_listed, None));
    assert!(state.held_at == h.now && state.main_at == h.now, "both lists are whole");
}

/// Max, 30-Dec-2026: a last open reply that White wins by what the site shows
/// gets one more search, at 64M; any other searched one is done.
#[test]
fn a_shown_win_gets_a_second_search() {
    let mut t = held_tree();
    let mut at = |black, value, visits| t.g.pos(P { black, eval: Some(value), visits, nodes: ONCE, ..Default::default() });
    let win = at(false, 9_491, 1);
    let others = [at(false, 8_999, 1), at(false, 9_997, 2), at(true, 9_997, 1)];
    let mut h = H::new();
    let cfg = RefillConfig { held_root: Some(t.root), held_every: 1, ..Default::default() };
    let mut state = RefillState::default();
    let last = [others[0], win, others[1], others[2]];
    held_run_with(&mut h, &t.g.g, &cfg, &mut state, &[], &last);
    for p in [win, others[0], others[1], others[2]] {
        let (c, i) = (t.g.g.core(PosId(p)), h.env.info(p));
        (i.eval_cp, i.backed_eval, i.white_to_move) = (Some(c.eval_cp.into()), None, !c.black_to_move());
    }
    let adopt = Input::BacklogAdopt { now: h.now, account: "max".into(), backlog: HELD_REPLIES.into(), size: 25 };
    let Output::Adoption(o) = h.apply(adopt).output else { panic!() };
    let got: Vec<_> = o.task_ids.iter().map(|id| h.t(*id).clone()).collect();
    assert_eq!(got.len(), 6, "the five of the list and the win");
    let task = got.iter().find(|t| t.pos == win).expect("the win is searched again");
    assert_eq!((task.budget, task.generation), (B64, 1));
    assert!(others.iter().all(|&p| state_of(&h, HELD_REPLIES, p) == ItemState::Dropped));
    h.q.check_invariants().unwrap();
}

/// Made again: a searched reply leaves the list, one whose request was
/// withdrawn comes back, and a row only moves when its place changed.
#[test]
fn the_held_list_follows_the_tree() {
    let mut t = held_tree();
    let mut h = H::new();
    let cfg = RefillConfig { held_root: Some(t.root), ..Default::default() };
    let mut state = RefillState::default();
    held_run(&mut h, &t.g.g, &cfg, &mut state);
    h.now += cfg.held_every;
    let rep = held_run(&mut h, &t.g.g, &cfg, &mut state);
    assert_eq!((rep.held_listed, rep.written), (5, 0), "nothing changed");
    // Both replies of `near` get a search: its eval is free.
    for p in t.near {
        let id = PosId(p);
        let (mut c, mut x) = (t.g.g.core(id), t.g.g.ext(id).unwrap());
        c.eval_cp = 650;
        (x.visits, x.nodes_invested) = (1, ONCE);
        t.g.g.put_core(id, c).unwrap();
        t.g.g.put_ext(id, x).unwrap();
    }
    h.now += cfg.held_every;
    let rep = held_run(&mut h, &t.g.g, &cfg, &mut state);
    assert_eq!((rep.held_listed, rep.held_written, rep.held_gone), (3, 0, 2));
    assert!(t.near.iter().all(|&p| state_of(&h, HELD_REPLIES, p) == ItemState::Dropped));
    // A withdrawn request: the reply is offered again, a waiting one is not.
    let adopt = Input::BacklogAdopt { now: h.now, account: "eclipsia".into(), backlog: HELD_REPLIES.into(), size: 25 };
    let Output::Adoption(o) = h.apply(adopt).output else { panic!() };
    assert_eq!(o.adopted, 3);
    let withdrawn = h.t(o.task_ids[0]).pos;
    h.apply(Input::Withdraw { now: h.now, account: "eclipsia".into(), task: o.task_ids[0] });
    h.now += cfg.held_every;
    let rep = held_run(&mut h, &t.g.g, &cfg, &mut state);
    assert_eq!((rep.held_listed, rep.held_written), (3, 1));
    assert_eq!(state_of(&h, HELD_REPLIES, withdrawn), ItemState::Open);
    h.q.check_invariants().unwrap();
    assert_eq!(QueueState::restore(&h.q.snapshot()).unwrap().digest(), h.q.digest());
}

// ------------------------------------------------------------ the main lines that end in an eval of the old net

/// White at `root` (new net) with `best`, `near` 40 worse and `far` 160
/// worse, all searched by the old net.  After `best` (its search shows 300 and
/// 440) Black has `quiet` (300), `wide` (440), `bad` (460) and `blank` (no
/// eval), never searched, `done` (330, new net) and `old` (320, old net); each
/// of these two has a best move and one 10 worse, never searched.  After
/// `near` (260 and 380) Black has `low` (260), `high` (380) and `none`.
struct MainTree {
    g: G,
    root: u64,
    best: u64,
    quiet: u64,
    wide: u64,
    blank: u64,
    after_old: u64,
    low: u64,
    high: u64,
    none: u64,
}

fn new_net(g: &mut G, pos: u64, eval: i16) {
    let mut c = g.g.core(PosId(pos));
    c.set_eval(eval, true);
    g.g.put_core(PosId(pos), c).unwrap();
}

fn main_tree() -> MainTree {
    let mut g = G::new();
    let seen = |eval: i16, black: bool| P { eval: Some(eval), black, visits: 1, nodes: ONCE, ..Default::default() };
    let fresh = |eval: i16, black: bool| P { eval: Some(eval), black, ..Default::default() };
    let shown = |first: i16, last: i16| {
        Some(json!([
            {"move": "e8d8", "eval_cp": first, "pv": ["e8d8"], "_budget": ADOPT_BUDGET},
            {"move": "e8d7", "eval_cp": last, "pv": ["e8d7"], "_budget": ADOPT_BUDGET},
        ]))
    };
    let root = g.pos(seen(300, false));
    let best = g.pos(P { analysis: shown(300, 440), ..seen(300, true) });
    let near = g.pos(P { analysis: shown(260, 380), ..seen(260, true) });
    let far = g.pos(P { analysis: shown(140, 150), ..seen(140, true) });
    for (mv, child) in [("e1e2", best), ("e1d1", near), ("e1f1", far)] {
        g.edge(root, mv, child);
    }
    let (quiet, wide, bad) = (g.pos(fresh(300, false)), g.pos(fresh(440, false)), g.pos(fresh(460, false)));
    let (blank, won) = (g.pos(P::default()), g.pos(P { status: Some(Status::WhiteWin), ..Default::default() }));
    let (done, old) = (g.pos(seen(330, false)), g.pos(seen(320, false)));
    for (mv, child) in [("e8d8", quiet), ("e8d7", wide), ("e8e7", bad), ("e8f7", blank), ("e8f8", won), ("h7h6", done), ("h7h5", old)] {
        g.edge(best, mv, child);
    }
    let mut below = Vec::new();
    for (parent, eval) in [(done, 330), (old, 320)] {
        for (mv, eval) in [("a2a3", eval), ("a2a4", eval - 10)] {
            let child = g.pos(fresh(eval, true));
            g.edge(parent, mv, child);
            below.push(child);
        }
    }
    let (low, high, none) = (g.pos(fresh(260, false)), g.pos(fresh(380, false)), g.pos(P::default()));
    for (mv, child) in [("e8d8", low), ("e8d7", high), ("e8e7", none)] {
        g.edge(near, mv, child);
    }
    new_net(&mut g, root, 300);
    new_net(&mut g, done, 330);
    MainTree { g, root, best, quiet, wide, blank, after_old: below[2], low, high, none }
}

fn main_run(h: &mut H, g: &MemGraph, cfg: &RefillConfig, state: &mut RefillState) -> refill::RefillReport {
    for id in 0..g.len() {
        let env = GraphEnv::new(g);
        *h.env.info(id) = env.pos(id);
        if let Some(a) = env.analysis(id) {
            h.env.analysis.insert(id, a);
        }
    }
    refill::run(cfg, state, &mut HIo { graph: Some(g), ..HIo::new(h) }).unwrap()
}

fn main_open(h: &H) -> Vec<u64> {
    let mut v: Vec<u64> = listed(h, MAIN_LINES).into_iter().filter(|&p| state_of(h, MAIN_LINES, p) == ItemState::Open).collect();
    v.sort();
    v
}

/// The moves nobody searched under the evals of the old net, as long as both
/// sides together gave away no more than the limit; the best lines first.
#[test]
fn the_main_lines_list_the_moves_nobody_searched() {
    let t = main_tree();
    let mut h = H::new();
    let mut state = RefillState::default();
    let off = RefillConfig { held_root: Some(t.root), held_every: 0, ..Default::default() };
    assert_eq!(main_run(&mut h, &t.g.g, &off, &mut state).main_walked, 0, "off unless it is asked for");
    let cfg = RefillConfig { main_every: HOUR, main_total: 150, ..off };
    let dry = main_run(&mut h, &t.g.g, &RefillConfig { dry_run: true, ..cfg.clone() }, &mut state.clone());
    assert_eq!((dry.main_listed, dry.main_written, main_open(&h).len()), (5, 5, 0), "a dry run writes nothing");
    let rep = main_run(&mut h, &t.g.g, &cfg, &mut state);
    assert_eq!((rep.main_walked, rep.main_old, rep.main_absent), (5, 3, 1), "`far` is over the limit");
    assert_eq!((rep.main_listed, rep.main_written, rep.main_gone), (5, 5, 0));
    // `blank` counts as 441; after `near` only `low` still fits: 40 + 120 is too much.
    assert_eq!(main_open(&h), [t.quiet, t.wide, t.blank, t.after_old, t.low]);
    let adopt = Input::BacklogAdopt { now: h.now, account: "wolfie".into(), backlog: MAIN_LINES.into(), size: 25 };
    let Output::Adoption(o) = h.apply(adopt).output else { panic!() };
    let tasks: Vec<_> = o.task_ids.iter().map(|id| h.t(*id).clone()).collect();
    assert_eq!(tasks.iter().take(3).map(|t| t.pos).collect::<Vec<_>>(), [t.quiet, t.after_old, t.low], "least given away first");
    assert_eq!(tasks.len(), 5);
    assert!(tasks.iter().all(|t| t.budget == B64 && t.arm == MAIN_LINES_ARM && t.source == Source::User));
    assert_eq!(main_run(&mut h, &t.g.g, &cfg, &mut state).main_walked, 0, "the next walk waits for its hour");
    h.now += HOUR;
    assert_eq!(main_run(&mut h, &t.g.g, &cfg, &mut state).main_written, 0, "what waits in the queue is not listed again");
    h.q.check_invariants().unwrap();
    assert_eq!(QueueState::restore(&h.q.snapshot()).unwrap().digest(), h.q.digest());
}

/// The server searches the list itself: a few of its best rows wait at a time,
/// for a machine on House first or one that no request keeps busy; people can
/// still take the others, or one of those.
#[test]
fn the_server_takes_from_the_main_lines_itself() {
    let t = main_tree();
    let mut h = H::new();
    let mut state = RefillState::default();
    let cfg = RefillConfig { held_root: Some(t.root), held_every: 0, main_every: HOUR, main_total: 150, ..Default::default() };
    main_run(&mut h, &t.g.g, &cfg, &mut state);
    let house = |h: &mut H, lists: &[&str], cap: usize| {
        let input = Input::BacklogHouse { now: h.now, lists: lists.iter().map(|l| l.to_string()).collect(), cap };
        let Output::Adoption(o) = h.apply(input).output else { panic!() };
        o
    };
    assert_eq!(house(&mut h, &[], 9).adopted, 0);
    assert_eq!(house(&mut h, &["lost-lines", "nothing"], 9).adopted, 0, "only the lists of a walk");
    let first = house(&mut h, &[HELD_REPLIES, MAIN_LINES], 3);
    let tasks: Vec<_> = first.task_ids.iter().map(|id| h.t(*id).clone()).collect();
    assert_eq!(tasks.iter().map(|t| t.pos).collect::<Vec<_>>(), [t.quiet, t.after_old, t.low], "an empty list is passed over");
    assert!(tasks.iter().all(|t| t.source == Source::Fill && t.requested_by.is_empty() && t.budget == B64 && t.arm == MAIN_LINES_ARM));
    let full = house(&mut h, &[MAIN_LINES], 3);
    assert_eq!((full.adopted, full.dropped), (0, 0), "three wait already");
    // A request goes first on an ordinary machine.
    let asked = h.user("stranger", B128);
    assert_eq!(h.lease("me", "home#1"), Some(asked));
    let ran = h.lease("me", "home#2").expect("then one of the server's");
    assert!(first.task_ids.contains(&ran));
    assert_eq!(house(&mut h, &[MAIN_LINES], 3).adopted, 1, "one is running, so there is room for one");
    // People take what is left.
    let adopt = Input::BacklogAdopt { now: h.now, account: "wolfie".into(), backlog: MAIN_LINES.into(), size: 25 };
    let Output::Adoption(o) = h.apply(adopt).output else { panic!() };
    assert_eq!(o.adopted, 1);
    assert!(main_open(&h).is_empty());
    h.now += HOUR;
    assert_eq!(main_run(&mut h, &t.g.g, &cfg, &mut state).main_written, 0, "what waits is not listed again");
    h.q.check_invariants().unwrap();
    assert_eq!(QueueState::restore(&h.q.snapshot()).unwrap().digest(), h.q.digest());
}

/// What was searched, closed or asked for meanwhile is not queued.
#[test]
fn the_server_takes_only_what_is_still_needed() {
    let mut t = main_tree();
    let mut h = H::new();
    let cfg = RefillConfig { held_root: Some(t.root), held_every: 0, main_every: HOUR, main_total: 150, ..Default::default() };
    main_run(&mut h, &t.g.g, &cfg, &mut RefillState::default());
    let mut x = t.g.g.ext(PosId(t.quiet)).unwrap();
    x.visits = 1;
    t.g.g.put_ext(PosId(t.quiet), x).unwrap();
    main_run(&mut h, &t.g.g, &RefillConfig { main_every: 0, ..cfg }, &mut RefillState::default());
    h.env.close(t.low, Status::WhiteWin);
    h.row(B64, |r| (r.pos, r.requested_by, r.source) = (t.wide, "ana".into(), Source::User));
    let Output::Adoption(o) = h.apply(Input::BacklogHouse { now: h.now, lists: vec![MAIN_LINES.into()], cap: 100 }).output else {
        panic!()
    };
    assert_eq!((o.adopted, o.dropped), (2, 3));
    assert_eq!(o.task_ids.iter().map(|id| h.t(*id).pos).collect::<Vec<_>>(), [t.after_old, t.blank]);
    h.q.check_invariants().unwrap();
}

/// Only the best moves are in the list; the others come up as it empties.
#[test]
fn the_main_lines_list_is_short() {
    let t = main_tree();
    let mut h = H::new();
    let mut state = RefillState::default();
    let cfg =
        RefillConfig { held_root: Some(t.root), held_every: 0, main_every: HOUR, main_total: 150, main_rows: 2, ..Default::default() };
    let rep = main_run(&mut h, &t.g.g, &cfg, &mut state);
    assert_eq!((rep.main_found, rep.main_listed), (5, 2));
    assert_eq!(main_open(&h), [t.quiet, t.after_old]);
    let mut x = t.g.g.ext(PosId(t.quiet)).unwrap();
    x.visits = 1;
    let mut g = t.g;
    g.g.put_ext(PosId(t.quiet), x).unwrap();
    h.now += HOUR;
    main_run(&mut h, &g.g, &cfg, &mut state);
    assert_eq!(main_open(&h), [t.after_old, t.low]);
}

/// Many rows with the same place, and room for some of them: the list keeps
/// those it has, in whatever order the next walk meets them.
#[test]
fn the_main_lines_keep_the_rows_they_have() {
    let mut g = G::new();
    let root = g.pos(P { black: true, eval: Some(500), visits: 1, nodes: ONCE, ..Default::default() });
    let mut reply = |mv: &str, eval: i16| {
        let p = g.pos(P { eval: Some(eval), ..Default::default() });
        g.edge(root, mv, p);
        p
    };
    // The walk meets these two first; they are 60 worse for Black at first.
    let others = [reply("e8d7", 560), reply("e8d8", 560)];
    let listed = [reply("e8e7", 500), reply("e8f7", 500)];
    let mut h = H::new();
    let mut state = RefillState::default();
    let cfg = RefillConfig { held_root: Some(root), held_every: 0, main_every: HOUR, main_total: 150, main_rows: 2, ..Default::default() };
    main_run(&mut h, &g.g, &cfg, &mut state);
    assert_eq!(main_open(&h), listed);
    for p in others {
        let mut c = g.g.core(PosId(p));
        c.eval_cp = 500;
        g.g.put_core(PosId(p), c).unwrap();
    }
    h.now += HOUR;
    let rep = main_run(&mut h, &g.g, &cfg, &mut state);
    assert_eq!((rep.main_found, rep.main_written, rep.main_gone), (4, 0, 0), "the same place for all four");
    assert_eq!(main_open(&h), listed);
}

/// A higher limit lists more, and what was listed stays.
#[test]
fn a_higher_limit_adds_lines() {
    let t = main_tree();
    let mut h = H::new();
    let mut state = RefillState::default();
    let cfg = RefillConfig { held_root: Some(t.root), held_every: 0, main_every: HOUR, main_total: 0, ..Default::default() };
    main_run(&mut h, &t.g.g, &cfg, &mut state);
    assert_eq!(main_open(&h), [t.quiet], "only the best line");
    h.now += HOUR;
    let rep = main_run(&mut h, &t.g.g, &RefillConfig { main_total: 161, ..cfg }, &mut state);
    assert_eq!((rep.main_gone, main_open(&h).len()), (0, 8), "with `bad`, `high` and `none`");
}

/// It fills itself again: a new eval that drops brings the lines that are now
/// the best ones, and takes away those that are not.
#[test]
fn the_main_lines_follow_the_evals() {
    let mut t = main_tree();
    let mut h = H::new();
    let mut state = RefillState::default();
    let cfg = RefillConfig { held_root: Some(t.root), held_every: 0, main_every: HOUR, main_total: 150, ..Default::default() };
    main_run(&mut h, &t.g.g, &cfg, &mut state);
    // The new net searches `best`: 100 lower, so White now plays `near`.
    new_net(&mut t.g, t.best, 200);
    h.now += HOUR;
    let rep = main_run(&mut h, &t.g.g, &cfg, &mut state);
    assert_eq!(main_open(&h), [t.after_old, t.low, t.high, t.none], "nothing right after a search of the new net");
    assert_eq!((rep.main_written, rep.main_gone), (4, 3), "`low` and `after_old` moved, `high` and `none` are new");
    // Somebody searches `low` meanwhile: it is not searched again.
    let mut x = t.g.g.ext(PosId(t.low)).unwrap();
    x.visits = 1;
    t.g.g.put_ext(PosId(t.low), x).unwrap();
    main_run(&mut h, &t.g.g, &RefillConfig { main_every: 0, ..cfg.clone() }, &mut state);
    let adopt = Input::BacklogAdopt { now: h.now, account: "wolfie".into(), backlog: MAIN_LINES.into(), size: 25 };
    let Output::Adoption(o) = h.apply(adopt).output else { panic!() };
    assert_eq!((o.adopted, o.dropped), (3, 1));
    h.now += HOUR;
    assert_eq!(main_run(&mut h, &t.g.g, &cfg, &mut state).main_written, 0);
    h.q.check_invariants().unwrap();
}
