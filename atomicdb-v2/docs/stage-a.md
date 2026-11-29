# Stage (a): rules of chess, preparers, expansion

Phase 3 of `docs/atomicdb/v2-plan.md`, in the order of `rules-spec.md`
section 16 (phase 3). This file is the contract between the stage (a)
crates and their callers (the writer, the queue, the shim), and the record
of what was measured.

| Crate | Rules | Side |
|---|---|---|
| `av2-chess` | POS-1.1, POS-4.1, DTM-5.1 (engine), TB-1.1, TB-1.3, MPV-1.1, MPV-1.2, MPV-2.1, MPV-2.2 | anywhere (pure) |
| `av2-tb` | TB-1.1, TB-1.2 | anywhere (pure, reads the table files) |
| `av2-prepare` | MPV-2.4, TB-2.1, TB-2.2, TB-2.3, TB-2.5 (routing), TB-3.1, SOL-1.1 to SOL-1.4 (certificate replay), the engine `Zeroing` oracle | preparers (before the writer) |
| `av2-expand` | POS-2.1, POS-5.1, EXP-1.1 | `prepare` before the writer, `expand` inside it |
| `av2-closure` | MPV-2.6, MPV-2.7, MPV-2.8 (gate), MPV-3.1, MPV-4.1, MPV-5.1 to MPV-5.4, REV-1.1 to REV-1.4, REV-2.1, REV-3.1 (intent), REV-4.1, TB-2.4, TB-5.1, SOL-2.1 to SOL-2.5, SOL-3.4 | the writer (closure doors) |

## 0. Wiring a landing (for the landing pipeline)

The order is v1's (`rules-spec.md` section 2.1 and 2.2); the functions are:

