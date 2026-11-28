# The semantic bridges: shim and golden cases

Plan `docs/atomicdb/v2-plan.md`, sections 7.1 and 7.2. Two ways of checking
that the v2 rules do what v1 does, both built on the same crate:

| Piece | What it is |
|---|---|
| `crates/av2-shim` | v1 `atomicdb_position` rows <-> v2 records (exact, or an error naming the column), `ShimGraph` (v1 rows in the in-memory v2 graph, the rows to write back), the registry of v2 entry points by v1 name |
| `crates/av2-py` | the `av2` Python extension (PyO3) that v1's test suite calls |
| `atomicdb/v2shim/` | the Django side: export, call, write back (`bridge`), routing of ported functions (`intercept`), the test runner and its per-test report (`runner`) |
| `crates/av2-golden` | replays v1's recorded batches (`atomicdb/golden_cases.py`, PR #338) on v2 and classifies every difference |
| `scripts/build_av2_py.py`, `scripts/shim_report.py` | build the extension; summarise a run and keep the ratchet |
| `.github/workflows/atomicdb-v2-shim.yml` | CI for both |

## Registering a ported function

One line in `crates/av2-shim/src/registry.rs`, block "ported v1 functions":

```rust
entry!("ingest.backup_cascade", adapters::backup_cascade),
```

The name is the v1 dotted name (`module.function` under `atomicdb/`). The
function has the signature `EntryFn`:

```rust
fn backup_cascade(ctx: &mut Ctx<'_>, args: &Args) -> Result<Value, EntryError> {
    let seeds = args.positions(ctx.graph, 0, "seed_keys")?;
    let report = av2_rules::cascade::backup_cascade(ctx.graph, &seeds, &mut env)?;
    ctx.writes.insert("$out".into(), json!({"report": {"changed": ...}}));
    Ok(json!(report.changed.len()))
}
```

- `ctx.graph` is a `ShimGraph`: it implements `GraphRead + GraphWrite`, so
  the rules run on it unchanged; whatever they change is written back.
- `Args` decodes the call as Python made it: positions (`{"$pos": key}`, a
  `Position`, a key string), lists, sets and querysets of them, integers,
  booleans, strings, moves; `args.kwargs` has the rest as JSON.
- `ctx.facts`: facts to log. An `Opaque` fact whose kind is upper case is a
  `DBEvent` kind: the adapter writes that event with the fact's data as
  payload (`av2_rules::effects::Event::to_fact` produces exactly that).
- `ctx.writes`: rows for tables outside the graph, `{table: [rows]}`
  (created, or updated by primary key); `$out` fills a dict the caller
  passed (`report=`); `$calls` asks for follow-up v1 calls after the
  write-back (a side effect another port owns, such as
  `proof.refresh_proof_numbers` at the end of a cascade; it goes to v2 as
  soon as that one is registered too).
- `entry!(name, f, tables = ["atomicdb_analysistask"])` exports extra tables
  into `ctx.extra.tables`.
- `ctx.constant("ingest", "CASCADE_GUARD_LIMIT")` and
  `ctx.setting("ATOMICDB_FRESH_CONTEXT")`: v1's module constants and
  settings as they are at the call (a test that patches a constant sends
  the patched value; a golden case sends the values it was recorded with).
  Build the rules' configuration from them, not from Rust defaults.
- `ctx.stubbed("ingest", "_loop_at_best_exit")`: whether the caller had
  replaced that function of those modules with a `unittest.mock` object
  (`bridge.export_stubs`), for v1 tests that switch a rule off that way.
- The return value is JSON; `{"$pos": key}` comes back to Python as a
  `Position`, `{"$set": [...]}` as a set, `{"$tuple": [...]}` as a tuple.

- `ctx.extra.prepared`: what a Python preparer read from v1's other models
  before the call (`atomicdb/v2shim/prepare.py`, `PREPARE[name]`), v2's
  "prepared inputs". Preparers only read; writes go back as `$calls` to the
  `apply_*` helpers of the same module (e.g. the quality arm's purchases of
  the ascent: room in, `apply_purchase` out).

Adapters live in `crates/av2-shim/src/adapters.rs`:

