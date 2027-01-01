//! Mate lines and the bounded exhaustive proof (rules MPV-1.1, MPV-1.2,
//! MPV-2.1, MPV-2.2), `atomicdb/logic.py` line by line, with one change the
//! owner decided (D1): the wall-clock `deadline` of v1 becomes a [`Steps`]
//! budget that counts work, so the same input always gives the same answer.
//!
//! A *step* is one position entered by the proof (v1's `visited`, counted
//! on entry, root included) or one ply walked by [`verify_mate_pv`] /
//! [`walk_pv`].  Where v1 asks `time.monotonic() >= deadline`, the port asks
//! [`Steps::exhausted`]; where v1 does work, the port spends.  `Steps::unlimited()`
//! is v1 with `deadline=None`.

use crate::{Result, apply_move, canonical_fen, immediate_end, legal_moves, terminal_status};
use av2_model::Status;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// The shared work budget that replaces v1's monotonic deadline (D1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Steps {
    left: u64,
    spent: u64,
}

impl Steps {
    pub fn new(steps: u64) -> Steps {
        Steps { left: steps, spent: 0 }
    }
    /// v1 with `deadline=None`.
    pub fn unlimited() -> Steps {
        Steps::new(u64::MAX)
    }
    /// v1's `deadline is not None and monotonic() >= deadline`.
    #[inline]
    pub fn exhausted(&self) -> bool {
        self.left == 0
    }
    #[inline]
    pub fn spend(&mut self) {
        if self.left != u64::MAX {
            self.left = self.left.saturating_sub(1);
        }
        self.spent += 1;
    }
    /// `n` calls of [`Steps::spend`] at once.
    #[inline]
    pub fn spend_n(&mut self, n: u64) {
        if self.left != u64::MAX {
            self.left = self.left.saturating_sub(n);
        }
        self.spent += n;
    }
    pub fn left(&self) -> u64 {
        self.left
    }
    pub fn spent(&self) -> u64 {
        self.spent
    }
}

/// `logic.verify_mate_pv`: the PV is legal ply by ply, never repeats a
/// position (canonical FEN), no position before its end is terminal, and the
/// end is terminal and won by `winner_white`.  An empty PV judges the root.
pub fn verify_mate_pv(root_fen: &str, pv: &[&str], winner_white: bool, steps: &mut Steps) -> Result<bool> {
    let mut fen = canonical_fen(root_fen);
    let mut seen = HashSet::new();
    seen.insert(fen.clone());
    for uci in pv {
        if steps.exhausted() {
            return Ok(false);
        }
        steps.spend();
        if terminal_status(&fen)?.is_some() {
            return Ok(false);
        }
        if !legal_moves(&fen)?.iter().any(|m| m == uci) {
            return Ok(false);
        }
        fen = apply_move(&fen, uci)?;
        if !seen.insert(fen.clone()) {
            return Ok(false);
        }
    }
    if steps.exhausted() {
        return Ok(false);
    }
    steps.spend();
    let want = if winner_white { Status::WhiteWin } else { Status::BlackWin };
    Ok(terminal_status(&fen)? == Some(want))
}

/// `logic.walk_pv`: the canonical positions of a PV, `[root, after 1 ply,
/// ...]`, with `verify_mate_pv`'s per-ply checks; says nothing of the end.
pub fn walk_pv(root_fen: &str, pv: &[&str], steps: &mut Steps) -> Result<Option<Vec<String>>> {
    let mut fen = canonical_fen(root_fen);
    let mut fens = vec![fen.clone()];
    let mut seen = HashSet::new();
    seen.insert(fen.clone());
    for uci in pv {
        if steps.exhausted() {
            return Ok(None);
        }
        steps.spend();
        if terminal_status(&fen)?.is_some() {
            return Ok(None);
        }
        if !legal_moves(&fen)?.iter().any(|m| m == uci) {
            return Ok(None);
        }
        fen = apply_move(&fen, uci)?;
        if !seen.insert(fen.clone()) {
            return Ok(None);
        }
        fens.push(fen.clone());
    }
    Ok(Some(fens))
}

/// The verdict of [`prove_forced_mate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Proven,
    NoMate,
    Inconclusive,
}

