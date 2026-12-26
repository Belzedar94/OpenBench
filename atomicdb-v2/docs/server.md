# AtomicDB v2 writer service (`av2-server`)

The skeleton of the one process of plan section 3.1: the single writer with
group commit, fed by a channel of prepared inputs, calling the
`av2_rules::Rules` trait, publishing each batch to lock-free readers through
the store's epoch, and a Prometheus endpoint with the per-stage timings of
plan section 3.6. The rules are stubs (`stub::StubRules`: log a fact, or
land a synthetic search with production's write shape) until `av2-rules`
lands; preparers, queue, API and pages plug in as producers of inputs and as
readers.

```
let svc = Service::start(store, rules, ServiceConfig { max_batch: 256, metrics_addr: Some("127.0.0.1:9187".into()) })?;
let ack = svc.submit_wait(input)?;        // durable and visible when it returns
let r = svc.reader();                     // lock-free reads from any thread
```

## The writer loop

1. With nothing in flight, wait for an input.
2. While batch n's fsync is in flight, gather everything that arrives; the
   store's sync thread posts "durable" into the same channel, so the writer
   wakes the moment the fsync completes.
3. Apply n, answer n's senders (`Ack { seq, output, batch_inputs }`).
4. Run the rules once over everything gathered, start batch n+1's commit
   (`Store::commit_start_notify`).
5. If the batch fills up before n's fsync completes, n+1 is computed on an
   overlay that reads through n (`Store::batch_after`), then n is finished
   and n+1 started: the fsync and the computation overlap.

A rejected batch of several inputs is retried input by input.

## Metrics (`GET /metrics`, `GET /healthz`)

The same listener answers `GET /status`, `GET /explain` and, to loopback
peers, `POST /admin/backup`; `--perf-dir` adds v1-format perf events.
See `docs/ops.md` (sections 3 and 9).

| Metric | What |
|---|---|
| `av2_writer_stage_seconds{stage=...}` | histogram per stage: `queue_wait` (per input), `compute` (rules), `finalize`, `write` (frame write and file growth), `fsync`, `apply`, `batch` (start to acknowledged) |
| `av2_submit_to_visible_seconds` | submit to acknowledgement: durable and visible to readers |
| `av2_fsync_wait_seconds` | part of each fsync the writer waited for |
| `av2_batch_inputs`, `av2_frame_kib` | batch sizes, frame sizes |
| `av2_inputs_total`, `av2_batches_total`, `av2_rejected_total`, `av2_retried_alone_total` | counters |
| `av2_queue_depth`, `av2_last_seq`, `av2_positions`, `av2_graph_live_bytes{file=...}`, `av2_log_bytes` | gauges |
| `av2_checkpoints_total`, `av2_checkpoint_seconds_max`, `av2_checkpoint_seconds_total`, `av2_segments_released_total`, `av2_keymap_compactions_total`, `av2_file_grows_total`, `av2_archive_bytes_total{form=raw|zstd}`, `av2_uptime_seconds` | store |

Not yet: read latency (readers live in `av2-web`), projector lag (phase 5),
lease latency (phase 4).

## Bench

```
av2-server --db DIR [--create] --listen 127.0.0.1:0 --bench-secs 8 --clients C [--rate R] [--fsync-delay-ms 16]
```

`C` clients submit synthetic landings, each as soon as its previous one is
acknowledged (or `R` per second). `--fsync-delay-ms` sleeps after every
fsync to simulate production's md RAID1 (16.4 ms median per `fdatasync`,
phase 0). Numbers are in the PR and `docs/store.md`.

## The v1 follower's input (`mirror`)

`mirror::MirrorRules` applies one poll of `av2-follow` (v1's new edges with positions they reach, ingest jobs, events, and the follower's cursor) as input, so a poll and its cursor share a log frame.  See
`docs/fullscale.md` section 4.

## Proof tables at start (the startup rebuild of D5)

Proof numbers live only in memory (D5).  The writer keeps them current from
each batch's proof calls, but after a start the tables are empty (the home
page shows the root at PN 1 / DN 1 and the pn selector has little to
descend).  `av2-server` (`--rules pipeline` / `--api`) now rebuilds every
active campaign's table in the background right after it starts serving
(`proof_rebuild.rs`; `--no-proof-rebuild` turns it off):

