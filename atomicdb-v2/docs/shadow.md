# The shadow differ (`av2-shadow`)

Plan section 7.4 and the phase 6 gate: "14 days with zero unexplained
differences". v2 follows production by tailing v1's append-only tables
(`av2-follow`, `docs/fullscale.md`). This crate compares what v2 holds and
serves with what v1 holds and serves, position by position, classifies
every difference, writes a nightly report and keeps the days-clean counter.

## What is compared

For each sampled position:

| what | v1 | v2 |
|---|---|---|
| stored row: every column v2 models (`av2_shim::v1::MODELED`: status, closure, proof, eval_cp, backed_*, best_move, mate_in, clock_slack, won_line, the two JSON columns, counters, flags, campaign) | `atomicdb_position` by primary key | the store's records, decoded to v1's columns (`av2_shim::v1::decode`) |
| out-edges: move -> child key | `atomicdb_edge WHERE parent_id = ANY(...)` (the `(parent_id, move_uci)` index) | the position's edge block |
| served answer `api/query` (some positions, see below) | the public API | `av2_view::api::api_query` on the same graph |

Both rows go through `av2_shim::v1::normalise` (the golden replay's rules:
JSON text parsed, `""` = NULL for the text choices, an empty pass list).
`priority` and `updated` are not compared (D5, plan 2.2.4). Answers are
compared with av2-compat under `tests/golden/normalize.json` in snapshot
mode with key order checked; a byte difference with equal values (number
text, escaping) is a failure too.

## Sampling (`pass`)

A pass takes, in this order and without duplicates:

1. positions that differed before and have not settled (`state.json`);
2. positions v1 touched since `--since-secs` (the follower's `SearchLanded`
   and `PositionCreated` facts, newest first, `--touched`), and up to
   `--parents` of their parents in v2 (where the climbs land);
3. the main lines from the roots (`--root KEY`, `--main-line-plies`): at each
   position the backed move, else the best move;
4. `--random` positions uniform over v2's ids.

v1 is read first, in batches of at most 500 keys, each batch one `READ ONLY,
REPEATABLE READ` transaction that also reads the largest ids of the three
followed tables; then v2. v2's cursor (the newest `v1.cursor` fact) is read
before v2, so it never claims more than v2 had applied. The first `--bodies`
positions also get their `api/query` answer compared (v1 then v2, one
position at a time).

Every comparison is an `Attempt` (key, source, time, both sides' ids and
value hashes, the differing fields, and, when something differs, both rows
and the tie evidence), one JSON line in `obs/<UTC day>.jsonl`. Each pass
appends a summary to `passes.jsonl`.

### v1 is read-only and cheap

- Rows: one `ssh root@HOST "sudo -u postgres psql"` session per pass (peer
  authentication, no credentials on the tower), every statement inside
  `BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY` with
  `statement_timeout = 5s`, `lock_timeout = 1s`,
  `default_transaction_read_only = on`, `application_name = av2-shadow`.
  Statements: `key = ANY(ARRAY[...])` on `atomicdb_position` (primary key),
  `parent_id = ANY(...)` on `atomicdb_edge`, `ORDER BY id DESC LIMIT 1` on
  the three followed tables. Keys are checked to be 64 lower-case hex
  characters before they go into SQL. Never a scan.
- Answers: `GET /atomicdb/api/query?fen=...` at most two a second against
  production (`v1::effective_rate` caps any higher setting), user agent
  `atomicdb-v2-shadow/1 (read-only, <=2 req/s)`.
- No pass runs in production's backup window (04:30-07:15 UTC) unless
  `--allow-backup-window`.
- One pass at a time per output directory (`pass.lock`, taken over after 3 h).

### Where v2 is read

A store has one writer and no read-only open. So:

- **live**: inside the follower's process. `av2-follow` built with
  `--features shadow` and started with `--shadow-out DIR` runs
  `av2_shadow::live` on its own thread: a pass every `--shadow-every-secs`
  (720 by default; first after `--shadow-first-secs`, 300), through the
  writer's `Reader` (`av2_store::Reader` implements `pass::V2Read`). The
  follower's poll loop only hands the thread what it applied (the searched
  positions and the parents of new edges, and its cursor up to the first
  hole) through a `live::Feed`; the thread opens its own ssh session per
  pass and never writes to the store. Flags: `--shadow-api URL` (served
  answers, 2 req/s at most), `--shadow-bodies`, `--shadow-touched`,
  `--shadow-parents`, `--shadow-random`, `--shadow-roots KEY,KEY` (default:
  the start position), `--shadow-plies`, `--shadow-settle-secs`. Each pass
  prints one `{"stage":"shadow",...}` line on stderr. Passes are skipped in
  the backup window;
