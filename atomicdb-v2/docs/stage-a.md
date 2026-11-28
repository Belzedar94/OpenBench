# Stage (a): rules of chess, preparers, expansion

Phase 3 of `docs/atomicdb/v2-plan.md`, in the order of `rules-spec.md`
section 16 (phase 3). This file is the contract between the stage (a)
crates and their callers (the writer, the queue, the shim), and the record
of what was measured.

| Crate | Rules | Side |
|---|---|---|
| `av2-chess` | POS-1.1, POS-4.1, DTM-5.1 (engine), TB-1.1, TB-1.3, MPV-1.1, MPV-1.2, MPV-2.1, MPV-2.2 | anywhere (pure) |
| `av2-tb` | TB-1.1, TB-1.2 | anywhere (pure, reads the table files) |
| `av2-prepare` | MPV-2.4, TB-2.1, TB-2.2, TB-2.3, TB-3.1, the engine `Zeroing` oracle | preparers (before the writer) |
| `av2-expand` | POS-2.1, POS-5.1, EXP-1.1 | `prepare` before the writer, `expand` inside it |

## 1. The rules of chess are v1's library

`av2-chess` compiles the Fairy-Stockfish sources of production's
`pyffish 0.0.89+variantcache` (KOTH-Stockfish `b523fd1d`, `fsf/VENDOR.md`)
with pyffish's flags. Equivalence with v1 (PR #360): 1,079,507 positions and
23,097,384 children (production's own `logic.py` and `.so` for 90,137 of
them, incl. 20,436 stored keys), every field, 0 differences, from 1 and 8
threads. In-process threads are safe; no process pool.

**Every FEN from outside goes through `pf::validate_fen` first** (owner,
28-Nov): like pyffish, the movegen trusts its input.

## 2. Contract with the queue: revival

v1 revives a tombstoned child (`priority <= DEAD/2` -> 0.0) whenever an
expansion, a link or a revocation reaches it (EXP-1.1, POS-3.1, REV-1.4).
v2 stores no priority (D5), so `av2_expand::expand` writes nothing for it
and returns the children it reached instead (owner, 28-Nov: a new edge into
a dead node is the revival signal). **The writer sends
`av2_queue::Input::Revive { positions }` with `Expansion::children`
(deduplicated) after every expansion**, as `docs/queue.md`'s integration
contract lists. The same applies to the link and revocation doors when they
are ported.

## 3. Tablebases

`av2-tb` probes with `shakmaty-syzygy`. Equivalence with python-chess on
the same files (PR #360): all 1,345 TB-shaped production rows and all
101,731 positions of random walks from them agree; the only disagreements
are random placements where the side not to move is in check (unreachable).
**The service opens the tables with `Access::Mmap`** (owner, 28-Nov): 1-4 us
per warm probe against python-chess's 52-115 us.

`av2_prepare::tb::ServerTables` holds the prober (`WdlProbe`: the real
tables or a closure in tests) and the server's horizon
(`ATOMICDB_TB_SERVER_MAX_MEN`: **6 on production**, 5 is only v1's settings
default). Who is believed beyond the horizon (`is_staff` or
`ATOMICDB_TB_TRUSTED`, production `belzedar`) is the caller's
`Submitter::trusted_beyond_tables`; trust changes are facts in the log
(determinism register 11).

## 4. Mate proofs with a step budget (D1)

`av2_chess::mate` is `logic.verify_mate_pv`, `walk_pv` and
`prove_forced_mate` line by line. The only change is D1: v1's monotonic
`deadline` becomes `Steps`, a shared work counter.

- A step is one position entered by the proof (v1's `visited`, counted on
  entry, root included) or one ply walked by `verify_mate_pv`/`walk_pv`
  (plus one for judging the end of a mate line).
- Where v1 asks `monotonic() >= deadline`, v2 asks `Steps::exhausted()`, at
  the same places; `Steps::unlimited()` is v1 with `deadline=None`.
- `prepare_mate_proofs` shares one budget between the verifications, the
  proofs and the TB lines of a landing, as v1 shares one allowance.
- The per-proof `budget_positions` (200,000) is unchanged.

### Calibrating the mate-proof budget

Measured on production (28-Nov, read-only, `nice 19`, one core): 572
stored `MATE_PV` witness lines (`TABLESAMPLE SYSTEM (0.01)`), each proved
as `prepare_mate_proofs` asks (`max_plies = len + 2`, the line as hint,
200,000 positions), with v1's own `logic.py` and no deadline:

| | |
|---|---:|
| v1 cost per position entered (cold memo) | **17.9 us** |
| positions v1 enters in production's 1.0 s | **~56,000** |
| (in the repository's 2.5 s) | (~140,000) |
| PROVEN proofs, positions needed: median / p90 / p99 / max | 1,460 / 91,000 / 162,000 / 181,000 |
| PROVEN proofs that need more than 1.0 s of v1 | 35 of 214 |

**`ONLINE_MATE_PROOF_STEPS = 140,000`** (owner, 28-Nov 13:08 UTC): the
work of the repository's 2.5 s, not production's hot-patched 1.0 s (which
would be ~56,000). In the sample, all but 5 of the 214 PROVEN lines certify
within it, against 179 under production's second. **Expected, listed
difference for the shadow comparison:** lines that production degrades to
ENGINE because its 1.0 s ran out (about 30 of every 214 proven lines in the
sample) are certified ANDOR by v2, with the proof's slack instead of the
length bound; nothing else changes, and v2 always certifies the same lines
whatever the load. The verification of the lines themselves costs one step
per ply, negligible next to the proofs.

Equivalence of the proofs with v1 (same run): **1,714 proofs (three
variants per line: hinted, a horizon one ply short, unhinted), 80 million
positions entered, verdict and worst run equal in every case**; 572
`verify_mate_pv` answers equal. The node counts are equal too (the
`test_proofs.py` real lines pin the exact budget at which each proof stops
fitting), so v2 enters the same positions in the same order.

## 5. Findings for other ports

- **Zeroing, castling** (for `av2-rules`): `exact::BoardZeroing` says a
  castling move whose UCI destination is an occupied square (the king's own
  square or its rook's, in the Chess960 starts of the tree: `c1c1`,
  `d1c1`) is zeroing; the engine (and v1) say it is not. 14 of 2,053,979
  moves of the production golden set differ, all castling;
  `av2_prepare::FsfZeroing` agrees with v1 on all of them
  (`examples/zeroing_diff.rs`).
- **pyffish's uninitialised value**: `is_immediate_game_end` returns garbage
  in its second slot when the game does not end; v1 never reads it.

## 6. Measuring

```
cargo run --release -p av2-chess   --example equiv     -- golden.jsonl...      # identity and movegen vs v1
cargo run --release -p av2-chess   --example bench     -- golden.jsonl 5000    # movegen/key/expansion per thread
cargo run --release -p av2-tb      --example tbequiv   -- "DIR;DIR" --mmap g.jsonl
cargo run --release -p av2-prepare --example mate_equiv   -- prod_mate.jsonl    # proofs vs v1, calibration
cargo run --release -p av2-prepare --example zeroing_diff -- golden.jsonl...
```

Golden data: `crates/av2-chess/tools/golden.py` (positions, from a FEN list
or random games), `crates/av2-chess/tools/golden_mate.py` (stored witness
lines), `crates/av2-tb/tools/tb_golden.py` (endgames); all run v1's own
`atomicdb/logic.py` on an installed pyffish / python-chess.