1. the writer starts collecting every batch's proof calls;
2. a thread runs `av2_proof::rebuild::rebuild` (scope: the campaign root's
   open subtree, stored numbers gate-off) over `LiveGraph`, the committed
   graph read one record at a time;
3. the next commit after the build installs the tables (`Proofs::set_table`)
   and replays the collected calls, so whatever changed during the build is
   refreshed with its ancestors.

Until the install the selector descends the incremental tables (empty after
a start, then what landings refreshed): it mints less well for a few
minutes but does not stop or wait.

**Kept over a restart (26-Dec).**  The rebuild grew with the tree (17 minutes
on 10-Dec, 44 to 70 on 26-Dec) and the site was slow all that time.  A stop in
order (SIGTERM) now drains the landings, ends the writer and saves the tables
to `<store>/proof-table.bin` with the last frame they hold (~0.6 GB, a few
seconds, inside the unit's 60 s).  The next start reads the file in the
rebuild's thread and installs it like a rebuild.  The file is a cache: another
frame, another formula (`av2_proof::saved::FORMULA`: raise it when a row's
content changes), a bad checksum, or a calculation from scratch more than 7
days old, and the rebuild runs.  `AV2_KEEP_PROOF_TABLE=0` turns it off; to
force one rebuild, delete the file while the server is stopped.
**Entropy in the rebuild and after it (5-Dec).**  The display-only entropy
(`Row.h`) is not computed during the numbers' fixpoint; once every row
exists, one pass computes it children first and carries changes up
(`refresh::recompute_entropy`).  Until the install, positions without a row
are combined live from their moves through at most `ROWLESS_DEPTH` (2)
row-less levels, so with an empty table a page's header can sit off the
min (attacker) / sum (defender) of its own rows; the rows always equal the
position after the move.  The tables are memory-only, so every start
recomputes every `h` with the running code.  To repair stored entropy on a
live table without a restart (display only, no row created, no number
changed), call `POST /admin/entropy-recompute?from=0&count=50000` on the
admin listener and repeat with `from=<next>` until `next` is `null`; each
call holds the proofs lock for one chunk (`count` at most 200,000).

**Cost at production scale (estimate, 30-Nov).**  v1's `ProofNode` table holds
47.2M rows (`pg_class` estimate) for 231M positions, one campaign
(`root-white-win`).  Measured rates on the tower: 212k rows/s through a plain
view and 145k rows/s through `LiveGraph` (synthetic store, 1.74M positions),
and 280k rows/s on the production slice of 28-Nov through a view
(docs/queue.md section 10).  At 145k to 280k rows/s, the build takes
**about 3 to 6 minutes** on one thread.  Peak extra memory, from the build's
own structures at 47M rows and 231M positions: the row list and queue
(~0.8 GB), the cycle detection's successor lists, slot map and Tarjan arrays
(~3 GB), the per-position recompute counter (`u16` per position, ~0.46 GB)
and bit sets (~0.1 GB): **about 4 to 5 GB of anonymous memory for those
minutes**, freed once installed.  The installed table is ~52 MB plus 40 B per
explicit row (~0.4 to 0.5 GB).  The writer's unit has `MemoryHigh=24G`;
watch `MemoryCurrent` during the first restart with the rebuild (file pages
are reclaimed first).

**The campaign root (fixed 30-Nov, after the first live rebuild).**  The
writer took `PosId(0)` as the default campaign's root.  `av2-load` gives the
start position id 0 only when it has no parent; production's start position
has four (edges back into it), so it is id 417,828 and id 0 is an orphan
endgame: the first live rebuild built that orphan's 352-row subtree and the
home page showed its numbers.  The root is now the start position by key
(`pipeline::START_KEY`, v1's `root-white-win` `root_id`; `start_root`), in the
writer and in the follower, and the selector descends from it and from the
ACTIVE community campaigns (v1 `ATOMICDB_CAMPAIGN_DESCENT`, default on).
