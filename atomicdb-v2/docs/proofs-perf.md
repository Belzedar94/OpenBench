# The online mate proofs: speed and scaling (29-Nov-2026)

The shadow's profile (29-Nov-2026) found landings bound by the
mate proofs of preparation (`av2_prepare::mate::prepare_mate_proofs`, D1
budget `ONLINE_MATE_PROOF_STEPS = 140,000`): 17% of jobs carry proof work and
take 99.9% of the preparation time, 2.6 s each on one core, and the pool of 4
preparer threads delivered about 2.9 cores because of a lock in the chess
library.  Neither the budget nor the synchronous pass changed here (owner
decisions); every verdict, worst run and step count is the same as before,
bit for bit.

## 1. The lock was the C++ library's iostreams

With the Microsoft C++ library every `std::istringstream` /
`std::ostringstream` builds a `std::locale` under the process-wide locale
lock, and every formatted number or whitespace skip calls `std::use_facet`,
which takes that lock again.  Fairy-Stockfish parses a FEN with an
`istringstream` (`Position::set`) and writes one with an `ostringstream`
(`Position::fen`), and the shim calls both for every position: once per
legal-move list, once per child.  So every library call of every thread went
through one lock.

Changes (all in `av2-chess`):

- `fsf/src/av2_fenio.h`: `FenIn` / `FenOut`, stream-free stand-ins that do
  exactly what the streams did for the operations `position.cpp` uses
  (failure states included); `position.cpp` uses them (three lines, see
  `fsf/VENDOR.md`).
- `build.rs` defines `NO_THREADS`, upstream's own switch: `do_move` no longer
  bumps the node counter of `Threads.main()`, one cache line every thread
  wrote on every move.
- Fewer trips to the shared heap: the shim keeps the FEN it hands to
  `Position::set` and the FENs `Position::fen` writes in thread-local buffers;
  `pf` passes FENs through a thread-local C string; `av2fsf_legal_move_count`
  counts moves without building their strings (the proof and `terminal_status`
  only need the count); `canonical_fen` builds its result in one allocation;
  the proof's memo interns every FEN once (a child list is a list of
  numbers, the path a flag per position: no string per child or per path
  entry), and moves are ordered on the stack.

None of this changes an answer:

| check | result |
|---|---|
| `examples/equiv.rs` against v1's own pyffish outputs (`prod_sample`, `prod_ep`, `prod_playout`), 6 threads | 90,137 positions, 2,053,979 children, **0 differences** |
| `examples/fen_dump.rs`, old build against new on the same fuzzed inputs (every shape the structural and public gates let through), seeds 1-3 x 150,000 | 74,987 accepted inputs, **identical output files** |
| `tests/threads.rs`, `tests/v1_ported.rs`, `tests/mate.rs`, `tests/public_fen.rs`, `tests/san.rs`, `tests/v1_ep_audit.rs` | green |

### Scaling of the proof search (`examples/proof_threads.rs`)

Threads proving the 572 hinted witness lines of v1's proof corpus
(`prod_mate.jsonl`), each proof capped at 20,000 steps, 8 s per point, on the
tower (5950X, 16 cores / 32 threads, other load 10-15%), system allocator:

| threads | before: steps/s | before: wall per step | after: steps/s | after: wall per step | after: cpu/wall |
|---:|---:|---:|---:|---:|---:|
| 1 | 63,434 | 15.8 us | 205,963 | 4.9 us | 1.00 |
| 2 | 91,264 | 21.9 us | 367,358 | 5.4 us | 1.00 |
| 4 | 82,398 | 48.5 us | **708,669** | 5.6 us | 1.00 |
| 6 | 43,097 | 139 us | **854,417** | 7.0 us | 0.98 |
| 8 | 38,656 | 207 us | 800,165 | 10.0 us | 0.92 |
| 12 | 22,470 | 534 us | 460,455 | 26 us | 0.53 |
| 16 | 17,804 | 899 us | 384,640 | 42 us | 0.43 |

