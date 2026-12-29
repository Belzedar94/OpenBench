# Rules port status (`av2-rules`)

v1 is gone since 8-Dec-2026.  What brought its data over and compared the two
(the follower, the shadow, the golden replays, the Python shim, the queue import
and the cut-over scripts) left the repository on 29-Dec-2026; commit 2322ceec is
the last one with it.

Phase 2 of `docs/atomicdb/v2-plan.md`, in the order of `rules-spec.md`
section 16. One row per rule id of the spec. **Ported** means the Rust code
reproduces the v1 function named in the spec; **tests** counts the v1 tests
translated into Rust (unit tests in the module, or `crates/av2-rules/tests/`)
against the portable tests of the group in `test-map.csv`; **deviations**
lists every place where the port does not do exactly what v1 does, and why.

Owner decisions applied (brief, 28-Nov): D1 step budgets, D2 noise cut and
size guards kept behind switches until the exact port passes, D3 ties by id
and FIFO cascade pops.  **30-Nov-2026: D2's noise cut is gone** (owner,
Discord 21:08 UTC: do the deferred behaviour changes now): the switch
`RulesConfig::noise_cut` and `ascent::worth_propagating` are removed; the
size guards stay.  The v1 tests whose expectations changed are listed in
step 8 below.

## Step 1: conventions, score bands, headline value

| Rule | Rust | Ported | Tests | Deviations |
|---|---|---|---|---|
| Spec 1.1 values and signs, `_status_eval`, `_better_for_mover` | `conv::status_eval`, `conv::better_for_mover`, `conv::stm_white` | yes | unit | Side to move from the record flag `F_BLACK_TO_MOVE` instead of the FEN (the loader sets it from the FEN). |
| Spec 1.2 verified / independent closures | `conv::is_verified`, `conv::closure_is_independent` | yes | unit (through CAS-3) | none |
| EXP-4.1 `_mate_moves_to_plies` | `conv::mate_moves_to_plies` | yes | 1 (`test_mate_clamp.py::MateDistanceUnitTests::test_the_worker_formula_decodes_back_to_plies`) | none |
| SB-1 constants | `bands::*` | yes | `test_tb_distance.py::MapTests` 5/5 | none |
| SB-2 `tb_distance` | `bands::tb_distance` | yes | (in MapTests) | none |
| SB-3 `engine_cp_to_stored` | `bands::engine_cp_to_stored` | yes | (in MapTests) | none |
| SB-4 `legacy_value`, `raw_score` | `bands::legacy_value`, `bands::raw_score` | yes | `NormalizeTests::test_bounds_and_wdl_in_the_raw_line` + word-boundary unit test | `raw_score` is a hand-written scan of `\bscore (cp\|mate) (-?\d+)\b` (no regex crate); a digit run too long for an `i64` is skipped where Python would match it (no worker sends one). |
| SB-5 `stored_from_raw` | `bands::stored_from_raw` | yes | NormalizeTests 4/4 | Lines are `serde_json` objects. |
| SB-6 `normalize_line(s)` | `bands::normalize_line`, `bands::normalize_lines` | yes | NormalizeTests 4/4 | Returns `None` for "unchanged" where v1 returns the same object; equality with the legacy value follows Python (`9500 == 9500.0`). |
| SB-7 `band` | `bands::band` | yes | `MapTests::test_band_names` | none |
| SB-8, SB-9, SB-10 | (where normalisation runs; the worker contract; thresholds) | SB-10 constants yes (`conv::MATE_BAND`, `conv::TB_CLAMP_CEILING`); SB-8 belongs to stage (a) | `MapTests::test_the_thresholds_the_code_reads_did_not_move` | none |
| BKD-10.1 `known_eval_of`, `best_known_eval` | `conv::known_eval_of`, `conv::best_known_eval` | yes | `test_selector_leak.py::RegretUsesBestKnownEvalTests::test_the_value_map_prefers_status_then_backed_then_eval` (the other 9 portable BKD-10 tests drive the selector, maps or the ascent: phase 4/5, or step 8) | none |
| Edge order by move name (`ORDER BY move_uci`, `sorted(key=move)`) | `conv::uci_order` | yes | exhaustive unit test against string order | none |

## Step 2: exact layer