impl Verdict {
    pub fn v1(self) -> &'static str {
        match self {
            Verdict::Proven => "PROVEN",
            Verdict::NoMate => "NO_MATE",
            Verdict::Inconclusive => "INCONCLUSIVE",
        }
    }
}

/// What a proof returns: the verdict, the worst reversible run of the proven
/// strategy (MPV-2.2, only for `Proven`), and the positions it entered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Proof {
    pub verdict: Verdict,
    pub worst_run: Option<u32>,
    pub visited: u64,
}

struct Exhausted;

/// What the proof asks the movegen about a node, remembered for the rest of
/// the proof.  Like v1's process memo (MPV-2.3) it never changes an answer
/// or a count: it only stops asking the same question twice.
///
/// `Node`: the legal moves and the terminal flag, asked of every position
/// entered, and the result of a terminal one.  `Kids`: the canonical child of
/// every move and whether it resets the fifty-move counter, asked only of
/// positions the search expands (not of leaves at the horizon), with one
/// library call (`pf::children`: one fresh position per child, exactly
/// `get_fen(fen, [move])`).
///
/// Every field is a function of the FEN alone (the library is deterministic
/// and keeps no state between calls).
#[derive(Clone, Copy)]
struct Node {
    moves_empty: bool,
    terminal: bool,
    /// `terminal_status(fen)` when `terminal` (asked at once: the search asks
    /// it right after entering a terminal node, and nothing else in between).
    status: Option<Status>,
}

impl Node {
    fn compute(fen: &str) -> Result<Node> {
        // `moves = legal_moves(fen)`: only its emptiness is read.
        let moves_empty = !crate::pf::has_legal_move(fen)?;
        // `not moves or _immediate_end(fen)`: the flag is only asked when
        // there are moves.
        let terminal = moves_empty || immediate_end(fen)?;
        let status = if terminal { terminal_status(fen)? } else { None };
        Ok(Node { moves_empty, terminal, status })
    }
}

/// A position of the proof, by number: the memo interns every canonical FEN
/// once, so a child list is a list of numbers and the path a flag per
/// position (a long proof enters tens of thousands of positions: keeping a
/// string per child and per path entry made it allocate hundreds of
/// megabytes, which threads paid for together on the shared heap).
type Id = u32;

/// The children of an expanded position, movegen order.
struct Kids {
    /// The moves' UCI strings, concatenated; kid `i` ends at `kids[i].end`.
    moves: String,
    kids: Vec<Kid>,
}

#[derive(Clone, Copy)]
struct Kid {
    child: Id,
    end: u16,
    zeroing: bool,
}

impl Kids {
    fn len(&self) -> usize {
        self.kids.len()
    }
    fn mv(&self, i: usize) -> &str {
        let start = if i == 0 { 0 } else { self.kids[i - 1].end as usize };
        &self.moves[start..self.kids[i].end as usize]
    }
}

/// The proof's memo: the positions it met, by [`Id`].
#[derive(Default)]
struct Memo {
    ids: HashMap<Rc<str>, Id>,
    fens: Vec<Rc<str>>,
    nodes: Vec<Option<Node>>,
    kids: Vec<Option<Rc<Kids>>>,
    on_path: Vec<bool>,
    /// Scratch for canonicalising children.
    buf: String,
}

impl Memo {
    fn intern(&mut self, fen: &str) -> Id {
        if let Some(&id) = self.ids.get(fen) {
            return id;
        }
        let id = self.fens.len() as Id;
        let rc: Rc<str> = Rc::from(fen);
        self.ids.insert(rc.clone(), id);
        self.fens.push(rc);
        self.nodes.push(None);
        self.kids.push(None);
        self.on_path.push(false);
        id
    }

    fn node(&mut self, id: Id) -> Result<Node> {
        if let Some(n) = self.nodes[id as usize] {
            return Ok(n);
        }
        let n = Node::compute(&self.fens[id as usize])?;
        self.nodes[id as usize] = Some(n);
        Ok(n)
    }

