# Full-scale load and the v1 follower (phase 6 foundations)

v1 is gone since 8-Dec-2026.  What brought its data over and compared the two
(the follower, the shadow, the golden replays, the Python shim, the queue import
and the cut-over scripts) left the repository on 29-Dec-2026; commit 2322ceec is
the last one with it.

How the shadow on the tower (owner decision D9) gets v1's graph without
touching the live database, and how it then keeps up with v1.

## 1. Getting a snapshot

v1's nightly backup (`/root/backup_dbs.sh`, 04:40 UTC) streams
`pg_dump --format=custom atomicdb` into restic on the Storage Box
(`/root/pgdump_to_restic.sh`, tag `pgdump`, file `/atomicdb-pg.dump`, since
28-Nov-2026; before that the archive was also kept on production's disk).

`scripts/prod/fetch_v1_snapshot.ps1 -Out FILE` copies it to the tower:
restic runs **on production**, with production's own environment, under a
1 GB memory cap, `nice 19` and idle-class I/O; only the archive's bytes cross
the ssh connection, so the repository password and the Storage Box key never
leave production.  It refuses the backup window (04:30-07:15 UTC) and the
deploy window (:02-:08), and checks the size against restic's record and the
`PGDMP` magic.  (`-LocalFile PATH` copies an archive that is on production's
disk instead.)

There is no restore: a restored Postgres would take about 190 GB, the tower
has under 100 GB free on each disk, and the loader does not need one.

## 2. Reading the archive (`av2_tools::pgdump`)

A reader for pg_dump's custom format (archive versions 1.14 to 1.16,
Postgres 12 to 17): header, table of contents, data blocks.  An archive
written to a pipe has no data offsets in its TOC, so `Archive::locate`
walks the chunk headers (reading straight through, no decompression: 27 s
for 18 GB on the NVMe, 11 minutes for the whole 39 GB archive on the
tower's busy spinning disk) and remembers the offsets in
`FILE.av2-offsets` (keyed by the file's length), so later runs start at
once.  The 28-Nov archive ends with a second copy of its TOC after the last
data block; the walk stops there.  `Archive::rows(table)` streams a
table's `COPY` text, inflated on a thread of its own (zlib through `flate2`
with the pure-Rust backend: 360 to 390 MB/s of text), and decodes rows into
the same `csv::StringRecord` shape as the CSV export, so `export::parse_position`
and `export::parse_edge` serve both.  `av2-pgdump --dump FILE [--table T
--head N | --count]` looks inside an archive.

## 3. Loading (`av2-load --pgdump`)

Three passes over the archive's data, memory about 16 bytes per position
plus 14 per edge:

1. **Keys** (position table, first column only): `(fingerprint, row)`
   pairs, sorted, with a 2^20-entry prefix index.
2. **Edges**: `(edge id, parent row, child row, move)` in 14 bytes, sorted by
   edge id.  Ids are then given exactly as the CSV load gives them (the
   root, other orphans in dump order, then every position in the order of
   its first incoming edge), the pairs become `(fingerprint, id)`, and the
   out-edge blocks and parent lists are written (sequentially, by parent
   then by child).  The edge array is freed.
3. **Positions** (full rows): each row is checked against pass 1 (same key,
   same row number), its blobs are appended to the blob arena in dump order,
   and its record (core, packed FEN, ext) goes to an id-range bucket file
   (`--window` ids per bucket, 16M by default).  Each bucket is then replayed
   into the columns, so the writes stay within one window of the core and
   FEN columns (about 1.1 GB) at a time.

`BulkLoader::set_record` and `finish_with_keys` are the store side: records
without keys, then the key map built from the sorted pairs with 32-bit ids.

`av2-check --pgdump FILE --sample-ppm K` compares the store with the
archive: every position whose key hashes into K per million field by field
(every v1 column the store keeps, the FEN and the three blobs), counts by
status, closure and proof over the sample, and every edge whose parent is
sampled (the edge in its parent's block, the parent in the child's list).
The sample is fixed by the keys, not by row order.

### 3.1 Measurements (28-Nov-2026 archive)

Tower (Ryzen 9 5950X, 32 GB, about 12 GB free; the archive on the 7,200 rpm
D: disk, read at 30 to 50 MB/s while other work used it; store and bucket
files on the NVMe), release build, shard bits 14, while other agents built.

| | |
|---|---:|
| Archive | 39,437,238,458 bytes (pg_dump 16, gzip); 62.7 GB of position text, 31.7 GB of edge text |
| Graph | **206,754,731 positions, 219,141,520 edges**; 198,155 orphans, 10,005,641 positions with several parents, 0 dangling edges, 0 bad rows, 1,097 FENs kept as blobs |
| Load, total | **1,557 s (26 min)**: keys 427 s, edges read 343 s, edges written 53 s, positions read 663 s, buckets replayed 33 s, key map and checkpoint 38 s |
| Memory | peak private bytes **7.3 GB** (keys 16 B and edges 14 B each, ids 4 B); peak working set 18.3 GB, the rest mapped store pages flushed at the end (free RAM touched 0.24 GB in the final flush, so the loader now flushes after the edges and after each bucket) |
| Bucket files | 18.9 GB, deleted as replayed |
| Store | **45.2 GB live, 218.8 B per position**: core 32, FEN 36, ext 18.3 (59.0M ext records), out 5, parents 5, edges 7.9, parent lists 1.1, key map 29.9, blobs 83.6 (56.3M blobs: analyses, witness lines) |
| Check, 1M sample (`--sample-ppm 4837`) | **999,187 positions, 0 missing, 0 differing fields**, status/closure/proof counts equal; **1,059,564 edges, 0 bad**; 988 s (positions 601 s, edges 382 s) |

The sampled counts by status/closure/proof: 753,722 UNKNOWN, 199,873
WHITE_WIN/MATE_PV/ENGINE, 16,216 WHITE_WIN/TERMINAL, 10,958
BLACK_WIN/MATE_PV/ENGINE, and the rest below 7,000 each.

The first checkpoint after a load writes the full manifest, which hashes
every file: the follower's first minutes read the whole 45 GB store once
(working set up to 20.7 GB, all of it reclaimable file pages).
## 4. The follower (`av2-follow`)

Tails v1's append-only tables by id and feeds them to av2-server's writer.

**Transport.**  One `ssh HOST psql` run per poll, under peer authentication
(`sudo -u postgres`), so no database credentials exist on the tower.  The
script is one `READ ONLY`, `REPEATABLE READ` transaction with
`statement_timeout = 5s`, `lock_timeout = 1s` and
`default_transaction_read_only = on`; it reads, with `COPY ... TO STDOUT`:

- `atomicdb_edge WHERE id > cursor ORDER BY id LIMIT n`, `LEFT JOIN`ed to the
  child's `atomicdb_position` row by primary key (the rows of new positions
  come with the edges that create them);