1. **Preparers**, before the writer: `av2_prepare::route::route_landing(fen,
   open, tb_wdl, tb_dtz, submitter, lines, tables,
   Some(ONLINE_MATE_PROOF_STEPS), &mut events)` (TB-2.5) gives
   `WorkerTb(None)` (rejected: the job ends `tb_rejected`, **no line is
   ingested**, no engine time credited), `WorkerTb(Some(p))` /
   `ServerTb(p)` (close by tables), or `Lines { lines, prepared }` (the
   normalised lines and `prepared.lines[index]`, v1's `mate_proofs`).
   `av2_expand::prepare(fen)` gives the expansion.
2. **Writer, TB result**: `av2_closure::tb::apply_prepared_tb(g, env, out,
   pos, &p)` (TB-2.4; it climbs from the position itself).
3. **Writer, ordinary landing**, inside the landing (EXP-2): after
   `av2_expand::expand`, for each line in line order whose move has an edge
   `pos -> child`: the claim seeding (CLM-1) first, then, when
   `prepared.lines.get(&index)` exists,
   `av2_closure::mate::apply_prepared_line(g, env, out, pos, child, prepared,
   trusted, tables)` (MPV-3.1, MPV-4.1, MPV-2.7, MPV-2.8, MPV-2.6 in v1's
   order). Its `LineOutcome`: `closed_keys` join the landing's
   `closed_keys` (cascade seeds and the parents' audience, EXP-6.1),
   `revoked` is `revoked_here`, `closed`/`certified` are the counters, and
   when `skip_best_eval` is set v1 `continue`s before the line's eval counts
   for the pass's best move.
   `trusted` = `TrustSet::account_trusted(delivering_account(task.delivered_by,
   payload.username))` (REV-2.1).
4. **`Out`** of every door: `events` are `DBEvent` rows (other than
   `NODE_CLOSED`, which goes through `Effects::node_closed` with the env's
   attribution); `intents` go to their owners in order:
   `RecordPendingClaim` / `RefutePendingClaims` (claims, CLM-4),
   `DisputedReanalysis` (queue, REV-3.1: raise the highest-generation PENDING
   task to 2,000,000,000 nodes and multipv 2, or create one),
   `Revive { positions }` (queue `Input::Revive`, REV-1.4).
5. **Other doors**: `av2_closure::revoke::revoke_closure` (REV-1.1; called by
   MPV-3.1 and SOL-2.4 already, and by `verify_mates` / `recertify_mates`),
   `av2_closure::chain::materialise_won_line` (MPV-5.1; also the proven-line
   jump and `materialise_mate_lines`), `av2_closure::solve::apply_solve_result`
   (SOL-2.1, with the attribution source `SOLVE`; verification first with
   `av2_prepare::solve::verify_certificate`), `av2_closure::tb::plan_tb_sweep`
   then `apply_prepared_tb` per item (TB-5.1, attribution of each item's
   first task).

Differences from v1 that are not semantic: `CLOSURE_REVOKED.revived` is
null and `.requeued` a boolean (tombstones and task ids are the queue's,
D5); a TB-2.5 worker WDL with no tables configured is rejected without a
`TB_REJECTED` event (production always has tables); the won-line walk is
v1's step-by-step form (v1's batched form writes the same rows); the
queue's numbers of `CLOSURE_REVOKED` are settled by the writer (section 0b).

## 0b. Certificates, revocation, trust and claims (SOL-1..3, REV-1..4, CLM-4, CMD)

Owned by the `certs` agent from 28-Nov. The signatures the landing calls
are unchanged; what was added is listed per module.

| Module | Rules | API | Called by |
|---|---|---|---|
| `av2_prepare::solve` | SOL-1.1..1.4 | `compress`, `decompress`, `parse_header`, `verify_certificate[_limits]` -> `Report` (unchanged); `verify` (same, error as `Rejection`) | the solver submit door, before the writer; CMD-3 |
| `av2_prepare::survive` | SOL-3.1..3.3, SOL-3.5 | `verify_certificate(text, root, SurvivalLimits) -> SurvivalReport` (rejection codes as v1), `verify_certificate_auto` (v1's routing for the `verifier` label), `declared_states`, `fortress_indicators`, `fortress_suspected`, `STAGE_BUDGETS` | the submit door; the solve scheduler |
| `av2_prepare::verdict` | SOL-2.1 steps 1-2 | `prepare_solve(outcome, blob, root_fen, goal, native_present) -> Prepared { verification, certificate_bytes, verify_seconds }`; `Prepared::task_fields()` (the `SolveTask` columns), `rejected()`; `Verification` (re-exported as `av2_closure::solve::Verification`) | the submit door |
| `av2_prepare::{container, py, rejection}` | SOL-1.1, Python string semantics | gzip as `gzip.GzipFile`, `int()`/`strip`/`split`/`repr` as Python | the verifiers |
| `av2_closure::revoke` | REV-1.1..1.4, REV-3.1 | `revoke_closure(g, env, out, seed, reason, requeue, mark_disputed) -> RevokeReport` (unchanged), `revoke_closure_guarded`, `settle_revocation_event`, `plan_disputed_reanalysis -> Reanalysis` | `mate` (MPV-3.1), `solve` (SOL-2.4), `regrade` (CMD-1/2); the queue applies REV-3.1 |
| `av2_closure::trust` | REV-2.1, SOL-2.6 | `TrustSet { gate, accounts, tb_trusted, staff }`: `account_trusted`, `trusted_submitter`, `apply(&TrustChange)`; `delivering_account` | the landing (`trusted` of `apply_prepared_line`), the submit door, TB-2.2 |
| `av2_closure::claims` | CLM-4.1 | `ClaimBook`: `apply_intent(&Intent, provenance, now)`, `resolve(pos, status, now)`, `record`, `refute`, `open_on`, `take_changes`, serde snapshot + `restore` | the writer |
| `av2_closure::solve` | SOL-2.1 tree half, SOL-2.2..2.5, SOL-3.4, REV-4.1 | `apply_solve_result(g, env, out, &SolveResult) -> SolveSummary` (unchanged), `close_by_certificate` (now public: CMD-3) | the writer, after the queue's `SolveSubmit` (attribution `SOLVE`) |
| `av2_closure::regrade` | CMD-1, CMD-2, CMD-3 | `apply_mate_regrade(g, env, out, &MateRegrade) -> RegradeOutcome`, `regrade_candidates`, `mate_proof_seeds`, `budget_for_witness`, `already_certified_budget`, `recover_witness`, `certificate_rejected`, `close_by_stored_certificate` | the writer, one input per row of a `verify_mates` / `recertify_mates` / `verify_certificate` pass |

### What the writer does with the doors' output

1. **Intents, in order, after each door call** (one input's intents before
   the next input: a reanalysis one revocation asks for is absorbed by a later
   closure, as in v1):
   - `Revive { positions }` -> `av2_queue::Input::Revive`; count how many of
     them were tombstones (`QueueState::is_dead` before reviving);
   - `DisputedReanalysis { pos }` -> the queue applies
     `revoke::plan_disputed_reanalysis(pending, visits, generations)`
     (raise the highest-generation PENDING task to 2,000,000,000 and
     `multipv = 2`, or create one at the first unused generation from
     `max(visits, 0)`, source `AUTO`, never rate-limited). **The queue has no
     input for this yet** (`av2-queue` to add);
   - after a revocation's `Revive` (and its `DisputedReanalysis`, if any):
     `revoke::settle_revocation_event(out, revived, requeued_task_id)`, which
     writes v1's two numbers into `CLOSURE_REVOKED` (the door writes `null`
     and a boolean);
   - `RecordPendingClaim` / `RefutePendingClaims` -> `ClaimBook::apply_intent`
     with the landing's closure provenance.
2. **Every closure** (`Effects::node_closed`, CAS-7.1): besides
   `Input::PositionClosed`, `ClaimBook::resolve(pos, status, now)`.
3. **Trust** is writer state: `TrustSet` changed only by `TrustChange` inputs
   (logged), read at each landing and submission.

### Solver submissions (SOL-2.1, SOL-2.6)

The submit door (HTTP: agent `api`): authenticate, parse (outcome `PROVED`,
`DISPROVED` or `UNKNOWN` only, as v1: `DISPROVED_WHITE_WIN` is refused at the
door, Q7), certificate upload up to 4 MiB (413 above), then
`prepare_solve(outcome, blob, position_fen, goal, native_present)` outside
the writer. The writer applies the queue's `Input::SolveSubmit` (dup, lease
checks, FAILED/COMPLETED, Q-2.59..2.61) and, for a COMPLETED submission,
`apply_solve_result` under `SOLVE` attribution with
`trusted_submitter = TrustSet::trusted_submitter(user)`.