    /// `fens[id]` is canonical (the root is canonicalised, children come from
    /// `canonical_fen`), so the raw child's halfmove field is v1's
    /// `is_zeroing(fen, move)`.
    fn kids(&mut self, id: Id) -> Result<Rc<Kids>> {
        if let Some(k) = &self.kids[id as usize] {
            return Ok(k.clone());
        }
        let fen = self.fens[id as usize].clone();
        // The shim's buffer is borrowed until the next library call, and
        // `canonical_fen` calls the library only for a FEN that declares an
        // en-passant square: those children are canonicalised afterwards.
        let mut moves = String::new();
        let mut kids: Vec<Kid> = Vec::new();
        let mut later: Vec<(usize, String)> = Vec::new();
        let mut buf = std::mem::take(&mut self.buf);
        let r = crate::pf::children_with(&fen, |uci, after| {
            moves.push_str(uci);
            // The library writes six fields with one space between them.
            let space = |from: usize| after[from..].find(' ').map_or(after.len(), |i| from + i);
            let ep = space(space(space(0) + 1) + 1) + 1;
            let ep_end = space(ep);
            let zeroing = after.get(ep_end + 1..space(ep_end + 1)) == Some("0");
            // Interning asks nothing of the library.
            let child = if &after[ep..ep_end] == "-" {
                // `canonical_fen`: the first four fields, counters `0 1`.
                buf.clear();
                buf.push_str(&after[..ep_end]);
                buf.push_str(" 0 1");
                debug_assert_eq!(buf, canonical_fen(after));
                self.intern(&buf)
            } else {
                later.push((kids.len(), after.to_string()));
                0
            };
            kids.push(Kid { child, end: moves.len() as u16, zeroing });
        });
        self.buf = buf;
        r?;
        for (i, after) in later {
            kids[i].child = self.intern(&canonical_fen(&after));
        }
        let k = Rc::new(Kids { moves, kids });
        self.kids[id as usize] = Some(k.clone());
        Ok(k)
    }
}

// ------------------------------------------------------------- bounded maps

/// A map bounded in bytes with two generations (an approximate LRU): new and
/// promoted entries go into `cur`; when `cur` holds half the cap, `old` is
/// dropped and `cur` becomes `old`.  A hit in `old` moves the entry back.
///
/// The generation dropped by a flip is left in `trash` for the caller to free
/// after releasing the shard's lock.
struct GenMap<K, V> {
    cur: HashMap<K, (V, usize)>,
    old: HashMap<K, (V, usize)>,
    bytes: usize,
    old_bytes: usize,
    cap: usize,
    trash: Option<HashMap<K, (V, usize)>>,
}

impl<K: std::hash::Hash + Eq, V: Clone> GenMap<K, V> {
    fn new(cap: usize) -> Self {
        GenMap { cur: HashMap::new(), old: HashMap::new(), bytes: 0, old_bytes: 0, cap, trash: None }
    }

    fn get<Q>(&mut self, k: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        if let Some((v, _)) = self.cur.get(k) {
            return Some(v.clone());
        }
        let (key, (v, size)) = self.old.remove_entry(k)?;
        self.old_bytes -= size;
        self.insert(key, v.clone(), size);
        Some(v)
    }

    fn insert(&mut self, k: K, v: V, size: usize) {
        if self.cap == 0 || size > self.cap / 2 {
            return;
        }
        if self.bytes + size > self.cap / 2 {
            let dropped = std::mem::replace(&mut self.old, std::mem::take(&mut self.cur));
            self.trash = Some(dropped);
            self.old_bytes = self.bytes;
            self.bytes = 0;
        }
        if let Some((_, s)) = self.cur.insert(k, (v, size)) {
            self.bytes -= s;
        }
        self.bytes += size;
    }

    fn len(&self) -> usize {
        self.cur.len() + self.old.len()
    }
}

const SHARDS: usize = 64;

fn shard_of<Q: std::hash::Hash + ?Sized>(k: &Q) -> usize {
    use std::hash::{BuildHasher, BuildHasherDefault};
    let h = BuildHasherDefault::<std::collections::hash_map::DefaultHasher>::default().hash_one(k);
    (h >> 58) as usize % SHARDS
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // A panic while a shard was held leaves complete entries behind: every
    // insert is one `HashMap::insert` of a finished value.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A shard operation, then the dropped generation (if any) freed after the
/// lock is released.
fn with_shard<K, V, T>(m: &Mutex<GenMap<K, V>>, f: impl FnOnce(&mut GenMap<K, V>) -> T) -> T {
    let (r, trash) = {
        let mut g = lock(m);
        let r = f(&mut g);
        (r, g.trash.take())
    };
    drop(trash);
    r
}

// ------------------------------------------------------------- the search

struct Search<'a> {
    winner: Status,
    winner_white: bool,
    budget_positions: u64,
    visited: u64,
    track_run: bool,
    steps: &'a mut Steps,
    /// The positions met, the path (`Memo::on_path`) included.
    memo: Memo,
}

