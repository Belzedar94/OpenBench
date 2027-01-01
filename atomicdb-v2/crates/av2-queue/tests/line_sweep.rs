//! The line sweep against a slow, simple version of its rule, over thousands
//! of random trees with transpositions, and over whole sweeps with results
//! arriving in between.

use av2_model::record::{F_BLACK_TO_MOVE, F_EXPANDED};
use av2_model::{Closure, Core, Edge, GraphRead, GraphWrite, Key, Move, PosId, Proof, Status};
use av2_queue::line_sweep::{ALWAYS, Ask, Goal, Ladder, SWEEP_MAX_POSITIONS, limits_for, next_asks, step, walk};
use av2_rules::testkit::TestGraph;
use std::collections::{BTreeSet, HashSet};

/// xorshift: the tests must give the same trees every time.
struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// The test's own idea of a position: no records, no flags.
#[derive(Clone, Default)]
struct P {
    black: bool,
    solved: bool,
    expanded: bool,
    searched: bool,
    /// Its value and its nodes come from the positions below it.
    from_below: bool,
    eval: Option<i32>,
    top: Option<usize>,
    kids: Vec<usize>,
}

fn mv(i: usize) -> Move {
    let sq = |n: usize| format!("{}{}", (b'a' + (n % 8) as u8) as char, 1 + n / 8);
    Move::parse(&format!("{}{}", sq(i % 64), sq((i + 9) % 64))).unwrap()
}

/// `n` positions in layers, White and Black in turn; edges go down, or
/// sometimes to an earlier layer (a repetition).
fn random_tree(r: &mut Rng, n: usize) -> Vec<P> {
    let layer = |i: usize| if i == 0 { 0 } else { 1 + (i - 1) / 5 };
    let mut t: Vec<P> = (0..n).map(|i| P { black: layer(i) % 2 == 1, ..P::default() }).collect();
    for i in 0..n {
        let want = 1 + r.below(8) as usize;
        let mut kids = BTreeSet::new();
        for _ in 0..want {
            let down = layer(i) + 1;
            let k = if r.chance(4) { r.below(n as u64) as usize } else { 1 + (down - 1) * 5 + r.below(5) as usize };
            if k < n && t[k].black != t[i].black {
                kids.insert(k);
            }
        }
        t[i].kids = kids.into_iter().collect();
        fill(r, &mut t[i]);
    }
    t[0].solved = false;
    t
}

/// What a search leaves on a position.
fn fill(r: &mut Rng, p: &mut P) {
    p.solved = r.chance(8);
    p.searched = r.chance(85);
    p.from_below = r.chance(50);
    p.expanded = p.searched || r.chance(50);
    p.eval = if p.searched || r.chance(40) { Some(100 * r.below(14) as i32) } else { None };
    p.top = if p.searched && !p.kids.is_empty() && r.chance(90) { Some(p.kids[r.below(p.kids.len() as u64) as usize]) } else { None };
    if !p.expanded {
        p.kids.clear();
        p.top = None;
    }
}

fn graph(t: &[P]) -> TestGraph {
    let mut g = TestGraph::new();
    for i in 0..t.len() {
        g.create(Key::of_canonical_fen(&format!("p{i}")).fingerprint(), None, Core::default()).unwrap();
    }
    for i in 0..t.len() {
        store(&mut g, t, i);
    }
    g
}

fn store(g: &mut TestGraph, t: &[P], i: usize) {
    let (id, p) = (PosId(i as u64), &t[i]);
    let edges: Vec<Edge> = p.kids.iter().enumerate().map(|(n, &k)| Edge { child: PosId(k as u64), mv: mv(n) }).collect();
    g.set_children(id, &edges).unwrap();
    let mut c = Core::default();
    c.set_flag(F_BLACK_TO_MOVE, p.black);
    c.set_flag(F_EXPANDED, p.expanded);
    if p.solved {
        c.set_status(Status::WhiteWin, Closure::Minimax, Proof::None);
    }
    let from_below = p.from_below;
    if let Some(v) = p.eval {
        if from_below { c.backed_eval = v as i16 } else { c.eval_cp = v as i16 }
    }
    if let Some(k) = p.top {
        let m = mv(p.kids.iter().position(|x| *x == k).unwrap());
        if from_below { c.backed_move = m } else { c.best_move = m }
    }
    g.put_core(id, c).unwrap();
    let mut x = g.ext(id).unwrap_or_default();
    (x.nodes_invested, x.backed_nodes) = match (p.searched, from_below) {
        (false, _) => (0, 0),
        (true, true) => (0, 64),
        (true, false) => (64, 0),
    };
    g.put_ext(id, x).unwrap();
}