Whole-budget proofs (cap 140,000, the landing's budget; their memos hold
tens of thousands of positions), after: 255,507 / 857,158 / **1,088,726** /
859,131 steps per second at 1 / 4 / 6 / 8 threads.  Before the memo interned
its FENs the same run fell to 270,439 at 8 threads (each long proof allocated
a string per child and per path entry, hundreds of megabytes freed at once).

- One thread: 15.8 us per step before, 4.9 us after (3.2x: the stream
  constructions and the allocations were most of a library call even without
  contention).
- The best pool size moves from 2 threads to 6: 854,417 steps/s against
  91,264 (9.4x); on the follower's 4 threads, 708,669 against 82,398 (8.6x).
  v1's peak (about 7.5 results/s, 17% with proof work, 101,000 steps each:
  the shadow's profile) needs about 130,000 steps/s: 4 threads now give
  5.5 times that.
- Past 8 threads the threads wait (cpu/wall falls to 0.4): the Windows heap.
  With mimalloc as the Rust global allocator (`--features mimalloc`) there is
  no collapse (12 / 16 threads: 648,318 / 543,945 steps/s) but no gain at 6-8
  either (731,157 at 6): the useful pool is 6 threads on this machine.
  Production runs static musl binaries, whose allocator has a global lock
  too: measure there before raising the pool (not measured here: nothing ran
  on production).

## 2. Remembering proofs (`av2_chess::mate::ProofCache`)

`ProofCache::prove` answers exactly what `prove_forced_mate` answers and
charges exactly the same steps.  Why that holds: the search is a pure
function of `(canonical root, hint, winner, max_plies, budget_positions,
track_run)` (the library keeps no state between calls, the movegen order is
fixed), and the budget is only checked on entering a position.  So a search
that finishes after entering `V` positions finishes the same way under any
limit `>= V` and spends `V`; under a smaller limit `L` it enters exactly `L`
positions, spends them and is INCONCLUSIVE.  The cache stores, per key,
either `Done { verdict, worst_run, V }` or `Exceeds(n)` (it ran out at `n`)
and derives the answer for any budget; a miss searches, up to
`max(caller's limit, min(budget_positions, ceiling))` so that the outcome
also answers later callers with a larger budget (`ceiling` =
`ONLINE_MATE_PROOF_STEPS` for the preparers: landings' budgets differ by the
steps their earlier checks spent).  Bounded in bytes (two generations, an
approximate LRU, 64 shards); `save` / `load` persist the outcomes (header:
format number and the library's banner; derived data, rebuildable).

`av2_prepare::mate::prepare_mate_proofs` uses the process's cache
(`proof_cache()`, `AV2_PROOF_CACHE_MB`, default 32 MB, 0 = off;
`set_proof_cache` to replace it).

Evidence (`tests/proof_cache.rs`): 120 lines of v1's proof corpus (verdicts
and runs equal to v1's) asked under every budget around the edge (0, 1,
V-1, V, V+1, V/2, 3V, 10^6, unlimited, partly spent), in both orders, of a
warm cache, a cache with a ceiling and an empty one: every answer and every
step count equal to `prove_forced_mate`; save/load round trip; a cache too
small to hold anything for long; four threads sharing one cache.  The whole
corpus (`AV2_PROOF_CORPUS=prod_mate.jsonl`, ignored by default): 1,714
proofs under 140,000, 56,000 and 139,963 steps, cold and warm, 10,284
answers equal; every unlimited proof equal to v1's verdict and run.
`examples/proof_dump.rs`, the old build against the new on the same 1,714
proofs x 4 budgets (1,000 to 140,000 steps): verdict, run, positions entered
and steps left identical (the search's internals changed: interned FENs).
The golden landings through the whole preparation with and without the
cache: every `PreparedLanding` identical (section 3).

**What it is worth on v1's stream: almost nothing.**  The premise was that
the same mate line comes back at every position along it and in every
re-search.  It does come back, but as a different proof: the next position
along the line is a different root two plies deeper, and a re-search returns
a different line.  `examples/proof_stream.rs` (av2-landing) read the
shadow's facts (v1's `IngestJob` payloads, 33 hours, 28-29 Nov): 361,683
jobs, 307,416 mate lines, **0 proofs asked twice** (named by position, line
and side; even by position, first move and side: 0 roots asked twice); only
949 jobs (0.26%) searched a position searched before.  On the golden
landings: 0 hits in one pass, 100% when the same landings are prepared again.
A miss costs 0.02% more search (the ceiling extension: 3,315 positions over
16.2 million).  It stays on by default (32 MB) for inputs that do repeat
(replays, a landing prepared again); `AV2_PROOF_CACHE_MB=0` turns it off.