- `atomicdb_ingestjob` (id, payload, created, position, task) and
  `atomicdb_dbevent` (id, ts, kind, payload) the same way;
- `max(id)` of the three tables (to report how far behind it is).

Every scan is a primary-key range or a primary-key lookup.  A parent that is
neither in the store nor created earlier in the same poll (rare) is fetched
by key in a second run.  Nothing is written to v1.  When a poll fills a
limit the next one follows after `--catchup-ms` (250 ms), otherwise after
`--poll-ms` (2 s).

**Late commits.**  Ids come from sequences, so a row can commit after a
higher id was read.  Gaps in a poll are kept as holes and asked for again by
id in every poll (`UNION ALL ... WHERE id = ANY(...)`, the oldest 5,000);
gaps wider than 10,000 are a sequence jump.  A hole is given up only when
Postgres says nothing can fill it any more: each poll also reads its own
snapshot's `xmin` and `xmax` (`pg_snapshot_xmin/xmax(pg_current_snapshot())`,
read-only, the same repeatable-read snapshot as the data).  A hole first seen
under a snapshot whose `xmax` was X is given up by a poll that asked for it
and whose `xmin` is at least X: every transaction that could have taken that
id had ended before that poll's snapshot, so a committed row would have been
returned.  A 10 s grace covers the instant between `nextval` and the
inserting transaction getting its xid; a 6 h ceiling (`--hole-max-secs`)
guards against a stuck horizon (an idle transaction left open on
production).  A long transaction keeps its holes open for as long as it runs,
where the earlier 120 s timeout would have lost its rows.  Most holes are
given up within seconds: v1's `ON CONFLICT DO NOTHING` inserts take ids too
(about 0.5% of edge ids) and their transactions are short.  Some fill: 452 in
7 minutes of steady state on 28-Nov, and 120 edges inside the dump's id range
were not in the dump (committed after its snapshot), which is why the edge
cursor starts 20,000 ids early.  Cursors written before the horizon rule keep
the 120 s timeout for their holes (`--hole-secs`).