/// The rule, word for word, with no order and no batches: follow the main
/// line; then add positions until nothing changes.
fn slow(t: &[P], root: usize, goal: Goal) -> HashSet<Ask> {
    let open = |i: usize| !t[i].solved;
    let weak = |v: Option<i32>| v.is_some_and(|v| goal.weak.is_some_and(|w| v < w));
    let known = |i: usize| t[i].searched && t[i].eval.is_some();
    // An eval from below leads on, and the reply still needs its own search.
    let done = |i: usize| known(i) && !t[i].from_below;
    let mut main: Vec<usize> = Vec::new();
    let mut at = Some(root);
    while let Some(i) = at.filter(|&i| open(i) && !main.contains(&i)) {
        main.push(i);
        at = if !t[i].black {
            t[i].top
        } else {
            // The best reply for Black; the first of equals.
            let mut best: Option<usize> = None;
            for &k in t[i].kids.iter().filter(|&&k| open(k) && known(k)) {
                if best.is_none_or(|b| t[k].eval < t[b].eval) {
                    best = Some(k);
                }
            }
            best
        };
    }
    let grow = |mut on: HashSet<usize>, below: Option<i32>| loop {
        let mut more = Vec::new();
        for &i in &on {
            if !t[i].black {
                more.extend(t[i].top.filter(|&k| open(k)));
            } else if let Some(l) = below {
                more.extend(t[i].kids.iter().copied().filter(|&k| open(k) && known(k) && t[k].eval.unwrap() < l));
            }
        }
        let before = on.len();
        on.extend(more);
        if on.len() == before {
            break on;
        }
    };
    // Where the replies are asked for, and where the weak leaves are.
    let near = grow(main.into_iter().collect(), goal.limit);
    let on = grow(near.clone(), goal.limit.max(goal.weak));
    let mut asks = HashSet::new();
    for &i in &on {
        if !t[i].black {
            if t[i].top.is_none() {
                asks.insert(Ask::Position(i as u64));
            }
        } else if goal.replies && near.contains(&i) && !t[i].expanded {
            asks.insert(Ask::RepliesOf(i as u64));
        } else if goal.replies && near.contains(&i) {
            asks.extend(t[i].kids.iter().filter(|&&k| open(k) && !done(k)).map(|&k| Ask::Position(k as u64)));
        }
        // The leaves below a position with a search of its own.
        if !t[i].searched || t[i].from_below {
            continue;
        }
        let leaf = |k: usize| open(k) && !t[k].searched;
        let leaves: Vec<usize> = if t[i].black {
            t[i].kids.iter().copied().filter(|&k| leaf(k) && weak(t[k].eval)).collect()
        } else {
            t[i].top.filter(|&k| leaf(k) && weak(t[i].eval)).into_iter().collect()
        };
        for k in leaves {
            asks.insert(Ask::Leaf(k as u64));
        }
    }
    asks
}

fn goals(r: &mut Rng, limit: Option<i32>) -> Goal {
    let weak = if r.chance(40) { None } else { Some(100 * r.below(15) as i32) };
    Goal { limit, replies: weak.is_none() || r.chance(60), weak }
}

fn limits(r: &mut Rng) -> Option<i32> {
    if r.chance(25) { None } else { Some(100 * r.below(15) as i32) }
}

#[test]
fn it_finds_exactly_what_the_slow_version_finds() {
    let mut r = Rng(0x5eed);
    let (mut asks, mut beyond, mut ends) = (0, 0, 0);
    for case in 0..12_000 {
        let n = 5 + r.below(90) as usize;
        let t = random_tree(&mut r, n);
        let g = graph(&t);
        let limit = limits(&mut r);
        let goal = goals(&mut r, limit);
        let w = walk(&g, 0, goal, SWEEP_MAX_POSITIONS);
        assert!(w.complete());
        let list = w.into_asks();
        let fast: HashSet<Ask> = list.iter().copied().collect();
        assert_eq!(fast.len(), list.len(), "case {case}: a search is listed twice");
        assert_eq!(fast, slow(&t, 0, goal), "case {case}, {goal:?}");
        asks += fast.len();
        beyond += usize::from(limit.is_some() && fast != slow(&t, 0, Goal { limit: None, ..goal }));
        ends += fast.iter().filter(|a| matches!(a, Ask::Leaf(..))).count();
    }
    assert!(
        asks > 10_000 && beyond > 500 && ends > 500,
        "the trees are too small to mean anything: {asks} asks, {beyond} with side lines, {ends} ends"
    );
}