enum Fail {
    Exhausted,
    Chess(crate::ChessError),
}

impl From<crate::ChessError> for Fail {
    fn from(e: crate::ChessError) -> Self {
        Fail::Chess(e)
    }
}
impl From<Exhausted> for Fail {
    fn from(_: Exhausted) -> Self {
        Fail::Exhausted
    }
}

impl Search<'_> {
    /// `(proved, worst_run)`; the run means something only when proved.
    fn search(&mut self, node: Id, plies_left: u32, hint: &[&str], run: u32) -> std::result::Result<(bool, u32), Fail> {
        if self.visited >= self.budget_positions || self.steps.exhausted() {
            return Err(Exhausted.into());
        }
        self.visited += 1;
        self.steps.spend();

        let n = self.memo.node(node)?;
        debug_assert!(!n.moves_empty || n.terminal);
        if n.terminal {
            return Ok((n.status == Some(self.winner), run));
        }
        if plies_left == 0 {
            return Ok((false, run));
        }
        let n = self.memo.kids(node)?;
        // Movegen order, with the hinted move moved to the front.
        let hinted = hint.first().copied();
        // (On the stack for any real position: one allocation less per node.)
        let len = n.len();
        let mut order_buf = [0u16; 128];
        let mut order_vec = Vec::new();
        let order: &mut [u16] = if len <= order_buf.len() {
            &mut order_buf[..len]
        } else {
            order_vec.resize(len, 0);
            &mut order_vec
        };
        for (k, o) in order.iter_mut().enumerate() {
            *o = k as u16;
        }
        if let Some(h) = hinted
            && let Some(i) = (0..len).position(|i| n.mv(i) == h)
        {
            // `order.remove(i); order.insert(0, i)`.
            order[..=i].rotate_right(1);
        }
        let winner_to_move = (self.memo.fens[node as usize].split_whitespace().nth(1) == Some("w")) == self.winner_white;
        if winner_to_move {
            for &i in order.iter() {
                let i = i as usize;
                let (mv, kid) = (n.mv(i), n.kids[i]);
                if self.memo.on_path[kid.child as usize] {
                    continue;
                }
                let child_hint: &[&str] = if Some(mv) == hinted { &hint[1..] } else { &[] };
                let child_run = if self.track_run && kid.zeroing { 0 } else { run + 1 };
                self.memo.on_path[kid.child as usize] = true;
                let r = self.search(kid.child, plies_left - 1, child_hint, child_run);
                self.memo.on_path[kid.child as usize] = false;
                let (proved, worst) = r?;
                if proved {
                    return Ok((true, run.max(worst)));
                }
            }
            return Ok((false, run));
        }
        let mut worst_here = run;
        for &i in order.iter() {
            let i = i as usize;
            let (mv, kid) = (n.mv(i), n.kids[i]);
            if self.memo.on_path[kid.child as usize] {
                return Ok((false, run));
            }
            let child_hint: &[&str] = if Some(mv) == hinted { &hint[1..] } else { &[] };
            let child_run = if self.track_run && kid.zeroing { 0 } else { run + 1 };
            self.memo.on_path[kid.child as usize] = true;
            let r = self.search(kid.child, plies_left - 1, child_hint, child_run);
            self.memo.on_path[kid.child as usize] = false;
            let (proved, worst) = r?;
            if !proved {
                return Ok((false, run));
            }
            if self.track_run {
                worst_here = worst_here.max(worst);
            }
        }
        Ok((true, worst_here))
    }
}

/// v1's default `budget_positions`.
pub const PROOF_BUDGET_POSITIONS: u64 = 200_000;

