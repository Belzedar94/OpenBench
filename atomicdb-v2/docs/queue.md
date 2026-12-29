# AtomicDB v2 work queue (`av2-queue`)

Phase 4 of `docs/atomicdb/v2-plan.md`: the task model, lanes and fairness,
the lease protocol, the engine gate, requests, the selector and the
background arms, ported from `docs/rules-spec-queue.md` (families Q, PRI,
SOL-4, SOL-5) as **state applied by the single writer**.

## 1. Shape

```
HTTP (auth, form parsing: protocol::parse_*)      timers / selector thread / rules
        |  Input { now, ... }                                |  Input::{Tick, Pool, Arm, Mint, Landed, PositionClosed, Revive}
        v                                                    v
  QueueState::apply(input, env: &dyn QueueEnv, refill: &mut dyn Refill) -> Applied { output, deltas, events }
        |                                  ^ reads the graph (overlay)     ^ proposes tasks (selector)
        v
  fact::record(input, applied)  ->  one Fact in the batch frame  (kind 11, Fact::Queue)
```

- **Pure.** Every input carries `now` (OQ-10), and everything else that comes
  from outside: the fresh lease token (random, made by the HTTP layer), the
  engine-gate verdict (`gate::GateFiles::rejects`, Q-9), the certificate
  verdict of a proof (a preparer). The rules read no clock, no file and no
  random source; iteration is over `BTreeMap`/`BTreeSet` only; ties break by
  id (D3).
- **Deltas.** `apply` records every row it changed and returns their new
  values (`state::Delta`). The writer logs input + deltas + events in the
  frame. Recovery = last queue snapshot (`QueueState::snapshot`, JSON,
  canonical) + `fact::replay` of the queue facts after it. Neither the graph
  nor the rules are needed to rebuild the queue, and a LEASED row is in the
  log, with its token and heartbeat, the moment the lease is acknowledged:
  after a restart the worker replays, heartbeats and submits against the same
  row (`tests/restart.rs` does it through a real `av2_store::Store` log).
  Deltas are whole-row upserts, so replaying a frame twice is harmless.
- **Every test checks recovery.** The harness (`tests/common`) applies each
  input, checks the invariants (`QueueState::check_invariants`: one row per
  slot, lease fields, backers, indexes equal to a rebuild) and checks that
  the deltas rebuild the new state from the old one, byte for byte.
- **Graph reads** go through `env::QueueEnv` (`GraphEnv` over any
  `GraphRead`; `MemEnv` for tests). The queue never writes the graph.
- **Selector.** `selector::Refill` proposes (`MintPlan`), the writer mints
  (`apply_mint`: slots re-checked, PRI-4.11). `PnSelector` is the production
  loop (PRI-4.4..4.7) over a `selector::Descent` (df-pn / value walker /
  campaign roots / OR clamp), to be implemented over `av2-proof`'s tables
  (PN-6/PN-9 are not in `av2-proof` yet). `RegretSelector` is the regret
  engine; its formula and walk are `av2-proof`'s (`priority::*`, one copy).
- **Arms.** Each background arm is a *scan* (reader side, over the graph:
  `arms::scan_engine_debt`, `arms::scan_coverage`; dn repair and fragile take
  their candidates from `av2-proof` frontier rows / BKD-4) and an *enqueue*
  in the writer (`Input::Arm`), which applies caps and hourly rooms to the
  queue as it is at that moment.

### Integration contract for the writer