| Rule | Rust | Ported | Tests | Deviations |
|---|---|---|---|---|
| CAS-1.1 (proofs file) `backup_status` | `exact::backup_status` | yes | unit table; through the cascade (step 4) | none |
| CAS-1.2 (proofs file) `backup_eval` | `exact::backup_eval` | yes | unit | none (no rule of the port calls it; kept for parity) |
| DTM-5.1 `is_zeroing` | `exact::Zeroing` trait, `exact::BoardZeroing` | yes | `test_clock_slack.py::ZeroingTests` 2/2; differential vs the engine library, 0 of 9,994,032 pairs differ (`tests/zeroing_vs_engine.rs`); Chess960 castling fixed after stage-a's production check (`chess960_castling_resets_nothing`) | v1 asks the pinned Fairy-Stockfish build for the halfmove counter after the move; the default oracle reads the parent's board (pawn move or capture of an occupied square, which is the atomic rule: en passant and promotions are pawn moves, castling never captures). A caller with the engine library can plug it in through the trait. |
| DTM-5.2 `edge_slack` | `exact::edge_slack` | yes | `SlackRecurrenceTests` (2) | Takes the zeroing answer instead of `(fen, uci)`. |
| DTM-5.3 `edge_supports` | `exact::edge_supports` | yes | unit | as DTM-5.2 |
| DTM-5.4 `minimax_slack` | `exact::minimax_slack` | yes | `SlackRecurrenceTests` (2) | as DTM-5.2 |
| DTM-5.5 `line_clock_slack` | `exact::line_clock_slack` | yes | unit (v1 has none) | Takes the zeroing answers of the line's plies. |
| DTM-5.6 `slack_from_run` | `exact::slack_from_run` | yes | `SlackRecurrenceTests::test_exhaustive_proof_uses_its_worst_reversible_run` | none |
| DTM-5.7 `slack_from_witness_length` | `exact::slack_from_witness_length` | yes | `SlackRecurrenceTests::test_uncertified_witness_uses_the_crude_length_bound` | none |
| DTM-5.8 `slack_from_dtz` | `exact::slack_from_dtz` | yes | `SlackRecurrenceTests::test_tablebase_needs_a_dtz_or_it_is_zero` | none in the recurrence.  **Deviation (second opinion, finding 2(a), approved by jean 21-Dec-2026)** in where the DTZ of a TB closure (TB-2.2, TB-2.4) comes from: the server's own DTZ tables up to five men (`ServerTables::server_dtz_men`, `av2_tb::Tablebases::probe_dtz_bound`, which adds the ply a rounded DTZ may hide), and no DTZ, so slack 0, beyond them, when the probe fails or when its sign contradicts the WDL.  v1 takes the worker's DTZ as sent (`dtz_verified: false`); `AV2_SERVER_DTZ=0` restores that.  Closures now say `dtz_verified: true`.  New closures only: stored rows keep their slack (`av2-closure/tests/doors.rs`: `the_server_dtz_decides_the_margin`, `no_server_dtz_no_margin`). |
| DTM-5.9 clamp, `CLOCK_SLACK_MAX` | `exact::clamp_slack`, `conv::CLOCK_SLACK_MAX` | yes | `SlackRecurrenceTests::test_terminal_takes_the_maximum` | none |
| CAS-1.2 fresh context `_supporting_status` | `exact::supporting_status` | yes | unit; `FreshContextTests` 4/4 through the cascade (step 4) | none |
| CAS-3.1 `_minimax_proof` | `exact::minimax_proof` | yes | unit; `test_proofs.py::MinimaxProofInheritanceTests` and `test_revocation.py::MinimaxWitnessPreferenceTests` through the cascade (step 4) | **Deviation (second opinion, finding 1, approved by jean 21-Dec-2026; `config::supporting_winners`, on by default, `AV2_SUPPORTING_WINNERS=0` restores v1)**: a win reads only the winners that support it under CAS-1.2, here and in CAS-1.3, DTM-5.10 and DTM-1 (`tests/astra_findings.rs`).  It changes 8 of the 260 scenarios of the v1 graph differential (`av2-closure/tests/v1diff_certs_graph.rs`, which therefore runs with v1's rule). |
| DTM-5.10 `_minimax_slack` | `exact::node_minimax_slack` | yes | `FreshContextTests::test_the_same_shape_closes_once_the_children_have_margin` (step 4) | none |
| CAS-1.3 witness of a new MINIMAX closure | `exact::minimax_witness` | yes | unit (all three fallbacks, the third is a v1 gap) | see CAS-3.1 (`supporting_winners`, on by default). |

Not portable here (they need the exhaustive prover, the TB probe or a
landing): `ProofRunTests` (MPV-2.1), `TablebaseDtzTests` (TB-2.4),
`ClosureSlackTests` (POS-2.1, REV-1.2), `test_closure_trust.py::TablebaseLineTests`
(TB-3.1), `test_solve.py` (SOL-1.4), `test_won_line_chain.py` (MPV-5): phase 3.

## Step 3: distances without loops

| Rule | Rust | Ported | Tests | Deviations |
|---|---|---|---|---|
| DTM-4.1 `_own_witness_plies` | `read::own_witness` | yes | through DTM-1/2 (`OwnWitnessTests`, `LoserWitnessFloorTests`) | none |
| DTM-1.1 winner's distance, `_witness_rank` | `distance::mate_distance_refresh` | yes | `test_mate_distance.py`: `ReportedShapeTests` 2/2 cascade tests, `OwnWitnessTests` 3/3 (the third with the revocation replaced by the reopened child it leaves), `UnnameableDistanceTests` 1/1; `tests.py::DtmRefineTests` 1/1; `test_chain_link_distance.py::EquivalentWitnessTests` (recurrence half) | Distances are `u16` in the record: a value past 65,534 saturates (only an inflating loop gets there, and DTM-3 plus the rewrite limit stop it long before).  **Deviation (golden case `…6833442`, 28-Nov)**: when the distance does not change, v1 keeps the stored `best_move` unless the better child is certified, even if the stored move's own child no longer gives the distance; a line that lengthens and shortens within one batch (FIFO pops, D3) then leaves a mate in 19 pointing at a mate in 20.  The port keeps the stored move only while its child, **or the node's own line**, still gives the distance (`cascade_dtm.rs`: `a_stored_move_that_no_longer_gives_the_distance_is_replaced`, `..._still_gives_the_distance_stays`, `a_stored_move_backed_by_the_own_line_stays`; `av2-golden` `port_differences.rs`, both fixtures).  The first version (#366) also replaced moves the own MATE_PV line backs, 14 rewrites v1 does not make (golden case `…4247874`, fresh sample 1,003 to 989 clean), and repaired contradictions stored before the batch, which v1 keeps.  Narrowed the same day: the repair applies only to a row the cascade has already rewritten in this batch (`DtmOpts::repair`), and never when the own line gives the distance.  Fresh sample (1,065 drain cases): pure v1 rule 1,003 clean, this rule **1,001**.  The #366 case's `best_move`/`backed_move` now match v1 (it stays a diff on two `time_invested` fields of another port).  The 2 cases that are no longer clean (`…5027665`, `…5868353`) are the same transient hitting v1 itself: v1 ends with `mate_in` 27 and `best_move` c5c6 (a mate in 31), or 13 and c1c8 (15), and v2 writes the move the distance comes from.  Dropping the deviation altogether gives back exact v1 parity (1,003) with #366's contradiction; that choice is the owner's.  Ties between moves that both give the distance (`…4677240`, f7f8q vs f7f8r, and three more) keep whichever was stored first: refresh order, D3, both answers consistent. |
| DTM-2.1 loser's distance | `distance::loser_distance` | yes | `AndMirrorTests` 2/2, `LoserWitnessFloorTests` 3/3 cascade tests, `tests.py::DtmTests` 2/2 | as DTM-1.1 |

Not ported here: the `backfill_mate_distance` command tests (CMD-4, phase 3:
the command reuses `mate_distance_refresh` with `LoopCheck::Always` and
`Overrides`, both ported) and the `NewClosureTests` of
`test_chain_link_distance.py` (they land a mate line: stage (a)).

## Step 4: the cascade driver, guards, closure side effects

| Rule | Rust | Ported | Tests | Deviations |
|---|---|---|---|---|
| CAS-1.1 `backup_cascade` | `cascade::backup_cascade` | yes | 21 cascade tests (`tests.py::BackupTests` 3/3 portable, `PartialExpansionTests`, `FreshContextTests` 4/4, `MinimaxProofInheritanceTests`, `MinimaxWitnessPreferenceTests`, the DTM tests above); property tests `tests/props_cascade.rs` | **Pop order FIFO (D3)** instead of Python set order; seeds first in their order, then each seed's parents in parent-list order. Events carry position ids; `CASCADE_CYCLE` lists the first 20 by id instead of by key (D3). |
| CAS-1.2 fresh context | `exact::supporting_status`, `RulesConfig::fresh_context` | yes | `FreshContextTests` 4/4 | none |
| CAS-1.3 witness | `exact::minimax_witness` | yes | `MinimaxWitnessPreferenceTests` | none.  **Finding** (property test `a_dag_does_not_depend_on_seed_order`): the witness is the first winning child closed *at the moment* the row closes, and DTM-1.1 keeps it when no child has a distance, so `best_move` of such a closure depends on visit order, in v1 too. Every other column of the fixed point is order-independent on a DAG. |
| CAS-1.4 closed keys and their parents are seeds | input of `backup_cascade` (stage (a) builds the seed list) | n/a here | `test_closure_reaches_all_parents.py` needs a landing: stage (a) | none |
| CAS-1.5 bulk reads | not ported (no semantic effect) | n/a | n/a | v2 reads its columns directly |
| CAS-2.1 `closable_rows` | `cascade::closable_rows` | yes | unit via the cascade's predicate; `RecascadeStatusCommandTests` are command tests (phase 3) | Returns the decided keys in input order instead of a dict in row order. |
| CAS-4.1 closure source | `effects::ClosureSource`, `effects::Attribution` | yes | `one_closure_event_per_closure_with_its_source` | The attribution is passed in `Env` instead of a context variable. |
| CAS-4.2 provenance | `effects::Provenance::clean` | yes (the value; the row is the projection's) | same | none |
| CAS-5.1 cascade guard | `RulesConfig::cascade_guard_limit`, `Event::CascadeGuard` | yes | `test_performance_guards.py::CascadeGuardTests` 1/1 | Switchable (D2). |
| CAS-5.2 rewrite limit | `RulesConfig::cascade_rewrite_limit`, `Event::CascadeCycle` | yes | `CascadeCycleTests` 2/2 | Switchable (D2). |
| CAS-7.1 closure side effects | `effects::Effects::node_closed` (one call per closure, before the row's write, with status, closure, proof, source, provenance) | yes (the call; the event row, provenance row, claim resolution, task absorption and campaign end are the implementer's: task model and projection) | `one_closure_event_per_closure_with_its_source`, `an_already_closed_row_fires_nothing` | none |
| PN-8.1 proof refresh hook | `effects::Effects::proof_refresh(seeds + changed)` | yes (the hook; step 10 is another agent's) | same | none |

The other portable CAS-1/CAS-7 tests go through `ingest_analysis`,
`revoke_closure`, `enqueue_pv_verification`, `materialise_won_line`, the
coverage arm or the drainer: they come with stage (a) and the queue model.

## Step 5: distance loops

| Rule | Rust | Ported | Tests | Deviations |
|---|---|---|---|---|
| DTM-3.1 the repetition check, `_support_next`, `support_reaches` | `distance::loser_distance`, `distance::support_next`, `distance::support_reaches`; hop limit `RulesConfig::mate_support_hops` / `DtmOpts::hops` | yes | `test_mate_distance_cycles.py::RepetitionLoopTests` 9/10 (the listed-backfill one is a command test) and the cascade half of `test_mate_distance.py::BackfillCycleTests` | none |

### Path dependence found by the property tests (v1 behaviour, ported as is)

- A `MATE_PV` row with no `won_line` (historic rows) stands on its stored
  `mate_in` as its own witness (DTM-4.1), so whatever number it first takes
  stays: the fixed point depends on visit order.  **Counted on production
  (28-Nov, read-only, `TABLESAMPLE SYSTEM (1)`, 2,074,102 rows sampled):
  0 of 454,878 sampled `MATE_PV` rows lack a `won_line`** (a 0.2% sample
  with another seed: 0 of 88,794).  With 95% confidence fewer than 7 in a
  million `MATE_PV` rows (under ~300 of ~45M) are such rows: the quirk is
  ported but has no data to act on.
- The witness of a new closure (CAS-1.3) is order-dependent when no distance
  names one; owner decision 28-Nov: **keep the exact port**.  Post-port
  simplification to list: recompute the witness on every visit of a decided
  row (first verified winning child by move, else first winning child),
  which makes `best_move` order-independent too.
- A `MINIMAX` row whose stored slack, grade or distance disagrees with its
  children changes when visited; a parent visited before reads the old
  value (and may close through it), one visited after reads the new one.
- With consistent rows and lines on every `MATE_PV`, the fixed point on a
  DAG is independent of seed order except for CAS-1.3 above (property test,
  400 cases per run, 5,000 checked once).

## Step 6: child contributions, coverage, floors

| Rule | Rust | Ported | Tests | Deviations |
|---|---|---|---|---|
| BKD-1.1 decided child | `backed::child_contribution` | yes | `test_backup_echo.py::ContributionTests::test_a_proven_child_is_never_an_echo`, `test_backed_eval.py::BackedGuardTests::test_solved_children_enter_with_their_truth_value` | none |
| BKD-1.2 open child | `backed::child_contribution` | yes | `ContributionTests` 4/4, `test_quality_tolerance.py` | none |
| BKD-1.3 echo | `backed::child_contribution_with`, `RulesConfig::echo_plies` (default `config::BACKED_ECHO_PLIES`) | yes | `ContributionTests::test_an_echo_is_read_as_the_childs_own_measure`; `EchoFamilyTests` (the one that sets `BACKED_ECHO_PLIES = 10 ** 9` runs through the shim's config) | The bound is configuration: `RulesConfig::echo_plies` for the ascent, `LoopCosts::echo_plies` for the children the loop rules re-read (kept equal; the shim sets both from v1's constant).  `stale_backed_rows` keeps the default. |
| BKD-1.4 a walked value counts for one ply (v2 only) | `backed::child_contribution_with`; switch `config::walked_one_ply` (server: `AV2_WALKED_ONE_PLY=0` turns it off) | v2 rule, no v1 original | `walked_one_ply.rs` (4 tests), `walked_one_ply_off.rs` | **Intended deviation, Eclipsia's complaint, approved by jean on 20-Dec-2026.** A child with no engine node behind it (`nodes_invested == 0` and `backed_nodes == 0`, the "walked" chip of the site) is read with the echo cut at 0: a backed value it carries up from below (`backed_plies >= 1`) is read as its own eval, and with no eval it informs nothing until it is searched.  So a value nobody searched travels at most one ply.  A decided child is unaffected (BKD-1.1), and so is any value with weight below it, however far it climbs.  A draw (0) is not cut: the loop rules' repetition verdicts are weightless by design and keep their own reach.  **Expectations changed:** `backed_floor.rs::a_walked_floor_is_refused_and_bought` (v1 bought the walked floor a 128M search; its 363 is now two plies from `node`, which no longer reads it, so nothing is refused or bought).  Fixtures given the weight production stores (`backed_nodes`), so that they keep testing loops and not walked values: the ring connector `D` in `loops_repetition.rs` (`open_ring`, `wolfram_shape`, `zero_shape`) and the ring members and tied children in `loop_echo.rs`. |
| the three rules, plain minimax over every legal move (v2 only, the same for both colours, off until jean or the owner says yes) | `backed::three_rules_for`; switch `config::three_rules` (server: `AV2_THREE_RULES=1`); the searches that number every move: `api::AllLines` (`AV2_ALL_LINES=black\|both`) | v2 rule, no v1 original | `av2-rules/tests/three_rules.rs`, `av2-server/tests/api.rs::a_black_search_lists_every_reply` |
| BKD-1.5 the parent's line stands over a shallower child (v2 only) | `backed::lines_stand` (from `children_of_with`), `line_values`, `own_depth`; the purchase in `backed_for`; switch `config::line_stands` (**off since 23-Dec-2026**, Belzedar's order; server: `AV2_LINE_STANDS=1` turns it on) | v2 rule, no v1 original | `line_stands.rs` (11 tests), `line_stands_off.rs` | **Intended deviation, math_god's Nxg5 and Eclipsia's 104d5f97, approved by jean on 20-Dec-2026.** A child heading one of the parent's current analysis lines is read at that line's eval while its own search (the depth of the first current line of its analysis) is shallower than the line by more than one ply (`child depth + 1 < line depth`), and the child is bought a search at the parent's quality (BKD-11.1).  Only a plain, exact line counts (no mate score, no mate or tablebase band, no `lowerbound` / `upperbound`, a `depth` in `raw`); only a searched child with at most half the parent's nodes (`0 < nodes`, `2 * nodes <= parent nodes`) whose value is plain and stands on no search heavier than half the parent's (`2 * quality <= parent nodes`); decided children are untouched.  The half: the impact run of 20-Dec-2026 (`av2-impact`, first 20,000 ids) showed parent and child at the same 128M rung, apart by a few hundred nodes of overshoot, and a 128M value from nine plies below overruled by the parent's line; a same-budget search is not the cheap search the rule is for.  Where a depth is unknown the child keeps its value, so no v1 fixture (lines without `raw`) changes.  The move then weighs the parent's own search, distance 0. |
| BKD-2.1 comparisons, quality tolerance | `conv::better_for_mover`, `backed::BACKED_QUALITY_TOLERANCE_DEN` | yes | `test_quality_tolerance.py` 17/17, ties tests | `quality < own * 0.5` is computed exactly as `2 * quality < own` (same answers for integers). |
| BKD-3.1 `is_floor` | `backed::is_floor` | yes | `test_backprop_floor.py::FloorTests` 8/8 | none |
| BKD-3.2 `_showcase_lines` | `backed::showcase_of` | yes | unit, FloorTests | A head that is not a UCI move is dropped (it can name no child, so no comparison changes). |
| BKD-3.3 the certificate against a floor | `backed::beats_certificate`, inside `backed_for` | yes | FloorTests, `FloorAndTheBulkButtonTests` (floor half) 2/2 | none |
| BKD-3.5 a Black position with every reply searched is no floor (v2 only) | `backed::replies_searched`, `backed::settle_floors`; switch `config::replies_searched` (server: `AV2_REPLIES_SEARCHED=0` turns it off) | v2 rule, no v1 original | `replies_searched.rs` (8 tests), `replies_searched_off.rs` | **Intended deviation, approved by jean on 22-Dec-2026.** See `rules-spec.md` BKD-3.5. |
| BKD-3.4 `refuses_floor` | `backed::refuses_floor` | yes | `FloorAndTheBulkButtonTests` | none |
| BKD-4.1 `_showcase_bound` | `backed::showcase_of`, `backed::showcase_from_graph` | yes | `test_showcase_bound.py::ShowcaseBoundTests` 7/7, unit | The bound is parsed from the `last_analysis` blob per level for gap rows only, as v1 reads it. |
| BKD-4.2 `coverage_is_partial` | `backed::coverage_is_partial` | yes | unit, ShowcaseBoundTests | none |
| BKD-4.3 bounded / complete | inside `backed_for` | yes | ShowcaseBoundTests | none |
| BKD-4.4 leftover-replies cap (v2 only) | `backed::leftover_capped`, inside `backed_for`; switch `config::leftover_cap` (server: `AV2_LEFTOVER_CAP=0` turns it off) | v2 rule, no v1 original | `backed_floor.rs` BKD-4.4 section (8 tests), `leftover_cap_off.rs` | **Intended deviation, math_god's rule, adopted by poll 16-Dec-2026 (5 yes, 1 no, 1 more discussion).** With Black to move and the coverage vouched for by the bound (`bounded`), the replies nobody informed count at the bound, so the value is at most the bound (White's point of view) until every reply is informed.  The move, distance and quality stay the best informed reply's: the line, the arrow and the selector's spine are unchanged, only the number is held.  White to move is untouched.  The bound is BKD-4.1's, the last current line, also when a production analysis lists its lines out of order (the stricter number then holds).  Changed expectations: `test_bound_gives_permission_but_never_wins_the_negamax` (1341 to 1326), `FloorTests::test_a_floor_that_respects_the_bound_still_travels` (900 to 800), `VetoedClaimTests::test_c8b0b2e2_falls_back_to_its_second_line` (1125 to 1006), `MeetingClimbTests::test_one_climb_after_the_other_needs_no_repair` (30 to 15, its lines listed out of order). |

## Step 7: `_backed_for` and the tie order

| Rule | Rust | Ported | Tests | Deviations |
|---|---|---|---|---|
| BKD-5.1 `_backed_for` | `backed::backed_for` | yes, all ten steps (the repetition branches act on `cycles` once the loop rules set it) | `test_backup_ties.py` 27 tests, `test_backed_eval.py::BackedGuardTests` 8/8, `test_backprop_claims.py` 2/2 | none |
| BKD-5.2 zero-support veto, vetoed claim set aside | inside `backed_for` | yes | `VetoedClaimTests` (2), `VetoGuardTests` 6/6 (repetitions set by hand) | none |
| BKD-5.3 directional guard | inside `backed_for` | yes | `QualityToleranceTests` | none |
| BKD-5.4 anchorless loss | inside `backed_for` | yes | `BackedIngestTests::test_a_walked_mate_line_stops_at_the_losers_partial_node` (rules half) | none |
| BKD-5.5 proof authority | inside `backed_for` | yes | ShowcaseBoundTests, ties | none |
| BKD-5.6 discrepancies in a complete branch (v2 only) | inside `backed_for`; switch `config::complete_discrepancies` (server: `AV2_COMPLETE_DISCREPANCIES=0` turns it off) | v2 rule, no v1 original | `backed_purchase.rs` BKD-5.6 section (3 tests), `complete_discrepancies_off.rs` | **Intended deviation, MoKy's idea, approved by jean on 20-Dec-2026.** With complete coverage (bounded or not), the question BKD-5.3 asks under partial coverage is asked too: when the best child claims strictly more for the mover than the row's own search, and carries less than half its support, the discrepancy `(best.move, row.key, own_quality)` is recorded and BKD-11.1 may buy the child that depth.  Repetitions are left to BKD-11.3, and a move already recorded by BKD-5.2 is not recorded twice.  Only a purchase: the value, move, distance and quality are unchanged.  No v1 expectation changed. |
| BKD-6.1 `_best_child` | `backed::best_child` | yes | `TieOrderTests` 10/10, `LongestDefenceTests` 5/5, `OwnMoveTests` 4/4 | none (ties end on the move name, as v1). |
| BKD-6.2 `_proof_rank` | `backed::proof_rank` | yes | unit, TieOrderTests | `-inf` is `i64::MIN`. |
| BKD-6.3 `_defence_moves` | `backed::defence_moves` | yes | unit (the `+inf` case v1 does not test), LongestDefenceTests | `+-inf` are `i64::MAX`/`MIN`. |
| BKD-6.4 grounding | `backed::grounding` | yes (fixed at 2 until the loop rules set `returns`/`circular`) | ties | none |

## Step 8: the ascent, noise cut, wakes, guards, stale rows

| Rule | Rust | Ported | Tests | Deviations |
|---|---|---|---|---|
| BKD-7.1 `backup_backed_evals` | `ascent::backup_backed_evals` | yes | `test_backed_eval.py` (BackedChainTests 6/6, propagation, drift, relic), `test_backprop_wakes.py::LateWakeTests` 3/3, `test_tb_distance.py::BackupTests` 3/3; property tests `tests/props_ascent.rs` | **Row order within a level and the order of woken parents: id order (D3)**; v1 has none (database order, set order). Changes no value; orders purchases and the rested/written lists. `bulk_update` leaves `updated` alone in v1; v2 bumps the record version (the plan's replacement for `updated`). |
| BKD-7.2 `_decide_level` | `ascent::decide_level` | yes, with steps 2, 4 and 7 as `loops::LoopRules` hooks (no-ops in `NoLoops`) | through BKD-7.1 and BKD-12.1 | none |
| BKD-7.3 `_rows_that_wait` | `ascent::rows_that_wait` | yes | through the ascent tests; chains of three or more rows are a v1 gap | none |
| BKD-7.4 revisit cap | `RulesConfig::backed_max_revisits` | yes | `LateWakeTests::test_a_wake_is_never_dropped_in_silence` | Switchable (D2). |
| BKD-7.5 node budget | `RulesConfig::backed_max_nodes` | yes | (v1 has none) | Switchable (D2). |
| BKD-7.6 settling look | inside `backup_backed_evals` | yes (its trigger fills once the loop rules mark returning rows) | step 11 | none |
| BKD-7.7 database error mid-ascent | not ported | n/a | n/a | v1 plumbing: no database errors in the writer; a graph error aborts the batch. |
| BKD-8.1 noise cut | retired (D2, 30-Nov-2026) | was ported and switchable until then | `BackedPropagationCostTests` 2 (one changed on purpose, below), `BackedArgmaxDriftTests` 2/2, plus `a_sub_ten_cp_drift_on_a_sibling_now_moves_the_parent` | **Intended deviation D2.** Changed expectations: `test_noise_under_a_move_nobody_stands_on_still_does_not_climb` (now 2 levels: the parent is woken and rests, same value) and `RepetitionZeroContractTests::test_a_partial_ring_stops_lending_the_number_it_invented` (C, woken by D's 5 cp move, ends with no backed value; it shows its own 898 and A keeps 898 on e6c5). |
| BKD-8.2 parents to wake | `ascent::parents_to_wake(written)` | yes | same | Every parent of every rewritten row (D2), in id order instead of set order (D3). |
| BKD-9.1 guard events | `effects::Event::BackedGuard` | yes | `BackedChainTests::test_ply_guard_is_recorded`, `test_stale_backed_sweep.py::CutAscentTests` | Keys are ids, sorted by id (D3). |
| BKD-9.2 the ingest carries its cut | `AscentReport::carry` (the ply-guard frontier) | the frontier yes; the carry after commit belongs to the writer (and disappears if D2 drops the ply guard) | `IngestCarryTests` 2/2 (as report contents) | none |
| BKD-10.1 headline value | step 1 | | | |
| BKD-12.1 `stale_backed_rows` | `ascent::stale_backed_rows` | yes | `AtRestTests::test_no_stale_rows_once_the_backup_is_at_rest`, `LostUpdateTests` (the check) | Returns `(id, stored, decided)` in id order instead of a dict. |
| BKD-12.2 the sweep, BKD-12.3 recascades, BKD-13 retries | not ported | n/a | command / v1-specific | v1 repairs of concurrency and cuts (spec: "nothing to port"). |

## Step 9: purchases from the ascent

| Rule | Rust | Ported | Tests | Deviations |
|---|---|---|---|---|
| BKD-11.1 quality convergence | `purchase::queue_quality_convergence` | yes: rung, interior cap, the child's own investment, server floor, order, room, event | `test_quality_tolerance.py` purchases, `test_backed_eval.py::BackedGuardTests::test_shallow_child_displaces_at_once_and_buys_convergence`, `test_backprop_floor.py` purchase, `test_arm_rate_budget.py::QualityRateTests` 4/4 | **The task write is an intent on `purchase::TaskSink`** (`quality_room`, `buy`); `get_or_create`/raise and `multipv_for` are the task model's. The arm's hourly room (a rolling window on `created` in v1) is the sink's, counted in log terms under D1. |
| BKD-11.2 rungs | `purchase::rung_matching`, `purchase::rung_at_least` | yes | unit | `nodes <= rung * 1.01` computed exactly as `100 * nodes <= 101 * rung` (same answers: every rung times 1.01 is exact in a double). |
| BKD-11.3 cycle disambiguation | `purchase::queue_cycle_disambiguation` | yes | `test_cycle_disambiguation.py` 3 tests need the repetition walk (step 11): not yet | as BKD-11.1 |
| `server_picked_budget`, `caps_interior` (queue file, read here) | `purchase::server_picked_budget`, `purchase::caps_interior`, `RulesConfig::auto_interior_deep_rungs` | yes (without the clamp argument, which the ascent never passes) | unit | none |

## Hooks left for the next steps

- **Step 10 (proof numbers)**: wired.  `Effects::proof_refresh(seeds +
  changed)` is called at the end of every cascade (PN-8.1); `proofs::ProofCalls`
  wraps the batch's effect sink, collects the calls in order (plus
  `ProofCalls::landing` for PN-8.4) and the writer replays them after the
  commit (`Rules::after_commit`, see "The writer pipeline" below) with
  `av2_proof::Proofs::after_batch(&committed, &calls, seq, now)`
  (gate-off numbers, `RefreshConfig::default()`).  `tests/proofs.rs`: a
  closure reaches the root's numbers; the property test
  `replay_after_commit_equals_inline` (200 cases) shows that replaying after
  the batch equals refreshing right after the cascade.  `av2-rules` links
  `av2-proof` for tests only (the proof crate's bench feature depends on
  `av2-tools`, which depends on `av2-rules`).
- **Steps 11 to 14 (loops)**: done, `loops::V1Loops` (below).  The writer
  passes `V1Loops::default()` as the ascent's `LoopRules`; `NoLoops` is the
  loop-free behaviour of steps 1-9.
- **Stage (a)**: ends with `climb::climb(cascade_seeds, backed_seeds)`
  (EXP-6.1); a batch merges seeds with `climb::merge_seeds` (EXP-6.2).
- **Zeroing differential check** (done, 28-Nov):
  `tests/zeroing_vs_engine.rs` plays seeded random games with `av2-chess`
  (half the moves captures when one exists) and asks, for every legal move
  of every position on the way, both `BoardZeroing` and
  `av2_chess::is_zeroing` (v1's `logic.is_zeroing` through the same
  Fairy-Stockfish library: the counter after the move is 0).  10,000 games
  (`AV2_ZEROING_GAMES=10000`): 580,550 positions, 9,994,032 (FEN, move)
  pairs, 3,499,167 zeroing, 182,718 captures, 36,556 promotions, 965 en
  passant, 15,141 castling moves: **0 disagreements**.  `cargo test` runs
  120 games (124,308 pairs, 2 s).  Random games start from the standard
  position, so they never castle Chess960-style: **stage-a's check (#368)
  on 2,053,979 legal moves of 90,137 production positions found 14
  disagreements, all Chess960 castling** in the tree's Chess960 starts
  (`c1c1`, `d1c1`: the king onto, or staying beside, its own rook was read
  as a capture).  Fixed (28-Nov): a king never captures in atomic chess, so
  a king move resets nothing; `chess960_castling_resets_nothing` checks three
  such positions move by move against the engine.  The board oracle stays the
  default; the engine one can be plugged in through `exact::Zeroing`.
- The golden cases: done with the `shim` agent's `av2-golden` (below).

## Steps 11 and 12: repetition marking and returning lines

| Rule | Rust | Ported | Tests | Deviations |
|---|---|---|---|---|
| LOOP-1.1 `_draw_cycling_children` | `repetition::draw_cycling_children` | yes | `tests/loops_repetition.rs` (35 tests: `test_backprop_repetition.py` 10/10 portable, `test_repetition_progress.py` 8/10, `test_cycle_disambiguation.py` 3/3, `test_backed_eval.py` `BackedRepetitionTests` 5/7 and `RepetitionZeroContractTests` 6/9, the counted `test_cycle_deadline.py`) | Parents walked in id order (v1: database order); no value depends on it. |
| LOOP-1.2 spine cache, step queries | `repetition::SpineCache`, `repetition::resolve_steps` | yes, including the cross-product fetch and the stored-pointer overwrite of `_resolve_spine_steps` and the decided-row exception of `_resolve_level_steps` | through LOOP-1.1, LOOP-3.1 | none |
| LOOP-2.1 `_resolve_returning_children` | `repetition::resolve_returning_children`, `loops::V1Loops::value_returning` | yes | ReturningLineTests, NestedLoopTests | **D1: the 1.0 s clock is a counted `Meter`** (below).  Children of a level valued in id order of their parents (v1: database order), which decides who is valued first when the clock runs out. |
| LOOP-2.2 `_value_on_line` | `repetition::value_on_line` | yes | as above | D1 |
| LOOP-2.3 `_line_verdict` | `repetition::line_verdict` | yes | `test_explorer_repetition_rows.py::BackupPinTests` (in `loops_pointer.rs`), `NoWayOutTests` | none |
| LOOP-6.1 a repetition settles only a complete node | `backed::backed_for` (step 7) | yes | `RepetitionZeroContractTests` | none |
| BKD-6.4 grounding with `returns`/`circular`, BKD-7.2 steps 2 and 4, BKD-7.6 settling look | `ascent::decide_level` with `V1Loops` | yes | `test_pointer_loop_grounding.py` 4/4, `test_repetition_progress.py` | none |
| VIEW-3.1 `line_moves` (with `_returning_path`, `_line_exit`) | `av2_view::lines::line_moves` (crate `av2-view`) | yes | `av2-view/tests/lines.rs` (returning row with path and exit, repetition on the route, the query row); the api-golden fixture (below) | D1: one table may spend `cycle_budget` units and a request's tables share `LINE_WALK_REQUEST_UNITS` (1.5 s of v1's clock), instead of wall-clock deadlines. |

## Steps 13 and 14: pointer loops and the best exit

| Rule | Rust | Ported | Tests | Deviations |
|---|---|---|---|---|
| LOOP-3.1 `_open_pointer_loops`, `_loop_still_closed` | `pointer_loops::open_pointer_loops`, `pointer_loops::loop_still_closed` | yes | `tests/loops_pointer.rs` (34 tests: `test_loop_best_exit.py` 24 of 25 portable, `test_pointer_loop_grounding.py` 4, `test_backup_echo.py::EchoFamilyTests` 1 of 2, `test_explorer_repetition_rows.py` backup tests 4) | none |
| LOOP-4.1 `_loop_at_best_exit` | `pointer_loops::loop_at_best_exit` | yes, the four clock checks at their places | AboveEveryExit, Plies, SideToMove, NoWayOut, Drain, OverlappingLoop, Bound | **D1: `BACKED_LOOP_MAX_SECONDS` is a counted budget per ascent** |
| LOOP-4.2 `_loop_ways_out`, `_region_children` | `pointer_loops::loop_ways_out`, `pointer_loops::region_children` | yes | as above | none |
| LOOP-5.1 bounds | `repetition::BACKED_CYCLE_MAX_PLIES`, `BACKED_CYCLE_MAX_NODES`, `LoopCosts` | yes | `Bound` tests, counted deadline tests | D1 |

Skipped (with reasons in the test files): tests through views, the API,
commands, query counts; `WaitingTests::test_the_wheel_of_the_report_in_miniature`
(patches `_rows_that_wait` away: since #364 the shim honours it as
`RulesConfig::waiting`); the echo test that patches `BACKED_ECHO_PLIES`:
honoured since `RulesConfig::echo_plies`; the request deadline of
`line_moves` (read side, `av2-view`).

### D1 calibration: the two wall-clock budgets as counted steps

v1 cuts the returning-line valuation 1.0 s after each top-level call
(`BACKED_CYCLE_MAX_SECONDS`, `_cycle_deadline`) and the best-exit rule after
1.0 s per ascent (`BACKED_LOOP_MAX_SECONDS`).  v2 counts instead: every
operation v1 makes at those places charges a `repetition::Meter` with what it
costs v1 on production, in microseconds, and the budgets stay 1,000,000
units, checked exactly where v1 reads the clock (strict `>`).

**How the costs were measured (28-Nov-2026, read-only on production).** A
script ran v1's own `stale_backed_rows` (one level of the backup, writes and
buys nothing) inside a `READ ONLY` transaction that was rolled back, with the
loop functions wrapped to count and time them, on 12,651 positions: the
start position's support spine and every reply along it, a 0.05% page
sample of open backed positions, and 24 loop families named in v1's code and
tests (BFS below each, up to 1,200 open positions), as single rows and as
levels of 32.  Results:

