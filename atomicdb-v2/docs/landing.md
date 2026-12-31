# Stage (a): landing a search (`av2-landing`)

v1 is gone since 8-Dec-2026.  What brought its data over and compared the two
(the follower, the shadow, the golden replays, the Python shim, the queue import
and the cut-over scripts) left the repository on 29-Dec-2026; commit 2322ceec is
the last one with it.

Phase 3 of `docs/atomicdb/v2-plan.md`, steps 3, 4 and 9 of `rules-spec.md`
section 16: what happens when a worker's search result lands. v1:
`ingest_queue.apply_job` and `ingest.ingest_analysis` with their helpers.
This file is the contract between the landing and its callers (the writer,
the preparers, the shim) and the record of what was measured.

| Rule | Where | Status |
|---|---|---|
| EXP-2.1 lines in order, best eval of the pass (with the quirks: a line without an edge, a `NO_MATE` line and a lost closure do not compete) | `apply::land` | ported |
| EXP-2.2 visits, nodes | `apply::land` | ported |
| EXP-2.3 showcase arbitration, `capped_analysis` | `showcase::arbitrate` | ported |
| EXP-2.4 pass history, `pass_summary`, `info_fields` | `showcase` | ported; `at` comes from the input's clock |
| EXP-2.5 restricted pass | `apply::land` | ported |
| EXP-2.6 own eval and best move, explicit fields | `apply::land` | ported |
| EXP-2.7 a closed position: only `time_invested` | `apply::land` | ported |
| EXP-5.1 arbiter budget of a mate stop | `payload::arbiter_budget` | ported |
| EXP-5.2 absorption | `av2_queue::Input::Landed` from the writer | ported (the queue's rule, sent by the pipeline, also on a skipped landing) |
| EXP-6.1 the landing record and its seeds | `landing::Landing` | ported (order notes below) |
| CLM-1.1, CLM-2.1 claims, who may refresh | `claims::seed_claim` | ported exactly (`ClaimMode::Child`, the default); D4 implemented (`ClaimMode::Edge`, section 5) |
| CLM-3.1 the audience of a re-seed | `landing::Landing::of` | ported (empty with D4) |
| POS-3.1 linking at creation, POS-3.2 relink on view, the click | `link` | ported as writer inputs (`av2_server::landing::Door`) |
| EXP-1.2 a node whose move list is completed outside `expand` is marked expanded and climbed (v1 #373, `rules-port-status.md`) | `link::mark_expanded_if_complete`, called by the link at birth, the relink on view and the click | ported for those three doors; the request doors (`_request_children`, `_request_moves`) and the PV walk belong to the queue and MPV-6 ports |
| MPV-2.6, 2.7, 2.8, 3.1, 4.1, MPV-5 (the mate-line doors), REV-1 | `av2_closure::mate::apply_prepared_line` (stage (a) agent, #377), called per line after the claim | wired as `docs/stage-a.md` section 0 says |
| TB-2.5 routing, TB-2.4 | `av2_prepare::route::route_landing` in the preparer, `av2_closure::tb::apply_prepared_tb` in the writer | wired |

## 1. Prepare outside, apply inside

**`prepare::prepare_from(snapshot, search, task, ctx)`** (any thread,
pure). The snapshot is one short read of the committed graph (FEN, open,
expanded: `Snapshot::read`, inside a `Reader::read` closure; nothing
expensive runs inside it because the closure is retried when a batch
applies). Then, outside: `pf::validate_fen`; TB-2.5 routing
(`av2_prepare::route::route_landing`: a worker WDL, TB-2.2; the server's own
tables, TB-2.3; else SB-6 normalisation and `prepare_mate_proofs` with the D1
step budget, `ONLINE_MATE_PROOF_STEPS` = 140,000 since #368); the expansion's
movegen (`av2_expand::prepare`); the arbiter budget (EXP-5.1); trust
(REV-2.1, answered by the caller from the trust facts); attribution
(CAS-4.1/4.2). The result is a `PreparedLanding`.

**`apply::land(graph, prepared, env)`** (the writer, on the batch overlay).
`ingest_analysis` step by step: the position must still be the one prepared
(its key) and open (EXP-2.7, else only `time_invested`); `av2_expand::expand`
(a prepared expansion of a position expanded meanwhile is a no-op); the line
loop: claim (CLM-1), then the doors (MPV-3.1, MPV-4.1, MPV-2.7, the trust
gate, MPV-2.6 + MPV-5: `av2_closure::mate::apply_prepared_line`, with the
writer's `ClimbEnv` for its closures and the revocation's cascade) in v1's
order, then the best eval; visits and nodes,
pass history, showcase, restricted and shallower guards, own eval and best
move; the landing record; `time_invested`. A TB result goes to
`apply_prepared_tb` instead (it climbs from the position itself). It returns
`LandOutcome`: the record (seeds), the expansion (children reached, for the
queue's revival), the doors' `Out` (`DBEvent`s and intents: pending claims,
refuted claims, disputed reanalyses, revival) and v1's summary; closures
(CAS-7.1) went through the `ClimbEnv`'s effects.

`ingest_analysis` normalises the lines again inside the transaction
(idempotent); `land` does the same.

## 2. In the writer (`av2-server`)

`PipelineInput::Search(PreparedLanding)` (`pipeline.rs`, `landing.rs`):

1. `av2_landing::land` (stage (a));
2. facts: `SEARCH_LANDED` (the search as landed, with its clock and the
   proof budget spent), stage (a)'s events (`MATE_PROOF_DISPUTED`,
   `MATE_WITNESS_CERTIFIED`, `TB_REJECTED`, `TB_LINE_REJECTED`), its
   `NODE_CLOSED`s, `pending_claim.v1`, `pending_claim_refuted.v1`,
   `disputed_reanalysis.v1`;
3. queue: `Revive` with the children the expansion reached (stage-a.md
   section 2), `PositionClosed` for each closure of stage (a) (CAS-7.1);
4. the climb (`av2_rules::climb`) from the landing's seeds, as v1's inline
   climb (one landing keeps its lists in order), with the landing's
   attribution; its closures as `NODE_CLOSED` facts and `PositionClosed`;
5. `Landed { pos, task, arbiter }` (EXP-5.2), also for a skipped landing,
   not for a refused TB result.

`PipelineInput::Door(Door)`: `Click` (`_materialise_child`), `Relink`
(`_relink_on_view`), `Create` (`get_or_create_position_linked`); each writes
its edges, sends `Revive` for the children it reached, and runs the climb
v1 runs (`settle_linked_children`, or the parent's climb after a click onto
a closed child). The page decides whether to send a relink (v1's
`RELINK_ON_VIEW_SECONDS` throttle is a cache entry, not a rule).

`Lander` (`landing.rs`) is the preparers' side: it turns an accepted
`av2_queue::Claim` into a `Search` and a `TaskContext` and prepares it from
the committed graph; `Lander::land` prepares, submits and waits for the
commit. End to end: `Input::Submit` -> `SubmitOut::Accepted { claim }` ->
`Lander::land(claim)` -> `PipelineInput::Search` -> durable and visible.

## 3. Golden landing cases

`av2-golden --kind stage_a` replays every production landing on v2 through
the shim entry `ingest_queue.apply_job` (`av2_shim::landing`). What v1 read
outside the graph comes from the case (`av2_golden::stage_a::prepared`): the
task row, trust, the mate proofs v1 prepared (v1's own verdicts: a replay of
the writer takes the preparer's output as it was, D1), the recorded TB
decision, and the clock of the pass history (the `at` v1 wrote; v2 carries
the time in the input).

| sample | cases | clean | differ |
|---|---:|---:|---:|
| first (07:39-08:07 UTC) | 374 | **374** | 0 |
| fresh (07:39-09:49 UTC) | 4,083 | **4,065** | 18 (+1 where v1 raised) |

Every one of the 19 is explained, none is a port difference
(`crates/av2-golden/tools/classify_stage_a.py` and the two diagnostics
below):

| cause | cases | how it is shown |
|---|---:|---|
| v1 raised (deadlock), its transaction rolled back: v1 wrote nothing | 1 | the case's `error` |
| the post image read rows another transaction committed after this case: columns no statement of the case wrote (`backed_*`, `closure` MINIMAX of a child, its own landing) | 7 | the column is in no `UPDATE`/`INSERT` of the case, or v2 wrote what v1's statement wrote |
| a claim lost the race CLM-1's predicate exists for: the conditional `UPDATE` touched no row (the child's own search committed in between) | 1 (also in the row above) | the seed `UPDATE` with `n = 0` |
| a closure v1 lost to a concurrent closer (compare-and-swap `WHERE status = 'UNKNOWN'` with `n = 0`): v1 did not close or materialise, and the line did not compete for the best eval | 6 | `AV2_GOLDEN_RACES=1` skips the same closures: every difference left is the concurrent closer's own write |
| a child closed by another transaction between `expand`'s read and the line loop's read | 2 | `AV2_GOLDEN_IMAGE=last` (the last value read of every row): both clean |

Two tool fixes came out of the replay: serde_json now parses floats exactly
(`float_roundtrip`: `time_invested` 370.09999999999997 came back as 370.1),
and an edge v2 writes on a `(parent, move)` the case read as existing without
its child (v1's won-line walk asks only `parent_id, move_uci`) is
`existing_edge`, not a difference.

The TB line case (1 of 4,083) needs the server tables' verdict on the end of
the line; the case does not record the probe, only its effect (v1's TB
closure of that end), so the replay takes that as the recorded probe
(`prepared.tb_line_ends`).

## 4. Differences from v1 that are not semantic

- **Clock.** `pass_summary.at` is the input's `now` (microseconds, UTC,
  printed as Python's `isoformat`), not `timezone.now()`.
- **Seed order** (EXP-6.1): `parents` and the audience in parent-list order
  (v1: database order, no ORDER BY); a parent with two moves to a child is
  listed once (v1: twice); `others` in closure order. The lists only seed the
  climb, whose first level is deduplicated.
- **A claim with the value the child already had** writes nothing (v1
  rewrites the value and `updated`).
- **Tombstones**: no stored priority (D5); the children an expansion, a link
  or a click reaches go to the queue as `Revive`.
- **Pending claims** are emitted every time; the projection keeps one open
  claim per (position, account, line), as v1's `exists()` check does.
- **`updated`** is not stored (record `version`).

## 5. D4: claims on the edge

Owner decision D4: a claim is stored on the edge of the search that made it,
not on the child. Storage: option (b) of the coordinator, a sparse table of
claimed edges only, in the store (`docs/store.md`, graph format 6).

**One flag.** `GraphRead::claims_on_edges()` is the mode; a store keeps it in
its control block (`ctl` offset 120), so the writer, the website and every
reader opened on the same store agree. `av2-server --claims edge|child`
switches it (one logged frame); `ClaimMode::of(g)` is what the landing uses,
and `land` refuses a `LandEnv` whose mode is not the graph's. The default is
v1's mode (`ClaimMode::Child`), until the shadow comparison has its D4 class.

**Writing** (`claims::seed_claim`, `ClaimMode::Edge`): a line with an eval
whose child is open and has no search of its own (`nodes_invested == 0`)
stores the claim on `(parent, move)` (`GraphWrite::put_claim`) when the edge
has none, or replaces it when the pass arbitrates (CLM-2, per edge). A
closed child or one with its own search gets nothing (nothing would read it).
The child's record is never written by a claim.

**Reading** (`GraphRead::edge_core(parent, edge)`): the child's record, with
`eval_cp` replaced by the claim on that edge when there is one and the child
has no search of its own. In v1's mode it is exactly `core(child)`. Every
reader that reads a child's eval through an edge goes through it:

| reader | where |
|---|---|
| the backed child contribution (BKD-1.2) | `av2_rules::backed::children_of_with` |
| the minimax children (`kids_by_move`, `kids_in_edge_order`) | `av2_rules::read` |
| the repetition walks: spine cache, line verdicts (LOOP-2.2/2.3) | `av2_rules::repetition` (`value_on_line_via`) |
| the distance support chain (DTM-3.1) | `av2_rules::distance` |
| the proof numbers' children and leaves (PN) | `av2_proof::ProofGraph::edge_node`, `refresh::load_children` |
| the queue: debt candidates, frontier children, unexplored / unjudged children, the sweep | `av2_queue::arms`, `QueueEnv::edge_pos` (`frontier`, `request`), `sweep` |
| the move table and the API's children | `av2_view::Pos::load_edge` (`moves`), `av2_web::store_site` |
| the shim's copy of the debt arm | `av2_shim::adapters` |

A reader of a position's **own** row (its page header, its own budget, its
own priority) sees only its own search in D4: an unsearched position shows no
number where v1 showed the last claim any parent left on it.

**Every behavioural difference** (tests: `crates/av2-landing/tests/d4_claims.rs`,
each in both modes):

1. **A second parent no longer sees another parent's claim.** v1: the
   child's `eval_cp` is the last claim any parent wrote (CLM-1.1); every
   parent's backed value reads it. D4: P reads its own claim on (P, move).
   `test_the_other_parent_follows_a_seed_it_did_not_write` inverts: the
   first parent keeps 500 via b1c3 (`a_second_parent_does_not_read_another_parents_claim`).
2. **The child's own value is only its own search.** With D4 `Core.eval_cp`
   is a measurement; CLM-1's "never overwrites a measurement" holds by
   construction. A walked-but-unsearched node (`backed_nodes > 0`,
   `nodes_invested == 0`) anchors its own backed value on nothing instead of
   its last claim, and its parents read their own claims, not v1's frozen
   one. Once the child is searched, every parent reads the measurement
   (`a_search_of_the_child_wins_over_the_claims_on_its_edges`).
3. **No refresh contest between parents.** CLM-2 still decides between passes
   of the same parent, per edge; v1's predicate `nodes_invested = 0 AND
   backed_nodes = 0` becomes `nodes_invested = 0` (a child's backed value no
   longer blocks a refresh, because the refresh no longer touches the child)
   (`only_an_arbitrating_pass_refreshes_a_claim_per_edge`).
4. **CLM-3 disappears.** A re-seed only changes what P reads, and P is the
   first backed seed; `LandOutcome::reseeded` and the landing's `audience`
   stay empty.
5. **Readers of a position's own row** (above): no claim shows there.
6. **The API** (`/api/query` children) shows a child's number from the
   queried parent's edge.
7. **Migration**: switching an existing store keeps v1's claims where v1 put
   them (on the children). Edge-mode readers prefer an edge's claim and fall
   back to the child's `eval_cp`, so a v1 claim still reads as before until
   the first D4 claim on that edge. Moving them is a decision of its own
   (open question in the PR: drop them, or copy each to every parent edge).

**Golden replay in both modes**: `AV2_GOLDEN_CLAIMS=edge av2-golden --mode v2
--kind stage_a DIR` replays with claims on edges; a `missing_write` of a
child's `eval_cp` whose value now sits on an edge into it is reclassified
`d4_claim_on_edge` (explained, by design). Stage (a) cases do not climb
(deferred propagation), so difference 1's climbs are not in them. Numbers in
section 7.

## 5b. The write depth threshold (owner, 6-Dec-2026)

A line whose raw `info depth` is below `LandEnv::min_line_depth`
(`av2-server --min-line-depth` / `AV2_MIN_LINE_DEPTH`, default 6, 0 = off)
writes no value: no claim (CLM-1.1), no part in the pass's eval (EXP-2.1),
no place in the showcase (EXP-2.3 arbitrates the other lines). Its mate
proof still goes to the closure doors, so a proved line closes as before. A
line that ends in mate counts at any depth: it is what stopped the search
(without this, production ran with the threshold off from 8 to 27-Dec-2026). A
pass with nothing but such lines adds no `nodes_invested` (it is not a search
of the position, so a claim the position holds cannot start to count as
searched); `visits` and `time_invested` still move and the pass history keeps
the pass as sent. Lines without a raw `info depth` are never judged shallow.
Why: searches cut by the mate stop after a few hundred nodes stored every
line at depth 1 to 5 while arbitrating with the task's budget (EXP-5.1), so a
depth-1 +181 took the showcase and outranked a 128M +955 (MoKy). No full
search in the 28-Nov golden rows stored a line below depth 7. The shim and
the golden replays run with the threshold off (v1 had none). Tests:
`crates/av2-landing/tests/write_depth.rs`.

## 5c. A search writes its line (MoKy, 21-Dec-2026; a trial)

`AV2_WRITE_LINES_BELOW=<fen>` (unset or empty: off): a search of that
position, or of any position below it, also writes the positions of its best
line (`av2_landing::line`). Approved by jean on 22-Dec-2026 for 1.Nf3 f6 only,
to compare how many replies close per day before and after.

`AV2_WRITE_LINES_HALF=1` takes half of those searches, by the position's key
(its 24th hex character is even). The other half, searched on the same days,
is the comparison: sampled on 22-Dec-2026, nearly every search and closure of
the day before was below 1.Nf3 f6, and closures went from 3.0 to 5.2 million a
day within the week, so days cannot be compared with each other.
`POST /admin/write-lines?on=0` on the listener stops the trial without a
restart (`on=1` starts it again; a restart goes back to the environment).

- **What is written.** At most seven moves, and only while the search still
  covered 24 plies below (`verify::line_plies`: a depth-30 line writes seven,
  a depth-26 one three). Each position is made as a click makes it. One with
  no value takes the line's eval, as the first move of every line always has
  (CLM-1): no nodes, "from lines only" on the page, replaced by the first
  search of the position.
- **What is not.** Nothing closes: a defender's position needs all its
  replies written. The walk stops at a closed position or at one with a search
  of its own, and a value already there stays. A line that mates, a search of
  some moves only, a tablebase result and a pass shallower than the stored one
  write nothing.
- **No backed values over it.** The line's positions are not climbed, so none
  of them becomes a floor (BKD-3). A parent from another move order reads the
  value like any other nobody searched: if it beats that parent's own search
  it does not count and one search checks it (BKD-5.2).
- **Where the work is done.** The preparer finds out whether the position is
  below the chosen one (at most `LINES_BELOW_LIMIT` = 512 ancestors, first
  parents first; one it cannot place is left out) and runs the movegen. The
  writer only writes.
- **Counters** on `/metrics`: `av2_line_searches_total`,
  `av2_line_positions_created_total`, `av2_line_positions_valued_total`.

Tests: `av2-server/tests/write_line.rs`.

## 6. Coordination with the stage (a) agent

The closure doors are the stage (a) agent's (`av2-closure`, #377). The
landing calls them as `docs/stage-a.md` section 0 says. 2,326 of the 4,083
production landings carry prepared mate lines (32,845 closures in the
sample), so the golden replay below is also the doors' replay.

## 7. Measured

Windows tower (5950X), release build, shared with other agents' builds (load
16 to 76% during the runs; numbers move with it).

**Through the whole of stage (a)** (`av2-server --rules landing`: closed-loop
clients walk the committed tree to an open unexpanded position, make up a
5-line search with legal PVs, prepare it on their own thread, submit it and
wait for the commit; each landing expands 18 to 20 children with real FENs,
seeds the claims, sets the showcase and climbs), `--fsync-delay-ms 10`:

| clients | landings/s | mean batch | submit to visible | prepare (client) | writer compute per batch |
|---:|---:|---:|---|---:|---:|
| 1 | 72 | 1.0 | mean 12.4 ms | 0.50 ms | 0.37 ms |
| 16 | **492** | 7.9 | mean 24 ms, p99 <= 50 ms | 2.2 ms | 2.7 ms (0.34 ms per landing) |
| 64 | 362 | 6.1 | mean 30 ms, p99 <= 100 ms | 52 ms | 3.2 ms |

The writer is not the limit: its compute is about 0.35 ms per landing
(expansion, claims, showcase, climb), so a 12 ms fsync window holds some 35
landings. Without the fsync delay, 16 clients land 622/s.

**Why preparing slows from 0.5 ms to 52 ms with 64 clients** (29-Nov,
`examples/prepare_threads.rs`, release, tower at 12-30% load): it is lock
or shared-line contention **inside the chess library's process-wide state**,
not oversubscription and not the Rust allocator. Per thread count, landings
prepared per second, wall and CPU time per landing (`prepare_from`: FEN
check, normalisation, the expansion's movegen):

| threads | landings/s | wall | CPU | CPU/wall |
|---:|---:|---:|---:|---:|
| 1 | 1,915 | 0.52 ms | 0.52 ms | 1.00 |
| 2 | 3,341 | 0.60 ms | 0.60 ms | 0.99 |
| 4 | **3,885** | 1.03 ms | 0.99 ms | 0.96 |
| 8 | 1,565 | 5.1 ms | 5.0 ms | 0.97 |
| 12 | 903 | 13.3 ms | 12.4 ms | 0.93 |
| 16 | 695 | 23.1 ms | 20.8 ms | 0.90 |

- CPU grows with wall (CPU/wall stays near 1): the threads burn the time,
  they do not wait for a core. Throughput falls past 4 threads.
- mimalloc as the Rust global allocator changes nothing (1,900 / 3,966 /
  1,499 / 680 landings/s at 1 / 4 / 8 / 16 threads).
- The chess library alone (`--kernel chess`: legal moves, one move applied
  per child, nothing else) shows the same curve (2,871 / 6,485 / 2,424 / 783
  per second at 1 / 4 / 8 / 16); the Rust half alone (`--kernel keys`: child
  keys, JSON) scales (82,621 / 288,771 / 525,339 / 752,156 per second).
- Two processes of 4 threads prepare 3,593 + 3,455 = 7,048 per second
  together, one process of 8 threads 2,400: the contention is per process
  (shared state of the C++ library or its CRT: the heap the C++ side
  allocates from, the `std::locale` of the string streams `Position::set` and
  `fen()` use), not the hardware.

(29-Nov, later: the shared state was the iostreams' locale lock of the
Microsoft C++ library, taken by every `Position::set` and `Position::fen`;
removed, with 0 differences against v1: `docs/proofs-perf.md`.  The proof
search now runs 3.5x faster on 4 threads than on 1, peaks at 6.)

So: run the preparers as a **bounded pool of about 4 threads per process**
(3,900 landings/s, eight times what the writer lands), not one per client;
past that, more processes. Removing the contention needs work in the
vendored library (no stream parsing in the shim's hot calls, or a scalable
allocator for the C++ side), which is not needed at production's rate. The
64-client figure above came from 64 client threads each preparing (and
making up searches) on its own thread, plus the tower's other load.

**The preparers on production's landings** (`prepare_landings`, 4,083
payloads of the fresh sample, D1 budget 56,000 steps at the time of the run):
single thread on a quiet box, p50 0.8 ms, p90 0.86 s, p99 1.09 s (the
landings whose mate lines stay inconclusive spend the whole budget: about
19.5 us per step, v1's cost); six threads on the loaded tower, mean 1.5 s, p90
4.4 s. Verdicts against v1's own: 3,549 equal, 51 PROVEN where v1 ran out of
wall clock (INCONCLUSIVE), 4 INCONCLUSIVE where v1 proved, 1 line v1 kept and
v2 did not (D1: the same step count gives the same verdict whatever the
load). With #368's 140,000 steps the tail grows about 2.5x.

**Golden replay**: 4,083 landings in 15 s (load p50 0.3 ms, run p50 0.9 ms).
29-Nov, after D4: `ClaimMode::Child` 4,065 clean, 18 diff, 1 v1 raised
(unchanged, every one explained as in section 3); `AV2_GOLDEN_CLAIMS=edge`
the same 4,065 clean and the same 18 cases: 18,259 child `eval_cp` claims
are on edges now (`d4_claim_on_edge`), every other column's counts are equal
to Child mode's, and the only counts that move are `eval_cp` ones inside the
18 race cases (17 in Child mode, 12 in Edge mode).

Commands:

```
av2-golden --mode v2 --kind stage_a DIR                                   # golden landings
AV2_GOLDEN_RACES=1 av2-golden --mode v2 --kind stage_a --cases C.jsonl DIR # with v1's lost closures
AV2_GOLDEN_IMAGE=last av2-golden ...                                       # last-read pre-image
python crates/av2-golden/tools/classify_stage_a.py CASES.jsonl REPORT.jsonl
cargo run --release -p av2-golden --example prepare_landings -- DIR       # preparers on production's payloads
av2-server --db DIR --create --rules landing --bench-secs 20 --clients 64 --fsync-delay-ms 10
AV2_GOLDEN_CLAIMS=edge av2-golden --mode v2 --kind stage_a DIR                   # golden landings with D4
cargo run --release -p av2-landing --example prepare_threads -- --threads 1,4,8,16 [--search] [--kernel chess|keys]
cargo run --release -p av2-landing --features mimalloc --example prepare_threads -- ...
```

## 8. Restart safety, the writer's door outputs, the follower's preparer

**Restart safety** (`av2_server::recovery`, test `crates/av2-server/tests/restart_landing.rs`).
v1's `IngestJob` row is written with the claim of the task and retried until
DONE. In v2 an accepted submit leaves a `landing_accepted.v1` fact (the
queue's `Claim`) in its frame; the landing leaves `SEARCH_LANDED` (also when
skipped or TB-refused); a claim that cannot be prepared or that the rules
refuse leaves `LANDING_FAILED` (v1: FAILED). `PendingLandings::rebuild(dir,
snapshot)` replays those facts (archive and live log, after an optional
snapshot) into "accepted, not landed"; `Lander::recover(svc, pending, now)`
re-prepares and lands each one, in task order. `av2-server --rules landing`
does it at startup. The crash test runs the pipeline in a child process up to
the accepted submit, kills it (`TerminateProcess`, no cleanup), reopens the
store: one claim pending, re-landed once (visits 1, time 7.5 s, eval 40),
nothing pending after a second rebuild, and the snapshot path agrees.

**What a writer restart loses, and how it comes back** (30-Nov audit, test
`crates/av2-server/tests/restart_state.rs`). The graph's checkpoint (and its
redo log) holds only the graph. Three pieces of writer state live outside
it: the accepted-not-landed claims (`PendingLandings`), the claim book
(CLM-4.1) and the queue (tasks, leases, tombstones). None of them is lost:
each is a pure function of the **facts** of the log, which are never deleted
(`Archive::Facts`, the default and production's: a released segment is
rewritten into `archive/` without its redo records). `RestartState`
(`restart.rs`) replays them; the snapshotter writes that replay to
`<store>/snapshots/` every `--snapshot-secs` (600 s) so a restart reads only
the frames after it. The snapshot is a cache of a deterministic replay, not
a second system of record: a missing, torn or unreadable snapshot (both files
are written to a temporary name, fsynced and renamed; a document without its
queue file is skipped) falls back to the older one or to the whole log, and
costs only time. So no new on-disk format and no CRC: the facts frames
already carry the log's CRC.

| state | system of record | after `kill -9` |
|---|---|---|
| accepted, not landed | `landing_accepted.v1` minus `SEARCH_LANDED` / `LANDING_FAILED` (same frame as the landing's writes) | re-landed once, in task order, before the API serves (below) |
| claim book | the writer's `claim_stored` / `claim_refuted` meta ops and the `NODE_CLOSED` events | identical open claims and `next_id`; a resolution's time is 0 on replay (the projection keeps the real one; no rule reads it) |
| queue, leases | the queue facts of every frame | a lease granted before the kill is still the worker's: its submit is accepted |

- **A submit is never lost.** The worker's 200 comes after the frame with
  `landing_accepted.v1` is durable. Production runs `--rules pipeline --api`:
  until 30-Nov that mode rebuilt the pending set and dropped it (only
  `--rules landing` re-landed), so a stop between the accept and the landing
  left the task COMPLETED and the search unlanded for good. Now
  `api_main::start` runs `Lander::recover` with the API's own lander (server
  tables, TB-trusted list) before the landing threads and the listener
  start. With `--no-land` or without `--api` the claims stay pending (logged)
  until a start that lands.
  **4-Dec-2026:** the worker submit door (`door.rs` `api_submit`, the path
  `api/submit` actually takes: `PipelineInput::Api(DoorInput::Submit)`) did
  not log `landing_accepted.v1` (only `PipelineInput::Queue(Submit)` did, the
  path the tests used), so recovery still never saw a production submit and
  every restart lost the results accepted in its last second.  The door now
  logs it (`pipeline::landing_accepted_fact`, test
  `tests/land_before_shutdown.rs`), SIGTERM drains the landers before the
  exit (docs/ops.md 3.2), and `POST /admin/reland-lost` re-lands the results
  lost before the fix (docs/ops.md 3.3).
- **A submit is never applied twice.** `SEARCH_LANDED` is in the landing's
  own frame, so a landing is either wholly durable (and no longer pending) or
  not at all. A worker that retries a submit whose 200 it lost gets the
  queue's `Dup` (the task is COMPLETED), with or without a restart in
  between.
- **Every landing is settled.** `Lander::land_or_fail` (live landings and
  recovery alike): a claim that cannot be prepared or that the rules refuse
  is logged as `LANDING_FAILED` at once (v1: FAILED), so a restart does not
  land a stale search much later; only a writer that stopped first ("writer
  stopped", a failed commit) leaves the claim pending for the next start.
- Recovery lands at the restart's clock, as v1's job processor does with a
  retried `IngestJob` (`pass_summary.at` is the time it actually landed).

**Trust in the API's lander** (REV-2.1, TB-2.2; test
`crates/av2-server/tests/lander_trust.rs`). `Lander::with_people(people)`
answers the preparation's `trusted` from the writer's own people tables
(`account_trusted`: the gate off, or the account in `TrustedAccount`) and
`submitter_trusted_beyond_tables` from staff + `ATOMICDB_TB_TRUSTED` (plus
`--tb-trusted`). It holds the same `Arc` the writer applies `TrustAdd`,
`TrustRemove`, `TrustGate`, `TbTrusted` and `StaffFlag` to, and reads it at
every preparation: a change is seen by the next landing prepared after its
commit, with no refresh interval (v1 reads `TrustedAccount` when it applies
the job). The verdict is recorded in `SEARCH_LANDED.trusted`. Until 30-Nov
the API's lander was `Lander::new` (everyone untrusted), so a trusted
account's unproven mate line became a pending claim instead of closing.

The crash test: a child process on a store that checkpoints after every
commit and rolls 64 KiB segments (so the history is in `archive/`) lands A,
records a pending claim, writes a restart snapshot while the writer runs,
accepts B without landing it, leases C, and is killed. The parent checks that
snapshot + tail and the whole log give byte-identical state (JSON and the
queue's snapshot bytes) at the store's last frame; B is the only pending
claim and is re-landed once (visits 1); B's and A's resubmits are `Dup`; C's
submit is accepted with its pre-kill lease; a second restart has nothing
pending and the claim still open.

**The writer's half of the doors** (stage-a.md section 0b, `pipeline.rs`):
after each input, its doors' intents in order: `Revive` -> queue `Revive`
(the tombstones it lifts are counted first), `DisputedReanalysis` -> logged
(`disputed_reanalysis.v1`) until the queue agent's input exists,
`RecordPendingClaim` / `RefutePendingClaims` -> `ClaimBook::apply_intent`
under the input's closure provenance. Each revocation is a `Revive` (with
its own `DisputedReanalysis` right after it) followed by its
`CLOSURE_REVOKED`; the k-th revocation's numbers go into the k-th event
through `revoke::settle_revocation_event` (the helper writes the last event,
so the writer hands it the events up to the k-th). Every closure of a door
or a climb absorbs its position's tasks and `ClaimBook::resolve`s its
claims; a claim recorded is logged as the projection's `claim_stored` op and a
refuted line as `claim_refuted` (one source for `PendingClaim`; `CONFIRMED` /
`CONTRADICTED` come from the closure's `NODE_CLOSED` event, as in v1), and
`recovery::replay_claim_book` rebuilds the book from those. Solver submissions:
`PipelineInput::Solve` applies the queue's `SolveSubmit` and, for a COMPLETED
one only, `apply_solve_result` under the `SOLVE` attribution with
`TrustSet::trusted_submitter` built from the people tables (`PeopleState::trust_set`:
the trusted accounts, the gate, the TB-trusted list and the staff flags, changed
by the `TrustAdd`/`TrustRemove`/`TrustGate`/`TbTrusted`/`StaffFlag` meta ops
through `PipelineInput::People`: one source). Port note: within one input the claim book sees the
doors' intents first and the input's closures after them; v1 interleaves
them per line, which differs only if one landing both records and closes a
claim on the same position.

**The follower's preparer** (`av2_landing::v1job`): `prepare_job(snapshot,
search_landed, task_row, trusted, tables, now)` turns a v1 `IngestJob` (as
the follower logs it, a `SearchLanded`) into a `PreparedLanding` for
`PipelineInput::Search`; `job_inputs` gives the search and task context
alone. Without a task row, closures are attributed `NONE` (the follower's
poll reads `atomicdb_ingestjob` only; joining `atomicdb_analysistask` on
`task_id` gives v1's attribution exactly). Mate proofs use the D1 budget.

**The Python shim** (`atomicdb/v2shim/prepare.py`): `ingest.ingest_analysis`
gets v1's own preparation (`prepare_mate_proofs` with v1's wall clock when
the caller passed none, and the server tables' verdict on the end of every
`TB_LINE`, `tb_line_ends`); the inline climb then runs the producers riding
on the landing (Q-8.23: uncertainty expansion, refuted-witness revisit,
value cascade, idle repair, autosolve) on the queue the preparer exported,
and the summary carries v1's keys (`backed_up`, `backed_evals`,
`uncertainty_expanded`, `witness_refuted`, `cascaded`, `repaired`,
`autosolved`). A deferred call writes v1's `PropagationSeed` row (the
drainer, also on v2, climbs it). `ingest_queue.apply_job` on an `IngestJob`
row (what v1's tests pass) runs on v1: its lifecycle (DONE, absorption, the
requester's notice) is the v2 writer's, not the entry's. The writer sends the
same Q-8.23 inputs after each landing's climb (`pipeline.rs`).

## MPV-6: the Verify-PV walk (`verify`, rules-core)

`ingest.enqueue_pv_verification` and its helpers (`rules-spec-proofs.md`
MPV-6.1 to 6.6), ported to `av2_landing::verify`:

| Rule | Where |
|---|---|
| MPV-6.1 candidates (`_verify_lines`, `_verify_tree_moves`, `_verify_candidates`) | `verify_lines`, `verify_tree_moves`, `verify_candidates` |
| MPV-6.2 step rule | `verify_step` |
| MPV-6.3 buying one node | `av2_queue::Input::VerifyBuy` (`av2-queue/src/verify.rs`), answered before the next step |
| MPV-6.4 the walk | `walk_pv_frontier`: each step is the click's door (`link::materialise_child` with the node's moves, so the link at birth and EXP-1.2 run as for a click), then the caller's `WalkEnv::after_step` (revival, climb) |
| MPV-6.5 covered prefix | `mark_verified` |
| MPV-6.6 line selection and receipt | `enqueue_pv_verification` -> `VerifyOutcome` |

**Prepared outside, applied inside.** The walk reads the graph and the
queue's answers as it goes (a covered position hands the walk to its own
line), so it runs in the writer: `av2_server::landing::Door::VerifyPv`, with
`PipelineOutput::Verified(VerifyOutcome)`.  The movegen it needs (legal
moves, child keys and their moves) is prepared outside by
`prepare_walk(snapshot, pos, line)` along each candidate line as written; a
step the walk takes off that path (a covered position's own line) is
computed in place and kept.  Purchases are queue inputs, logged with the
batch.

**Differences.** `requested_at` is the input's `now`.  v1 guards the climb
after a step onto a closed child with "the node is open"; v2 runs the
click's climb (`materialise_child`), which on a closed node changes nothing.

**Tests.** `tests/v1_mpv6.rs` (33): `test_pv_verify.py`
EnqueuePvVerification (17), TreeCandidate (6, the receipt's sentence is the
page's), ChosenLine (7), PvWalkDiscoversATerminal (the closure; the two
"does not call the cascade" tests measure v1's cost, not a value);
`test_link_children_at_creation.py::SolvedChildClimbsTests` (the walk);
`test_then_verify.py::VerifyHonoursNewestFirstTests` (the effect of the
LIFO preference).  `av2-server/tests/verify_door.rs`: the door end to end.

## 9. Not done

- REV-3.1's queue input (the queue agent's); the writer logs the intent.
- (Done: `PendingLandings`, the claim book and the queue are rebuilt from
  the facts and snapshotted by `restart.rs`; production's mode re-lands the
  pending claims. Section 8, "What a writer restart loses".)
- D4's migration of v1's child claims (section 5, point 7).