#[allow(clippy::too_many_arguments)]
fn run_search(
    root: &str,
    winner_white: bool,
    max_plies: u32,
    budget_positions: u64,
    hint: &[&str],
    track_run: bool,
    steps: &mut Steps,
) -> Result<Proof> {
    let mut s = Search {
        winner: if winner_white { Status::WhiteWin } else { Status::BlackWin },
        winner_white,
        budget_positions,
        visited: 0,
        track_run,
        steps,
        memo: Memo::default(),
    };
    let root = s.memo.intern(root);
    s.memo.on_path[root as usize] = true;
    let r = s.search(root, max_plies, hint, 0);
    let visited = s.visited;
    match r {
        Ok((true, worst)) => Ok(Proof { verdict: Verdict::Proven, worst_run: track_run.then_some(worst), visited }),
        Ok((false, _)) => Ok(Proof { verdict: Verdict::NoMate, worst_run: None, visited }),
        Err(Fail::Exhausted) => Ok(Proof { verdict: Verdict::Inconclusive, worst_run: None, visited }),
        Err(Fail::Chess(e)) => Err(e),
    }
}

/// `logic.prove_forced_mate` (MPV-2.1) with `return_run` (MPV-2.2) when
/// `track_run`.  Depth-first AND/OR search, movegen order after the hint, no
/// transposition table, a repetition on the branch fails the branch.
///
/// (A transposition table that skipped subtrees would change how many
/// positions a proof enters, so how many steps it spends, and so the verdicts
/// at the edge of the budget: it is not used.  Sub-results are reused only
/// as the movegen's answers, in the proof's memo; whole outcomes are
/// remembered by [`ProofCache`].)
pub fn prove_forced_mate(
    fen: &str,
    winner_white: bool,
    max_plies: u32,
    budget_positions: u64,
    hint: &[&str],
    track_run: bool,
    steps: &mut Steps,
) -> Result<Proof> {
    run_search(&canonical_fen(fen), winner_white, max_plies, budget_positions, hint, track_run, steps)
}

// ------------------------------------------------------------- outcomes

/// What is known of one proof (`ProofKey`), whatever the budget it was run
/// with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// The search finishes after entering `visited` positions, with this
    /// answer (`Proven` with its run, or `NoMate`).
    Done { verdict: Verdict, worst_run: Option<u32>, visited: u64 },
    /// The search needs to enter more than this many positions.
    Exceeds(u64),
}

/// Everything a proof's course depends on, besides its budget.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ProofKey {
    /// The canonical root.
    root: Box<str>,
    /// The hint's moves, space-separated.
    hint: Box<str>,
    winner_white: bool,
    max_plies: u32,
    budget_positions: u64,
    track_run: bool,
}

impl ProofKey {
    fn bytes(&self) -> usize {
        self.root.len() + self.hint.len() + 128
    }
}

/// The answer of a proof run with the budget `steps` and `budget_positions`
/// (the search stops when it is about to enter a position past `limit =
/// min(budget_positions, steps.left())`), given what is known of it; `None`
/// when that is not enough to tell.
///
/// The search is a pure function of its key (same positions entered, in the
/// same order, whatever the budget), and the budget is only checked on entry:
/// a search that finishes after `V` entries finishes the same way under any
/// limit `>= V` and spends `V`; under a smaller limit it enters exactly
/// `limit` positions, spends them and is INCONCLUSIVE.
fn answer(o: Outcome, budget_positions: u64, steps: &mut Steps) -> Option<Proof> {
    let limit = budget_positions.min(steps.left());
    let inconclusive = |steps: &mut Steps| {
        steps.spend_n(limit);
        Proof { verdict: Verdict::Inconclusive, worst_run: None, visited: limit }
    };
    match o {
        Outcome::Done { verdict, worst_run, visited } if visited <= limit => {
            steps.spend_n(visited);
            Some(Proof { verdict, worst_run, visited })
        }
        Outcome::Done { .. } => Some(inconclusive(steps)),
        Outcome::Exceeds(n) if limit <= n => Some(inconclusive(steps)),
        Outcome::Exceeds(_) => None,
    }
}