| Measure | Value |
|---|---|
| top-level valuations with a returning child | 48 |
| wall time per valuation, p50 / p90 / max | 0.10 s / 0.22 s / 0.39 s |
| valuations the 1 s clock cut | **0** |
| valuations the 64-re-read cap cut | 13 (ported exactly) |
| fit `secs = a * re-reads + b * step queries` | a = **2.26 ms**, b = **1.16 ms**, R² = 0.983 |
| `_line_verdict` alone | 22-27 µs mean (17-26 µs p50) |
| best-exit calls (loop sizes 20, 20, 4, 4) | 3-17 ms, 0 late; fit 30 µs per lap verdict + 4.0 ms of reads |

So `LOOP_COSTS = { reread: 2,260, step_query: 1,160, verdict: 30,
loop_reads: 4,000 }` µs, budgets 1,000,000.  On the 48 measured valuations
the counted clock predicts 0.27x to 1.27x of the measured time (median
0.97x) and cuts none of them, as v1's clock cut none: the outcomes match.
Under today's load the clock is far from biting (largest valuation 0.39 s,
about 140 re-reads where 1 s is about 440); it bit in v1 on 19-Oct, when a
family full of loops turned valuations into minutes.  A cost per operation
measured on a calmer or busier day moves the bound proportionally; the
constants are in one place (`repetition::LOOP_COSTS`) and the golden cases
will show any valuation where v1's clock and the count disagree.