| v1 function | v2 | notes |
|---|---|---|
| `ingest.backup_cascade` | `av2_rules::cascade` | `report['changed']`; `NODE_CLOSED` runs v1's `_emit_closure_events` after the write-back (provenance, claims, tasks, campaigns belong to other ports); guard/cycle events as `DBEvent`s; the proof refresh is a follow-up `proof.refresh_proof_numbers` |
| `ingest.backup_backed_evals` | `av2_rules::ascent` with `loops::V1Loops` | quality-arm purchases through a `TaskSink` fed by `prepare._quality_arm`, written back by `prepare.apply_purchase` |
| `proof.refresh_proof_numbers` | `av2_proof::Proofs::refresh` | campaigns and `ProofNode` rows from the exported tables, v1's key order (`KeyOrdered`), `PROOF_*` constants as the test has them, solve gate from `ATOMICDB_SOLVE_GATE` (off by default); rows written back by (campaign, position) |
| `ingest.request_analysis` | `av2_queue::QueueState::apply(Input::Request)` | tasks (epoch ms) and stored priorities from `prepare._queue`; deltas written back by `prepare.write_tasks`; returns v1's `RequestOutcome`; the both-flags `ValueError` |
| `propagation_queue.drain_batch` | `av2_rules::climb` per closure source | golden cases; not the queue arms after the climb, the job summaries or `_after_commit` |
| `ingest.next_tasks` | `av2_queue::RegretSelector` + `Input::Mint` | the regret path on the stored priorities (`prepare._queue`), tombstones imported; returns the PENDING tasks (`{"$task": id}`, decoded through `prepare.TASK_IDS`); the pn selector and the inline refresh fall back to v1 |
| `ingest.enqueue_coverage_completion` | `arms::coverage_gap` + `Input::Arm(Coverage)` | scan in v1's `-updated` order (`prepare._coverage`) |
| `ingest.enqueue_engine_debt` | `arms::scan_engine_debt` + `Input::Arm(Debt)` | candidates in key order; `SolveTask` rows from `prepare._solves`, new ones written back by `prepare.write_tasks` |
| `ingest.refresh_priorities` | `av2_proof::priority::priorities` | the v1 engine (global regret walk from the start position); tombstones = stored `priority <= DEAD/2`; votes of ACTIVE campaigns; `top_k` returns v1's `_TopK` dict and writes nothing; otherwise changed priorities written back and the pass booked (`_priority_refresh_cache`, `_record_pass`) by `prepare.write_priorities`; `ATOMICDB_SELECTOR_V2` (bounded engine) falls back to v1 |

**Partial ports fall back per call.** An adapter returns
`EntryError::NotPorted` when the call asks for something v2 cannot be told
about, and `intercept` runs that call on v1 (counted as a v1 call):

- a v1 constant v2 hard-codes was patched by the test (`queue_constants_hold`,
  `priority_constants_hold`, `rules_constants_hold`: e.g.
  `SERVER_PICKED_MIN_NODES = 0`, `BACKED_ECHO_PLIES = 10**9`,
  `BACKED_CYCLE_MAX_NODES = 0`);
- a v1 loop internal was replaced by a function of the test (a spy:
  `bridge.export_stubs` sends it as `spy:ingest._loop_at_best_exit`,
  `ctx.spied`);
- the ascent runs inside `ingest.carried_cuts()` (BKD-9.2, not ported);
- `request_analysis` falls to `request_subtree` (Q-7.10; av2-queue answers
  `saturated`);
- a setting selects an engine that is not ported (`ATOMICDB_SELECTOR=pn`,
  `ATOMICDB_INLINE_SELECTOR`, `ATOMICDB_SELECTOR_V2`).

`won_line = ''` maps to NULL (v1's only reader, `enqueue_engine_debt`,
excludes both).

Loops are `V1Loops` with the `BACKED_LOOP_MAX_SECONDS` / `BACKED_CYCLE_MAX_SECONDS` the caller had
(`adapters::loops_from`; a test that mocks `_loop_at_best_exit` out gets a
zero loop budget, which skips the rule as the mock does; one that mocks
`_rows_that_wait` out gets `RulesConfig::waiting = false`).

An adapter that must raise what v1 raises returns
`EntryError::Raise("ValueError", message)`.
Nothing else is needed on the Python side: `intercept` routes every name
`av2.entries()` lists. Golden cases use two names: `propagation_queue.drain_batch`
(a climb) and `ingest_queue.apply_job` (a landing).

## Running v1's tests on v2

```
python atomicdb-v2/scripts/build_av2_py.py            # once per Rust change
ATOMICDB_ENGINE=v2 python manage.py test atomicdb \
    --testrunner atomicdb.v2shim.runner.ShimRunner --portability portable \
    --shim-report shim-v2.json
python atomicdb-v2/scripts/shim_report.py shim-v2.json --v1 shim-v1.json \
    --baseline atomicdb-v2/docs/shim-baseline.txt
```