**Input path.**  A poll becomes one `av2_server::mirror::MirrorInput`, and
`MirrorRules` (an `av2_rules::Rules`) applies it in the writer:

- edges and the positions they reach go into the graph (`PositionCreated`,
  `EdgesAdded` facts, origin `Import`); an edge already present is skipped,
  so replaying a poll changes nothing;
- ingest jobs become `SearchLanded` facts (payload byte for byte, task,
  position, arrival time);
- events become `Opaque` facts (`v1.dbevent`);
- the follower's cursor (last id and holes per table) is the last fact of
  the input, in the same frame.

**Exactly once.**  On start the follower reads the newest cursor fact from
the store's log (newest segment first, then the archive): the store and the
cursor cannot disagree, whatever happens to the process.  Without one it
starts from `--start-dump FILE` (the archive's largest ids; edges 20,000
earlier, since re-applying an edge is a no-op) or explicit ids.

**Through the real pipeline.**  `MirrorRules` stands where the shadow's
rules will stand.  Once stage (a)'s preparers turn a v1 payload into a
`pipeline::PreparedLanding`, the follower submits `PipelineInput::Landing`s
to the real service instead, and v1's edges become a check (each must exist
in v2 after its landing) rather than writes: see the decision in section 5.

### 4.1 Measurements (28-Nov-2026, tower to production over ssh)

On the loaded 206.75M-position store, from `--start-dump` (the dump was
taken at 04:40 UTC; the run started at 13:38):

| | |
|---|---:|
| Start | the archive's largest ids (edge 219,988,568 less 20,000; job 6,295,528; event 49,722,208), read from the dump in 9.5 min on the spinning disk (explicit `--start-edge/--start-job/--start-event` skip this) |
| Backlog at start | 2.55M edges, 52.6k jobs, 526k events (about 9 h of v1) |
| Catch-up | **15 min** for 2.72M edges, 74.8k jobs, 642k events and 2.55M new positions: about 3,000 edges/s at 5,000 edges per poll; poll p50 0.70 s (query and transfer), apply p50 0.37 s, p99 1.2 s (durable commits on the NVMe) |
| Re-applied margin | 19,880 edges present (no-ops), 120 edges in the dump's range that were not in the dump |
| Kill -9 | then a restart: resumed from poll 646 in the log, nothing lost or repeated |
| Steady state (7 min) | v1 wrote about 105 edges/s, 3 jobs/s, 17 events/s; **lag 1 to 3 s** (the 2 s poll interval); poll p50 144 ms, p99 324 ms; apply p50 14 ms, p99 355 ms; 452 holes filled (late commits), 25 to 56 open |
| Production side | one ssh session and one backend for the whole run; every statement a primary-key range or lookup, 5 s timeout; 21 MB read in the 7 minutes of steady state |
| Store after | 209,348,642 positions, 45.6 GB live (218.0 B per position) |
## 5. Decisions needed

1. **What the shadow writes.**  (a) Mirror v1's graph (today: v1's edges and
   positions are copied, values recomputed by v2's rules from the landings),
   or (b) build the graph from the landings alone, through the real pipeline,
   with v1's edges only checked.  (b) is the real shadow and the follower is
   ready for it; it needs stage (a)'s preparer for v1 payloads.
2. **Where the shadow lives.**  The tower's D: is a 7,200 rpm disk; the
   store belongs on the NVMe (C:, about 40 GB for the 28-Nov graph).
3. **A standing follower.**  A long-running process on the tower needs an
   owner, a lifetime and a single-instance guard (the 13-Oct lesson); at one
   poll every 2 s it makes about 43,000 ssh logins a day on production.  A
   single persistent `psql` session over one ssh connection would remove
   that; it is a small change in `V1::run`.

