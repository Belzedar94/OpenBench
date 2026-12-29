//! Which positions right after a promotion decide the open positions of an
//! ending (Max, 29-Dec-2026), instead of the whole table of the ending after
//! it.
//!
//! A position that is `could` and not `sure` hangs on promotions.  White has
//! to pick one move and answer every one of Black's, so the least number of
//! promotions is a cost: the cheapest move for White, all of them for Black.
//! Within a place of the pawns the costs come out in order (Knuth's version
//! of Dijkstra), and a position leans only on earlier ones, so no win goes in
//! a circle.  Then the open positions ask for what they need, from the first
//! places of the pawns to the last, and take what is asked for already.

use super::*;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};
use std::sync::Mutex;

const STEP: f32 = 1e-3;

/// The men of a position after a promotion, in any order.
pub(crate) fn key(p: &At) -> u128 {
    let mut men = p.men;
    men[..p.n].sort_unstable_by_key(|m| m.at);
    men[..p.n].iter().fold(1u128 << 1 | p.black as u128, |k, m| k << 10 | (m.black as u128) << 9 | (m.kind as u128) << 6 | m.at as u128)
}

enum Child {
    /// Won without any promotion.
    Free,
    /// Not won, whatever the promotions are.
    Never,
    Own(usize, usize),
    Leaf(At, f32),
}

pub struct Promotions<'a> {
    pub sure: &'a Sure,
    pub could: &'a Sure,
    pub tb: &'a crate::Tablebases,
    /// What Black's other moves add to the dearest one: 1 adds them all up.
    pub share: f32,
    /// Asked for in the round before: they cost little now.
    pub used: HashMap<u128, u32>,
    /// Every promotion that can come up, not the fewest.
    pub all: bool,
    cost: Vec<OnceLock<Box<[f32]>>>,
}

struct Solved {
    cost: Box<[f32]>,
    order: Vec<u32>,
}

impl<'a> Promotions<'a> {
    pub fn new(sure: &'a Sure, could: &'a Sure, tb: &'a crate::Tablebases) -> Self {
        let cost = (0..sure.won.len()).map(|_| OnceLock::new()).collect();
        Promotions { sure, could, tb, share: 0.1, used: HashMap::new(), all: false, cost }
    }

    fn hangs(&self, s: usize, i: usize) -> bool {
        self.could.won[s].get().is_some_and(|b| b.has(i)) && !self.sure.won[s].get().is_some_and(|b| b.has(i))
    }

    fn child(&self, n: &Next<MEN>, black: bool, seen: &[Seen; 2]) -> Child {
        if self.sure.after(n, black, self.sure.depth, self.tb, &seen[0]) {
            return Child::Free;
        }
        if !self.could.after(n, black, self.could.depth, self.tb, &seen[1]) {
            return Child::Never;
        }
        let Next::To(q, _) = n else { return Child::Never };
        let w = self.sure.whole.len();
        if q.n == self.sure.n() && q.men[w..q.n].iter().all(|m| m.kind == P) {
            let (s, i) = self.sure.place(q);
            return if self.hangs(s, i) { Child::Own(s, i) } else { Child::Leaf(*q, 20.0) };
        }
        let k = key(q);
        // By how often a search found the win (4,000 promotions of
        // KPPPvKPPP): a queen with Black's first pawn 1, 2 or more steps from
        // promotion 77, 94 and 97 %; another man, where the queen had failed,
        // never; after a promotion of Black 20 to 80 %, so only when forced.
        let queen = q.men[w..q.n].iter().any(|m| m.kind == Q && !m.black);
        let steps = q.men[w..q.n].iter().filter(|m| m.kind == P && m.black).map(|m| m.at / 8).min().unwrap_or(7);
        let price = match steps {
            _ if q.n < self.sure.n() || black => 20.0,
            _ if !queen => 10.0,
            1 => 3.0,
            2 => 1.5,
            _ => 1.0,
        };
        Child::Leaf(*q, self.used.get(&k).map_or(price, |n| price / (2.0 + *n as f32)))
    }