Sub-results within one proof: the proof already remembers the movegen's
answers per position (`Memo`, as v1's process memo).  A transposition table
that skipped subtrees would change how many positions a proof enters, so the
steps it spends, so the verdicts at the edge of the budget: it is not
allowed.  A movegen memo shared between proofs was tried and dropped: on the
golden landings it answered 0.6% of its lookups (44,565 of 7.3 million), held
1.4 GB, and with the Windows heap threads sharing it ran slower than without
it.

## 3. The preparation stage on production's landings

`examples/proof_replay.rs` (av2-golden): the `stage_a` golden landings
(v1's payloads, 28-Nov), prepared as the service prepares them
(`prepare_from`, D1 budget), file order, threads taking the next job; before
= `origin/atomicdb-v2` at `ca666c71` (`examples/prepare_landings.rs`, same
jobs), after = this branch.

374 landings (no worker TB), 145 of them with proof work (39%, more than
the shadow's 17%), 16.2 million proof steps charged in all, the same in
every run:

| threads | before: jobs/s | before: all jobs p90 / p99 | after: jobs/s | after: proof jobs p50 / p99 | after: all jobs p90 / p99 |
|---:|---:|---|---:|---|---|
| 1 | 2.3 (160.5 s) | 1.64 s / 2.25 s | 7.3 (51.4 s) | 374 / 853 ms | 526 / 753 ms |
| 4 | 3.6 (102.8 s) | 4.08 s / 5.87 s | **23.2** (16.1 s) | 440 / 1,163 ms | 632 / 969 ms |
| 6 | 1.3 (285.0 s) | 16.9 s / 24.2 s | **29.6** (12.6 s) | 529 / 1,334 ms | 733 / 1,076 ms |
| 8 | not run | | 26.1 (14.3 s) | 801 / 1,793 ms | 1,083 / 1,642 ms |

On the follower's 4 threads the preparation stage runs 6.4x faster; with 6
threads, 8.2x the old best (4 threads).  The median job (no proof work):
1.4 ms before on 4 threads (0.6 ms on 1), 0.3 ms after.

With the cache (4 threads, same landings): a first pass gets 0 hits (25.3
jobs/s, every `PreparedLanding` identical to the uncached run); a second pass
of the same landings answers all 180 proofs from the cache (8,157 jobs/s,
proof jobs p99 2.3 ms, all 374 identical again).

## 4. Text again (1-Jan-2027)

On the server the landing threads took 5 of its 12 processor threads, half of
it in these proofs, and most of that in reading and writing FENs.  Now:

- `av2fsf_children` makes and takes back every move on one position; it set up
  the parent from its FEN once per child before;
- `av2fsf_has_legal_move` stops at the first legal move, for the questions
  that need no count (`terminal_status`, the proof's leaves);
- `Node::compute` reads each child's text once, and `FenOut` writes one digit
  without `vsnprintf` (musl's `std::to_string`).

270 proofs under four budgets: the same verdicts, runs, positions and steps
left, 29 s of processor time instead of 104 s (33 to 6 microseconds a step).
396,788 real positions have the same 7,030,011 children, byte for byte
(`examples/children_dump.rs`).

## 5. Not done / to decide

- The allocator of `av2-server`'s binaries (mimalloc or not) matters only
  past 8 preparer threads on the tower; on production's musl build it is
  unmeasured.  Owner of the binaries: core.
- `--preparers` (default 4 in `av2-follow`) can go to 6 on the tower.