/// Counters of a [`ProofCache`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProofCacheStats {
    /// Proofs asked of the cache.
    pub proofs: u64,
    /// Answered from a stored outcome (no search).
    pub hits: u64,
    /// Searched.
    pub misses: u64,
    /// Positions the searches entered.
    pub searched: u64,
    /// Of those, positions entered past the caller's own limit (the
    /// `ceiling` extension: the price of answering later callers with a
    /// larger budget).
    pub extended: u64,
    /// Outcomes held, and their approximate bytes.
    pub outcomes: usize,
    pub outcome_bytes: usize,
}

/// Remembered proofs (MPV-2.1 outcomes), bounded in bytes.
///
/// [`ProofCache::prove`] returns exactly what [`prove_forced_mate`] returns
/// for the same arguments, and spends exactly the same steps, whether the
/// outcome was stored or not: a stored outcome is the course of a search,
/// which does not depend on the budget (see `answer`).  A search the cache
/// does run goes up to `max(caller's limit, min(budget_positions,
/// ceiling))` positions, so that its outcome also answers later callers with
/// a larger budget (the landings' budgets differ by the steps their earlier
/// checks spent); the caller is still answered under its own limit.
pub struct ProofCache {
    shards: Box<[Mutex<GenMap<ProofKey, Outcome>>]>,
    ceiling: u64,
    proofs: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    searched: AtomicU64,
    extended: AtomicU64,
}

/// Bump when the search, or what an outcome means, changes: files written
/// under another version are not loaded.
pub const PROOF_CACHE_FORMAT: u32 = 1;
const MAGIC: &[u8; 8] = b"AV2PROOF";

impl ProofCache {
    /// `outcome_bytes` for the outcomes (0 = keep nothing), `ceiling` as
    /// above (0 = search only to the caller's limit).
    pub fn new(outcome_bytes: usize, ceiling: u64) -> ProofCache {
        let cap = outcome_bytes / SHARDS;
        ProofCache {
            shards: (0..SHARDS).map(|_| Mutex::new(GenMap::new(cap))).collect(),
            ceiling,
            proofs: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            searched: AtomicU64::new(0),
            extended: AtomicU64::new(0),
        }
    }

