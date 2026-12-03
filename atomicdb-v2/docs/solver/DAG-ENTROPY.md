# Transposition-aware ("DAG") proof entropy

Design note, 3 December 2026. Display only, like the entropy it changes: nothing here touches `pn`/`dn`, closures, values, the queue or the selector. No code, deployment or production state was changed to write it. The measurements are read-only queries against the public `api/query`.

Context: the entropy is defined in [PLAN.md](PLAN.md), section 3, "Leaf initialisation" (jean, 1-Dec), and implemented in `crates/av2-proof/src/entropy.rs` and `refresh.rs` (`combine_value`). Since #516, a Black (defender) position sums over every legal reply and counts a child position once when two of its own replies reach it. A position reached by two different paths further down is still counted once per path. This note is about that remaining case.

## 1. The problem, measured

The rules in production today:

- open leaf: `H = min(200, 80000/e)` bits at a best known value `e > 0` (White's view), `+inf` at `e <= 0`;
- Black to move: `H = log2(sum of 2^H_i)` over every legal reply; an unsearched reply counts at the last MultiPV eval, else at the best known value; a proven reply (`H = 0`) is left out; one `+inf` reply makes the node `+inf`;
- White to move: the minimum over the moves once every move has a value, else the minimum of its own leaf estimate and the moves that have one.

The sum runs over paths. If a position X can be reached from a Black node B by k different paths, `2^H(X)` enters B's sum k times. The overstatement in bits is therefore at most `log2(max k)` over the positions in the sum, and it is only that large when the repeated position is the dominant term of the sum. A repeated position that is 10 bits below the largest term changes the total by less than 0.003 bits.

**Probe.** From 16 roots (the start position and the first 10 plies of the White-best / Black-best main line, 1.Nf3 f6 2.Nc3 c6 3.Nd5 ... 4.e4 e6 5.Bb5 Nc6, plus the Black position after each of 1.e3, 1.Nh3, 1.d4, 1.e4 and 1.Nc3), I walked jean's bounded cone: White plays its top-1 move (the move with the lowest `entropy_bits`, which is what the minimum rule picks), Black plays its top 5 unresolved replies (by score), 6 plies deep. That gives at most 125 frontier paths per root. Positions are compared by the first four FEN fields (production ignores counters and repetition, `history_scope = COUNTERS_AND_REPETITION_IGNORED`). Each frontier member carries its own `entropy_bits` as the API shows it (leaf estimate when it has none). 972 requests in all, at no more than 4 per second.

| Per root (16 roots) | min | median | max |
|---|---|---|---|
| frontier paths | 22 | 60.5 | 107 |
| distinct frontier positions | 19 | 54 | 100 |
| paths / distinct | 1.00 | 1.12 | 1.32 |
| largest multiplicity of one position | 1 | 2 | 5 |
| overstatement if every leaf had the same H, `log2(paths/distinct)` | 0 | 0.16 bits | 0.40 bits |
| actual overstatement, per-path sum minus distinct-set sum | 0 | 5e-8 bits | 0.165 bits |

- Transpositions are common: 15 of 16 roots have at least one, and up to 24% of a root's frontier paths are duplicates (median 11%). The worst position was reached by 5 paths (test case (a) below).
- They barely move the number. Only 1 root in 16 (the Black position after 1.Nc3, where a leaf of about 200 bits is reached twice) moves by more than the 1/32-bit storage step: 204.80 against 204.63 bits. On the whole main line both sums round to the same stored value, because the sum is dominated by one deep line near 88 bits, which is reached once.
- Truncation: 155 of the 1,029 paths (15%) stop before ply 6 at an unexplored position. On the main line it is 17 of 552 (3%); below the side first moves it is 138 of 477 (29%). No path stopped at a closed position, because proven replies are left out of the top 5 by construction.
- Jean's bound held: no cone came close to 125 (largest 107), because most Black positions have fewer than 5 unresolved replies.

Conclusion of the measurement: the per-path sum is wrong in principle, but in the explored opening the error is below display resolution almost everywhere. It reaches `log2 k` bits only where k paths meet on the dominant line. MoKy's case is one of those: three replies into the continuation that carries the sum gives +1.58 bits.

## 2. Proposed definition

Only the Black combine changes. White keeps "minimum over its moves" (with its own leaf estimate while some move is unexplored), and leaves and closed positions keep their rules.

For a Black position B, build its cone C(B) by walking down from B:

1. At a Black position inside the cone, every legal reply is accounted for. The top `W_B = 5` unresolved replies by score are expanded further. Every other reply is a frontier member at the value it has today (its own H, else the MultiPV/best-known fallback). Proven replies (`H = 0`) are left out. A reply that has no position yet (not materialised) is its own frontier member keyed by (parent, move), so it can never merge with anything.
2. At a White position inside the cone, follow its top `W_W = 1` move: the move the White rule already picks (lowest H among the moves with a value). If the White rule takes the position's own leaf estimate instead (some move unexplored and the leaf is cheaper), the position stops there and is a frontier member at that estimate. A White position with no valued move is a frontier member at its own value.
3. Stop at depth `D = 6` plies below B. A position reached at the cut is a frontier member at its stored H.
4. Positions are keyed by position id (the store's key already ignores counters and repetition). A position that is expanded somewhere in the cone is never also a frontier member (no ancestor/descendant double count; none occurred in the probe). A position met again below itself (a cycle) is skipped.

Then `H_dag(B) = log2( sum over distinct frontier members p of 2^H(p) )`, with the same rules as today: `+inf` if any member is `+inf`, 0 if nothing is left (everything proven), `+inf` if B's own best known value is at or below 0 for White. Stored with the same 1/32-bit quantisation in the same `u16`.

Properties:

- When the cone is a tree (no position twice), `H_dag(B)` equals today's value exactly, up to quantisation. That makes the existing golden tests a regression guard: tree-shaped fixtures must not change.
- `H_dag(B)` is never above today's value, and never below it by more than `log2` of the largest multiplicity inside the cone.
- Beyond D, transpositions between two different frontier members' subtrees are still counted per path. Each member's own H dedupes its own cone, so what remains is a meeting more than 6 plies below B between subtrees of two different members. The measured multiplicities suggest that is rare and small. A stage-2 measurement should confirm it.
- `W_B`, `W_W` and `D` are constants, chosen to keep the set at no more than 125 expanded leaf paths. They decide only which positions are looked at for merging, never whether a reply counts: every legal reply of every Black position in the cone is still in the sum.

## 3. Cost in the writer

**Memory.** None per position. The cone is recomputed from the graph and the proof table whenever it is needed, and nothing new is stored: H stays the `u16` in the row's padding, so a row stays 32 bytes. The transient scratch for one recomputation is a hash set of at most about 1,000 position ids (the ≤125 expanded paths, plus the non-expanded replies of at most 31 Black positions inside the cone), so ≤16 KB, reused across recomputations. Storing exact frontier sets per row instead would cost about 4 KB per Black row (≤ ~600 members × 6 bytes), which is out of the question with 206.8M positions in the graph.

**Work per recomputation.** At most 31 Black positions and 155 White positions in the cone. Each Black one reads its out-edges and child rows (about 25 to 30 in the middlegame). Each White one reads its moves to find its top-1, unless that is cached (see below). In the worst case that is about 6,000 row lookups, roughly 0.3 to 0.6 ms in memory (estimate). The measured cones are half the size of the bound (median 54 frontier positions).

**Propagation.** Today `propagate_entropy` / `touch_entropy` (the `Touch` adapter's list after each batch) recompute a position and push its parents only when its stored H changed. With cones, B depends on positions up to 6 plies down, and an intermediate position can keep the same quantised H while B's changes. So a change must travel up to 6 plies whether or not the intermediate values move. Concretely: an entry carries a remaining distance (6 when it starts from a changed or touched position). A recomputation that changes H restarts the distance at 6; one that does not passes the distance minus 1 to its parents. The existing per-node visit cap and `max_nodes` stay. 10.0M of the 206.8M positions (4.8%) have several parents, so the upward walk is mostly a chain of about 6 positions, with occasional fan-in.

**Keeping it cheap.**
- Cache the White top-1 in the row. `selected` holds the proof-number choice, so this is a new byte-sized index, or a reuse of padding if any is left. Without it, the White positions dominate the cost.
- Short-circuit: if the walk finds no repeated key, the result equals today's value, and today's cheaper per-reply sum can be written instead. Only cones with a repeat pay for the set.
- If a batch's recomputations exceed a budget, finish the rest with today's per-path rule. It is never wrong by more than `log2 k`, and the next touch repairs it.

## 4. Options compared

| | Status quo (#516) | Exact bounded sets (this note) | HyperLogLog-style sketch per row |
|---|---|---|---|
| Same-level transpositions | merged | merged | merged |
| Deeper transpositions | counted per path | merged within 6 plies | merged at any depth (approximately) |
| Error | ≤ `log2 k` of the dominant leaf; measured median 5e-8 bits, max 0.165 | exact inside the cone; per path beyond it | ±2 to 3% on a count at 1 KB of registers, which is ±0.03 to 0.04 bits, the size of the effect it fixes |
| Memory | 0 | 0 per row, ≤16 KB scratch | about 1 KB per row (tens of GB over the proof tables) |
| Writer cost | parents only | cone walk ≤ ~6k lookups, distance-6 propagation | sketch union at every Black node, every change |
| Fit to the quantity | exact recurrence | exact recurrence | poor: the sum is weighted by `2^H`, with weights spread over hundreds of bits. Cardinality sketches estimate counts, not such sums, so they need weighted variants (k-min-values with exponential keys) that are larger still |

**Recommendation.** Exact bounded sets with `W_B = 5`, `W_W = 1`, `D = 6`, the short-circuit and the cached White top-1. No sketch: within jean's bound the exact set is small enough that an approximation buys nothing, and beyond it the measured multiplicities don't justify the memory. Priority is low on the numbers: the probe shows the per-path error below display resolution on 15 of 16 nodes. It is worth doing for correctness where users look (MoKy's case is real and reaches 1.58 bits), and because it makes the number explainable: "each position counted once". Ship it behind a switch, compute both values side by side on a shadow rebuild, and publish the distribution of `H_path - H_dag` over all Black rows before switching the display.

## 5. Test cases

Both use real move sequences, checked with pyffish (atomic). Positions are compared without counters.

**(a) MoKy: three replies into one continuation.** Root B, Black to move after 1.Nf3 f6 2.Nc3:
`rnbqkbnr/ppppp1pp/5p2/8/8/2N2N2/PPPPPPPP/R1BQKB1R b KQkq -`.
The replies 2...e6, 2...Nh6 and 2...Na6 all reach, by five paths in the top-5 / top-1 cone, the same position after White's knight takes on c7 and explodes it:
`r3kb1r/pp1p2pp/n3pp1n/8/6P1/5N2/PPPPPP1P/R1BQKB1R b KQkq -`
- e6 Nb5 Nh6 g4 Na6 Nxc7
- e6 Nb5 Na6 Nxc7 Nh6 g4
- Nh6 g4 e6 Nb5 Na6 Nxc7
- Nh6 g4 Na6 Nd5 e6 Nxc7
- Na6 Nd5 e6 Nxc7 Nh6 g4

Expected:
- Unit fixture (this cone, X = the exploded position at `H = 64.344`, every other frontier member proven): per-path `64.344 + log2 5 = 66.666`, DAG `64.344`.
- MoKy's three-reply form (three replies, each reaching X once, nothing else open): per-path `H_X + log2 3 = H_X + 1.585`, DAG `H_X`.
- Production values (all frontier members as the API showed them on 3-Dec): per-path 88.056821, DAG 88.056820. Both store as 88.0625, so the display does not change: X is 23.7 bits below the dominant line.

**(b) jean: move-order swaps.** Pure Black swap, ...Bb4 and ...Ng4 in either order around the same White move. Root after 1.Nf3 f6 2.Nc3 e5 3.e3 Nh6 4.d3, Black to move:
`rnbqkb1r/pppp2pp/5p1n/4p3/8/2NPPN2/PPP2PPP/R1BQKB1R b KQkq -`.
4...Bb4 5.b3 Ng4 and 4...Ng4 5.b3 Bb4 both reach
`rnbqk2r/pppp2pp/5p2/4p3/1b4n1/1PNPPN2/P1P2PPP/R1BQKB1R w KQkq -`.
Expected with that position at H and its two paths as the only open frontier members: per-path `H + 1`, DAG `H`.

As found in production (two-sided swap, from the probe), root after 1.Nf3 f6, White to move: 2.Nc3 e6 3.Nb5 Nh6 4.g4 Bb4 and 2.Nc3 Nh6 3.g4 e6 4.Nb5 Bb4 both reach
`rnbqk2r/pppp2pp/4pp1n/1N6/1b4P1/5N2/PPPPPP1P/R1BQKB1R w KQkq -` (API H = 61.125).
Expected: that member counted once, 61.125 instead of 62.125 in a fixture where it is alone. In the production cone, no change to the stored value.

Also required: a tree-shaped fixture (no repeats) must give exactly today's value; a cone containing a `+inf` member is `+inf`; a fully proven cone is 0; a frontier copy of an expanded position is not counted twice.

## 6. Open questions

For jean:
1. Top 5 Black replies by score (Black's best) or by H (the largest terms of the sum)? By H targets exactly the terms that can move the total. The probe used score.
2. Is `D = 6` right, given that the error that remains is bounded by `log2 k` of the dominant leaf? Or should the cone follow the dominant line deeper (top-1 for both sides beyond ply 6), where a repeat would actually show?
3. Should White's top-1 follow H (as the minimum rule does) or the score (`best_move`)? They differ where the lowest-entropy move is not the engine's choice.

For MoKy:
4. Which position prompted the report? If its repeated continuation is the dominant term, the fix moves it by 1.58 bits. If not, by less than the display step. A FEN would let us check it before and after.
5. Should the explorer say "counted once (transposition)" next to a reply whose continuation merges with a sibling's, so the sum stays readable by hand?

Data: probe script and raw responses kept outside the repository (`.scratch/`, git-ignored), 972 requests on 3-Dec-2026.