    fn solve(&self, s: usize, seen: &[Seen; 2]) -> Solved {
        let size = 2usize << (6 * self.sure.whole.len());
        let mut cost = vec![f32::INFINITY; size].into_boxed_slice();
        let mut order = vec![0u32; size];
        // Black: moves still open, the dearest and the sum of the others.
        let mut left = vec![(0u16, 0f32, 0f32); size];
        let (mut up, mut heap) = (Vec::<(u32, u32)>::new(), BinaryHeap::new());
        let push = |heap: &mut BinaryHeap<_>, c: f32, i: usize| heap.push(Reverse((c.to_bits(), i as u32)));
        for i in (0..size).filter(|i| self.hangs(s, *i)) {
            let p = self.sure.at(s, i);
            let (mut open, mut most, mut sum, mut dead, mut least) = (0u16, 0f32, 0f32, false, f32::INFINITY);
            p.each(|n| {
                let c = match self.child(&n, p.black, seen) {
                    Child::Free => 0.0,
                    Child::Never => f32::INFINITY,
                    Child::Leaf(_, c) => c,
                    Child::Own(t, j) if t == s => {
                        up.push((j as u32, i as u32));
                        open += 1;
                        return;
                    }
                    Child::Own(t, j) => self.cost[t].get().map_or(f32::INFINITY, |c| c[j]),
                };
                dead |= c == f32::INFINITY;
                least = least.min(c);
                most = most.max(c);
                sum += if c == f32::INFINITY { 0.0 } else { c };
            });
            if p.black {
                left[i] = (if dead { u16::MAX } else { open }, most, sum);
                if !dead && open == 0 {
                    push(&mut heap, most + self.share * (sum - most) + STEP, i);
                }
            } else if least < f32::INFINITY {
                push(&mut heap, least + STEP, i);
            }
        }
        up.sort_unstable();
        let mut turn = 0;
        while let Some(Reverse((c, i))) = heap.pop() {
            let (c, i) = (f32::from_bits(c), i as usize);
            if order[i] != 0 {
                continue;
            }
            turn += 1;
            (order[i], cost[i]) = (turn, c);
            let from = up.partition_point(|e| (e.0 as usize) < i);
            for &(_, j) in up[from..].iter().take_while(|e| e.0 as usize == i) {
                let j = j as usize;
                if order[j] != 0 {
                    continue;
                }
                if j >> (6 * self.sure.whole.len()) == 0 {
                    push(&mut heap, c + STEP, j);
                } else if left[j].0 != u16::MAX {
                    left[j].0 -= 1;
                    left[j].1 = left[j].1.max(c);
                    left[j].2 += c;
                    if left[j].0 == 0 {
                        push(&mut heap, left[j].1 + self.share * (left[j].2 - left[j].1) + STEP, j);
                    }
                }
            }
        }
        Solved { cost, order }
    }

    fn steps(&self, s: usize) -> u8 {
        let men = self.sure.at(s, 0);
        men.men[self.sure.whole.len()..men.n].iter().map(|m| if m.black { 7 - m.at / 8 } else { m.at / 8 }).sum()
    }

    /// Runs `f` for the slices of `todo` on some threads.
    fn each_slice(todo: &[usize], threads: usize, f: impl Fn(usize, &[Seen; 2]) + Sync) {
        let next = AtomicUsize::new(0);
        std::thread::scope(|x| {
            for _ in 0..threads.min(todo.len()) {
                x.spawn(|| {
                    let seen: [Seen; 2] = [0, 1].map(|_| RefCell::new(vec![(0, false); 1 << 16]));
                    while let Some(&s) = todo.get(next.fetch_add(1, Relaxed)) {
                        f(s, &seen);
                    }
                });
            }
        });
    }