    /// [`prove_forced_mate`], remembered.
    #[allow(clippy::too_many_arguments)]
    pub fn prove(
        &self,
        fen: &str,
        winner_white: bool,
        max_plies: u32,
        budget_positions: u64,
        hint: &[&str],
        track_run: bool,
        steps: &mut Steps,
    ) -> Result<Proof> {
        self.proofs.fetch_add(1, Ordering::Relaxed);
        let root = canonical_fen(fen);
        let key = ProofKey { root: root.into(), hint: hint.join(" ").into(), winner_white, max_plies, budget_positions, track_run };
        let shard = &self.shards[shard_of(&key)];
        let known = with_shard(shard, |g| g.get(&key));
        if let Some(o) = known
            && let Some(p) = answer(o, budget_positions, steps)
        {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(p);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let limit = budget_positions.min(steps.left());
        let run_to = limit.max(budget_positions.min(self.ceiling));
        let p = run_search(&key.root, winner_white, max_plies, run_to, hint, track_run, &mut Steps::unlimited())?;
        let o = match p.verdict {
            Verdict::Inconclusive => Outcome::Exceeds(run_to),
            verdict => Outcome::Done { verdict, worst_run: p.worst_run, visited: p.visited },
        };
        self.searched.fetch_add(p.visited, Ordering::Relaxed);
        self.extended.fetch_add(p.visited.saturating_sub(limit), Ordering::Relaxed);
        // Keep the most telling fact when another thread stored one meanwhile
        // (both are true of the same search).
        with_shard(shard, |g| {
            let keep = match (g.get(&key), o) {
                (Some(Outcome::Done { .. }), _) => None,
                (Some(Outcome::Exceeds(m)), Outcome::Exceeds(n)) => Some(Outcome::Exceeds(m.max(n))),
                _ => Some(o),
            };
            if let Some(keep) = keep {
                let size = key.bytes();
                g.insert(key, keep, size);
            }
        });
        Ok(answer(o, budget_positions, steps).expect("a search to the caller's limit answers it"))
    }

    pub fn stats(&self) -> ProofCacheStats {
        let (mut outcomes, mut outcome_bytes) = (0, 0);
        for s in self.shards.iter() {
            let g = lock(s);
            outcomes += g.len();
            outcome_bytes += g.bytes + g.old_bytes;
        }
        ProofCacheStats {
            proofs: self.proofs.load(Ordering::Relaxed),
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            searched: self.searched.load(Ordering::Relaxed),
            extended: self.extended.load(Ordering::Relaxed),
            outcomes,
            outcome_bytes,
        }
    }

    /// Write the outcomes (derived data: losing the file only costs the
    /// searches again).  The header names [`PROOF_CACHE_FORMAT`] and the
    /// chess library's banner.
    pub fn save(&self, w: &mut impl std::io::Write) -> std::io::Result<usize> {
        fn put_str(w: &mut impl std::io::Write, s: &str) -> std::io::Result<()> {
            w.write_all(&(s.len() as u32).to_le_bytes())?;
            w.write_all(s.as_bytes())
        }
        w.write_all(MAGIC)?;
        w.write_all(&PROOF_CACHE_FORMAT.to_le_bytes())?;
        put_str(w, &crate::pf::info())?;
        let mut n = 0;
        for s in self.shards.iter() {
            let g = lock(s);
            for (k, (o, _)) in g.old.iter().chain(g.cur.iter()) {
                let (kind, verdict, run, count) = match *o {
                    Outcome::Done { verdict, worst_run, visited } => {
                        (0u8, if verdict == Verdict::Proven { 1u8 } else { 0 }, worst_run.unwrap_or(u32::MAX), visited)
                    }
                    Outcome::Exceeds(m) => (1, 0, u32::MAX, m),
                };
                w.write_all(&[kind, verdict, k.winner_white as u8, k.track_run as u8])?;
                w.write_all(&k.max_plies.to_le_bytes())?;
                w.write_all(&k.budget_positions.to_le_bytes())?;
                w.write_all(&run.to_le_bytes())?;
                w.write_all(&count.to_le_bytes())?;
                put_str(w, &k.root)?;
                put_str(w, &k.hint)?;
                n += 1;
            }
        }
        Ok(n)
    }

    /// Read outcomes written by [`ProofCache::save`]: `Ok(None)` when the
    /// file was written by another format or library build (nothing is
    /// loaded), else the number of outcomes added.
    pub fn load(&self, r: &mut impl std::io::Read) -> std::io::Result<Option<usize>> {
        fn get<const N: usize>(r: &mut impl std::io::Read) -> std::io::Result<[u8; N]> {
            let mut b = [0u8; N];
            r.read_exact(&mut b)?;
            Ok(b)
        }
        fn get_str(r: &mut impl std::io::Read) -> std::io::Result<String> {
            let n = u32::from_le_bytes(get::<4>(r)?) as usize;
            if n > 1 << 20 {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "string too long"));
            }
            let mut b = vec![0u8; n];
            r.read_exact(&mut b)?;
            String::from_utf8(b).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "not UTF-8"))
        }
        if &get::<8>(r)? != MAGIC || u32::from_le_bytes(get::<4>(r)?) != PROOF_CACHE_FORMAT || get_str(r)? != crate::pf::info() {
            return Ok(None);
        }
        let mut n = 0;
        loop {
            let head = match get::<4>(r) {
                Ok(h) => h,
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e),
            };
            let max_plies = u32::from_le_bytes(get::<4>(r)?);
            let budget_positions = u64::from_le_bytes(get::<8>(r)?);
            let run = u32::from_le_bytes(get::<4>(r)?);
            let count = u64::from_le_bytes(get::<8>(r)?);
            let root = get_str(r)?;
            let hint = get_str(r)?;
            let o = match head[0] {
                0 => Outcome::Done {
                    verdict: if head[1] == 1 { Verdict::Proven } else { Verdict::NoMate },
                    worst_run: (run != u32::MAX).then_some(run),
                    visited: count,
                },
                1 => Outcome::Exceeds(count),
                _ => return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "bad outcome kind")),
            };
            let key = ProofKey {
                root: root.into(),
                hint: hint.into(),
                winner_white: head[2] == 1,
                max_plies,
                budget_positions,
                track_run: head[3] == 1,
            };
            let size = key.bytes();
            with_shard(&self.shards[shard_of(&key)], |g| g.insert(key, o, size));
            n += 1;
        }
        Ok(Some(n))
    }
}