## 6. The standing follower (since 28-Nov-2026)

Owner: the AtomicDB v2 coordinator.  Folder (permanent, on the NVMe):
`C:\Users\djime\Documents\Chess_variants\Codex\Fairy-Stockfish organization\atomicdb-v2-shadow\`
with `store/`, `bin/av2-follow.exe` (a copy, so rebuilding or cleaning a
checkout does not touch it), `logs/` and `av2_shadow.py`
(`scripts/shadow/av2_shadow.py` in the repo).

    python av2_shadow.py start | stop | status | ensure

- `start` launches the supervisor hidden (`CREATE_NO_WINDOW`), below-normal
  priority, outside the caller's job (`CREATE_BREAKAWAY_FROM_JOB`, as
  `D:\OpenBench-workers\launch_t8.py` does), unless one is running
  (`supervisor.pid` checked against the live process).
- The supervisor runs the follower with a 6 h lifetime (`--secs`) and starts it
  again when it exits (after a pause that grows to 15 min if it failed),
  rotating `follow.jsonl`, `follow.out.log`, `follow.err.log` and
  `supervisor.log` at 32 MB (5 kept) before each start.
- `stop` writes `stop`: the follower finishes its poll, stops the writer
  cleanly and exits, then the supervisor; `start` removes a stale stop file.
- The follower takes `store/follow.lock` (opened without sharing) for its whole
  life: a second follower on the store cannot start, whatever launched it.
- `ensure` (start if not running) is what a scheduled relaunch would call; no
  scheduled task exists (creating one is the owner's call).
- The shadow differ runs inside the follower (`bin/av2-follow.exe` is built
  with `--features shadow`) with `--shadow-out shadow/` and served-answer
  comparisons against `https://belzedar.duckdns.org` at 2 requests/s
  (docs/shadow.md).  Once per UTC day after 00:30 the supervisor runs
  `nightly.ps1 -Out shadow -Exe bin/av2-shadow.exe` (yesterday's report and
  the days-clean gate, never `-Post`), logged to `logs/nightly.log`; no
  scheduled task is needed.  The days stay dirty until the follower lands
  searches through the real pipeline (mode b).

**Upgrades.**  `Store::open` brings an older graph format up to date (3 -> 4:
the ext record grew to 72 bytes): it replays the log under the old format,
checkpoints, rewrites `ext.col` into a new file, renames it over the old one
and only then writes the new format number; a marker file makes an
interrupted upgrade finish on the next open.  The shadow store went 3 -> 4 on
28-Nov in about two minutes.

**Disk.**  Files now grow by at most 1 GiB at a time (it was half their
size: a 5 GB step of the FEN column at once).  Measured growth: 155 bytes of
graph per new position (2.59M positions added 403 MB of live data) plus the
archive of facts (0.31 GB for 9.5 hours of v1); with v1 creating about 6.5M
positions a day, about 1.0 GB/day of graph and 0.8 GB/day of facts, so
**about 1.8 GB/day**.  On 28-Nov the store took 53.3 GiB on disk (about 7 GiB
of it allocated ahead) with 40 GiB free on C:, which is about 25 days if
nothing else grows on C:.  The facts archive (`store/archive/`) is the part
that grows without bound and can move to another disk.

## 7. Text in the store (measured 29-Nov-2026)

`av2-text --db DIR` reads `graph/ctl` and the blob arena straight from the
files, sequentially and read-only, so it runs beside the live follower
(38 s for the 17.7 GB arena of the shadow store at 218.4M positions):

| | blobs | bytes | |
|---|---:|---:|---|
| Analysis JSON (`last_analysis` lists and `analysis_passes`) | 11.27M | 14.91 GB | 1.32 KB each; the `raw` engine lines are **6.95 GB (47%)** of it and repeat the `pv` arrays, score and depth; deflate on one blob in 1,000: **0.348** |
| Witness lines (`won_line`) | 47.95M | 2.60 GB | 54 B, 11 moves on average; **15.3M are exact duplicates**, and **43.4M (91%) are one move plus a line also stored** (the same mate line at every position along it): storing those as a move and a reference would save **1.96 GB (75%)** |
| FENs kept as blobs | 1,097 | 61 KB | |

