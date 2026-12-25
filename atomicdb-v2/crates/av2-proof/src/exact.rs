//! Exact proof numbers of a graph with loops, from scratch.
//!
//! The proof number of a position is the size of the smallest finite proof:
//! a minimum where the attacker moves, a sum where the defender moves (the
//! disproof number with the sides exchanged).  A move whose number depends
//! on the position itself costs at least as much as the position, so it is
//! never the minimum.  The numbers are then what Knuth's generalisation of
//! Dijkstra's algorithm settles, smallest first: a minimum is settled by its
//! first settled child, a sum by its last.  No loop has to be looked for,
//! and each edge is read a fixed number of times.
//!
//! A position every one of whose routes goes round a loop has no finite
//! proof and is not refuted either: its minimum stands at
//! [`PROOF_MAX_LEAF`], as `refresh` gives it.

use crate::campaign::Campaign;
use crate::gate::GateConfig;
use crate::graph::ProofGraph;
use crate::numbers::{self, LeafInput, PROOF_INFINITY, PROOF_MAX_LEAF, sticky_index};
use crate::rebuild::{REBUILD_MAX_ENTROPY_VISITS, RebuildReport, Scope, children_first, rows_of};
use crate::refresh::recompute_entropy;
use crate::table::{ProofTable, Row};
use av2_model::{Edge, Move, PosId, Status};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

const NO_ROW: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Its number does not come from its moves (closed, or a leaf).
    Fixed,
    Min,
    Sum,
}

/// The exact numbers of the rows of a scope, in ascending id order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Exact {
    pub rows: Vec<PosId>,
    pub pn: Vec<u64>,
    pub dn: Vec<u64>,
    /// Rows settled at [`PROOF_MAX_LEAF`] because every route loops, for pn
    /// and for dn.
    pub loops_only: [u64; 2],
}

struct Side<'a, G: ProofGraph + ?Sized> {
    g: &'a G,
    campaign: &'a Campaign,
    gate: GateConfig,
    rows: &'a [PosId],
    slot: &'a [u32],
    want_dn: bool,
}

impl<G: ProofGraph + ?Sized> Side<'_, G> {
    fn pick(&self, n: (u64, u64)) -> u64 {
        if self.want_dn { n.1 } else { n.0 }
    }

    fn solve(&self) -> (Vec<u64>, u64) {
        let n = self.rows.len();
        let goal = self.campaign.goal;
        let mut kind = vec![Kind::Fixed; n];
        // Min: children that can still give a finite number.  Sum: children
        // not settled yet.
        let mut left = vec![0u32; n];
        // Sum: what the settled children and the row-less ones add up to.
        let mut acc = vec![0u64; n];
        let mut val = vec![PROOF_INFINITY; n];
        let mut settled = vec![false; n];
        // No finite number whatever the loops do (refuted).
        let mut dead = vec![false; n];
        let mut dying: Vec<u32> = Vec::new();
        // Two moves to one child: counted twice in a sum.
        let mut twice: HashMap<(u32, u32), u64> = HashMap::new();
        let mut heap: BinaryHeap<Reverse<(u64, u32)>> = BinaryHeap::new();
        let mut edges: Vec<Edge> = Vec::new();
        let mut kids: Vec<u32> = Vec::new();
        for (i, &id) in self.rows.iter().enumerate() {
            let node = self.g.node(id);
            let fixed = match numbers::terminal_numbers(node.status, goal) {
                Some(x) => Some(x),
                None => {
                    edges.clear();
                    self.g.out_edges(id, &mut edges);
                    (edges.is_empty() || !self.g.is_expanded(id)).then(|| {
                        let annoyance = self.gate.full(|| self.g.gate_row(id));
                        let leaf = LeafInput { black_to_move: node.black_to_move, status: node.status, eval_cp: node.eval_cp };
                        numbers::leaf_numbers(leaf, goal, None, annoyance, false).0
                    })
                }
            };
            if let Some(x) = fixed {
                let v = self.pick(x);
                if v >= PROOF_INFINITY {
                    dead[i] = true;
                    dying.push(i as u32);
                } else {
                    heap.push(Reverse((v, i as u32)));
                }
                continue;
            }
            let min = goal.is_or_node(node.black_to_move) != self.want_dn;
            kind[i] = if min { Kind::Min } else { Kind::Sum };
            kids.clear();
            let (mut least, mut sum) = (PROOF_INFINITY, 0u64);
            for e in &edges {
                let s = self.slot[e.child.index()];
                if s != NO_ROW {
                    if kids.contains(&s) {
                        if !min {
                            *twice.entry((i as u32, s)).or_insert(1) += 1;
                        }
                    } else {
                        kids.push(s);
                    }
                    continue;
                }
                let c = self.g.edge_node(id, e);
                let annoyance = self.gate.shallow(|| self.g.fen_of(e.child), c.eval_cp);
                let leaf = LeafInput { black_to_move: c.black_to_move, status: c.status, eval_cp: c.eval_cp };
                let v = self.pick(numbers::leaf_numbers(leaf, goal, None, annoyance, false).0);
                least = least.min(v);
                sum = numbers::saturating_sum([sum, v]);
            }
            left[i] = kids.len() as u32;
            acc[i] = sum;
            if min {
                if least < PROOF_INFINITY {
                    left[i] += 1; // never dead: a row-less move is open
                    heap.push(Reverse((least, i as u32)));
                }
            } else if kids.is_empty() {
                heap.push(Reverse((sum, i as u32)));
            }
        }
        let mut parents: Vec<PosId> = Vec::new();
        // The refuted ones first, on a count of their own.
        let mut alive = left.clone();
        while let Some(i) = dying.pop() {
            parents.clear();
            self.g.in_parents(self.rows[i as usize], &mut parents);
            for p in &parents {
                let s = self.slot[p.index()] as usize;
                if s == NO_ROW as usize || dead[s] || kind[s] == Kind::Fixed {
                    continue;
                }
                // An edge written since the count (a live tree) is left out:
                // the server replays the batches committed meanwhile.
                alive[s] = alive[s].saturating_sub(1);
                if kind[s] == Kind::Sum || alive[s] == 0 {
                    dead[s] = true;
                    dying.push(s as u32);
                }
            }
        }
        let mut loops_only = 0;
        loop {
            while let Some(Reverse((v, i))) = heap.pop() {
                let i = i as usize;
                if settled[i] || dead[i] {
                    continue;
                }
                settled[i] = true;
                val[i] = v;
                parents.clear();
                self.g.in_parents(self.rows[i], &mut parents);
                for p in &parents {
                    let s = self.slot[p.index()];
                    if s == NO_ROW || settled[s as usize] || dead[s as usize] {
                        continue;
                    }
                    let k = s as usize;
                    match kind[k] {
                        Kind::Fixed => {}
                        Kind::Min => heap.push(Reverse((v, s))),
                        Kind::Sum if left[k] == 0 => {}
                        Kind::Sum => {
                            let times = if twice.is_empty() { 1 } else { twice.get(&(s, i as u32)).copied().unwrap_or(1) };
                            acc[k] = numbers::saturating_sum([acc[k], v.saturating_mul(times)]);
                            left[k] -= 1;
                            if left[k] == 0 {
                                heap.push(Reverse((acc[k], s)));
                            }
                        }
                    }
                }
            }
            if loops_only > 0 {
                break;
            }
            // Neither settled nor refuted: every route goes round a loop.
            for i in 0..n {
                if !settled[i] && !dead[i] && kind[i] == Kind::Min {
                    loops_only += 1;
                    heap.push(Reverse((PROOF_MAX_LEAF, i as u32)));
                }
            }
            if loops_only == 0 {
                break;
            }
        }
        (val, loops_only)
    }
}