/// One walk that counts for every limit says what a walk with each limit says,
/// also when it stops early.
#[test]
fn one_walk_counts_for_every_limit() {
    let mut r = Rng(0x1add);
    let (mut early, mut different, mut weak) = (0, 0, 0);
    for case in 0..6_000 {
        let n = 5 + r.below(90) as usize;
        let t = random_tree(&mut r, n);
        let g = graph(&t);
        // Every other tree is walked for the leaves.
        let leaves = case % 2 == 1;
        let goal = if leaves { Ladder::LEAVES } else { Ladder::GOAL };
        let max = if r.chance(50) { SWEEP_MAX_POSITIONS } else { 1 + r.below(40) as usize };
        let size = 1 + r.below(12) as usize;
        let mut l = Ladder::new(0, max);
        loop {
            let batch = l.batch(size);
            if batch.is_empty() {
                break;
            }
            l.absorb(step(&g, &batch, goal));
        }
        early += usize::from(l.known_to().is_some());
        let at = |limit: Option<i32>| {
            l.asks().filter(|a| a.1 == ALWAYS || limit.is_some_and(|l| a.1 < l)).map(|a| a.0).collect::<HashSet<Ask>>()
        };
        if leaves {
            let only = |all: HashSet<Ask>| all.into_iter().filter(|a| matches!(a, Ask::Leaf(..))).collect::<HashSet<Ask>>();
            for limit in (0..=1_500).step_by(50).filter(|&v| l.known_to().is_none_or(|k| v <= k)) {
                let want = only(slow(&t, 0, Goal { limit: None, replies: false, weak: Some(limit) }));
                assert_eq!(only(at(Some(limit))), want, "case {case}, leaves below {limit}");
                weak += want.len();
            }
            continue;
        }
        if l.known_to().is_none_or(|k| k != ALWAYS) {
            assert_eq!(at(None), slow(&t, 0, Goal::replies(None)), "case {case}: the main line");
        }
        for limit in (0..=1_500).step_by(50) {
            if l.known_to().is_none_or(|k| limit <= k) {
                assert_eq!(at(Some(limit)), slow(&t, 0, Goal::replies(Some(limit))), "case {case}, limit {limit}");
                different += usize::from(at(Some(limit)) != at(None));
            }
        }
    }
    assert!(early > 300 && different > 5_000 && weak > 5_000, "{early} stopped early, {different} limits with side lines, {weak} leaves");
}

#[test]
fn the_limits_offered_are_the_highest_that_fit() {
    let found = vec![(ALWAYS, 3), (900, 20), (1_010, 60), (1_190, 800), (1_440, 9_000)];
    assert_eq!(limits_for(found.clone(), None, &[100, 1_000, 10_000]), vec![(1_150, 83), (1_400, 883), (1_450, 9_883)]);
    // Known only up to +12.00: nothing is said above it.
    assert_eq!(limits_for(found.clone(), Some(1_200), &[100, 1_000, 10_000]), vec![(1_150, 83), (1_200, 883)]);
    // Two sizes with the same answer: once.  Nothing beside the main line: no offer.
    assert_eq!(limits_for(found, None, &[30, 40]), vec![(1_000, 23)]);
    assert!(limits_for(vec![(ALWAYS, 5)], None, &[100]).is_empty());
    assert!(limits_for(vec![(ALWAYS, 5), (700, 4_000)], None, &[100]).is_empty());
}