Without `ATOMICDB_ENGINE=v2` the same command runs on v1. What happens on v2:

1. The runner wraps every v1 function the tests drive (the `functions`
   column of `test-map.csv`) and every ported name, in its module and in
   every `atomicdb` module that imported it by name.
2. A call the **test** makes to a ported function goes to v2: all
   `Position` and `Edge` rows are exported (a test database holds a few
   hundred), loaded into a fresh `ShimGraph` (ids in creation order, the
   loader's rule), the entry runs, and the changed columns, created
   positions and edges, events and other rows are written back; the
   `Position` instances the test passed in are updated in place.
3. A call to a function not ported yet runs on v1, and so does everything
   that function calls inside itself: setup stays on v1, the act under test
   moves to v2 as soon as it is ported. `ATOMICDB_V2_STRICT=1` makes an
   unported non-setup function raise instead.
4. A v1 value v2 cannot hold (a centipawn value beyond 16 bits, a move that
   is not UCI on 8x8, the empty string where v1 means NULL...) fails the
   call with `V2Error('unrepresentable')` naming the column.

`ATOMICDB_V2_ONLY` / `ATOMICDB_V2_EXCLUDE` (comma-separated names) narrow
what is routed, to bisect a failure.

Classes in the report: `v2-pass`, `v2-fail` (at least one call went to v2),
`v1-only` (passed with every rule call still on v1; the report lists the
functions those tests wait for), `no-rule-call`, `fail-without-v2` (the
shim broke a test: a CI failure), `skip`. CI fails when a test of
`shim-baseline.txt` stops passing on v2; `--update-baseline` adds new passes.

Not covered: the `mixed` tests (they assert through views and commands that
call rules from places the shim does not route) and the `v1-specific`
ones; `--parallel` (the counters live in one process).

## Replaying golden cases

```
cargo build --release -p av2-golden
av2-golden --mode v2|echo|noop [--kind drain|stage_a] [--limit N] \
           [--json report.json] [--cases cases.jsonl] [--fail-on-diff] DIR_OR_FILES...
```

Reads `.jsonl`, `.jsonl.gz` and `.jsonl.zst` (one zstd frame per case; a
file copied while the recorder writes it ends in a torn frame, which is
reported and skipped). For each case:

1. **Pre-image**: the first value read of every row the case can attribute
   (a port of `golden_cases.pre_image`, including positions read through an
   edge join), plus the edges: a row carrying an edge's parent, move and
   child is an edge (the drainer never selects edge ids); a row saying only
   "this position has that parent" is a *parent link*, counted, its ends
   loaded without columns. Rows v1 updated without reading them, and ends
   of edges it inserted, are loaded without columns too.
2. **Run**: `v2` calls the batch's entry on the isolated graph; `echo`
   writes v1's own writes through the v2 graph (no rules: a difference is a
   value v2 cannot hold, or a bug of the tool); `noop` writes nothing.
3. **Diff**, per (position, column), from the case's commits (later commits
   override earlier ones; a ROLLBACK leaves nothing in the commits):

| class | meaning | failure |
|---|---|---|
| `match` | same value written, or v1 wrote what v2 already had (also an edge v1 "inserted" with `ON CONFLICT DO NOTHING` that was already there) | no |
| `value_diff` | both wrote, different values | yes |
| `missing_write` / `extra_write` | only v1 / only v2 wrote | yes |
| `missing_row` / `extra_row`, `missing_edge` / `extra_edge` / `edge_child_diff` | positions and edges inserted by one side | yes |
| `unrepresentable`, `load_unrepresentable` | a v1 value the v2 records cannot hold | yes |
| `unread_input` | a difference on a column the case never read: v2 started from a default, not from v1's value | listed |
| `not_modeled` | `priority` (D5), `updated` (record version) | no |

Case status: `clean`, `diff`, `not_ported`, `v2_error`, `load_error`,
`v1_error`; incomplete cases (oversize, uncaptured selects, unkeyed writes,
capture errors) are counted with their reason.

### Finding why a case differs

```
av2-golden --classify [--kind drain] PATH         # every differing case, a first class and its evidence
av2-golden --explain CASE_ID[:KEY_PREFIX] PATH     # rows before / v1 wrote / v2 wrote, per position and child,
                                                   # every value read twice, concurrent changes, v1 events
AV2_GOLDEN_QUERIES=1 av2-golden --explain CASE:KEY PATH   # the statements that mention a key
AV2_GOLDEN_EXPORT=DIR av2-golden --explain CASE PATH      # the case as JSON for the v1 oracle
av2-golden --set AV2_NOISE_CUT=false ...           # force a setting (experiments)
ATOMICDB_GOLDEN_ORACLE=DIR PYTHONHASHSEED=n python manage.py test atomicdb.v2shim.test_golden_v1
```