/// The exact numbers of every row of `scope`.
pub fn exact_numbers<G: ProofGraph + ?Sized>(g: &G, campaign: &Campaign, gate: GateConfig, scope: Scope) -> Exact {
    let (rows, _) = rows_of(g, scope, campaign);
    let mut slot = vec![NO_ROW; g.positions() as usize];
    for (i, id) in rows.iter().enumerate() {
        slot[id.index()] = i as u32;
    }
    let side = |want_dn| Side { g, campaign, gate, rows: &rows, slot: &slot, want_dn }.solve();
    let (pn, a) = side(false);
    let (dn, b) = side(true);
    Exact { rows, pn, dn, loops_only: [a, b] }
}

/// A campaign's table from the exact numbers: what `rebuild` gives, without
/// its loop marks and without a worklist.  `selected` as `compute_numbers`
/// picks it with no history.
pub fn rebuild_exact<G: ProofGraph + ?Sized>(
    g: &G,
    campaign: &Campaign,
    gate: GateConfig,
    scope: Scope,
    seq: u64,
) -> (ProofTable, RebuildReport) {
    let goal = campaign.goal;
    let x = exact_numbers(g, campaign, gate, scope);
    let (rows, in_r) = rows_of(g, scope, campaign);
    let mut table = ProofTable::new();
    let mut edges: Vec<Edge> = Vec::new();
    let mut nums: Vec<(u64, u64)> = Vec::new();
    let at = |id: PosId| x.rows.binary_search(&id).ok().map(|i| (x.pn[i], x.dn[i]));
    for (i, &id) in x.rows.iter().enumerate() {
        let node = g.node(id);
        edges.clear();
        if node.status == Status::Unknown && g.is_expanded(id) {
            g.out_edges(id, &mut edges);
        }
        let mut selected = Move::NONE;
        if !edges.is_empty() {
            nums.clear();
            for e in &edges {
                nums.push(at(e.child).unwrap_or_else(|| {
                    let c = g.edge_node(id, e);
                    let annoyance = gate.shallow(|| g.fen_of(e.child), c.eval_cp);
                    let leaf = LeafInput { black_to_move: c.black_to_move, status: c.status, eval_cp: c.eval_cp };
                    numbers::leaf_numbers(leaf, goal, None, annoyance, false).0
                }));
            }
            let or_node = goal.is_or_node(node.black_to_move);
            let best = (0..nums.len()).min_by_key(|&k| if or_node { nums[k].0 } else { nums[k].1 }).unwrap_or(0);
            selected = edges[if or_node { sticky_index(best, None, &nums) } else { best }].mv;
        }
        table.put(id, Row { pn: x.pn[i], dn: x.dn[i], expanded: !edges.is_empty(), selected, born: seq, h: crate::entropy::H_NONE });
    }
    let rep = RebuildReport {
        rows: rows.len() as u64,
        computations: 2 * rows.len() as u64,
        cyclic_nodes: x.loops_only[0] + x.loops_only[1],
        unconverged: 0,
    };
    let order = children_first(g, &rows, &in_r);
    recompute_entropy(g, goal, &mut table, &order, REBUILD_MAX_ENTROPY_VISITS, u64::MAX);
    (table, rep)
}