**For the queue (`av2-queue::SolveVerdict`)**: it carries `verified` and
`reason` only; v1 also stores `certificate` (the blob), `certificate_bytes`,
`certificate_nodes`, `certificate_format`, `survival_tau`, `survival_states`
(`Prepared::task_fields()`), and `advisory_pn/dn`, `telemetry`. And
`SOLVE_REJECTED` must be written once: the queue writes it today (with
`pos` where v1 writes `key`), and `apply_solve_result` also writes it for a
`Verification::Rejected`; the writer should call `apply_solve_result` only
for COMPLETED submissions (as v1 returns early) and the queue's payload
should use `key`.

### Port notes

- **Equivalence with v1** (v1's own code, run locally by the differential
  tests): the verifiers on 2,345 scenarios (1,704 SOLVE, 641 survival:
  random mates found in random games, v1's fixtures and mined certificate,
  fortress boxes, each mutated 1-3 times), every answer identical (report,
  or message and code) except 5 survival certificates whose states carry
  castling rights without the pieces (FENs the library calls invalid: v2
  refuses them as `state-not-canonical` before the movegen sees them, v1
  rejects them later with another code). The writer halves on 260 random
  graphs of real positions (121 revocations, 69 solver results, 36
  `verify_mates` and 34 `recertify_mates` passes): closure columns, events,
  tasks and tombstones identical in all 260.
- **Outside FENs** go through `validate_fen` first: the certificate root
  (SOLVE; with an expected root a different board/side/castling is "a
  different position" first, as v1) and every survival state.
- **D1**: the survival verifier's budget is v1's movegen count; v1's 120 s
  timeout of the native tool is dropped. v2's verifier is native code
  (100,000 positions/s, the native tool's speed), so it always runs;
  `verify_certificate_auto` keeps v1's routing only for the `verifier` label.
- **D3**: revocation queues parents in parent-list order, once per edge.
- **Ported as is** (owner): the revocation asymmetry (keep test on raw
  statuses, re-closing cascade with fresh context), Q9 double
  `MATE_PROOF_DISPUTED` (the landing's), Q10 (no signal on an open
  position), Q11 (upgrade of any non-ANDOR closure), Q7 (survival dead on the
  wire).

## 1. The rules of chess are v1's library

`av2-chess` compiles the Fairy-Stockfish sources of production's
`pyffish 0.0.89+variantcache` (KOTH-Stockfish `b523fd1d`, `fsf/VENDOR.md`)
with pyffish's flags. Equivalence with v1 (PR #360): 1,079,507 positions and
23,097,384 children (production's own `logic.py` and `.so` for 90,137 of
them, incl. 20,436 stored keys), every field, 0 differences, from 1 and 8
threads. In-process threads are safe; no process pool.

**Every FEN from outside is checked before the movegen sees it** (owner,
28-Nov; MoKy's review 29-Nov): like pyffish, the movegen trusts its input and
a malformed FEN can crash the process. A FEN from the public (FEN box,
request API, URLs) goes through `av2_chess::checked_fen` (v1's
`_parse_public_fen`); any other outside FEN
(certificate roots, survival states, stored FENs) through
`pf::validate_fen`, which refuses in Rust whatever fails
`public::structurally_safe` before Fairy-Stockfish's own validator runs:
fuzzing showed that validator corrupts the heap on malformed boards. See
section 5 and `examples/fuzz_fen.rs`.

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
cargo run --release -p av2-prepare --example certs_bench                       # SOL-1/SOL-3 verifier speed
cargo run --release -p av2-closure --example revoke_bench                       # REV-1 speed
cargo test -p av2-prepare --test v1diff_certs                                    # verifiers vs v1 (verifiers_v1.json)
cargo test -p av2-closure --test v1diff_certs_graph                              # REV/SOL-2/CMD vs v1 (graph_v1.json)
```

Golden data: `crates/av2-chess/tools/golden.py` (positions, from a FEN list
or random games), `crates/av2-chess/tools/golden_mate.py` (stored witness
lines), `crates/av2-tb/tools/tb_golden.py` (endgames); all run v1's own
`atomicdb/logic.py` on an installed pyffish / python-chess.