Text is 17.5 GB of the 47.6 GB of live data (37%), FENs not counted
(36 bytes per position in the FEN column, 7.9 GB).

Proposals, largest first; none is in this PR because each changes a contract
other crates read:
1. **Compress analysis blobs** (a flag bit in the blob length, deflate or
   zstd, decompressed in `View::blob`): about 9.7 GB saved at the measured
   ratio, more with a shared zstd dictionary; costs microseconds per blob
   read.  Contained in `av2-store` plus a format bump (blobs written before
   stay readable); `av2-text` and `av2-replay` read the arena raw and would
   learn the flag.
2. **Do not keep `raw`** in v2's copy of the analysis (stage (a) decides what
   a landing stores; the facts keep the payload byte for byte anyway):
   6.95 GB, and it composes with 1.
3. **Witness lines by reference** (`won_line` = first move + blob reference
   + ply offset into a stored line): 1.96 GB; touches the rules that write
   and read witness lines (closures, mate-line materialisation), so it
   belongs with the rules port.

## 8. Memory for the cut-over (measured 29-Nov-2026)

The store maps its files; their pages are the OS's file cache, not the
process's private memory.  The follower process holds **0.14 GB private**
(working set 0.6 GB: the pages it touches while it writes).

What the explorer, the climbs and the queue touch (the hot set), per
position: core 32 B, key map 29.5, ext 22.7 (28% of positions have one,
80 bytes since format 5), edges 7.9, out 5, parents 5, parent lists 1.1:
**103 B per position, 22.5 GB at 218.4M positions**.  Cold (read per page
shown or per landing): FEN 36 B (7.9 GB), blobs 81 B (17.7 GB).

Growth: v1 created 6.5M positions a day on 28-Nov and 12.6M a day on
29-Nov (3.15M in one 6 h follower run), so the hot set grows **0.7 to
1.3 GB a day**, not 0.5.

Against a 24 GB cap with about 14 GB of everything else, 10 GB is left for
the cache: under half of today's hot set.  The store keeps working with less
(a page fault is an NVMe read, about 0.1 ms), but the explorer's tail latency
and the climbs' throughput then depend on the disk.  To decide (owner):
- whether the cap counts the file cache (a Linux cgroup's `memory.max` does;
  a Windows job memory limit counts committed private memory only);
- the options that fit: shrink the hot set (the key map's 29.5 B per position
  could drop to about 20 with a load factor of 0.85 instead of 0.6), lift the
  cap, or accept disk reads for cold subtrees.

## 9. Mode (b): landings through the real pipeline (since 29-Nov-2026)

`av2-follow` now defaults to `--mode b` (`av2_server::follow`):

