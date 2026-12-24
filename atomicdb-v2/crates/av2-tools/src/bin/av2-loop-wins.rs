//! av2-loop-wins: wins that only stand on themselves (cz_eclipsia,
//! 24-Dec-2026).  Read-only, beside the live writer.
//!
//! ```text
//! av2-loop-wins --db DIR [--limit N] [--json OUT]
//! ```
//!
//! An engine's mate line closes a position by itself (MATE_PV), before the
//! other side's replies are in the tree.  When such a reply enters the tree
//! later, it can be closed by minimax through a line that goes back to the
//! very position the mate line closed.  Then nothing in the tree answers that
//! reply: a game that follows the tree goes round for ever.
//!
//! The check asks every win for a way out of the circles.  A win stands when
//!
//! * it ended the game, comes from the tablebases, or has a proof of its own
//!   (AND/OR, provari);
//! * no move of it that is won too is in the tree (the engine's word, as for
//!   every other MATE_PV);
//! * the winner is to move and one of its won moves stands;
//! * the loser is to move and all of its replies that are won stand.
//!
//! The rest do not.  Most of them only lean on others: the circles that lean
//! on nothing outside themselves are the ones to repair, and the attacker's
//! positions there are the ones to search.

use av2_model::record::CORE_SIZE;
use av2_model::{Closure, GraphRead, Key, PosId, Proof, Status};
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die, emit};
use serde_json::json;
use std::time::Instant;

struct Bits(Vec<u64>);

impl Bits {
    fn new(n: u64) -> Bits {
        Bits(vec![0; n as usize / 64 + 1])
    }
    fn has(&self, i: u64) -> bool {
        self.0[i as usize / 64] >> (i % 64) & 1 == 1
    }
    fn set(&mut self, i: u64) {
        self.0[i as usize / 64] |= 1 << (i % 64);
    }
}

fn won(s: Status) -> bool {
    matches!(s, Status::WhiteWin | Status::BlackWin)
}

/// Whether the side to move is the one that wins.
fn attacker(c: &av2_model::Core) -> bool {
    (c.status() == Status::WhiteWin) != c.black_to_move()
}

/// The moves of a won position that are won for the same side.
fn won_moves(g: &dyn GraphRead, id: PosId, n: u64, buf: &mut Vec<av2_model::Edge>, out: &mut Vec<u64>) {
    let s = g.core(id).status();
    buf.clear();
    out.clear();
    g.children(id, buf);
    out.extend(buf.iter().map(|e| e.child.0).filter(|&c| c < n && g.core(PosId(c)).status() == s));
}

/// The wins that do not stand (module doc), in id order, and the rounds.
fn unfounded(g: &dyn GraphRead, n: u64, progress: &mut dyn FnMut(&str, usize)) -> Vec<u32> {
    let mut stands = Bits::new(n);
    let mut open: Vec<u32> = Vec::new();
    for i in 0..n {
        let c = g.core(PosId(i));
        if !won(c.status()) {
            continue;
        }
        let by_line = matches!(c.closure(), Closure::Minimax | Closure::MatePv) && !matches!(c.proof(), Proof::AndOr | Proof::Provari);
        if by_line { open.push(i as u32) } else { stands.set(i) }
    }
    progress("to check", open.len());
    let (mut buf, mut to) = (Vec::new(), Vec::new());
    // Children are mostly newer than their parents: the last id first.
    open.reverse();
    loop {
        let before = open.len();
        open.retain(|&i| {
            let id = PosId(u64::from(i));
            won_moves(g, id, n, &mut buf, &mut to);
            let ok = if to.is_empty() {
                true
            } else if attacker(&g.core(id)) {
                to.iter().any(|&c| stands.has(c))
            } else {
                to.iter().all(|&c| stands.has(c))
            };
            if ok {
                stands.set(u64::from(i));
            }
            !ok
        });
        progress("left", open.len());
        if open.len() == before {
            open.reverse();
            return open;
        }
    }
}

/// The circles among `left` that lean on nothing in `left` outside them
/// (Tarjan, without recursion): the positions of each.
fn circles(g: &dyn GraphRead, n: u64, left: &[u32]) -> Vec<Vec<u32>> {
    const NEW: u32 = u32::MAX;
    let at = |c: u64| left.binary_search(&(c as u32)).ok();
    let (mut buf, mut to) = (Vec::new(), Vec::new());
    let (mut ends, mut edges) = (Vec::with_capacity(left.len()), Vec::<u32>::new());
    for &i in left {
        won_moves(g, PosId(u64::from(i)), n, &mut buf, &mut to);
        edges.extend(to.iter().filter_map(|&c| at(c)).map(|x| x as u32));
        ends.push(edges.len());
    }
    let of = |i: usize| &edges[if i == 0 { 0 } else { ends[i - 1] }..ends[i]];
    let m = left.len();
    let (mut index, mut low, mut group) = (vec![NEW; m], vec![0u32; m], vec![NEW; m]);
    let (mut stack, mut work, mut next) = (Vec::<usize>::new(), Vec::<(usize, usize)>::new(), 0u32);
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for root in 0..m {
        if index[root] != NEW {
            continue;
        }
        work.push((root, 0));
        while let Some(&mut (i, ref mut k)) = work.last_mut() {
            if *k == 0 {
                index[i] = next;
                low[i] = next;
                next += 1;
                stack.push(i);
            }
            if let Some(&c) = of(i).get(*k) {
                *k += 1;
                let c = c as usize;
                if index[c] == NEW {
                    work.push((c, 0));
                } else if group[c] == NEW {
                    low[i] = low[i].min(index[c]);
                }
                continue;
            }
            work.pop();
            if let Some(&(parent, _)) = work.last() {
                low[parent] = low[parent].min(low[i]);
            }
            if low[i] == index[i] {
                let mut members = Vec::new();
                while let Some(x) = stack.pop() {
                    group[x] = groups.len() as u32;
                    members.push(x);
                    if x == i {
                        break;
                    }
                }
                groups.push(members);
            }
        }
    }
    let alone = |x: &Vec<usize>| x.iter().all(|&i| of(i).iter().all(|&c| group[c as usize] == group[i]));
    groups.iter().filter(|x| alone(x)).map(|x| x.iter().map(|&i| left[i]).collect()).collect()
}