## Step 15: batch-size independence and termination

`tests/props_batch.rs`.  From a graph at rest, 1 to 7 re-searches land (eval
moves, +128M nodes); climbing after each one or once with the merged seeds
(EXP-6.2) is compared on every rule-visible column.

| Setting | Compared cases | Differ |
|---|---:|---:|
| DAG, noise cut off (D2) | 1,496 | **0** (asserted, plus a 300-case property test) |
| DAG, noise cut on (v1) | 1,496 | 8 (0.5%) |
| cycles, loop rules, noise cut off | 1,414 | 8 (0.6%) |
| cycles, loop rules, noise cut on (v1) | 1,417 | 33 (2.3%) |

So with D2 the climb is batch-size independent on DAGs; v1's noise cut breaks
it in 0.5% of small dense cases, and the loop rules break it on their own
(the spine cache and the loop walks read pointers in the order levels decide
them, LOOP-1.1 "Determinism").  **Owner decision (28-Nov): accepted, as v1
accepts it.**  v2's log records every batch's boundaries, so a replay applies
the same inputs in the same batches and is deterministic whatever the batch
sizes were; what is not promised is that a different batching of the same
inputs ends in the same backed columns on graphs with loops (on DAGs with D2
it does).  Termination: on any graph, cycles
included, every climb ends within the level bound and an ascent cut by a
bound reports a `BACKED_GUARD` event (property test, 300 cases).