The **v1 oracle** settles a case: it loads exactly the rows v2 started
from into the test database and runs v1's own `drain_batch` (arms off).
v1-isolated equal to v2 and different from v1-recorded means production's
v1 saw more than the case holds (a capture gap); v1-isolated different
from v2 under every hash seed is a port difference. `docs/golden-report.md`
is the classified report of the samples.
## Numbers (28-Nov, Windows tower, release build)

Golden cases copied from production (9 files, 16 MB compressed, 532 cases:
158 climbs, 374 landings, recorded 07:39-08:07 UTC at rate 0.2):

| mode | result | wall |
|---|---|---|
| echo | 532/532 clean: 41,828 fields and edges matched, 0 unrepresentable | 3.5 s |
| noop | 27,909 missing writes, 12,744 missing edges, 393 unread inputs | 5.6 s |
| v2, climbs (`drain_batch` on av2-rules steps 1-9, `NoLoops`) | **145 of 158 clean**; 13 differ: 1,342 extra writes, 320 value diffs, 88 missing writes, all in `backed_*` columns; 984 unread inputs | 4.3 s |
| v2, landings | 374 not ported (stage (a)) | |

Per case: load p50 0.43 ms, p99 50 ms, max 160 ms (the largest pre-image
held 22k positions); the cases read 143,903 positions, 136,421 edges and
366 parent links without a move.

Python bridge, one `av2.call` (JSON in, load, run, collect changes, JSON
out), synthetic rows with a 0.5 kB analysis each:

| positions | edges | ms per call |
|---:|---:|---:|
| 100 | 99 | 2.5 |
| 1,000 | 999 | 32 |
| 10,000 | 9,999 | 330 |

Portable suite (1,314 tests, SQLite, serial): 153 s on v1 with the runner,
138 s on v2 with every function wrapped and nothing ported (1,294 `v1-only`,
18 `no-rule-call`, 2 skips, 0 broken by the shim).

With `ingest.backup_cascade` and `ingest.backup_backed_evals` registered
(131 s): **114 pass on v2**, 45 `v2-fail`, 1,135 `v1-only`, 18
`no-rule-call`, 2 skips, 0 broken. 21 of the passes use fixtures that name
moves freely and ran with UCI stand-ins. The 45 failures are loop and
repetition tests (`test_loop_best_exit` 17, `test_backprop_repetition` 8,
`test_backed_eval` repetition classes 8, `test_repetition_progress` 5,
`test_cycle_disambiguation` 3, `test_pointer_loop_grounding` 2,
`test_backup_echo` 1, `test_stale_backed_sweep` 1): the adapters run
`NoLoops` because steps 11-14 are not ported.

### 28-Nov, second round

With `proof.refresh_proof_numbers`, `ingest.request_analysis`, `V1Loops`
with the caller's loop budgets (#364) and the DTM-1.1 fix (#366): **237 of
1,314 portable tests pass on v2**, 6 `v2-fail`, 1,051 `v1-only`, 0 broken.
The 6: two need the breadth swap's expansion (stage (a)), one the carried
cut (BKD-9.2), one a wall-clock loop budget, one disables a rule v2 has no
switch for (`_without_the_rule` on the echo rule), one spies on
`_loop_at_best_exit`'s arguments.

### 28-Nov, third round

With `next_tasks`, `enqueue_coverage_completion`, `enqueue_engine_debt`
and `refresh_priorities` registered and the per-call fallbacks above:
**282 of 1,314 portable tests pass on v2**, 0 `v2-fail`, 1,012 `v1-only`,
18 `no-rule-call`, 2 skips, 0 broken. The six failures of the second round
are gone: two run on v1 per call (a patched `BACKED_CYCLE_MAX_NODES`, the
echo rule switched off through `BACKED_ECHO_PLIES`), two pass with their
spied / carried call on v1 and the rest on v2, two (the breadth swap) fall
to `request_subtree` and run on v1. Not registered: `request_subtree`
(Q-7.10 not in av2-queue), the dn-repair and fragile arms (proof frontier,
BKD-4 candidates), idle repair, autosolve and backlog (not ported).

Golden, fresh sample (5,148 cases, 135 MB): echo 5,147 clean (1 v1
error); `docs/golden-report.md` has the classification of the climbs that
differ (v1 oracle: capture gaps, v1 nondeterminism, carried cuts, tie
orders, one port difference fixed in #366).