- **offline**: `av2-shadow pass --v2-store DIR` opens a store nobody else
  has open (a stopped follower's store, or a copy). On Windows it refuses
  when any file of the store is held by another process; elsewhere it
  needs `--force-open`;
- **development**: the golden fixture (`demo`, below).

### What the live shadow will show until stage (a) is wired

The follower today applies `MirrorRules` (`docs/fullscale.md` section 4):
v1's new edges and positions are copied, but landings are only logged
(`TODO(rules)` in `mirror.rs`). A position that existed at the snapshot and
that v1 has searched or climbed since keeps its snapshot values in v2, so
touched positions and their ancestors will differ (`eval_cp`, `backed_*`,
`nodes_invested`, `visits`, `last_analysis`, ...) and the days will be
dirty. That is the shadow doing its job, not noise to classify away; the
counter starts meaning something once the follower hands landings to the
real pipeline (fullscale decision 5.1 (b)).

### What stays on disk

- `obs/<day>.jsonl` holds full attempts only for positions that differ or
  that a pass was asking about again (their match is `caught_up`). A clean
  comparison of a position nobody was waiting on is only counted, per
  source, in the pass's line of `passes.jsonl` (`clean`); the report adds
  those counts to `same`.
- An attempt keeps of each row only the columns the classes read (status,
  closure, proof, mate_in, clock_slack, eval_cp, best_move, the backed
  columns, nodes_invested). A large column in a difference (the two JSON
  columns, `won_line`, over 160 characters) is kept as
  `~<bytes>B #<xxh3> <first 80 characters>`: two different values never
  print the same.
- Closed days become `obs/<day>.jsonl.zst` (zstd). Raw attempts of days
  older than `--keep-days` (14) are deleted, but only once the day's report
  exists: the gate's history lives in `reports/day-<day>.json` (aggregates
  and the unexplained list) and `gate.json`. The live thread compacts after
  each pass (`--shadow-keep-days`), `report` after writing, and
  `av2-shadow compact --out DIR` on demand.
- Measured on the first live hours (28-Nov, 14,378 attempts, 21.4 MB in the
  first format): the new format keeps 3,073 lines, 4.9 MB, and the closed
  day compresses to 0.8 MB (pure-Rust zstd, fastest level): about 26 times
  smaller. A full day was 0.32 GB in the first format; expect about 70 MB
  raw while the day is open and about 12 MB once closed.

## When a difference counts (`settle`)

One differing comparison proves nothing: v2 follows seconds behind and
either side can change between two reads. A difference **settles** when
two attempts on the same position, at least `--settle-secs` (600) apart,
both differ, each side answered the same both times (equal hashes), and v2's
cursor at the later attempt covers v1's ids of the earlier one (v2 had
applied everything v1 had then). Outcomes per position and day: `same`,
`caught_up` (differed, then matched), `settled` (classified), `moving`
(differs but never held still; asked again up to `--max-attempts` 4, listed
in the report, not counted against the gate). The previous day's last two
hours are read too, so a difference seen just before midnight can settle
after it.

## Classes (`classify`, `tests/shadow/expected.json`)

| class | what it explains | active |
|---|---|---|
| `D1-mate-proof` | `proof` ENGINE vs ANDOR with the same `status` (v2's step budget vs production's hot-patched 1.0 s); `clock_slack`, `won_line` and the served `$.trust` follow | yes |
| `D1-walk-budget` | served paths `normalize.json` marks budgeted (repetition and returning rows, their scores, the arrow) | yes |
| `decision` | served paths listed under an owner decision in `normalize.json` (none today) | yes |
| `D2-noise-cut` | `backed_eval` within 10 cp, with the `backed_*` columns, `$.score`, `$.backed_plies`, `$.best_move`, the row order | yes since 30-Nov-2026 (v2 has no noise cut) |
| `D3-tie-order` | `best_move` / `backed_move` where both moves lead to children that stand equal (status, `mate_in`, best known eval), read on v2's graph; `$.best_move` and the row order follow | yes |
| `D4-claim-on-edge` | `eval_cp` of an open position no search reached (`nodes_invested`, `backed_nodes` 0 on both sides); `$.point`, `$.score` follow | yes |
| `DEV-DTM-1` | the documented deviation of `docs/rules-port-status.md` ("Documented deviations"): P decisive with the same `mate_in` m on both sides and another `best_move`; v1's move leads to a child (v1's row) of P's status with `mate_in` != m - 1, v2's to one (v2's row) with m - 1; `backed_move` may differ the same way. The pass reads v1's child row by key for every `best_move` difference | yes (owner, 28-Nov: keep) |
| `searched-nodes-pending` | `$.moves[i].searched_nodes` where v2 answers null. It is the child's deepest COMPLETED search, a queue fact; a store without a running queue knows only the ext `ladder_searched` field (`pass::LadderSource`), which the pg_dump load does not fill | yes, until the follower feeds completed budgets |
| `listed:<id>` | entries of `listed` (any of key, what, field, v1, v2, until) | |

**Children in parents' answers.** A differing row of a parent's move table
(`$.moves[i]...`, or the table's row order) shows a child. The pass compares
that child on its stored row (v1 by key, v2 from the graph) and keeps it in
the parent's evidence (`ChildObs`). An explained child explains the row
with its class; an unexplained child leaves the row unexplained even on a
budgeted path; an equal child leaves the row to the other rules.

New entries of the "Documented deviations" section become classes here
(code plus an entry in `expected.json`), each with its signature tested.
Two expected sources of difference need no class of their own: the mate
proof's budget (v2's step count against production's 1.0 s gives more ANDOR
certifications in v2) is `D1-mate-proof`; EXP-1.2 was deployed to v1 on
28-Nov, so both sides should agree there and any difference is reported as
unexplained.

Everything else is **unexplained**. The capture artefacts of the golden
cases (concurrent reads, edges inserted mid-batch, post-commit rechecks,
`docs/golden-report.md`) do not need classes here: they are transient and
never settle. v1's nondeterminism shows up either as `D3-tie-order` (set
pops), `D1-walk-budget` (the 1.5 s walk) or as positions that keep moving.