### Benchmark with the loop rules

`av2-climb` on a fresh export of the same root ball (28-Nov 09:44-09:58
UTC, read-only, the export SQL of `bench/sql` plus `fen` and `won_line`:
1,560,875 positions, 1,999,440 edges, 52,783 witness lines), NVMe, release,
32 climbs per commit, one fsync per commit, 300 commits per row:

| Workload | Loop rules | Noise cut | Climbs/s with commits | Rules only, µs/climb | Rows written per climb | Rows processed |
|---|---|---|---:|---:|---:|---:|
| re-search | no (steps 1-9) | on | 12,525 | 44.1 | 1.75 | 5.7 |
| re-search | **yes** | on (v1) | **9,124** | 80.1 | 1.32 | 4.9 |
| re-search | yes | off (D2) | 10,222 | 69.1 | 1.14 | 4.7 |
| mate line closes a child | **yes** | on (v1) | **6,149** | 107.9 | 1.54 + 1.76 | 6.8 |
| mate line closes a child | yes | off (D2) | 6,716 | 89.9 | 1.51 + 1.66 | 6.5 |

With FENs in the store the fresh-context rule now reads boards (the #347
numbers had no FEN: 31.6 µs per re-search climb, 15,876/s).  The loop rules
cost about 36 µs per climb on top (the repetition walk of every backed child
of every row decided, LOOP-1.1, and the pointer-loop walk of every level,
LOOP-3.1); the rows sampled differ between rows of the table (seeds), so
compare per-climb costs, not single rows.

### Golden cases (28-Nov, from the `shim` branch, PR #350, before it merged)

`av2-golden --mode v2 --kind drain` on the 158 recorded production climbs
(`propagation_queue.drain_batch`, recorded 07:39-08:07 UTC), in a scratch
merge of #350 with this stack, its adapters switched from `NoLoops` to
`V1Loops`:

| Loop rules | Clean | Differ | Field diffs |
|---|---:|---:|---|
| `NoLoops` (the shim's adapters today) | 145 | 13 | 1,342 extra writes, 320 value diffs, 88 missing writes (`backed_*`) |
| **`V1Loops` (calibrated budgets)** | **154** | **4** | 42 value diffs, 12 missing writes (`backed_*`) |
| `V1Loops`, unlimited budgets | 154 | 4 | identical to the calibrated run |
| `V1Loops`, budgets 0 | 146 | 12 | 444 value diffs, 1,505 extra writes |

So the loop rules close 9 of the 13 differing climbs, and the calibrated
budgets behave like unlimited ones on these cases (as v1's clock did not
bite).  The 4 left are the largest and longest batches of the sample (v1
took 0.8 to 6.5 s and read 2,300 to 15,000 positions; the clean ones
p50 144 ms and 194 positions); their differences are ties between moves of
equal value and the plies and support that follow (one family also 986 vs
968).

**The 4 explained (28-Nov, from the case files).**  Each case records v1's
commits in order: the climb's own commit first, then the commits of the
post-commit rechecks (CAS-6.1 landing recheck, CAS-6.4 meeting points),
which re-read rows after the climb and repair what they find stale.  For
every differing row of all four cases, **v1's first commit holds exactly
v2's values**; the differences are written by the later commits (8, 10, 2
and 2 commits in the four cases):

