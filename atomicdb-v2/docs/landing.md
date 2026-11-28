# Stage (a): landing a search (`av2-landing`)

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
| CLM-1.1, CLM-2.1 claims, who may refresh | `claims::seed_claim` (`ClaimMode::Child`) | ported exactly; D4 below |
| CLM-3.1 the audience of a re-seed | `landing::Landing::of` | ported |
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
not on the child. `ClaimMode::Edge` is the seam; it refuses to run until
the storage exists. What changes against v1 (and what each reader must do):

1. **A second parent no longer sees another parent's claim.** v1: the
   child's `eval_cp` is the last claim any parent wrote (CLM-1.1, "the newer
   claim replaces the older one on the child", `test_backprop_wakes`); every
   parent's backed value reads it. D4: parent P reads its own claim on
   (P, move); a parent whose search never named the move sees no number
   from it. `test_the_other_parent_follows_a_seed_it_did_not_write` inverts:
   the first parent keeps 500 via b1c3.
2. **The child's own value is only its own search.** v1's child
   `eval_cp` mixes measurement and claim (the predicate `nodes_invested = 0
   AND backed_nodes = 0` tells them apart); with D4 `Core.eval_cp` is a
   measurement and CLM-1's "never overwrites a measurement" holds by
   construction. A walked-but-unsearched node anchors its own backed value on
   nothing instead of its last claim.
3. **No refresh contest between parents.** CLM-2 (only an arbitrating
   pass refreshes) still decides between passes of the same parent, per
   edge.
4. **CLM-3 disappears.** A re-seed only changes what P reads, and P is
   already the first backed seed; the audience query and its climbs go.
5. **Readers that read a child's `eval_cp` through an edge must read the
   edge's claim when the child has no search of its own**: the backed
   child contribution (`av2_rules::backed`, BKD-1.2), the line verdicts of
   the repetition walks (`av2_rules::repetition`), the proof numbers' leaf
   evaluation (`av2-proof`, PN), the selector's regret and the queue arms
   that rank children, and the pages (the move table's walked value).
6. **The API** (`/api/query` children) shows a child's number from the
   queried parent's edge instead of the child row.

Storage options (the store's format, the core agent's call):

| option | cost | note |
|---|---|---|
| (a) a 16-bit claim per edge in the out-edge block | +2 B per edge (~400 MB at 200M edges), store format v4 | every edge pays, most never claimed |
| (b) a sparse claim table keyed by (parent id, move), in the store | ~11 B per claimed edge (about 5 per searched position) | a new structure with its own redo records |
| (c) derived from the parent's showcase (the plan's views table: "seeded evals: function of the parent's showcase lines"), with the line heads in the ext record (the `TODO(rules)` of `av2_model::Ext`) | no new storage | a non-arbitrating pass's lines and lines past the 8 stored no longer claim anything; one more difference to accept |

**Decision needed** (owner): which storage, and whether the readers of
point 5 switch in one step with the landing. Recommendation: (b), because it
keeps v1's per-pass claim rules (CLM-2) exactly and costs only claimed edges;
the readers switch together behind one flag, and the golden cases are
replayed with `ClaimMode::Child` until the switch.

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
landings. Past 16 clients the made-up searches and the preparers saturate the
tower's free cores. Without the fsync delay, 16 clients land 622/s.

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

Commands:

```
av2-golden --mode v2 --kind stage_a DIR                                   # golden landings
AV2_GOLDEN_RACES=1 av2-golden --mode v2 --kind stage_a --cases C.jsonl DIR # with v1's lost closures
AV2_GOLDEN_IMAGE=last av2-golden ...                                       # last-read pre-image
python crates/av2-golden/tools/classify_stage_a.py CASES.jsonl REPORT.jsonl
cargo run --release -p av2-golden --example prepare_landings -- DIR       # preparers on production's payloads
av2-server --db DIR --create --rules landing --bench-secs 20 --clients 64 --fsync-delay-ms 10
```

## 8. Not done

- REV-3.1 `_queue_disputed_reanalysis` (`Intent::DisputedReanalysis`) has no
  queue input yet: logged as `disputed_reanalysis.v1` (queue agent).
- EXP-1.2 from the request doors and the Verify PV walk: done (rules-core).
  The request doors send `Door::Complete` once after their clicks
  (`link::complete_parent`, v1 `views._complete_parent`); the walk's steps
  are clicks with the parent's moves, so EXP-1.2 runs per new edge.
- A claim accepted by the queue and not landed when the process stops is
  not re-landed at restart (v1's `IngestJob` row is durable and retried):
  the writer must rebuild "accepted, not landed" from the log (`Submit`
  facts without `SEARCH_LANDED`) and re-prepare them.
- The Python shim's `prepare.py` does not yet fill `prepared` for
  `ingest_queue.apply_job` / `ingest.ingest_analysis` (the v1 test suite on
  v2): the entries fall back to v2's own preparer (D1 budget, trusted by
  default for `ingest_analysis`, as v1's default).
- D4 (section 5).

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