/// Whole sweeps: ask, let some results arrive (which open new positions, move
/// evals and solve some), and walk again.
#[test]
fn a_sweep_goes_on_until_the_cap_or_until_nothing_is_missing() {
    let mut r = Rng(0xcafe);
    let (mut capped, mut finished, mut rounds_max) = (0, 0, 0);
    for case in 0..400 {
        let mut t = random_tree(&mut r, 60);
        let limit = limits(&mut r);
        let cap = 1 + r.below(60) as usize;
        let mut sent: HashSet<u64> = HashSet::new();
        let mut waiting: Vec<u64> = Vec::new();
        let mut rounds = 0;
        loop {
            rounds += 1;
            assert!(rounds < 2_000, "case {case} does not end");
            let g = graph(&t);
            let mut missing: Vec<u64> = Vec::new();
            let mut unborn = false;
            for a in walk(&g, 0, Goal::replies(limit), SWEEP_MAX_POSITIONS).into_asks() {
                match a {
                    Ask::Position(p) => missing.push(p),
                    Ask::Leaf(..) => unreachable!("not asked for"),
                    Ask::RepliesOf(p) => {
                        // The request door puts the replies in the tree.
                        let i = p as usize;
                        t[i].expanded = true;
                        let first = t.len();
                        for _ in 0..r.below(4) {
                            t.push(P { black: false, ..P::default() });
                        }
                        t[i].kids = (first..t.len()).collect();
                        unborn = true;
                    }
                }
            }
            if unborn {
                continue;
            }
            let live: HashSet<u64> = waiting.iter().copied().collect();
            let now = next_asks(&missing, &sent, |k| live.contains(k), cap);
            for k in &now {
                assert!(sent.insert(*k), "case {case}: asked twice for {k}");
                assert!(!t[*k as usize].solved, "case {case}: asked for a solved position");
            }
            assert!(sent.len() <= cap, "case {case}: over the cap");
            if missing.iter().any(|k| !sent.contains(k)) {
                assert_eq!(sent.len(), cap, "case {case}: searches left out below the cap");
            }
            waiting.extend(now);
            if waiting.is_empty() {
                if sent.len() == cap {
                    capped += 1
                } else {
                    finished += 1
                }
                break;
            }
            // Some of them come back.
            for _ in 0..=r.below(3) {
                if waiting.is_empty() {
                    break;
                }
                let k = waiting.swap_remove(r.below(waiting.len() as u64) as usize) as usize;
                let first = t.len();
                if t.len() < 400 {
                    for _ in 0..1 + r.below(3) {
                        let black = !t[k].black;
                        t.push(P { black, ..P::default() });
                    }
                }
                let new: Vec<usize> = (first..t.len()).collect();
                t[k].kids.extend(new);
                let kids = t[k].kids.clone();
                (t[k].searched, t[k].from_below) = (true, false);
                t[k].expanded = true;
                t[k].eval = Some(100 * r.below(14) as i32);
                t[k].top = if kids.is_empty() { None } else { Some(kids[r.below(kids.len() as u64) as usize]) };
                t[k].solved = r.chance(15);
            }
        }
        rounds_max = rounds_max.max(rounds);
    }
    assert!(capped > 50 && finished > 50 && rounds_max > 10, "{capped} capped, {finished} finished, {rounds_max} rounds");
}

/// The order: the main line, then the side line that costs Black least.
#[test]
fn the_main_line_is_asked_first() {
    let s = |black, eval, top, kids: &[usize]| P { black, searched: true, expanded: true, eval, top, kids: kids.to_vec(), ..P::default() };
    let new = P::default();
    // 0 Black: 1 (+3.00), 2 (+4.00), 3 (+5.40), 4 (+5.50); each has a White
    // top move (5..=8) to a Black position with one reply nobody searched.
    let mut t = vec![s(true, Some(300), None, &[4, 3, 2, 1])];
    for (i, v) in [300, 400, 540, 550].into_iter().enumerate() {
        t.push(s(false, Some(v), Some(5 + i), &[5 + i]));
    }
    t.extend((0..4).map(|i| s(true, None, None, &[9 + i])));
    t.extend((0..4).map(|_| new.clone()));
    let g = graph(&t);
    let asks = |limit| walk(&g, 0, Goal::replies(limit), SWEEP_MAX_POSITIONS).into_asks();
    let at = |list: &[u64]| list.iter().map(|&p| Ask::Position(p)).collect::<Vec<_>>();
    assert_eq!(asks(None), at(&[9]));
    // +5.50 itself is not below a limit of +5.50.
    assert_eq!(asks(Some(550)), at(&[9, 10, 11]));
    assert_eq!(walk(&g, 0, Goal::replies(Some(550)), SWEEP_MAX_POSITIONS).under(), 3);
    // The main line is followed even when it is above the limit.
    assert_eq!(asks(Some(100)), at(&[9]));
}