| Case | v1's climb (commit 0) | Later v1 commits | Why the recheck rewrote it |
|---|---|---|---|
| `d1decd` (6.5 s, 15,353 positions) | 5 rows = v2 (968 ...) | commits 1-6: 986, 1054 via g4g5 | a landing on `9761d84e` committed during the batch (its eval 844 -> 1054, nodes 0 -> 128M between two reads, queries 17 and 364); the rechecks read it |
| `878fae` (2.5 s, 7,282) | 6 rows = v2 | commits 1-7 | stale rows after the climb: sub-epsilon changes (BKD-8.1, the noise cut) left parents on a sibling; the meeting-point recheck re-decided them, one level at a time |
| `a2e664` (0.8 s, 2,321) | `a16e6fda` = v2 (1266, b7h1, 3 plies, 128000304) | commit 1: (1266, b7c6, 5, 128000427) | its child via b7c6 moved 1262 -> 1266 with the same move: below the noise cut, and `a16e6fda` stood on b7h1, so the climb did not wake it; the recheck (a `stale_backed_rows` of the climb's keys, queries 257-288) did |
| `9a561c` (1.3 s, 3,343) | `c1779036` = v2 | commit 1 | a landing expanded and searched `3f7e306f` during the batch (unexpanded -> expanded, eval null -> 1934, queries 5 and 365); the recheck read it |

How it was checked: (1) a probe over the case files listed, for every row,
the columns whose value changed between two reads of the same batch on
columns the batch never writes (or rows it never writes): 6 of the 158
cases have such changes, including `d1decd` and `9a561c`; (2) replaying
with ids assigned in v1's key order instead of the loader's order (D3) gives
the same 4 cases and the same 54 field differences, so row order is not the
cause; (3) the per-commit view above.  **No port bug**: v2 reproduces v1's
climb in all 158 cases; what remains is v1's post-commit repair, which v2's
single writer does not need for races (CAS-6 is not ported, spec section 16
step 15) and which, for staleness left by the noise cut, D2 makes
unnecessary.  The shim's report keeps the full comparison, with these four
as known recheck effects.  The shim's adapters now pass `V1Loops::default()`.

## Benchmark: climbs on the production slice

`av2-climb` (`crates/av2-tools/src/bin/av2-climb.rs`) on the slice of
`docs/store.md` (1,560,369 positions, 1,994,101 edges, loaded with
`av2-load`), Windows 10, Ryzen 9 5950X, store on the NVMe, release build,
32 climbs per commit, one fsync per commit, 300 commits per row:

| Workload | Noise cut | Climbs/s with commits | Rules only, µs per climb | Rules only, climbs/s | Rows written per climb (cascade + backed) | Levels | Rows processed | Commit p50 / p99 |
|---|---|---:|---:|---:|---:|---:|---:|---|
| re-search of a searched interior position | on (v1) | **15,876** | 31.6 | 31,656 | 0.06 + 1.75 | 2.2 | 5.7 (max 194) | 1.81 / 4.16 ms |
| same | off (D2) | 17,484 | 28.0 | 35,679 | 0.05 + 1.31 | 2.1 | 5.0 (max 56) | 1.73 / 3.40 ms |
| mate line closes a child | on (v1) | **10,449** | 40.1 | 24,919 | 1.60 + 1.83 | 2.1 | 6.9 (max 79) | 1.44 / 2.79 ms |
| same | off (D2) | 10,239 | 38.3 | 26,114 | 1.70 + 1.72 | 2.1 | 6.7 (max 63) | 1.36 / 2.55 ms |

Against the stand-ins: the store's `climb_b32` with stand-in rules (five
blind writes up the first-parent chain, no reads of children) measured
38,100/s; the storage benchmark's mmap store 23,297/s re-searches.  The real
rules read every child of every row they decide and buy as they go, and
still leave the commit (fsync, ~0.8 ms) as a large share of a 32-climb
batch.  The rows differ in seed between the two settings (different
positions), so the D2 columns are not a paired comparison.  The slice has
no FEN, witness lines or showcases (see the tool's header); the
closure-workload count of climbs is lower because a pick that finds no
open child is skipped.

## The writer pipeline (`av2-server`, `--rules pipeline`)

`crates/av2-server/src/pipeline.rs`, `PipelineRules`: what the single
writer runs per batch, in input order, on the batch's overlay.

- **A landing** (`PreparedLanding`: the position, its legal children with
  their keys and FENs and terminal status, eval, best move, nodes, the task,
  the analysis blob): EXP-2.7 a closed position changes nothing (the queue
  still absorbs the task); otherwise the children are created (terminal
  children born closed), the position is expanded and its numbers written
  (EXP-1.1, EXP-2.2, EXP-2.6), the `SearchLanded` fact is logged, and the
  position is climbed (`climb::climb`) with `V1Loops`, `BoardZeroing`, the
  proof calls collected by `ProofCalls`, and the queue's quality arm as the
  ascent's `TaskSink` (`av2_queue::QualityBuyer`, below).  Each closure is
  then a queue `PositionClosed` (CAS-7.1) and the landing a queue `Landed`
  (EXP-5.2); every queue change goes into the frame as a `queue.v1` fact,
  the rules' events as facts too.
- **A queue input** (lease, release, refill...): `QueueState::apply`, logged.
- **After the commit**: `Rules::after_commit(committed, seq)` (new, with
  `abandoned` for a failed commit) replays the batch's proof calls with
  `Proofs::after_batch` under the shared proofs' write lock; the writer calls
  it right after acknowledging, batches in the order they were computed.
- **Stage (a) is a stand-in here**: `land()` takes prepared children as
  given.  The real expansion (move generation, tablebases, mate-PV
  verification) is `stage-a`'s (#360) and replaces it.
- The purchase adapter: `av2_queue::quality` (Q-8.15).  Room = min(the
  `quality` arm's hourly room, `QUALITY_QUEUE_CAP` minus its PENDING tasks);
  a purchase is `get_or_create(child, visits)` with `multipv_for`, source
  `FILL`, arm `quality`, or raises a smaller PENDING budget; the buyer's
  deltas travel as one `Input::Purchases` fact per batch.

### End-to-end benchmark (28-Nov)

`av2-server --rules stub|pipeline --fsync-delay-ms 10` (prod's in-place log
fsync measured 8-11 ms), fresh store on the C: NVMe, synthetic landings
(20-38 children with FENs, a 1.2 kB analysis blob and the `SearchLanded`
fact per landing, for both rule sets), 20 s per row, Windows 10, 5950X,
release build:

| Clients | Rules | Landings/s | Mean batch | Submit-to-visible mean | Compute per batch | Post-commit per batch |
|---:|---|---:|---:|---:|---:|---:|
| 128 | stub | 3,864 (1,706 in a run with a disk stall) | 64 | | | |
| 128 | pipeline | **3,135** / 2,982 | 64 | ~41 ms | ~4 ms | ~1.9 ms |
| 256 | stub | 4,589 | 128 | | | |
| 256 | pipeline | **3,719** | 128 | 68.6 ms | 10.3 ms | 4.5 ms |
| 512 | stub | 9,067 | 255 | | | |
| 512 | pipeline | **5,662** | 255 | 89.9 ms | 22 ms | 9.7 ms |

For reference, v1's writer on prod with 128 clients: 2,239 landings/s (batch
64, mean 57 ms).  The C: disk is shared with other agents' runs, so the stub
rows are noisy; the pipeline rows are the real rules on a young graph
(shallow climbs), not the production slice.  The post-commit proof replay
runs on the writer thread between commits; moving it to its own thread is
the next lever if batches grow.

## The read side: `av2-view` (rules-spec section 11, VIEW)

`crates/av2-view`, a pure library over any `GraphRead` (the store's
reader) plus a `ViewSource` for what lives outside the graph (the deepest
COMPLETED budget of a position, the opening catalog), for the website and
the API alike:

| Rule | Rust | Notes |
|---|---|---|
| VIEW-1.1 one number per node | `source::Pos::best_known_eval`, `query::query_block` | `score` and every row quote `best_known_eval`; `point` keeps the own eval |
| VIEW-2.1 the move table | `moves::child_moves` | rank, tiers, mate distances, floors (`refuses_floor`), `borrowed` (`_own_line_values`), repetition and returning rows; ties by `(-rank, floor, uci != first, uci)` |
| VIEW-2.2 header move, arrow, API `best_move` | `moves::header_move`, `first_among_equals`, `arrow_move` | |
| VIEW-3.1 rows valued on the route | `lines::line_moves` | the backup's own marking and valuation; D1 counted budgets |
| VIEW-2 sign flips, analysis block | `query::analysis_block`, `info_fields` | stored lines flipped to the side to move, pass summaries passed through in their stored key order |
| endpoints | `api::api_query`, `api_principal_variations`, `api_backed_source` (`api::get` by path) | status and body text; headers, CSRF and nginx are the HTTP layer's |
| `_parse_public_fen` | `fen::parse_public_fen` | |
| `JsonResponse` bytes | `json::Json::dumps` | `", "`/`": "`, `ensure_ascii`, Python float `repr`, key order |
| `views.explore`'s rules half | `explorer::explorer_table` | THE explorer-row function (owner/coordinator decision 28-Nov): `MoveRow` (the API row) + pn/dn, `claim` (`_claim_note`/`_FLOOR_NOTE`), `css`, `backed_light`, `own_search`, `mate_str`, `searched_h`, pending/claim marks, `blocked`, returning-line words with SAN, off-tree moves, playable moves, header values, `_line_note`, `_moves_summary`, `_node_story`; `av2-web`'s `StoreSite` renders from it |
| `san.py` | `san::sans`, `san::san` | read off the FEN, the move generator only to disambiguate |
| `_walk_lines_to_root` | `lineage::line_to_root` (`line_to_root_with` + `Limits` for v1's ceilings, the per-ply edge-row cap included) | the canonical line; computed fresh (v1 caches it 2 min) |
| line labels: `_format_san_line`, `_line_readings_many`, `_line_labels`, `_san_line`, `_walk_route_labels` / `_validated_play_route` | `lineage::format_san_line`, `line_reading`, `line_labels`, `san_line`, `route_reading`, `validated_route` | "1. Nf3 f6 … tail", "deep line, ply ≥N · … tail", "… fragment"; SAN from pyffish (`av2_chess::san`) as `pf.get_san_moves` writes it; tests `tests/line_labels.rs` (test_lineage_render.py, the label tests of tests.py) |
| `openings.match_line_keys`, `community_names.in_force` / `deepest_on_line` / `credit`, `_opening_and_credit_for_keys` | `openings::*`, `ViewSource::opening` (default) | `?opening=1`; catalogue from the committed JSON (`Catalog::load`), hides and community names from the projection through `OpeningNames` |
| `roots.value_of`, `value_text`, `numbered`, `walk_main_line`, `first_table`, `_first_table_rows` order | `roots::*` | the graph half of the roots page; records, snapshots, votes, routes are the projection's. Deviation (owner/coordinator decision 28-Nov: keep it): v1's `backed_move = ''` (stop) vs `NULL` (fall back to `best_move`) is one value in the record, read as `NULL`. Production, 28-Nov 16:55 UTC, `TABLESAMPLE SYSTEM (0.05)` read-only: 0 of 105,802 sampled rows have `backed_move = ''` (88.6 % NULL), and 0 have `best_move = ''`; no shadow class expected (should one appear, it is this rule: v1's main line stops, v2's follows `best_move`) |

Ported view tests (`crates/av2-view/tests/`): `arrow_tie_order.rs` (8/8 of
`test_arrow_tie_order.py`), `repetition_rows.rs` (21: every data assertion of
`test_explorer_repetition_rows.py`; the markup/tooltip and query-count tests
are v1-specific), `floor_rows.rs` (the 6 view tests of
`test_backprop_floor.py`), `headline_value.rs` (5 of 7; the two map-snapshot
tests are in `av2-map/tests/projection.rs`), `main_line.rs` (5 walk tests of
`test_root_extremes.py::MainLineTests`), unit tests for `ValueTests` (3 of
4; the migration one is v1-specific), `explorer.rs`, `lines.rs`.

**Checked against v1's recorded answers** (`av2-view/tests/api_golden.rs`,
the api-golden fixture `tests/golden/v1-20261128/`, 28-Nov): the fixture's
rows (200 positions, their edges, children and searched budgets) loaded into
a graph, every recorded request about one of them answered and compared byte
for byte:

| Recorded answers | Byte-identical |
|---|---:|
| `api/query`, plain, on the 196 consistent positions | **216/216** (all 196 positions) |
| `api/backed-source` whose walk stays inside the fixture | **46/46** |
| `api/principal-variations` whose lines stay inside the fixture | **14/14** |
| refusals (400 invalid fen, 404 unknown position), all three endpoints | **43/43** |
| `api/query?opening=1` (no opening catalog in the fixture) | 1/30 |
| walks below the fixture (backed-source 30, principal-variations 70) | 15/100 |
| positions that moved between the recording and the read | 20/127 |

The same comparison runs a second time on a real av2-store the fixture is
copied into (`tests/common/mod.rs::to_store`, one commit, the views on the
store's lock-free reader): identical tallies, and the two graphs answer
every recorded request byte for byte the same.  `examples/golden_server.rs`
serves the three endpoints from that store over HTTP with v1's headers, for
`av2-compat replay --mode snapshot --strict-order --bytes` (numbers in the
PR).

**Live v1 explorer pages** (28-Nov ~17:05-18:20 UTC,
`tools/view/sample_v1_pages.py` on production, `examples/v1_pages.rs`): 66
pages fetched from the local app at <= 1 request a second, each followed at
once by a read-only extract of what it was drawn from (position, children,
the reverse walk to the start position, backed_move chains, searched
budgets, work in flight, open claims, pn/dn), loaded into an av2-store and
compared row by row on v1's route (the canonical line).  Compared per row:
order, chip colour, state, value or mate, chips (backed / walked /
borrowed / repetition / returns / pending / claim), the claim note, pn/dn,
the depth column, the link; per page: the arrow and the moves summary.

| Sample | Pages identical | Rows identical |
|---|---:|---:|
| 40 positions from random walks (depth 0-5 from the root) | 40/40 | 787/787 |
| 26 positions from walks through searched children (depth 6-36) | 26/26 | 384/384 |

The samples held no repetition, returning, pending or claim row; those
shapes are covered by the ported tests.

`?opening=1`'s canonical-line walk on the same extracts (av2-store, release,
warm): 40 shallow positions p50 23 us / p90 119 us / max 286 us; 26 deep ones
(mean line 6.1 plies, up to ~350 nodes visited) p50 238 us / p90 479 us / max
805 us.  v1 pays 200-300 ms cold for it (`api_query`'s own comment).

The fixture has no repetition or returning row (its rows stop at the
children); `tests/lines.rs` covers those shapes.  `AV2_VIEW_ACTUAL=<path>`
writes the answers as a recording for `av2-compat compare --mode snapshot
--strict-order --bytes`.

Two contracts for the loader that fills the store (found here):
- the JSON columns (`last_analysis`, `analysis_passes`) must be stored with
  v1's key order and number text: the pass summaries go back out verbatim,
  and `av2-shim`'s re-encoding through `serde_json` sorts keys;
- floats must be parsed correctly rounded: `serde_json` without the
  `float_roundtrip` feature reads `221.45999999999998` one ulp off, and
  `seconds` then prints `221.46`.

## v1 rule added after the spec: EXP-1.2 (to port with EXP-1 / POS-3)

v1 PR #373 (`fix/expand-complete`, into `spell-runner`, 28-Nov, owner
approval on Discord 13:11 UTC) adds a rule the spec does not have yet.  It
belongs to whoever ports EXP-1 and POS-3 (the `landing` agent); this note is
here instead of code to avoid touching that work.  Number proposed: EXP-1.2.

- **Statement.** `mark_expanded_if_complete(pos, legal=None)`: when `pos` is
  open (`UNKNOWN`) and unexpanded, has at least one legal move, and has an
  edge on **every** legal move (`Edge(parent=pos, move_uci in legal)` covers
  `legal`), set `pos.expanded = True` with a conditional update (only if the
  row is still `expanded = False, status = 'UNKNOWN'`; a row closed or
  expanded meanwhile is not touched and the call returns false).  Then the
  side effects EXP-1.1 has on existing children, applied to the children of
  those edges: revive every child with `priority <= DEAD/2` to `0.0`
  (without touching `updated`), and, when `pos.reachable` (as read by the
  caller), mark every unmarked child reachable.  No edge is written and no
  position is created.  A node with one legal move and no edge for it is
  left exactly as it was.  Returns whether it marked.  The caller climbs:
  `backup_cascade([pos])` + `backup_backed_evals([pos, ...])` (the same
  climb as `settle_linked_children`), so a node whose children allow it
  closes at once (CAS-1.1 now sees `expanded = True`: every move loses /
  every move draws) and its backed coverage becomes complete (BKD-4).
- **Callers (every v1 path that writes edges outside `expand`).**
  - `link_existing_children` (POS-3.1, and POS-3.2 through it): after the
    insert, only when every `(uci, key)` it looked at was found (a partial
    link costs the same SELECT + INSERT as before).  When it marks, its
    return value is never empty (the closed linked children, or every linked
    child when none is closed), so the caller's existing
    `settle_linked_children` climb runs.  **This changes POS-3.1's "the node
    stays `expanded = False`"** to "stays unexpanded while a legal move has no
    edge".
  - `_materialise_child` (click, `set_route`): when its `get_or_create` of
    the parent's edge created the edge (`made`), it calls the rule on the
    parent before the climbs; if it marked, the parent is climbed
    (`backup_cascade([parent])` + `backup_backed_evals([parent])`) even when
    the child is open, unless the `closed_below` climb from the child already
    runs (that one re-reads the parent).  Argument `complete_parent=False`
    skips it.
  - `_request_children` (`api/request-children`) and `_request_moves` (the
    move list): pass `complete_parent=False` per move and call
    `_complete_parent(pos)` once after the loop, **also when no edge was
    written** (a node already complete before the request is caught): mark,
    then `settle_linked_children(pos)`.  Early returns (already solved, queue
    full, bad input) skip it.
  - `_relink_on_view` (POS-3.2): when every legal move already has its edge
    (nothing missing), call the rule inside the same `atomic()` + swallowed
    `DatabaseError` as the link, and climb with all parents if it marked.
    Still gated by `ATOMICDB_LINK_CHILDREN_AT_CREATION` and the relink cache
    entry, like the rest of POS-3.2.
  - `_walk_pv_frontier` (Verify PV walk): when it created the edge from
    `node`, call the rule on `node`; if it marked, climb `node`
    (`backup_cascade([node])` + `backup_backed_evals([node])`) unless the
    `closed_below` climb runs.
  - Not called from the won-line chain (`_won_line_chain`,
    `_materialise_stepwise`): every parent it writes an edge from is closed
    by the same walk.
- **Code (v1, after #373).** `atomicdb/ingest.py:mark_expanded_if_complete:739`,
  `ingest.py:link_existing_children:631`, `ingest.py:_walk_pv_frontier:10110`,
  `views.py:_materialise_child:4375`, `views.py:_complete_parent:4421`,
  `views.py:_relink_on_view:5888`, `views.py:_request_children:3722`,
  `views.py:_request_moves:3144`.
- **Tests (v1).** `test_expand_complete.py` (12: the helper's missing-edge,
  once-only, closed, stale-row and side-effect cases; request-children with
  every reply closed closes the parent with no parent search; one reply
  without an edge keeps it open and unexpanded; an open reply completes the
  list without closing; the click on the last move closes the parent; a
  click on an existing edge does not look; a node born with every child
  closed closes at birth), `test_relink_on_view.py::RelinkOnViewTests::test_a_node_with_every_edge_is_marked_expanded_once`
  (replaces `test_a_node_with_every_edge_costs_one_read`) and
  `::test_linking_the_last_missing_children_marks_the_node_expanded`.
- **Ordering.** After the edge that completes the list is written (for a
  node born on a click: after its links, before the parent's edge; the climb
  runs after both).  Determinism: the conditional update makes concurrent
  markers idempotent; in the single-writer v2 it is a plain check-and-set.

## Documented deviations (expected differences for the shadow differ)

Differences between v1 and v2 that are decided and expected.  A shadow
run that compares v2's writes with v1's (agent `shadow-diff`) classifies a
difference by these signatures before calling it a failure.

| Id | Rule | Signature (machine-checkable, on the rows after the batch) | Decision |
|---|---|---|---|
| DEV-DTM-1 | DTM-1.1 `mate_distance_refresh` | P is decisive with `mate_in = m` in **both** v1 and v2 and P's `best_move` differs; with `C1` = the child of v1's `best_move` and `C2` = the child of v2's `best_move`: `C1.status == P.status` and `C1.mate_in != m - 1` (v1's row is inconsistent: its move does not give its distance), while `C2.status == P.status` and `C2.mate_in == m - 1`.  The `backed_move` of P may differ in the same way (the ascent ties on the decided child). | Owner, 28-Nov: keep. A v1 row whose `best_move` contradicts its `mate_in` is a v1 bug, and bug fixes are allowed under the freeze.  Seen in the fresh golden sample: `…5027665` (v1 27 next to a mate in 31 through c5c6; v2 f5g6), `…5868353` (v1 13 next to c1c8, a mate in 15; v2 c1d1). |

## Known v1 gaps under review

v1 behaviours that look wrong and wait for an owner decision.  Until one is
taken the port keeps v1 exactly (gap included); if a fix is accepted, it is
ported together with the rule it changes.

### GAP-1 The multipv certificate does not hold against an unsearched claim (BKD-3.3, BKD-5.2)

- **Case.** cz_eclipsia, 28-Nov 14:53 UTC, `0575b33a` (14. h5, Black to
  move), "bad backprop".  The line 14...Qxe5 15.O-O-O d4 16.Be7 Rf4 17.hxg6
  Kf7 18.Ne4 read +15.50 for nine plies, all of it from 18...h6 (`d2b20794`):
  never searched, `eval_cp` 1550 seeded by an engine line on 1-Aug.  At
  18.Ne4 (`48f054d3`, Black to move) the own `best_move` ...d3 was proven
  lost; the restricted 128M pass of 26-Nov (...h6 among its `searchmoves`)
  gave ...Rh4 1625, ...Bd2 1751, then three mates for White (bound 9985).
- **Mechanism.** BKD-3.3 sets aside only floors (BKD-3.1); a seeded claim is
  not a floor.  BKD-5.2 vetoes only a claim better for the mover than the
  own `eval_cp`, and that number was the stale 1419 of the refuted ...d3
  (EXP-2.5: a restricted pass can only improve `eval_cp`).  With the bound the
  table is complete (BKD-4.3), so the minimum over informed children is the
  1550 claim, quality 0, and it climbs.  The stored row matches the rules
  exactly: not a stale row.
- **Minimal case.** Side to move with own `eval_cp` E; a showcase of two or
  more current lines with bound B; a child outside the lines with no search,
  no backing and no proof, and a seeded `eval_cp` C that is worse than E for
  the mover (so no veto), better than B, and better than every other
  informed child.  The node backs C with quality 0.
- **Size (production sample, 28-Nov).** `TABLESAMPLE SYSTEM (0.5)`, 1,041,959
  of ~208.7M positions: 52 positions decided this way (~10,400 extrapolated,
  95% CI about 7,600 to 13,300); 48 of them not on the own `best_move`.  On
  main lines: of the 4,499 open informed positions within 3 plies of the
  start, 11 have a backed line that ends in such a decision (9 distinct
  deciding positions, plies 3 to 24); within 1 ply only 1. a4 (-514 from a
  claim at ply 24, 4 cp from its own search there).
- **Proposed v1 fix (a), not merged.**
  [OpenBench#387](https://github.com/Belzedar94/OpenBench/pull/387) into
  `spell-runner`: BKD-3.3 also holds against an unsearched claim (child
  contribution from `eval_cp` with `nodes_invested == 0`, new flag
  `_ChildValue.claim`), except the claim on the own `best_move` (same
  exemption as BKD-5.2); `_decide_level` reads `last_analysis` for rows with
  such a child as it does for floors.  `refuses_floor` (BKD-3.4, VIEW-2.1)
  stays floors-only: the explorer row of an unsearched number already says
  so and keeps its `borrowed` link, and the arrow follows the header's
  move.  The set-aside claim buys its search like a floor (BKD-11.1, at the click
  rung).  Tests: `atomicdb/test_backprop_claim_certificate.py` (9).
- **Port impact if accepted.** BKD-1 (child contribution carries `claim`),
  BKD-3.3, the gap-row read of BKD-7.2 (`_decide_level`), BKD-12.1 through it.
  The rest of BKD-5 and the explorer are unchanged.

## Owner change of 1-Dec-2026: an unexpanded open position is a proof leaf

PN-4.1 `compute_numbers` (v1 `proof.py`, step 3) built an open position's
numbers from whatever replies it had, expanded or not, so an unexpanded
Black-to-move position whose one to three existing replies were WHITE_WIN read
`pn 0 / dn INF` ("proved") while `backup_status` kept it open (production: g6,
`71d55f7e...`, through Na4/Nb5/Qd3).  Changed with the owner's approval: an
open position that is not `expanded` gets its leaf numbers (its own eval, as
any frontier leaf); its existing replies count once its move list is complete.
`ProofGraph::is_expanded` (`Core::expanded` for a store), `refresh.rs`
`compute_numbers`; test `an_unexpanded_open_position_is_a_leaf_whatever_replies_exist`.
The v1-differential scenarios (`v1diff`) do not model `expanded`; a position
there is complete once it has replies, so they still compare every other rule
with v1.