fn main() {
    let a = Args::parse();
    let out = a.get("json").map(std::path::PathBuf::from);
    let maps = Maps::open_read_only(&a.path("db").join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let v = View::new(&maps);
    let mut n = v.len().min(maps.f(av2_store::layout::F_CORE).len() / CORE_SIZE as u64).min(u64::from(u32::MAX));
    if a.n("limit", 0) > 0 {
        n = n.min(a.n("limit", 0));
    }
    let t0 = Instant::now();
    let left = unfounded(&v, n, &mut |what, k| emit(&out, &json!({"stage": what, "wins": k, "secs": t0.elapsed().as_secs()}).to_string()));
    // By the winner, by closure, and the root.
    let mut kinds = std::collections::BTreeMap::<String, u64>::new();
    for &i in &left {
        let c = v.core(PosId(u64::from(i)));
        *kinds
            .entry(format!("{} {:?}, {} to move", c.status().v1(), c.closure(), if attacker(&c) { "winner" } else { "loser" }))
            .or_default() += 1;
    }
    emit(&out, &json!({"stage": "do not stand", "wins": left.len(), "kinds": kinds}).to_string());
    let mut found = circles(&v, n, &left);
    found.sort_by_key(|x| (x.len(), x.iter().min().copied()));
    let claim = |i: &u32| v.core(PosId(u64::from(*i))).closure() == Closure::MatePv;
    let sizes = [2usize, 4, 8, 16, 64, 256, 1024, usize::MAX];
    let mut by_size = [0u64; 8];
    let mut nothing = 0;
    for x in &found {
        by_size[sizes.iter().position(|&s| x.len() <= s).unwrap_or(7)] += 1;
        nothing += u64::from(!x.iter().any(claim));
    }
    let list = |x: &[u32], want: &dyn Fn(&av2_model::Core) -> bool| -> Vec<serde_json::Value> {
        let pick = x.iter().map(|&i| PosId(u64::from(i))).filter(|&p| want(&v.core(p)));
        pick.take(50).filter_map(|p| v.fen(p)).map(|f| json!({"key": Key::of_canonical_fen(&f).to_hex(), "fen": f})).collect()
    };
    emit(
        &out,
        &json!({"stage": "circles", "circles": found.len(), "by_size_up_to_2_4_8_16_64_256_1024_more": by_size,
            "positions_in_them": found.iter().map(Vec::len).sum::<usize>(), "without_any_engine_line": nothing, "secs": t0.elapsed().as_secs()})
        .to_string(),
    );
    for x in found.iter().take(a.n("list", 100_000) as usize) {
        emit(
            &out,
            &json!({"size": x.len(), "engine_lines": list(x, &|c| c.closure() == Closure::MatePv),
                "to_search": list(x, &|c| attacker(c) && c.closure() == Closure::Minimax)})
            .to_string(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_rules::testkit::Fixture;

    fn win(f: &mut Fixture, name: &str, black: bool, closure: Closure) -> PosId {
        let id = f.named(name, black);
        f.set(id, |c| c.set_status(Status::WhiteWin, closure, Proof::Engine));
        id
    }

    /// Eclipsia's case: Rd1 closed by a mate line; the reply Bf2 closed by
    /// Rf1 Bg3, which goes back to Rd1.
    #[test]
    fn a_reply_that_only_goes_back_does_not_stand() {
        let mut f = Fixture::new();
        let rd1 = win(&mut f, "rd1", true, Closure::MatePv);
        let bf2 = win(&mut f, "bf2", false, Closure::Minimax);
        let rf1 = win(&mut f, "rf1", true, Closure::Minimax);
        let bg3 = win(&mut f, "bg3", false, Closure::Minimax);
        let above = win(&mut f, "above", false, Closure::Minimax);
        let other = win(&mut f, "other", false, Closure::Terminal);
        f.edge(above, "a2a3", rd1);
        f.edge(rd1, "g3f2", bf2);
        f.edge(rd1, "h7g8", other);
        f.edge(bf2, "d1f1", rf1);
        f.edge(rf1, "f2g3", bg3);
        f.edge(bg3, "f1d1", rd1);
        let left = |f: &Fixture| unfounded(&f.g, 100.min(f.g.len()), &mut |_, _| ());
        let mut bad: Vec<u64> = left(&f).into_iter().map(u64::from).collect();
        bad.sort_unstable();
        let mut want = [rd1.0, bf2.0, rf1.0, bg3.0, above.0];
        want.sort_unstable();
        assert_eq!(bad, want);
        // One circle to repair; `above` only leans on it.
        let n = f.g.len();
        let c = circles(&f.g, n, &left(&f));
        assert_eq!((c.len(), c[0].len()), (1, 4));
        // Rb1 with a mate line of its own: everything stands.
        let rb1 = win(&mut f, "rb1", true, Closure::MatePv);
        f.edge(bf2, "a1b1", rb1);
        assert!(left(&f).is_empty());
    }
}