| The writer must send | When | Rule |
|---|---|---|
| `Input::Lease/Heartbeat/Submit/Release/Solve*` | each worker call (after auth + parsing) | Q-2 |
| `Input::Landed { pos, task, arbiter }` | a search landed (arbiter per EXP-5.1) | Q-3.13 / EXP-5.2 |
| `Input::PositionClosed { pos }` | every closure | CAS-7 |
| `Input::Revive { positions }` | expand / link / revocation / goto revive a tombstone | PRI-1.7 |
| `Input::VerifyBuy { account, pos, route }` -> `Output::VerifyBuy { state, budget }` | one per open position the Verify-PV walk reaches (`av2_landing::verify`, the writer's `Door::VerifyPv`), read before the walk's next step; `src/verify.rs` (rules-core) | MPV-6.3 `_buy_verification` |
| `Input::Cascade { pos, open_before }` | after a landing's climb, status before the cascade | PRI-4.9 |
| `Input::Tick { now }` | every selector pass (and at least every few minutes) | SOL-5.4, retention |
| `Input::Arm`, `Input::Pool` | the selector cycle, in PRI-6.1 order | Q-8, PRI-4.3 |
| a queue snapshot | next to each checkpoint | recovery |

`SubmitOut::Accepted { claim }` is what the landing pipeline gets (v1's
`IngestJob` payload plus the task context `apply_job` reads).

## 2. Owner decisions applied

| Decision | Where |
|---|---|
| D1/OQ-10 inputs carry `now`, token, gate verdict, certificate verdict | `input.rs` |
| D3 ties by id | regret ranking, debt candidates (v1: by key), coverage scan (v1: `-updated` with no tie-break; v2: record `version`, then id), edge order (block order = v1 edge id order) |
| D5 priority computed in memory | `RegretSelector` over `av2_proof::priority`; **off for the lease order** (below) |
| D8 drop workers without lease tokens | a lease from a build < `LEASE_TOKEN_BUILD` answers `UpgradeRequired` and writes nothing; no legacy windows (Q-2.6), no legacy filter (Q-2.23); heartbeat, submit and release need the exact non-empty token; an imported tokenless LEASED row is recycled after 4 minutes like any other |
| Coordinator 28-Nov: AUTO/FILL leases ordered as v1 does today | `QueueState::queue_rank`: `DEAD` for a tombstone, 0.0 for a revived position, else the **stored** v1 value (env); `QueueConfig::computed_priority` (off) is the later switch |
| Constants in one place | priority constants, `MATE_BAND`, OR clamp: `av2-proof`, re-exported by `av2-queue::consts`; queue-only constants in `consts.rs` |

## 3. Open questions OQ-1..OQ-39

"As is" = v1 behaviour ported (brief: undecided questions keep v1 until the owner rules; the spec's recommendation stands).

| OQ | Decision here |
|---|---|
| 1 double apply | out of this crate (landing pipeline); the claim is one transition, each search is claimed once |
| 2 poison jobs | out of this crate (preparers) |
| 3 seeds never park | moot (no seed queue) |
| 4 live vs backfill absorption | live absorption ported (`Landed`); the hourly backfill (Q-3.25) ported as `Input::Backfill` (section 10); recommendation unchanged |
| 5 untrusted mate stops | the caller passes `arbiter`; as is |
| 6 rejected TB results | landing pipeline; as is |
| 7 batch-size dependence | D2, not a queue matter |
| 8 provenance of deferred climbs | moot (no seeds) |
| 9 tokenless workers | **D8**, see §2 |
| 10 outside inputs | **recorded in the input**, see §1 |
| 11 starvation ages from `created` | as is |
| 12 sweep16 share state | as is: 60 s waiting flag (including the fleet-wide 60 s "not waiting" after one failed share pass) and the lease counter, both writer state (no cache, no random fallback); since the 3-Dec-2026 poll the share is only consulted when no user request is waiting for the lease (§9) |
| 13 personal worker + campaign takes a stranger's request | as is |
| 14 searchmoves order / empty case | edge order (D3); empty case as v1 (no restriction) |
| 15 deep cap keyed by author | as is |
| 16 lock artefacts | gone by construction: "first eligible row in the total order"; one slot never holds two live leases (property-tested) |
| 17 solve submit not fenced under the lock | the checks and the transition are one writer step, so the race cannot happen (equivalent to fencing) |
| 18 release absorbs globally | as is (`absorb_requeued` at every lease and release) |
| 19 synchronous-ingest reply shape | API layer |
| 20 solve "dup" before the checks | as is |
| 21 FAILED SolveTasks re-bought by debt/fragile | as is |
| 22 regret selector / priority column | D5 + coordinator: computed in memory, lease order by stored values |
| 23 bounded approximation | moot (v1 global Dijkstra, `av2-proof`) |
| 24 tie-breaks | D3, see §2 |
| 25 pn counter = max task id + attempt | as is: the max task id is writer state, so it is exactly reproducible |
| 26 tombstones | boolean `dead` + `revived` set (revival = v1's 0.0), explicit `Revive` input |
| 27 `bootstrap_root` | not ported (no production caller); recommendation: drop |
| 28 production values | `QueueConfig` (code defaults, `production_known()` = pn, pool 64); the rest must be captured from production |
| 29 cascade reads the pre-closure status | as is (`open_before`) |
| 30 system callers lower a request's band | as is (bulk children with `source=AUTO` demotes, tested; the quality raise demotes a PENDING request to FILL, tested) |
| 31 stale fields on revive | as is |
| 32 undo bypasses the cap | as is |
| 33 two meanings of "already searched" | as is (`completed_max_budget` vs `searched_budget`) |
| 34 MultiPV not recomputed on a raise | as is |
| 35 backer lost on the follow-up path | as is |
| 36 requests change other people's rows | as is (`then_verify`, background lift on every live USER row) |
| 37 state files | writer state: sweep plan and cursor, backlog cursors (`arm_state`, §8) |
| 38 bulk click skips an absorbed slot | as is |
| 39 SolveTask uniqueness | as is |

## 4. Coverage

| Family | Status |
|---|---|
| Q-1 task model | ported (rows, states, slots, absorption, CANCELLED, indexes as row sets). Q-1.21 notifications: projection |
| Q-2.1..2.29 lease | ported; Q-2.21 head pages not needed (lazy order, §5); Q-2.29.2 console line: HTTP layer; auth (Q-2.1/2.30): HTTP layer |
| Q-2.30..2.51 heartbeat/submit/release/gate | ported; parsers in `protocol.rs` (Python `int()`/`float()`/`round()` semantics) |
| Q-2.52..2.61, SOL-5 proof leases | ported; verification is a preparer verdict in the input |
| Q-9 engine gate | ported (`gate.rs`, file stamps cached like v1, exact `REJECTION_DETAIL`) |
| Q-3, Q-4 ingest/propagation queues | replaced by the single writer; interface = `Claim` out, `Landed`/`PositionClosed` in; Q-3.25 hourly backfill = `Input::Backfill` |
| Q-5 lanes and fairness | ported (5.1-5.8, 5.10, 5.11); 5.9 queue table: projection |
| Q-6 requests | ported 6.1-6.22 (breadth swap and `request_subtree` wired in, §8), 6.23-6.26 door, 6.27 `then_verify`, bump/withdraw/undo/clear doors, 6.42-6.45 backlog adoption and subscriptions (§8), the backlog loaders (§11); **not**: 6.28-6.34 door parsing (API), 6.36 verify-PV (MPV-6), 6.40-6.41 lists |
| Q-7 frontier/subtree/breadth swap/uncertainty/witness arms | ported 7.1-7.12 (`frontier.rs`, §8) |
| Q-8 arms | ported 8.1-8.21 (rates, receipts, debt, coverage, dn repair, fragile, quality purchases, bulk children); 8.15 in `quality.rs`: the queue's `QualityBuyer` answers the backed ascent's `av2_rules::purchase::TaskSink`, `Input::Purchases` logs it (§9) |
| Q-10 sweep16, idle repair | ported 10.1-10.11, 10.20-10.28 (§9) |
| SOL-4 autosolve | ported 4.1-4.8 (§9) |
| Q-11 campaigns | lease side ported (worker campaign band); ownership/rotation: graph + people facts, not here |
| PRI-1, PRI-2.1 | `av2-proof` (formula, walk); tombstones here |
| PRI-3 refresh passes | replaced by in-memory compute (D5) |
| PRI-4 | ported 4.1-4.9, 4.11 (regret minting, pool, pn loop with `Descent`, value budget, cascade); 4.10 not ported (OQ-27) |
| PRI-5 budgets | ported, all |
| PRI-6 | the cycle is the writer's orchestration (§1 table); planner/shadow not ported |

Tests: 132 Rust tests; about 250 v1 tests of `test-map.csv` are ported by
name (each test's doc comment names the v1 tests it ports). Property tests
(`tests/properties.rs`): 12 random workloads x 400 inputs (no double lease,
superseded tokens fenced, expiry, one live lease per slot, snapshot + log
replay = live state), the lazy lease order equal to the full sort (60 random
queues x 5 workers), a cost-weighted fairness bound (served nodes of two
waiting accounts never differ by more than the largest budget) and the
single-worker round robin (counts differ by at most 1).

Corrections the port made to test expectations (they were mine, not v1's):
none of them changed a rule; they are where v1 semantics surprised the
porter (backers win ties against a plain stranger row; a hand-over
re-resolves the lane to the lighter backer; a LIFO account's first turn can
go to an older id of another account).

## 5. Numbers

Windows 10, Ryzen 9 5950X, release build, `av2-queue-bench` on the
production slice (1,560,369 positions, `av2-load --root b1791d7fc9ae3d38966568c2`),
stored v1 priorities read from the slice export (`--pos-csv`).

| Measure | Result |
|---|---|
| Lease, 1,000 USER requests + 64 AUTO, 100 busy slots | mean 69 us, p50 60 us, p99 140 us |
| Lease, 10,000 requests | mean 340 us, p99 514 us |
| Lease, 20,000 requests (v1 took 1-3 s at this size, 25-Nov) | mean 487 us, p99 671 us |
| Lease, 50,000 requests | mean 995 us, p50 928 us, p99 2.5 ms |
| Queue fact per lease (input + deltas + events) | 0.84-1.10 KB |
| Snapshot 50,064 tasks | 23 MB, write 48 ms, restore 156 ms |
| Regret Dijkstra, whole slice (warm) | 0.26 s; full priority pass 0.35 s |
| Descents, real walk (av2-proof, slice of 28-Nov): df-pn `descend` / value `descend_value` | 6.1 us (164k/s) / 10.5 us (95k/s); see section 10 |
| `next_tasks(8)` plan, pn loop over `ProofDescent` | 55 us (df-pn), 1.66 ms (value walker) |
| `next_tasks(8)` plan, regret engine (ranked list) | 1.9 us |
| `queue_ahead` at 50,000 requests (display only, read copy) | 24 ms |

The first lease implementation sorted every live row per lease (15 ms at
50,000). The lazy order walks each fair-share partition once and keeps only
the head of each (own first, named) class of each partition in a heap; it
is exact (property test) and 16x faster.

## 6. Not done / next

- `queue_ahead` is O(position): fine on a read copy; a counting structure if
  it ever moves back into the writer.

## 6b. Alignment with `api-contract.md` (#344)

- Errors and bodies of the worker protocol map one to one onto the outputs
  (`LeaseOut`, `HeartbeatOut`, `SubmitOut`, `SolveSubmitOut`, release
  count); the form rules are the parsers of `protocol.rs`.
- `RequestOut.detail` carries the 4.1 task fields (`task`, `budget_nodes`,
  `task_state` waiting/searching, `priority` low/normal, `backed`); `ahead`
  is added by the HTTP layer after the commit (display only).
- D8: `LeaseOut::UpgradeRequired` is `400 {"error": "upgrade-required"}`
  (contract section 2.2 and section 10; compat scenario `upgrade-required`,
  `av2-compat worker --decision-d8`).

## 7. Owner decisions of 28-Nov (applied)

1. **Stored v1 priority:** a read-only column. `sql/export.sql` exports
   `priority`; `av2-load` writes `<store>/v1prio.col` (f64 LE per id,
   `av2_model::record::V1PRIO_FILE`); `env::V1Priority` maps it and
   `GraphEnv { priority: Some(&v1prio) }` feeds `QueueState::queue_rank`.
   Tombstones and revivals stay queue state. 1,217,498 of the slice's
   1,560,369 positions carry a non-zero value (124 tombstones).
   The move-tree map reads the same column (coordinator, 29-Nov): its
   "historical" count is `priority <= DEAD / 2` (`av2-map`,
   `MapSource::priority`; `av2-server --map-build-at` passes
   `env::V1Priority`). **When `QueueConfig::computed_priority` is switched
   on**, the selector must give the map a tombstone flag through
   `MapSource::priority` (a value at or below
   `av2_map::build::HISTORICAL_PRIORITY_CUTOFF` for a tombstone, above it
   otherwise) instead of `v1prio.col`; see `docs/map.md`.
2. **Ladder memory:** two `u32` fields in the ext record
   (`Ext::ladder_bought`, `Ext::ladder_searched`, 1,000-node units floored,
   which keeps every comparison against a rung or clamp exact; ext 72 B,
   store format 2). Retention (`Input::Tick`) folds a row into them and
   returns the write in `Applied::ladder`; the writer stores it with
   `Ladder::store_in` in the same batch, before the next input. The queue
   reads them through `QueueEnv::ladder`. `export.sql` computes them for the
   rows the queue does not import (COMPLETED, generation < visits) and exports
   the rows it does (`analysistask_queue.csv`), plus every SolveTask and the
   people tables the queue reads.
3. **Queue facts:** `av2_facts::Fact::Queue`, kind 11 (payload unchanged;
   `fact::decode` still reads the earlier `Opaque "queue.v1"`).
4. **D8 wire answer:** see 6b.

## 8. Frontier, subtree and backlogs (Q-7, Q-6.42..Q-6.45)

Code: `frontier.rs` (Q-7.1..Q-7.12), `backlog.rs` (Q-6.42..Q-6.45); tests
`tests/frontier.rs` (66), `tests/backlog.rs` (54), timings
`tests/frontier_timing.rs` (ignored, release).

**Expansion is a writer effect.** v1's walks call EXP-1 `expand` on the
positions they reach (`_ensure_expanded`, `_expand_frontier`,
`_subtree_parents`). Each walk here is a read-only probe followed by the
execution of its plan. When the probe reaches an open position that is not
expanded, the request changes nothing (no delta, no event) and answers
`Output::Expand { positions }` (walk order; a whole subtree chunk at once).
The writer expands them (EXP-1, with the revivals it causes) and applies the
**same input** again; the re-run gets one level further. This gives v1's
result exactly: the descent buys only where it stops; in the subtree walk a
purchase touches only its own position, no later candidate reads it (visited
set), and its answer (`_request_rung(only_if_missing)`) is decided by the
reads the coverage already made; nothing before the walk writes on the paths
that reach it (Q-6.24/6.25/5.10 write only when they return early);
`expand` is idempotent and changes no status or value. An `Expand` answer
needs no logging (no deltas).

**Writer contract additions.**

| The writer must send | When | Rule |
|---|---|---|
| on `Output::Expand { positions }` | expand them (EXP-1), re-apply the same input | Q-7.3, Q-7.8 |
| `Input::UncertaintyExpand { keys }` | per landing, keys = position + parents, after the status cascade and the backed climb | Q-7.11 |
| `Input::WitnessRefuted { pos, parents }` | right after it | Q-7.12 |
| `Input::BacklogTopUp { active_accounts }` | every ~5 min (`warm_public_snapshot`); accounts = subscribers with `User.is_active` | Q-6.45 |
| `Input::BacklogLoad`, `BacklogAdopt`, `BacklogSubscribe`, `BacklogUnsubscribe` | the loaders and the queue page doors | Q-6.42, Q-6.45 |
| `Input::BacklogLoadClearWins`, `BacklogTier` | the clear-wins loader and tier pass (§11) | Q-6 / Q-10 loaders |

**Backlog rows live in the queue state** (snapshot + whole-row deltas
`Delta::BacklogItem` / `Delta::BacklogSub`), not in a relational side table:
an adoption reads OPEN rows in id order, mints tasks and moves the rows in
one writer step, and the top-up reads and writes subscriptions with the
tasks it creates. A row names its position by id (the loader maps v1's
`position_key`). `SKIP LOCKED` is moot with one writer: rows are taken in id
order (D3).

**Remembered arms.** `idle_repair._already_repaired` and
`backlog._already_deep` read searched COMPLETED rows of the `repair` and
`deep25` arms forever, but retention folds such rows out after an hour.
Retention now records `(position, arm)` for those two arms
(`state::REMEMBERED_ARMS`, `Delta::ArmSearched`, snapshot field
`arm_searched`); migration: `export.sql` must list the v1 rows of those arms
that are not imported (`QueueState::import_arm_searched`).

**Snapshot.** The new fields (`backlog_items`, `backlog_subs`,
`arm_searched`, `config.limits`, and §9's `arms`) are format 3; a format-2
snapshot restores with them empty / default (tested).

**Determinism (D3) and D1.**
- Q-7.4 route of a child reached by two moves: the last edge in edge order
  (as `enqueue_unexplored_children`); Q-7.5 `Edge...first()` without order:
  the first edge in edge order.
- Q-7.11 / Q-7.12 unordered `key__in` rows with a cumulative cap: ascending
  position id.
- Q-6.45 `top_up`: the 30 s monotonic budget is a step budget
  (`TOPUP_STEP_BUDGET` = 40 = the subscription cap, so a pass starts every
  subscription it reads, as v1's passes do in practice); the input may lower
  it. The per-pass `has_open` memo is kept stale as in v1 (tested). v1's
  "an untick during the pass wins" cannot happen with one writer; the
  conditional record is kept.

**Other choices.**
- v1's `mock.patch` of module constants (frontier widths and caps, subtree
  bounds, `ADOPT_WAITING_MAX`, the `REQUEST_QUEUE_MAX` the adoption reads)
  is `QueueConfig::limits` (`frontier::RuleLimits`, defaults = v1), so the
  ported tests set them through a logged input.
- `descent_key`, the `key` of `BREADTH_SWAP` / `SUBTREE_REQUEST` /
  `UNCERTAINTY_EXPAND` and `parent`/`child` of `WITNESS_REFUTED` carry the
  position id (v1: the key); the HTTP layer and the projection map it.
- `lines_short` needs `len(legal_moves(fen))`: `QueueEnv::legal_move_count`
  counts the edges of an expanded position (every open position with a
  stored search is expanded, `ingest.py:1036`); `None` reads as "not short"
  (v1's unreadable-FEN answer).
- `budget_floor == 10B` with `only_if_missing`/`one_search`/`only_unexplored`
  (v1 raises `ValueError`, the API refuses it before): `refused`, nothing
  written.
- The Q-10 predicates the verdicts read are the Q-10 port's own
  (`sweep::qualifies`, `repair::shallow_showcase`, `showcase::info_field`,
  `showcase::quiet_top`, `showcase::current_lines`): one copy.
- Not ported (not in these rule ids): the counts cache, the receipt texts,
  the JSON/HTML doors.  The loaders: §11.

**Numbers** (release, 5950X, `tests/frontier_timing.rs`):

| Measure | Result |
|---|---|
| Subtree click, 3 searched lines x 30 replies, 78 searches bought | 158 us |
| Subtree click, 3 searched lines x 64 replies, 78 searches bought | 194 us |
| Breadth-swap click, 20 children, 8 bought (incl. a state clone) | 22.5 us |
| Adopt 100 lost lines (201 deltas) | 0.70 ms |
| Adopt clear wins at 8M, a batch of 100 places = 1,600 positions (3,201 deltas) | 12.1 ms |

## 9. Sweep16, idle repair, autosolve, quality arm (Q-10, SOL-4, Q-8.15)

Modules: `sweep.rs` (Q-10.1..10.11), `repair.rs` (Q-10.20..10.27; Q-10.28
`fits_slot` was already in `lease.rs`), `autosolve.rs` (SOL-4.1..4.8),
`history_walk.rs` (the walk down the completed searches both arms share,
v1 `drip_backlog`), `quality.rs` (Q-8.15, upstream `QualityBuyer`),
`showcase.rs` (reading `last_analysis`: current lines, `info_fields`),
`arm_state.rs` (their writer state). Tests: `tests/sweep.rs`,
`tests/repair.rs`, `tests/autosolve.rs`, `tests/quality.rs` (the rules' purchases over
`QualityBuyer`; 53 Rust tests,
about 165 v1 tests by name).

### What the writer sends

| Input | When | Rule |
|---|---|---|
| `Sweep16 { sweep: Plan { plan } }` | after `sweep::build_plan(graph, root, ...)` on a reader (v1: daily timer); the caller makes the build id | Q-10.2..10.4 |
| `Sweep16 { sweep: Drip { cap, user_backlog_max, scan } }` | selector pass, step `sweep16` (after `repair-backlog`, before `pool`); `SweepOp::drip_default()` = the production flags | Q-10.5..10.8 |
| `Sweep16 { sweep: Forget / WithdrawPending / Rewind }` | operator (`--stop`, `--withdraw` = Forget + WithdrawPending, `--rewind`) | Q-10.11 |
| `LandingArms { pos, parents }` | each landing, after its `Cascade` (and after the Q-7.11/7.12 inputs): idle repair, then autosolve | Q-8.23, Q-10.26, SOL-4.7 |
| `HistoryWalk { step }` | selector pass, steps `autosolve95` then `repair-backlog`; `WalkStep::new(q, arm, history)` with the history rows of `q.walk_window(arm, 2000)` | Q-10.27, SOL-4.8 |
| `Purchases` (`QualityBuyer::finish_fact`) | the batch's backed ascent, through `q.quality_buyer(now)` as its `TaskSink` | Q-8.15 |
| `ResetBacklogState { arm }` | operator (v1 `idle_repair.reset_backlog_state()` / `autosolve.reset_backlog_state()`) | Q-10.27, SOL-4.8 |

`QueueEnv::analysis(pos)` (shared with §8) reads the showcase; `GraphEnv`
unwraps the blob (a list, or `{"lines": [...]}`: `env::analysis_blob_lines`).

### Decisions (v1 mechanism -> v2)

Kept, behaviour exact:
- **The sweep drip and both idle-repair buyers are kept, not dropped.** The
  single writer does not make them moot: the drip's cap (256 waiting), hourly
  ceiling (1,200), user-backlog gate, 2,048-key scan per pass and plan order
  decide which positions are bought and when; the history walks are the only
  path to the showcases that landed before the arms existed or while their
  queues were full. Cadence stays one step per selector pass.
- Arms, caps, rooms, budgets (128,640,000 sweep, 128,640,000 / 514,560,000
  repair, 8M F0 passes), receipts (`SWEEP16_ENQUEUED`, `IDLE_REPAIR`,
  `AUTOSOLVE95_ENQUEUED`, `CYCLE_DISAMBIGUATION`, `QUALITY_CONVERGENCE`),
  revive, the landing order, the walk's resume-mid-row and wrap-around.

Changed (state that existed only because v1 had many processes):
- `sweep16.json`, `sweep16_cursor.json`, `idle_repair.json`,
  `autosolve.json`, `_memory`, `_backlog` -> `ArmState` in the queue state:
  snapshot (format 3, shared with §8's new fields; format 2 still restores,
  empty) and `Delta::Arms`
  (the plan only on Plan/Forget, a cursor delta per step). The unreadable-file
  branches are gone with the files.
- Rewind takes effect at once (v1: a running selector kept its in-memory
  cursor until restarted, a multi-process artefact).
- The `O_EXCL` lock of the plan build: gone (one plan input).
- The plan's 7,200 s wall-clock deadline: dropped (D1); the walk keeps its
  2.5M-node step budget and 200 plies, the scan is one pass over the ids
  (v1: 256 key-prefix statements, same result set). `stopped: 'time'` is
  never produced. `uuid4` build id and `built_at`: carried by the input.
- Ties: the scan orders `(-|value|, id)` (v1 by key), the walk follows edge
  order (D3); `connector_parents` cuts at 16 by id (v1 by key).
- Backlog rows: the queue folds COMPLETED rows out of memory an hour after
  they finish, so the step carries the history rows of its window
  (`WalkStep.history`, read from the projection); the writer merges them
  with the rows it holds (its copy wins), giving v1's read whatever the
  projection's lag. `1 + max(id)` is `max_task_id() + 1` (v1 differs only if
  the newest row was hard-deleted by `withdraw_pending`). A step read for a
  cursor that is no longer the writer's does nothing.
- `_already_repaired` across retention: §8's remembered arms
  (`arm_searched`, `state::REMEMBERED_ARMS`), one record read by both the
  idle repair and the backlog verdicts (`QueueState::arm_ran`); without it
  retention would make "never repaired twice" false after an hour.
- Hourly rooms count v1's rows (`arm = X AND created >= now - 1h`): a sweep
  revive moves the row's entry to now, a quality raise moves the row's entry
  from its old arm to `quality` (`rearm_log`); since section 12 the
  coverage/dn promotions of `arms::fill_child` do the same (the drift flagged
  here is fixed).
- Swallowed exceptions in the landing hooks (savepoints): moot (no failure
  path in the pure rules); `FailureContainmentTests` not ported.
- Duplicate autosolve passes from two concurrent buyers (no unique row in
  v1): impossible with one writer.
- `sweep_status().completed_retained` counts the rows in memory (v1 counted
  every row ever made; display only).
- The waiting flag and the lease counter of the share were already writer
  state (OQ-12); the random fallback was already gone.
- **Deliberate change from v1 (community poll, 3-Dec-2026):** the sweep16
  share (`ATOMICDB_SWEEP16_SHARE`, the server's clear-wins re-searches) runs
  only when no user request is waiting.  `QueueState::lease` first computes
  the normal order's pick for this lease (`choose_pending`, deep cap
  honoured); if it is a USER row, that row is leased and the share is not
  consulted (its counter does not move).  Otherwise the share decides as in
  v1, so it is a fraction of the leases that had no user request to serve.
  A user's adopted backlog rows (any arm, sweep16 included) are user
  requests and keep their place; a request the lease cannot take (budget
  cap, slot, engine) does not hold the share back.  v1's
  `test_a_share_of_one_serves_the_sweep_before_a_request` is overruled.

`reset_backlog_state` (v1 deletes `idle_repair.json` / `autosolve.json`
and forgets the process copy) is `Input::ResetBacklogState { arm }`: the
walk's cursor goes to `None` (one `Delta::Arms` walk delta, nothing when it
already was), the other walk's cursor stays, the next step starts from the
newest search (`tests/loaders.rs`).  The sweep tests that combine the drip
with the hourly absorb pass (`test_the_hourly_absorb_pass_leaves_its_tasks_alone`,
`test_a_search_that_lands_while_it_waits_still_absorbs_it`) run the drip,
then `Input::Backfill` (`tests/sweep.rs`).

Not ported: v1 query-count tests, CLI/orchestration tests, the workers page and feed
visibility (projection), `ArbitrationTests` (EXP-2, landing pipeline).

### Open points

- Q-8.15: one copy of the purchase arithmetic (`av2-rules::purchase`); the
  queue's `QualityBuyer` keeps v1's hourly count on a raise (`rearm_log`).
- Migration must seed: `import_arm_searched` (§8: repair and deep25 rows
  COMPLETED with nodes among the rows not imported), `import_sweep` (plan + cursor),
  `import_walk_cursor` (both walks), `import_arm_created` (rows created in
  the last hour, else every hourly ceiling starts empty at cut-over).
- The plan is millions of ids in the snapshot (about 2M ids, ~16 MB of JSON):
  acceptable next to 23 MB for 50k tasks, but a binary side file would be
  smaller if it matters.

## 10. The descents over av2-proof (PN-6, PN-9) and the hourly backfill (Q-3.25)

**Descent.** `av2_proof::descent` ports `proof.descend` (PN-6.5, with
`_ranked_children`/`_primary_index`, PN-6.4), the value walker
`proof.descend_value` (PN-9.2 to PN-9.11: value ranking, spine step and
fallback primary, spine walk, tip plan, competitive alternatives, lazy
detours with the 64 cap, best unexplored child, plan order, long-line weight
and the selection loop), and the draws `_point`/`_bucket`/`campaign_roots`/
`campaign_start` (PN-6.2, PN-6.3; one copy, the queue re-exports them).
`av2_queue::ProofDescent` implements the queue's `Descent` trait over it
(campaigns and tables from `av2_proof::Proofs`, OR clamp from
`av2_proof::clamp`).  The walker reads the backed-value columns through the
new defaulted `ProofGraph::value` (`ValueInfo`: backed eval/move/plies,
nodes invested, backed nodes).

- *Gate.* Owner decision (28-Nov): stored and served pn/dn are gate-off; the
  edge-view pricing inside the descents (`shallow_annoyance`) runs with
  `DescentConfig::gate` on, which `ProofDescent::new` sets.
- *`_has_live_task`.* Passed in by the minting loop as a closure over
  `QueueState::has_live_task` (PENDING or LEASED, any generation), so the
  walker stays a read of the graph.
- *Saturation threshold* (`_saturated_nodes`) comes from the queue's ladder
  (`VALUE_SPINE_NODES`), not copied into av2-proof.
- *Dropped:* `shared_alt.observe` (a shadow logger, off by default in v1, whose
  result the walk never reads).
- *Differential test.* `av2-proof/src/v1diff/descent.rs` +
  `v1diff/run_v1_descent.py`: 34 random scenarios (DAGs, cyclic graphs with
  back edges followed by the spine, gate on), each step a graph change, the
  backed-value columns, live tasks, a v1 refresh, then 8 queries
  (`descend`/`descend_value` with random counter, reservation, start and
  `max_plies` including 0..3).  10,400 answers from v1's own code
  (`v1_descent_results.json`), all equal; every arm occurs (spine 2348,
  rung 1100, bottleneck 354, backup 151, explore 94, cycle 39, none 1114).
- *Ported tests:* `DescentTests` (df-pn, 7), `ProofDescentIsImmuneTests`,
  `CampaignShareTests` (8), `SelectedChildHysteresisTests` (descent part),
  `test_value_descent.py` walk tests in av2-proof, the pool-level ones
  (`ProductionRootTests`, `PoolVarietyTests`, `ClampsStillWinTests`,
  `LongLinePenaltyTests`, reservation pool) in `av2-queue/tests/descent.rs`.

**Numbers** (5950X, release, fresh production slice of 28-Nov: depth-6 ball,
1,560,962 positions, 2,017,309 edges; `av2-queue-bench`): proof table
rebuilt from scratch 0.65 s (180,971 rows); df-pn `descend` 6.1 µs
(164k/s); value walk `descend_value` 10.5 µs (95k/s); a refill plan of 8
through `PnSelector` 55 µs with df-pn, 1.66 ms with the value walker (each
later attempt walks detours around the reserved tips, up to 64 per walk).
Lease latency unchanged: 71 µs at 1k USER requests, 324 µs at 10k, 918 µs
(p99 1.18 ms) at 50k.

**Q-3.25 backfill.** `Input::Backfill { now }` absorbs the PENDING tasks on a
closed position and those shadowed by a COMPLETED task of the same position
with `budget >= theirs` and `completed >= their created`.  Exactness across
retention: `prune` keeps a COMPLETED row while it still shadows a PENDING row
of its position, so a pass sees every covering row v1 would.  The writer runs
it hourly, as production's cron does.

## 11. Backlog loaders (v1 `backlog.py` "filling the lists", `atomicdb_backlog`)

The spec has no numbered rule for them (test-map rows `Q-10` / `Q-6` of
`test_backlog.py::ShallowScan`, `::DeepWinsLoader`, `::BestLineLoader`, the
loader rows of `::ClearWins` / `::ClearWinsTiers`).  Code:
`backlog_load.rs` (the reads), `backlog.rs` (the writes), `sweep.rs`
(`walk_strategy_tree_by`: v1's `match` / `on_level` hooks of
`walk_strategy_tree`, PR #224; `walk_strategy_tree` is the sweep's case of it).

| v1 | read (pure, reader thread, read copy of the queue) | input to the writer |
|---|---|---|
| `load_keys(name, keys)` | (the caller's keys) | `BacklogLoad` (existing) |
| `load_clear_wins(keys)` (`load-clear-wins`, keys = the plan's `keys`) | `read_clear_wins(env, keys)`: qualifying keys in list order, `held` = under the floor; `left_out` | `BacklogLoadClearWins { rows }`: a new row with `held` starts HELD, a row already there is left alone |
| `tier_clear_wins(chunk)` (`tier-clear-wins`) | `tier_chunk(q, env, after, chunk)` / `tier_clear_wins(q, env, chunk)`: moves open->held, held->open, held->dropped | `BacklogTier { moves }`: each applied only if the row is still in the state read (v1's guarded `UPDATE`); output `Tiered` counts |
| `scan_shallow_step` / `scan_shallow` (`scan-shallow`) | `scan_shallow_step(q, env, history, cursor, batch, stop_below)` / `scan_shallow(...)` | `BacklogLoad { SHALLOW }` |
| `scan_deep_step`, `order_deep_wins`, `deep_tree_match` (`load-deep-wins [--tree] [--below-mate]`) | `scan_deep_step(...)`, `walk_deep_tree(graph, root, ...)`, `order_deep_wins(found, tree, below_mate)` | `BacklogLoad { DEEP_WINS }` |
| `walk_best_line`, `best_line_check` (`load-best-line`) | `walk_best_line(graph, root, ...)`, `best_line_check(q, env, keys)` | `BacklogLoad { BEST_LINE }` |
| v2 only (Eclipsia, 23-Dec-2026): the unsearched replies that hold evals back | `held::HeldWalk`, `held::held_step`, `QueueState::held_changes` | `BacklogHeld` |
| v2 only (math_god, 28-Dec-2026; off): the main lines the new net has not searched | `held::HeldWalk` with `main_lines::main_step`, `QueueState::held_changes` | `BacklogHeld { backlog: "main-lines", .. }` |

- **Task history.** The scans read `AnalysisTask(state=COMPLETED)` in an id
  window; the step takes the history rows of the window (`HistoryRow`, the
  projection) and merges them with the rows the queue holds, its copy winning
  (as `history_walk`).  `1 + max(id)` = `max_task_id() + 1` (`scan_start`).
- **The caller keeps** the scan cursor and state files, `--skip`/`--limit`,
  `--max-steps`, `--dry-run` (the read without its input; `backlog_has` gives
  "would add"), the pauses, and the chunking of loads (v1: 2,000 keys per
  statement; one input per chunk or one for all, same rows).
- **`_OPEN`** (`priority > DEAD/2`) is "not a tombstone" (queue state), as in
  adoption; `load_clear_wins` and `tier_clear_wins` read without it, as v1.
  The deep-wins `priority` is `QueueState::queue_rank` (v1's column, the
  tombstone/revival overrides included).
- **D1.** `--tree-seconds` (default 1,800 s) of `load-deep-wins --tree` and
  `load-best-line` is dropped: the walks keep their step budgets
  (`max_nodes` 2.5M = `TREE_MAX_NODES` for the deep-wins tree,
  5M = `BEST_LINE_MAX_NODES` for the best line; `max_plies` 200), so
  `stopped: 'time'` is never produced.  `--pause` is the caller's pacing.
- **D3.** `scan_shallow_step` / `scan_deep_step` read their positions with an
  unordered `key__in`: ascending position id here (as Q-7.11/7.12), which is
  also the order the shallow scan adds them in.  `order_deep_wins` breaks its
  last tie by id (v1: key).
- **Not ported:** the command's output lines, `--file` parsing (JSON or one
  key per line, `KEY_RE` validation: the caller maps keys to ids),
  `status` (`backlog_counts` + subscriptions is the projection's), the
  counts-cache invalidation.

Tests: `tests/loaders.rs` (14: the rule parts of `ShallowScan` (3),
`ClearWins::test_the_loader_keeps_the_sweeps_order_and_is_idempotent`,
`ClearWinsTiers::test_the_loader_holds_what_is_under_the_floor`,
`::test_tier_clear_wins_moves_rows_by_their_value_now`, `DeepWinsLoader` (5),
`BestLineLoader` (4), and `BacklogStateTests::test_resetting_forgets_the_file`
of idle repair and autosolve) and the two drip + absorb-pass tests in
`tests/sweep.rs`.

## 12. Cut-over seeding of the arms' history; owner answers of 28-Nov

**Owner answers.** (1) Production has no `ATOMICDB_BREADTH_SWAP` (settings
default False): breadth swap stays off by default (`QueueConfig::breadth_swap
= false`), behind config.  (2) `arm_searched` stays queue state.  (3) The
quality raise that demotes a pending USER request to FILL is ported as is.
(4) The cut-over seeds the arms' history (below).

**What is seeded** (`av2_tools::queue_seed::seed_arms`, called by the load
path after the queue rows are imported; each piece optional):

| Source | Hook | Without it |
|---|---|---|
| `arm_searched.csv` (`export.sql`): searched COMPLETED rows of `repair` / `deep25` | `import_arm_searched` | positions repaired or deep-searched before cut-over would be bought again |
| `arm_created.csv`: rows of any arm created in v1's last hour, AnalysisTask and SolveTask, oldest first | `import_arm_created` | every hourly ceiling starts empty (Q-8.3) |
| `sweep16.json` + `sweep16_cursor.json` (`ATOMICDB_STATE_DIR`) | `import_sweep` | sweep16 off until the next rebuild |
| `idle_repair.json`, `autosolve.json` | `import_walk_cursor` | the history walks restart from the newest search |

Mapping rules: keys are mapped to v2 ids with the store's lookup; an unknown
key is dropped and counted (`SeedReport`).  A sweep key dropped before the
cursor moves the cursor back by one, so the next key served is the one v1
would serve.  The sweep cursor is used only when its `build_id` matches the
plan (`_load_cursor`); a walk cursor that is missing, not an int or not
positive means "from the top" (as v1 reads it).  `built_at` is parsed from
v1's ISO string.  `export.sql` also exports `backlogitem.csv` and
`backlogsubscription.csv` (rows for `import_backlog_item` /
`import_backlog_sub`; mapping those CSV rows is the full load path's).

**Dependency note.** `av2-tools` now depends on `av2-queue` (which depends
on `av2-proof`).  The av2-proof bench binaries used to depend on
`av2-tools` for four command-line helpers, which made a cycle that cargo
resolves by silently dropping the edge; they now carry a copy of those
helpers (`av2-proof/src/bin/cli/mod.rs`) and av2-proof no longer depends on
av2-tools.

**`arms::fill_child` hourly count (Q-8.3).**  A coverage / dn-repair
promotion of a PENDING AUTO row rewrites its `arm`; v1 counts an arm's hour
as `arm = X AND created >= now - 1h`, so the row leaves its old arm's count
and joins the new arm's with its own `created`.  v2 now does the same
(`rearm_log`, as the quality raise and the sweep revive do); v1 itself does
not drift.  Test: `tests/selector.rs::a_promotion_moves_the_rows_hourly_entry`.

## 13. Solve results (SOL-2 columns), `SOLVE_REJECTED`, REV-3.1

**SolveTask columns.** `SolveSubmitReq` now carries the solver's advisory
`pn`/`dn` and fortress telemetry, and `SolveVerdict` the rest of
`av2_prepare::verdict::Prepared::task_fields()` (certificate bytes, nodes,
format, survival tau and states) plus the certificate itself as a `BlobRef`
into the store's blob arena (decision of 28-Nov: evidence never lives in
meta.sqlite, a rebuildable view; the projection copies every SolveTask column
except the blob).  As
in v1 `apply_solve_result`: advisory and telemetry (when non-empty) are
written on every submission; the certificate fields only when it verifies;
the survival fields only for a verified `DISPROVED_WHITE_WIN`.
`export.sql` already exports every SolveTask column (`certificate` as
bytea: the load path stores it as a blob).

**`SOLVE_REJECTED`** is written once, by the queue, with v1's payload keys
`{task, key, reason[:500], machine}` (`key` is the position id, mapped to
the hex key by the projection like every queue event).  Writer contract: it
runs the rules' `apply_solve_result` only for a `Completed` submission,
never for `Rejected` (agreed with the certs agent).

**REV-3.1** `Input::DisputedReanalysis { now, pos }` (`reanalysis.rs`) is
the task write of `_queue_disputed_reanalysis`: the highest-generation
PENDING task of the position is raised to 2B and multipv 2 (any source), else
a new AUTO 2B/multipv-2 task on the first generation not used from
`max(visits, 0)` up.  No arm, no hourly ceiling, no server floor or interior
cap.  The rules' `plan_disputed_reanalysis` (MPV-2.7, REV-1.1) decides when
the writer sends it.

**Entry points for the shim** (v1 functions its tests call directly):

| v1 | v2 |
|---|---|
| `ingest._descend_frontier` (Q-7.5) | `Input::DescendFrontier { now, pos, account, route, background }` → `Output::Walked { status, detail }` or `Output::Expand` |
| `ingest._next_tasks_by_proof(n)` (PN-6.6) | pure: `PnSelector { descent: &ProofDescent::new(graph, proofs, community) }.next_tasks(&q, &env, n, now)` → `MintPlan`; the write: `Input::Mint { now, plan }` (or `Input::Pool` with the selector as the writer's `Refill`) |
| `sweep.drip` and the plan ops (Q-10.5..10.11) | `Input::Sweep16 { now, sweep: SweepOp }` |
| idle-repair / autosolve backlog walks (Q-10.27, SOL-4.8) | `Input::HistoryWalk { now, step }` |
| `enqueue_dn_repair` (Q-8.11) | `Input::Arm { now, step: ArmStep::DnRepair { frontier } }` |

**Inputs of the site's request doors** (docs/web.md 2.14, added with the
port of `request-unexplored/`, `request-moves/`, `pv-verify/` and the line
label of `api/request`):

| v1 | v2 | Output |
|---|---|---|
| `_account_queue_full(account)` then `_queue_full_response(account)` (the doors that check the cap before anything else) | `Input::AccountCap { now, account }`: the cap of Q-5.10, and when it is reached the `LANE_CAP_HIT` receipt of Q-5.11 (one per account and minute, the same receipt key as `Request`) | `Status { "queue-full-account" \| "ok" }` |
| `RequestLog.objects.create(ip, position)` written by a door outside `_queue_request` (`api_request_unexplored`) | `Input::RequestReceipt { now, ip, pos }`: Q-6.25's hour receipt | `Ok` |
| `_api_moves_outcome`'s `UPDATE ... SET route WHERE pk AND route = ''` | `Input::LabelRoute { now, task, route }`: a PENDING or LEASED task with an empty `route` takes it; nothing else changes | `Status { "labelled" \| "kept" \| "not-live" }` |

The writer also honours the `Output::Expand` contract of section 8 for every
person's request (`site_door::request_expanding`: expand, revive, apply the
same input again, at most `EXPAND_ROUNDS` = 256 rounds); before this port
`api/request` and `api/request-children` refused such a request.

## 14. Exact searched budgets after retirement

v1 shows `searched_nodes` as the exact `budget_nodes` of the deepest searched
task (e.g. 128,897,612).  The ext ladder fields keep 1000-node units (exact
for every rung comparison), so after retention v2 answered 128,897,000.  The
ext record now also keeps the exact value (`Ext::searched_exact`, store
format 5); `Ladder` reads `Ext::searched_nodes()` (exact when set, else the
units) and writes both, the loader fills it from the export's
`ladder_searched` column, and `QueueState::searched_budget` (what av2-view
and av2-web show) and the shadow's `searched_budget` return it.  The bought
rung stays in units (only compared against rungs).

## 15. Cut-over import of v1's live queue (`av2-queue-import`)

`av2-load --pgdump` loads the graph and the follower lands v1's searches,
but neither brings v1's queue: without this step every pending and leased
task, every waiting USER request (30-Nov 08:20 UTC: 1,300 PENDING USER,
262 FILL, 80 AUTO, 281 LEASED, 66,957 CANCELLED; by 10:00 ~4,760 PENDING
USER, almost all of one account) would vanish at the switch, and AUTO/FILL
would have no v1 priority.

**Pieces.**

| Piece | What |
|---|---|
| `deploy/scripts/v1-queue-export.sh DIR [--no-current]` | read-only `\copy` of v1's queue tables (index reads; `analysistask_current.csv` is the one sequential scan, of `atomicdb_analysistask` only), v1's arm state files, and `v1_counts.csv` (live PENDING/LEASED by state/source) |
| `av2_tools::queue_import::build` | CSV -> `QueueState` (keys -> ids through the store; `import_task/solve/ping/pref/serving/backlog_*`, then `queue_seed::seed_arms`) |
| `av2-queue-import --csv DIR [--store DIR] [--dry-run] [--allow-lost N]` (av2-server) | builds, adds tombstones from `v1prio.col`, logs the queue, verifies; without `--store` counts the export only |
| `QueueState::import_deltas`, `fact::import_facts` | the whole state as `Delta::Reset` + whole rows, cut into `Input::Import { part, parts }` records under 8 MB each (a frame holds 16 MB) |
| `av2-load --pgdump` / `av2-v1prio --pgdump FILE --store DIR` | write `<store>/v1prio.col` (the loader now does it on the dump path too; `av2-v1prio` for a store loaded before) |
| `cutover.sh` step 6a | between "the follower stops" and "the writer starts": export, dry run, import, compare `v1_counts.csv` with the imported PENDING/LEASED counts (must be equal; the cut-over aborts otherwise) |

**Semantics.**
- Rows: PENDING, LEASED, CANCELLED, COMPLETED within the hour (the served
  window), and absorbed COMPLETED rows with `generation >= visits` (v2's
  visits; revivable, they hold their slot) - the same set as
  `sql/export.sql`'s `analysistask_queue.csv`.  Every column the queue
  keeps: `requested_by`, `also_requested_by` (backers), `lane_account`,
  `queue_seq`, `background`, `requested_at`, so each requester's rows, their
  order and the fair share are v1's (test: 12,000 USER rows over three
  accounts, the next 300 leases equal on both sides).
- LEASED rows keep machine, token, session and heartbeat: a worker holding a
  v1 lease heartbeats and submits on v2 against the same row; one that went
  away is recycled by the lease expiry like any other (Q-2.7).  No re-queue.
- `Delta::Reset` (part 0) drops what the follower's queue held - the rows
  its landings minted (cascade, arms), its solves, arm logs - and keeps the
  queue configuration.  The projection deletes the live (PENDING/LEASED)
  task and solve rows on it; history rows stay.  Importing twice gives the
  same queue (each import starts with Reset).
- Tombstones: positions with `v1prio.col <= DEAD / 2` (`import_dead`); a
  tombstone of the archive that the follower's queue revived stays revived
  (0.0).  Tombstones made by v1's selector after the archive are not seen:
  `atomicdb_position.priority`'s index is not used by the planner on
  production (seq scan of 67 GB), so they cannot be read at the switch.
- Not imported: SolveTask certificate bytes (the queue reads none; the
  projection keeps v1's history), RequestLog receipts (Q-6.25 hour dedupe
  starts empty).
- Unknown position keys are counted per file; PENDING/LEASED rows lost that
  way make the import refuse unless `--allow-lost N`.

**Verification.** After writing, the tool runs the writer's own restart load
(`RestartState::load`: newest snapshot + every frame after it) and compares
the queue's digest with the one it built; `cutover.sh` compares v1's live
counts with the imported ones.

**Numbers** (tower, 5950X, debug-optimised test build,
`av2-server/tests/queue_import.rs`): see the PR description.

**Revive (coordinator, 30-Nov): tombstones only.** `Input::Revive` resets a position to 0.0 only when it is a tombstone (the queue's `dead` set, or a stored priority `<= DEAD / 2`), as v1's revive paths do; any other position keeps its stored v1 priority (`tests/fairness.rs::a_revive_resets_tombstones_only`).

**v1's deferred climbs (`PropagationSeed`, Q-4).** At the cut-over none is
owed: step 2 waits until v1's seed table is empty (its drainer keeps running
until then).  The gap is at the other end: the archive `av2-load` reads holds
landed values whose climb was still waiting (30-Nov: ~39,000 seeds, the
oldest ~2.5 h); v1 climbs them after the archive, rewriting existing rows the
follower does not read.  `av2-follow --start-dump FILE`, at its first start
(no cursor in the store), now reads the archive's `atomicdb_propagationseed`
rows (`av2_server::seeds`: merged by source then position as the drainer's
`_merge` does) and submits each as `PipelineInput::Climb` (the climb from the
landing's seeds under its closure source, then the producers riding on the
landing, as after a search) before the first job after the archive lands.
`--no-dump-seeds` skips it.  One climb per merged landing instead of v1's
multi-landing batch (equal at rest, Q-4.21, D2/D3).

## 16. The selector inside the writer (v1 `atomicdb-selector`)

v1 filled the queue from separate processes (the selector service every
120 s, timers); v2 went live (30-Nov 17:21) with the writer's queue on
`NoRefill` and nothing sending `Tick`, `Pool` or the drip, so no AUTO/FILL
task was minted once the imported queue emptied.  Now (`av2-server`,
`selector.rs`, on by default in the production writer; `--no-selector`
turns it off):

- `PipelineRules::selector`: the lease's refill (Q-2) and `Input::Pool`
  mint through `PnSelector` over the proof tables (`ProofDescent`, campaign
  descent off), as production's `ATOMICDB_SELECTOR=pn`.
- `PipelineRules::v1prio`: the writer's `GraphEnv` reads `<store>/v1prio.col`,
  so AUTO/FILL leases are ordered by v1's stored priority (before, the
  writer read 0.0 everywhere).
- A thread runs v1's production pass (PRI-6.2) every `--selector-interval`
  (120 s): `Tick` (solve-lease recycle, retention), the sweep16 drip
  (`SweepOp::drip_default`), `Pool` to `--pool-target` (64); a `Tick` every
  30 s between passes; `Backfill` hourly (the `atomicdb-absorb-zombies`
  cron).  One JSON line per pass on stderr; `av2_selector_*` on `/metrics`.
- Analysis leases of dead workers are recycled by the next lease after
  `LEASE_MINUTES` (Q-2.5), as in v1 (not by a timer).

- The arms of v1's pass that read outside the queue (1-Dec), each in v1's
  place and with v1's caps, through `selector::ArmSources`; a step whose
  source is missing is skipped and counted (`av2_selector_skipped_total`):
  - (4) debt (`enqueue_engine_debt`, cap 500, `--no-debt`): `DebtScan`
    reads the committed graph `--debt-slice` (65,536) positions per
    seqlock read and at most `--debt-scan-budget` (32M) per pass, from a
    cursor that wraps (D3: id order for v1's key order), stopping at the
    room under the cap among positions the queue copy has not taken.  The
    `Input::Arm { Debt }` carries at most 500 candidates.  Metrics
    `av2_selector_debt_scanned_total`, `_debt_cursor`, `_debt_scan_seconds`.
  - (8) repair backlog (`idle_repair.drip_backlog`, `--no-repair-backlog`):
    `Input::HistoryWalk { Repair }` for the queue copy's walk cursor, with
    the COMPLETED rows of the window (2,000 ids) read from the projection's
    `task` table (`history_from_meta`; v1 rows without `pos_id` resolved by
    key).
  - backlog top-up (`backlog.top_up()`, v1's `warm_public_snapshot` timer:
    first 2 min after the start, then every 5 min,
    `--backlog-top-up-every`, `--no-backlog-top-up`): `Input::BacklogTopUp`
    with the `User.is_active` usernames of `--django-db`, read at each run.
    Without the accounts it does not run (an empty list would turn every
    subscription off).  `av2_selector_backlog_top_up_{checked,adopted}`.

Not wired yet: v1's other timers outside the queue.

## 17. The v1 ladder backfill of 30-Nov-2026 (`ladder_backfill.rs`)

The ext ladder (`ladder_bought`, `ladder_searched`, `searched_exact`, Q-6.2) is
how the queue remembers the COMPLETED rows it no longer holds. The CSV export
derives it (`sql/export.sql`). `av2-load --pgdump` reads `atomicdb_position`,
which has no such columns, and the cut-over imported only v1's live queue
(section 15). So every position v1 had searched came over with an empty ladder.
The explorer's DEPTH column, `only_if_missing`, the next rung and the exhausted
ladder then read "never searched", and the doors queued those positions again
(prod, 30-Nov: 6.57M positions; about 2,900 USER searches between 17:21 and
23:00 repeated a v1 search).

Repair, on the service listener (loopback only), with files under
`<home>/ladder-backfill/`:

- `POST /admin/ladder-backfill?file=NAME[&dry=1][&chunk=2000][&pause_ms=20]`:
  each line is one v1 COMPLETED task (`key, generation, budget_nodes,
  searched`). Rows with `generation < visits` are folded by the export's rule
  and merged into the ext ladder by max. A ladder only grows, and a second
  pass writes nothing. Only ext records change, and the queue reads them.
- `POST /admin/absorb-covered?file=NAME`: task ids, one per line.
  `Input::AbsorbCovered` absorbs (Q-1.11) the ones that are still PENDING
  (USER, AUTO or FILL) and that a search covers (`searched_budget >= budget`). Run it
  after the backfill; it rechecks every row, so a stale list is harmless.

A future `--pgdump` load must derive the ladder from `atomicdb_analysistask`
(or run this backfill afterwards).

## 18. The "improve distance" request (owner, 1-Dec-2026; extended 3-Dec-2026)

On a proven win, a signed-in visitor may press "Improve mate distance" on the
explorer: `RequestReq.improve` (the form field `improve=1`). The writer keeps
the flag only with its switch on (`av2-server --improve-distance` or
`AV2_IMPROVE_DISTANCE=1`, on in production); off, the request is a plain one.

- **Where.** A win (`WHITE_WIN`/`BLACK_WIN`) that is not terminal and not a
  tablebase closure, with a mate distance (a *measured* win, a shorter line
  may replace it) or with none yet (an *unmeasured* win, a proven line gives
  it one; Eclipsia, 3-Dec-2026: a MINIMAX win standing on 6-man WDL hits,
  which give no distance). Page: `av2-web` `explore::improvable`; model:
  `Core::improvable`; queue: `PosInfo::improvable` (in the tables' range a
  worker answers with the tables, so the queue reads `tb_applicable`).
  Scripts: `POST /atomicdb/api/request` with `improve=1` and credentials
  (cz_eclipsia, 23-Dec-2026).
- **Queue.** `request_improve`: one USER search at the next rung of the
  position's ladder (the top rung again once it is spent, where a plain
  request only walks below the position), at least `budget_for`, marked
  `improve`; joins or revives the slot's task as a plain request does. The
  lease keeps serving an `improve` task on a measured win (`serves_task`);
  an unmeasured win is served to every USER task already.
- **Landing.** `land_unmeasured`: only the mate lines act, on the children.
  A PROVEN line measures a closed child of the winner's colour that has no
  distance (MPV-4.1 `adopt_certified_line`: MATE_PV, AND/OR) and, with
  `improve`, replaces a longer distance (`improve_with_line`). The climb's
  distance refresh then gives the position (and its ancestors) a distance;
  a winner to move whose own line was longer adopts the shorter one
  (`adopt_shorter_own_line`). Status and closure kind never change.