- **Jobs.** Each v1 `IngestJob` row comes with its `AnalysisTask` row (a
  `LEFT JOIN` on the task's primary key in the same read-only poll: source,
  requested_by, budget_nodes, route, then_verify, delivered_by, engine_sha)
  and is prepared outside the writer by a pool of `--preparers` threads (4:
  the chess library's lock contention makes more threads slower) with
  `av2_landing::v1job::prepare_job`, against a snapshot of its position, then
  lands as `PipelineInput::Search`, in v1's job order.  A job whose position a
  landing of the same poll creates is prepared again after it (three rounds);
  one whose position v2 does not have is logged (`v1.job_unknown_position`).
- **Trust.** v1's `atomicdb_trustedaccount` list is read every poll; a name
  the writer does not trust yet becomes a people `TrustAdd` meta op (logged).
- **Edges** are a check: after the poll's landings, the parent, the child and
  the edge must be in the graph; a miss is checked once more at the next poll
  and then counted (`follow_b` report line: present, missing parent, child,
  edge).
- **Facts.** One `PipelineInput::Facts` per poll logs the jobs as read, v1's
  events, the jobs not prepared or rejected, and the cursor, last.
- **Exactly once.** On restart the jobs landed after the newest cursor
  (`SEARCH_LANDED` facts later in the log) are not landed again
  (`mirror::last_cursor_and_landed`).
- **Writer state** (`av2_server::restart`): the queue, the pending landings,
  and the claim book are restored from `<store>/snapshots/`
  (`restart-<seq>.json` + `queue-<seq>.bin`, the two newest kept) plus the
  frames after it; a thread rebuilds the same state from the log every
  `--snapshot-secs` (600) and once at exit and writes the snapshot.  `av2-server`
  (`--rules landing` and `pipeline`) uses the same restart sequence and
  re-lands the pending claims from it.
- **People tables** (trust, campaigns, moderation, watched keys, Alice games)
  come back at every start (`restart::restore_people`): `av2-server` starts the
  projection (`--meta`) on the store before the writer, waits until it has
  caught up, loads `PeopleState` from it and replays the frames after its
  applied frame; the follower (no projection) replays every frame from empty.
- Claims stay on children (`ClaimMode::Child`, the default of format 6).

## 10. Hybrid mode and where a landing's time goes (29-Nov-2026)

**Hybrid** (`--mode hybrid`, now the default): each poll first copies v1's
structure (`PipelineInput::Mirror`: positions and edges as mode (a), plus
positions v1 holds without any edge, fetched by key when a job on them is
still waiting after two minutes with the edge copy caught up), then lands
the jobs through the real pipeline for values.  A job whose position is not
in v2 yet goes back into the cursor (`job.retry`) and is read again by id
until it lands (an hour at most).  The shadow then tests values.

**Cause 2 of the first mode (b) run** (parent present, children missing):
not a different expansion.  In the example, v1 expanded `333725f9Ã¢â‚¬Â¦` at
11:57 (18 edges, `f7g5` and `f7h8` among them) through a door or an API
request (the only ingest job on it came at 12:11), so mode (b), which only
lands jobs, never saw that expansion.  Hybrid compares every v2 expansion
with v1's edges already there: on 873 expansions, **0 moves leading to a
different child and 0 moves only v1 has**; the moves only v2 has (17,447)
are v1 edges not copied yet when the landing came (the edge copy was behind).

**Profile** (two hybrid runs on the 218M-position store, 683 s and 401 s):

| | |
|---|---:|
| Preparation (outside the writer, 4 threads) | **89% of a poll's time** |
| ... of which jobs with mate-proof work | **99.9%**: 439 of 2,597 jobs, 2.6 s each, 313 of them (71%) ran out of the 140,000-step budget (D1) |
| ... other jobs | 2,158 of 2,597 under 10 ms |
| Proof steps | 44.6M, 25 us per step |
| Writer per landing (compute + finalize + write + fsync + apply) | about 14 ms; writer busy 15 s of 780 s (compute 3.8 s for 1,056 inputs) |
| Structure copy per poll | under 25 ms |
| Page faults | 15.2M in 13 minutes (working set 8.7 GB) |

The landing path is bound by the online mate proofs (`av2_prepare::mate`,
D1's budget), not by the store or the writer.  Each job with a mate line
costs up to 2.5 s of one core, and most of them exhaust the budget without a
proof.  At v1's peak (about 7.5 results/s) with 18% of jobs carrying proof
work, that is about 3.5 core-seconds per second, against 4 preparer threads
that run at an effective 2.9 cores (the chess library's lock).  Ways out
(owner and landing2 decision; not changed here):
1. remember exhausted proofs: the same mate line comes back at every
   position along it and in every re-search, and 71% of the work today ends
   in "budget exhausted";
2. prove in the background: land the values at once, settle the closure
   when the proof finishes (a semantic change from v1's synchronous pass);
3. a lock-free or per-thread chess context for the proof search, so more
   than 4 threads help.

Done since (`docs/proofs-perf.md`): 3 (the lock was the iostreams' locale
lock in the vendored library; a proof step costs a third of what it did and
the pool scales to 6 threads) and 1 (exact, but v1's stream almost never asks
the same proof twice, so it is not what speeds landings up).

## 11. Pre-cut-over checklist (open items)

- **Allocator scaling on the static Linux (musl) build: unmeasured.**  musl's
  allocator serialises; with 6 preparer threads plus the writer and the
  site's readers, measure preparation and landings/s on the production box's
  static build (or link a scalable allocator) before the cut-over.
- Memory: the hot set against the cap (section 8).
- Disk runway on the production box for the store, the facts archive and
  the shadow's output.