/// seaside_cliff, 28-Dec-2026: White's top move with only a borrowed eval is
/// played all the same, and all Black replies after it are asked for.
#[test]
fn an_unsearched_top_move_is_still_played() {
    let kids = [2, 3, 4];
    let mut t = vec![
        P { searched: true, expanded: true, eval: Some(900), top: Some(1), kids: vec![1], ..P::default() },
        P { black: true, expanded: true, eval: Some(900), kids: kids.to_vec(), ..P::default() },
    ];
    t.extend(kids.map(|_| P::default()));
    let all: Vec<Ask> = kids.iter().map(|&k| Ask::Position(k as u64)).collect();
    let run = |t: &[P]| walk(&graph(t), 0, Goal::replies(None), SWEEP_MAX_POSITIONS).into_asks();
    assert_eq!(run(&t), all);
    // Not even its replies are in the tree yet.
    t[1].expanded = false;
    t[1].kids.clear();
    assert_eq!(run(&t), vec![Ask::RepliesOf(1)]);
}

/// A leaf is where the searches stop, not where the tree does, and only the
/// weak ones are checked, on every line they are on (seaside_cliff,
/// 29-Dec-2026).
#[test]
fn weak_leaves_are_found_on_every_line() {
    let s = |black, eval, kids: &[usize]| P {
        black,
        searched: true,
        expanded: true,
        eval: Some(eval),
        top: if black { None } else { kids.first().copied() },
        kids: kids.to_vec(),
        ..P::default()
    };
    let hope = |black, eval| P { black, eval: Some(eval), ..P::default() };
    // White 0 (+5.00) plays to Black 1, whose replies 2 (+5.10) and 3 (+7.00)
    // are searched; White plays to 4 and 5, which nobody searched.
    let t = vec![s(false, 500, &[1]), s(true, 500, &[2, 3]), s(false, 510, &[4]), s(false, 700, &[5]), hope(true, 510), hope(true, 700)];
    let asks = |t: &[P], goal| walk(&graph(t), 0, goal, SWEEP_MAX_POSITIONS).into_asks();
    let ends = |weak| Goal { limit: None, replies: false, weak: Some(weak) };
    assert_eq!(asks(&t, ends(600)), vec![Ask::Leaf(4)]);
    assert_eq!(asks(&t, ends(800)), vec![Ask::Leaf(4), Ask::Leaf(5)]);
    assert!(asks(&t, ends(510)).is_empty(), "+5.10 itself is not below +5.10");
    // Both: the replies only where their own limit goes.
    let both = Goal { replies: true, ..ends(800) };
    assert_eq!(asks(&t, both), vec![Ask::Leaf(4), Ask::RepliesOf(4), Ask::Leaf(5)]);
    assert_eq!(asks(&t, Goal { limit: Some(1_000), ..both }), vec![Ask::Leaf(4), Ask::RepliesOf(4), Ask::Leaf(5), Ask::RepliesOf(5)]);
    // Black 4 gets its own search: every open reply below the eval is a leaf,
    // also when another reply is searched.
    let mut t = t;
    t[4] = P { black: true, searched: true, expanded: true, eval: Some(520), kids: vec![6, 7, 8, 9], ..P::default() };
    t.extend([hope(false, 560), P { solved: true, ..hope(false, 500) }, hope(false, 520), hope(false, 640)]);
    // The one furthest below first.
    assert_eq!(asks(&t, ends(600)), vec![Ask::Leaf(8), Ask::Leaf(6)]);
    t[8] = s(false, 700, &[]);
    // Searched, and above the number: no leaf any more (the main line goes on there, and has no move).
    assert_eq!(asks(&t, ends(600)), vec![Ask::Leaf(6), Ask::Position(8)]);
}

#[test]
fn the_position_budget_stops_the_walk() {
    let mut r = Rng(99);
    let mut stopped = 0;
    for _ in 0..200 {
        let t = random_tree(&mut r, 90);
        let g = graph(&t);
        let w = walk(&g, 0, Goal::replies(Some(1_400)), 6);
        assert!(w.positions() <= 6);
        stopped += usize::from(!w.complete());
    }
    assert!(stopped > 20, "{stopped}");
}

#[test]
fn next_asks_counts_what_was_sent() {
    let sent: HashSet<u64> = [1, 2].into();
    assert_eq!(next_asks(&[1, 3, 3, 4, 5], &sent, |&k| k == 4, 4), vec![3, 5]);
    assert_eq!(next_asks(&[3, 5], &sent, |_| false, 3), vec![3]);
    assert!(next_asks(&[3, 5], &sent, |_| false, 1).is_empty());
}