    /// The promotions that decide the positions `ask`, with how many
    /// positions lean on each; and how many of `ask` they decide.
    pub fn fewest(&mut self, ask: &[(usize, usize)], threads: usize) -> (HashMap<u128, (At, u32)>, usize) {
        let levels = 6 * self.sure.pawns.len() as u8;
        let mut by: Vec<Vec<usize>> = vec![Vec::new(); levels as usize + 1];
        (0..self.sure.won.len()).for_each(|s| by[self.steps(s) as usize].push(s));
        // Only places that a position asked for can still come to.
        let first: HashSet<usize> = ask.iter().map(|a| a.0).collect();
        let men = |s: usize| self.sure.at(s, 0);
        let w = self.sure.whole.len();
        let ahead = |a: &At, b: &At| (w..a.n).all(|j| if a.men[j].black { b.men[j].at <= a.men[j].at } else { b.men[j].at >= a.men[j].at });
        let first: Vec<At> = first.into_iter().map(men).collect();
        by.iter_mut().for_each(|l| l.retain(|s| first.iter().any(|a| ahead(a, &men(*s)))));
        self.cost = (0..self.sure.won.len()).map(|_| OnceLock::new()).collect();
        for l in by.iter().rev() {
            Self::each_slice(l, threads, |s, seen| {
                let _ = self.cost[s].set(self.solve(s, seen).cost);
            });
        }
        let want: Vec<Mutex<HashSet<u32>>> = (0..self.sure.won.len()).map(|_| Mutex::default()).collect();
        let mut decided = 0;
        for &(s, i) in ask {
            if self.cost[s].get().is_some_and(|c| c[i] < f32::INFINITY) {
                want[s].lock().expect("a set").insert(i as u32);
                decided += 1;
            }
        }
        // In many parts: one lock for all let 20 threads do the work of two.
        let leaves: Vec<Mutex<HashMap<u128, (At, u32)>>> = (0..1024).map(|_| Mutex::default()).collect();
        let part =
            |k: u128| leaves[(((k ^ (k >> 64)) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 54) as usize].lock().expect("the leaves");
        for l in &by {
            let todo: Vec<usize> = l.iter().copied().filter(|s| !want[*s].lock().expect("a set").is_empty()).collect();
            Self::each_slice(&todo, threads, |s, seen| {
                let order = self.solve(s, seen).order;
                let mut mine: HashSet<u32> = std::mem::take(&mut *want[s].lock().expect("a set"));
                let mut heap: BinaryHeap<(u32, u32)> = mine.iter().map(|i| (order[*i as usize], *i)).collect();
                while let Some((turn, i)) = heap.pop() {
                    let p = self.sure.at(s, i as usize);
                    let (mut best, mut pick) = (f32::INFINITY, Vec::new());
                    p.each(|n| {
                        let c = self.child(&n, p.black, seen);
                        let price = match &c {
                            Child::Free => return,
                            Child::Never => f32::INFINITY,
                            Child::Leaf(q, c) => {
                                if part(key(q)).contains_key(&key(q)) {
                                    0.0
                                } else {
                                    *c
                                }
                            }
                            Child::Own(t, j) if *t == s => match (order[*j], mine.contains(&(*j as u32))) {
                                (o, _) if o == 0 || o >= turn => f32::INFINITY,
                                (_, true) => 0.0,
                                _ => self.cost[s].get().map_or(f32::INFINITY, |c| c[*j]),
                            },
                            Child::Own(t, j) => match self.cost[*t].get().map_or(f32::INFINITY, |c| c[*j]) {
                                c if c < f32::INFINITY && want[*t].lock().expect("a set").contains(&(*j as u32)) => 0.0,
                                c => c,
                            },
                        };
                        if price == f32::INFINITY {
                            return;
                        }
                        if p.black || self.all {
                            pick.push(c);
                        } else if price < best {
                            (best, pick) = (price, vec![c]);
                        }
                    });
                    for c in pick {
                        match c {
                            Child::Leaf(q, _) => part(key(&q)).entry(key(&q)).or_insert((q, 0)).1 += 1,
                            Child::Own(t, j) if t == s => {
                                if mine.insert(j as u32) {
                                    heap.push((order[j], j as u32));
                                }
                            }
                            Child::Own(t, j) => {
                                want[t].lock().expect("a set").insert(j as u32);
                            }
                            _ => {}
                        }
                    }
                }
            });
            // Nothing after this looks back at them.
            for s in l {
                self.cost[*s].take();
                std::mem::take(&mut *want[*s].lock().expect("a set"));
            }
        }
        (leaves.into_iter().flat_map(|l| l.into_inner().expect("the leaves")).collect(), decided)
    }
}

/// `av2-sure --promotions OUT`: the open positions of `list` that hang on a
/// promotion, and the fewest promotions that decide them, one a line with how
/// many positions lean on it.
pub fn report(
    sure: &Sure,
    could: &Sure,
    tb: &crate::Tablebases,
    list: &str,
    (shares, rounds): (Vec<f32>, usize),
    threads: usize,
) -> Vec<(String, u32)> {
    let mut ask: Vec<(usize, usize)> = Vec::new();
    for l in list.lines() {
        let Some((fen, "?")) = l.split_once(';') else { continue };
        let Some(q) = At::of_fen(fen).and_then(|p| sure.fit(&p)) else { continue };
        let (s, i) = sure.place(&q);
        if could.has(&q) && !sure.has(&q) {
            ask.push((s, i));
        }
    }
    ask.sort_unstable();
    ask.dedup();
    println!("open and hanging on a promotion: {}", ask.len());
    let mut p = Promotions::new(sure, could, tb);
    let mut best: HashMap<u128, (At, u32)> = HashMap::new();
    for share in shares {
        (p.share, p.used) = (share, HashMap::new());
        for round in 1..=rounds {
            let t = std::time::Instant::now();
            let (leaves, decided) = p.fewest(&ask, threads);
            println!("share {share} round {round}: {} promotions decide {decided}, {:.0} s", leaves.len(), t.elapsed().as_secs_f32());
            p.used = leaves.iter().map(|(k, l)| (*k, l.1)).collect();
            if best.is_empty() || leaves.len() < best.len() {
                best = leaves;
            }
        }
    }
    let mut out: Vec<(String, u32)> = best.into_values().map(|(q, n)| (fen(&q), n)).collect();
    out.sort_by_key(|x| Reverse(x.1));
    out
}

/// The keys of the FENs of a file, one a line, up to a `;`.
pub fn known(list: &str) -> HashSet<u128> {
    list.lines().filter_map(|l| At::of_fen(l.split(';').next()?)).map(|q| key(&q)).collect()
}

fn fen(q: &At) -> String {
    use shakmaty::{EnPassantMode, fen::Fen};
    q.shakmaty().map_or_else(|| format!("{q:?}"), |p| Fen::from_position(&p, EnPassantMode::Legal).to_string())
}
