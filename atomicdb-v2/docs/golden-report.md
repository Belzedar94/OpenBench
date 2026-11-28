# Golden cases: why v2 and v1 differ (28-Nov)

Plan 7.2. The recorder (`atomicdb/golden_cases.py`) writes, for a sample
of production's batches, everything the batch read and wrote; `av2-golden`
replays each case on v2 in isolation (`docs/shim.md`). This report covers
the climbs (`propagation_queue.drain_batch`). Landings (`ingest_queue.apply_job`)
wait for stage (a).

## The samples

| sample | taken | files | cases | climbs |
|---|---|---|---|---|
| first | 07:39-08:07 UTC | 9 (16 MB zstd) | 532 | 158 |
| fresh | 07:39-09:49 UTC (contains the first) | 28 (135 MB zstd) | 5,148 | 1,065 |

Echo mode (v1's own writes through the v2 records) is clean on 5,147 of
5,148 (the one left is a case where v1 raised). Every value v1 wrote fits
the v2 records.

## Climbs that differ

| rules | first sample | fresh sample |
|---|---|---|
| steps 1-9, `NoLoops` | 145 / 158 clean, 13 differ | 960 / 1,065 clean, 105 differ |
| steps 1-14, `V1Loops` (#355) | 154 / 158 clean, 4 differ | 1,003 / 1,065 clean, 62 differ |

### The first sample's 13 (with `NoLoops`)

12 were the missing loop rules. In 8 of them v2 pumped a value round a
cycle (`backed_plies` 64 and more). The other 4 were positions on short
cycles where v1's repetition rules set a returning child aside. One example
is case `…3082208`: position 88833cc8 kept 1262 from its child g1f1, the
line that comes back through it, where v1 takes 1259 from g2f1.

The 13th (`…2274283`) is a capture gap. Child g4g5 (9761d84e) was searched
by another worker while the climb ran: its `eval_cp` went from 844 to 1054
and `nodes_invested` from 0 to 128M between two reads of the same batch.
v2's values are v1's first pass exactly (968).

With the loop rules ported, 9 of the 13 are clean. rules-core found that
the 4 left are v1's post-commit rechecks (e044518).

### The fresh sample's 62 (with `V1Loops`)

Each was replayed on **v1 itself** by the oracle
(`atomicdb/v2shim/test_golden_v1.py`): v1's own `drain_batch` runs on
exactly the rows v2 started from, with the queue arms off, under
`PYTHONHASHSEED` 1, 2 and 3. The comparison settles the cause:

| outcome of the v1 oracle | cases | meaning |
|---|---:|---|
| v1-isolated = v2 under every seed | 44 | **v2 ports v1 exactly on these inputs.** Production's v1 saw more than the case holds (below) |
| v1-isolated = v2 under some seeds only | 10 | v1 is not deterministic here: its cascade pops a Python `set` (D3). v2 matches one of v1's own runs |
| v1-isolated ≠ v2, cut ascent carried on | 2 | `BACKED_GUARD` then `carry_cut_ascents` in more commits (BKD-9.2, not ported: v2 runs ascents to rest once D2 lands) |
| v1-isolated ≠ v2, largest batch | 1 | `…8111032`: 29 commits, 3 rechecks, 2,000+ differing fields against production. 32 fields differ against v1-isolated. Suspected D1 (the loop walk's wall-clock budget against v2's counted one); not settled |
| **v1-isolated ≠ v2, port difference** | 1 | `…6833442`: see below |
| v1-isolated ≠ v2, promotion tie | 1 | `…4677240`: see below |
| v1-isolated ≠ v2, move ties | 3 | `…6810965`, `…8682221`, `…9328380`: like `…4677240` (equal mates, refresh order) |

Where production's v1 differs from v1-isolated (the 44), the classifier
(`av2-golden --classify`) names the gap:

- **concurrent reads**: a position the climb decides on changed between
  two reads of the batch (READ COMMITTED). Another landing committed in
  between;
- **edges inserted mid-batch**: the cascade asked for the parents of a seed
  before another transaction inserted the edge, and the ascent read the
  edge later. Example `…8341458`: e95480df→d4e5 appeared at statement 163,
  after the parents query (statement 3). v1 never visited the parent in its
  cascade; v2, which has the edge from the start, closes it;
- **recheck after commit**: v1 committed and climbed again in a second
  transaction (`LANDING_RECHECK`), reading what other transactions had
  committed in between. In those cases v2's value is one v1 itself wrote
  earlier in the case and then changed again;
- **concurrent writes in the post image**: the case lists as written by
  the climb columns a climb never writes (`won_line`, `eval_cp`, `visits`...).
  The post image is read at commit and sees other transactions' commits.

None of these exist in v2 (one writer, one snapshot per batch); they are
not port differences.

## The port differences

**`…6833442` (DTM-1.1, fixed by #366).** Parent 3b746816 (White to
move) has two winning replies: c1e3 (its mate falls from 20 to 18 in the
batch) and f1d1 (mate 20). v2 closes it MINIMAX with `mate_in` 19 =
1 + c1e3's 18, but writes `best_move` = `backed_move` = f1d1. The row
contradicts itself. v1-isolated writes c1e3 under every seed.
Repro shrunk to 25 positions and 2 seed rows:
`crates/av2-golden/tests/fixtures/mate-witness-6833442.json`, test
`port_differences.rs`. rules-core fixed it in #366 ("a stored best_move stays only while its child gives the distance"); the test now runs in CI.

**`…4677240` (promotion tie).** b968e92c: f7f8q and f7f8r both end at mate 8.
v1-isolated picks q under every seed, v2 picks r. `uci_order` is right; the
difference is when the parent is refreshed relative to its two children
(FIFO pops, D3). The same shape as the three move ties above. Reported
with the first one.

**DEV-DTM-1 (#376).** rules-core narrowed the deviation: the fresh sample
is **1,001 / 1,065 clean** (`own-witness-4247874` passes, no longer
ignored). The 2 cases left by the deviation (`…5027665`, `…5868353`) are
rows v1 itself leaves contradictory (`mate_in` 27 with a `best_move` whose
child is a mate in 30, and 13 with 14): v2 writes the move the distance
comes from (`docs/rules-port-status.md`, DTM-1.1). `av2-golden --classify`
names them `DEV-DTM-1` when every failing value is a move or distance
column of a row v1 leaves with a `best_move` child that does not give
`mate_in - 1`. Classes of the 64 that differ: concurrent read 32, CAS-6
recheck 15, D3 tie order 6, loop 5, D2 carried cut 2, DEV-DTM-1 2,
concurrent write 1, unexplained 1 (`…7991718`: 14 values on a 3,344-field batch, not investigated yet).

**Regression of the #366 deviation (fixed by #376).** With #364-#366
the fresh sample goes from 1,003 to 989 clean climbs: 14 new cases, all
`best_move` moves v2 now rewrites where v1 keeps them; the oracle confirms
5 of 5 checked (v1-isolated keeps the stored move under every seed). Shape:
a MATE_PV closure whose own line gives the distance, one child of that
line gets longer, another child ties the distance; v1's
`mate_distance_refresh` keeps the stored move (distance unchanged, child
not verified), v2's "the stored move stays only while its child gives the
distance" switches it. Repro, 7 positions:
`tests/fixtures/own-witness-4247874.json`, test
`port_differences::a_stored_move_backed_by_the_own_line_stays_when_the_distance_does_not_change`
(passes since #376).

## How to reproduce

```
av2-golden --mode v2 --kind drain --cases cases.jsonl DIR          # what differs
av2-golden --classify --kind drain DIR                              # a first class per case
av2-golden --explain CASE_ID[:KEY] DIR                              # the evidence
AV2_GOLDEN_EXPORT=OUT av2-golden --explain CASE_ID DIR              # export for the oracle
ATOMICDB_GOLDEN_ORACLE=OUT PYTHONHASHSEED=1 python manage.py test atomicdb.v2shim.test_golden_v1
cargo run --release -p av2-golden --example minimize -- OUT/CASE.json KEY > fixture.json
```

The samples stay on the tower (`D:\ob-pub\v2-shim-data`). They are not
committed: they carry account names.