A changed expectations file changes no raw data: `report --all` rebuilds
every day and the counter from `obs/`. The report records the file's digest.

## Report and gate (`report`)

`av2-shadow report --out DIR --day DAY` (default: yesterday, UTC) writes
`reports/day-DAY.json`, `reports/day-DAY.md`, `reports/discord-DAY.txt`
(under 2,000 characters) and `gate.json`. A day is

- `clean`: no unexplained difference, at least `--min-positions` (2,000)
  conclusive positions over at least `--min-passes` (12) passes, and no pass
  that failed outright;
- `dirty`: at least one unexplained difference;
- `incomplete`: not enough compared.

`gate.json` holds the number of consecutive clean days ending with the
latest reported day; a dirty or incomplete day, or a day without a report,
sets it back to zero. The gate passes at 14 (`av2-shadow gate` exits 0 then,
3 before).

`scripts/shadow/nightly.ps1 -Out DIR` builds yesterday's report and prints
the summary; with `-Post -Channel ID` it sends it through
`C:\Users\djime\.claude\belzedar-tools\discord_post.py` (the coordinator
schedules it, e.g. 00:30 UTC).

## Development: the golden fixture

`av2-shadow demo --out DIR` builds a real store from the api-golden
fixture's 4,117 rows and 3,943 edges (`tests/golden/v1-20261128/`), checks
it against the fixture (v1 = the rows and the 196 recorded answers of the
consistent positions), perturbs one position per class (D1, D3, D4 and one
unexplained `backed_eval` in v2; DEV-DTM-1 in v1, a move that contradicts
its distance), changes one position in v2 for the first
pass only (`caught_up`) and one in v1 between the passes (`moving`), runs
two passes 700 s apart and writes the day's report. `tests/demo.rs` runs the
same and checks that each perturbed position lands in its class, that an
untouched store answers every row, edge and recorded answer exactly as v1,
and that listing the unexplained positions turns the day clean.

`av2-shadow probe --v1-host root@HOST --ssh-key KEY` reads the fixture's
positions from production now (read-only, by key) and compares them with
the fixture: it checks the v1 path end to end.

The sample report of `demo` is in `docs/shadow-sample/` (markdown, JSON,
the Discord text and `gate.json`).

## Numbers (28-Nov-2026, the tower, `examples/bench.rs`, release)

| | |
|---|---|
| build a store from the fixture (4,117 positions, 3,943 edges) | 82 ms |
| compare rows and edges, v1 in memory, v2 the store | 49 us per position |
| the same plus 196 served answers (v2 computes `api/query`) | 53 us per position (about 85 us per answer) |
| report of a day of 400,000 attempts over 150,000 positions | 134 ms |
| one attempt on disk (equal sides) | 160 bytes: about 64 MB for such a day |
| v1 read of 200 keys (rows + edges + ids, one transaction), `probe` against production | 1.9 s with the ssh login, then 118 and 129 ms |

The v1 side dominates a live pass: a batch of 500 keys costs one round trip
of about 0.1 to 0.3 s; served answers cost 0.5 s each at the 2/s cap, so
`--bodies 120` adds a minute per pass. On 28-Nov the probe found 196 of the
fixture's 200 positions unchanged since the recording (4 had moved
`backed_eval`, 3 had new edges).
