# AtomicDB v2 operations

How v2 is built, laid out on the production box, backed up, restored,
watched, cut over to and rolled back from (plan `docs/atomicdb/v2-plan.md`,
sections 3.5, 3.6 and 8). Everything here is prepared and rehearsed
locally; nothing in this document has been applied to production.

| What | Where |
|---|---|
| Release build (CI) | `.github/workflows/atomicdb-v2-release.yml` |
| systemd units (writer, follower, site, backup, drill), env file, users, directories | `atomicdb-v2/deploy/{systemd,etc,sysusers,tmpfiles}/` |
| nginx: upstreams, modes, proposed site file, test | `atomicdb-v2/deploy/nginx/` |
| Ops scripts | `atomicdb-v2/deploy/scripts/` (`install`, `switch-nginx`, `backup`, `restore-drill`, `cutover`, `rollback`) |
| Operator's tools | `crates/av2-ops` (`rollback-export`, `restore-verify`, `explain`, `follow-cursor`, `inject`, `create`) |
| Service listener: `/status`, `/explain`, `/admin/backup`, perf sink | `crates/av2-server` (`lib.rs`, `explain.rs`, `perf.rs`, `http.rs`) |
| v1's side of the rollback | `atomicdb/management/commands/atomicdb_v2_replay.py`, test `atomicdb/test_v2_rollback_replay.py` |
| Perf report over v1 and v2 events | `atomicdb-v2/deploy/perf/av2_perf_report.py` |
| Local rehearsal | `atomicdb-v2/deploy/rehearsal/` (`rehearse.ps1`, `v1_side.py`) |

## 1. Release build

The workflow builds, on every push or PR touching `atomicdb-v2/` (and on
tags `av2-*`), the artifact `atomicdb-v2-<sha12>-x86_64-linux-musl.tar.gz`:

```
bin/            static x86_64-unknown-linux-musl binaries (no interpreter, no NEEDED):
                av2-server (built with --features web) av2-follow av2-web av2-ops
                av2-compat av2-load av2-check av2-replay av2-crashtest av2-perf av2-climb
                av2-projection (mimalloc, like av2-server and av2-follow: the cut-over import)
site/           the assembled site (av2-web assemble: v1's static files + v2's islands)
deploy/         this directory's units, nginx files, env file and scripts
sql/            the v1 export queries (projection-import.sh: projection_*.sql)
tests/golden/   normalize.json + v1-20261128/responses.jsonl.gz (av2-compat's live check)
docs/ops.md     this file
VERSION         commit and ref
SHA256SUMS      every file
```

- **Binaries** are built in `ghcr.io/rust-cross/rust-musl-cross:x86_64-musl`
  (musl gcc/g++ with a static libstdc++). C (SQLite bundled by `av2-web`)
  and C++ (the Fairy-Stockfish library of `av2-chess`, which the server will
  link once stage (a) lands) both build there; no libclang. A separate step
  links `av2-chess`'s tests against musl to keep that path proven
  (`continue-on-error` until a release binary needs it).
- Every binary is checked to be static (`readelf`: no program interpreter,
  no `NEEDED`), and a smoke run creates a store, runs the writer service
  for 2 s and verifies the store.
- **Site**: `cargo leptos build --release` (the islands' WASM) then
  `av2-web assemble`, as the `web` job of `atomicdb-v2.yml` does.
- Pure-Rust binaries also cross-compile on the Windows tower without any C
  toolchain (how the phase-0 binaries were built):
  `CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld cargo build --release --target x86_64-unknown-linux-musl -p av2-server -p av2-ops -p av2-tools`
  (3 min with `-j 6`; `av2-server` 23.9 MB, `av2-ops` 10.8 MB, tools 7-12 MB,
  with the release profile's line tables). `av2-web` (bundled SQLite) and
  `av2-compat` (ring) need a musl C compiler: CI.

The same workflow also runs the ops checks (section 5's nginx test,
`shellcheck` on every script, `systemd-analyze verify` on the units) and
v1's replay command test on SQLite, and packages only when all pass.

## 2. Layout on the production box

| Item | Value |
|---|---|
| User | `atomicdb-v2` (system user, `sysusers.d`), no shell |
| Releases | `/opt/atomicdb-v2/releases/<artifact name>/`, `/opt/atomicdb-v2/current` -> the active one |
| Config | `/etc/atomicdb-v2/atomicdb-v2.env` (no secrets; read by units and scripts) |
| Store | `/var/lib/atomicdb-v2/db` (`graph/`, `log/`, blobs, `archive/`) |
| Graph copies | `/var/lib/atomicdb-v2/backup/graph-<UTC stamp>/` (+ `backup.json`) |
| Cut-over records | `/var/lib/atomicdb-v2/cutover/` (`cutover-*.json`, `latest.json`, `rollback-*/`) |
| Drill verdicts | `/var/lib/atomicdb-v2/drills/drills.jsonl`, scratch `/var/lib/atomicdb-v2/drill/` |
| Perf events | `/var/lib/atomicdb-perf/events-YYYYMMDD.jsonl` (v1's directory, shared) |
| Logs | journald (`journalctl -u atomicdb-v2`); `/var/log/atomicdb-v2/` for script output |
| Service listener | `127.0.0.1:9187` (never proxied) |
| Site and API | `127.0.0.1:8090` (`atomicdb-v2-web.service`, nginx upstream `atomicdb_v2`) |

Units (`deploy/systemd/`), installed stopped and disabled:

| Unit | What | Resources |
|---|---|---|
| `atomicdb-v2.service` | the writer and its listener (`av2-server --db --listen --max-batch --rules --backup-root --perf-dir --meta --measure`); `--measure` takes over v1's hourly capture and root extremes (projection.md 6.1), whose v1 timer the cut-over stops | `MemoryHigh=24G`, `MemoryMax=32G` (the graph is mmapped: its pages are page cache charged to the unit, reclaimed under `MemoryHigh`), `CPUWeight=500`, `IOWeight=500`, `LimitNOFILE=65536`; writes only `/var/lib/atomicdb-v2` and the perf directory (`ProtectSystem=strict`) |
| `atomicdb-v2-web.service` | the site and public API (`av2-web serve`) as its own process; the release's `av2-server` is built with `--features web` (the site over the store, docs/web.md); when that site is complete the same flags go on `atomicdb-v2.service` (`--web 127.0.0.1:8090 ...`) and this unit goes (plan 3.1); reads Django's SQLite and secret key for sessions (ACLs set by `install.sh`) | `MemoryMax=6G`, `CPUWeight=500` |
| `atomicdb-v2.service.d/20-site-api.conf` | the drop-in that makes the writer the site, the public API and the worker protocol on `AV2_WEB_LISTEN` (`--web` = `--api`, `--web-writes`, site root, origin, Django's SQLite and key, opening catalogue, server tablebases and trusted accounts as v1's `ATOMICDB_TB_*`, 6 landing threads, engine gate files, `api/map/v1` snapshot rebuilt at 05:30); installed by `install.sh`. `cutover.sh` stops `atomicdb-v2-web` (same address) just before the writer starts and seeds the map snapshot from v1's; `rollback.sh` sends reads to v1 (`maint-v1`) as soon as the writer stops | as the writer |
| `atomicdb-v2-follow.service` | the v1 follower (`av2-follow`, plan 7.4) before the cut-over: it owns the store then (`Conflicts=atomicdb-v2.service`: one writer per store), with the writer's listener address and `--backup-root`, so `/metrics`, `/status` and backups work in both phases; its status lines go to `AV2_FOLLOW_JSON`; its connection flags (`AV2_FOLLOW_ARGS`, ssh + psql today) are its owner's | `MemoryHigh=24G`, `MemoryMax=32G`, nice 5 |
| `atomicdb-v2-backup.service` + `.timer` | section 6, daily 03:30 UTC | idle I/O, nice 10 |
| `atomicdb-v2-restore-drill.service` + `.timer` | section 7, first Sunday of the month, 09:00 UTC | idle I/O, nice 15, `MemoryMax=8G` |

Stopping the writer is safe at any moment: every acknowledged batch is
fsynced before it is acknowledged and recovery replays the log (store.md:
125 + 200 `kill -9` trials). There is no drain to wait for on stop.

The unit name matches v1's sampler glob (`system.slice/atomicdb-*.service`),
so v2's CPU and memory appear in the same baseline tables without a change.

## 3. The service listener

`av2-server --listen 127.0.0.1:9187` answers (one short thread per
connection, at most 16 at once):

| Route | What |
|---|---|
| `GET /metrics` | Prometheus text: per-stage histograms (`queue_wait`, `compute`, `finalize`, `write`, `fsync`, `apply`, `batch`), submit-to-visible, batch and frame sizes, counters, queue depth, positions, live bytes per graph file, log and archive bytes, checkpoints (docs/server.md has the list) |
| `GET /healthz` | `ok` |
| `GET /status` | JSON for scripts: `last_seq` (the store's, from the start), `applied_seq`, `positions`, `queue_depth`, `inputs_total`, `batches_total`, `rejected_total`, `uptime_seconds`, log/archive bytes, checkpoints, the configured directories; `follow` is `null` (the follower's cursor is read from the log: `av2-ops follow-cursor`) |
| `GET /explain?key=HEX` or `?id=N` [`&history=1&limit=200&edges=64`] | section 9 |
| `POST /admin/backup[?name=NAME]` | section 6; loopback peers only (403 otherwise); 403 without `--backup-root`; 409 if NAME exists or a backup is running |
| `POST /admin/trust-add?username=NAME[&note=TEXT]` | adds NAME to the trusted accounts (REV-2.1, the closure trust gate); loopback peers only; see below |
| `POST /admin/trust-remove?username=NAME` | removes NAME from the trusted accounts; loopback peers only; see below |
| `POST /admin/clear-queue?username=NAME[&apply=1]` | counts (without `apply=1`) or withdraws the waiting requests of one account, as its own "Clear my queue" does: a request that others asked for too goes to them, running searches go on. For an account the owner blocks (`auth_user.is_active = 0` in Django's database, which stops new requests only) |
| `POST /admin/reland-lost?since_ms=A&until_ms=B[&limit=N][&apply=1]` | lists (dry run) or re-lands COMPLETED results that never landed; loopback peers only; needs `--meta`; section 3.3 |
| `POST /admin/proof-file?file=NAME` | checks `NAME.pvr` for the position in `NAME.fen` (both in `proof-files/`, next to the store) and applies it as an upload by `AtomicDB`; loopback peers only; needs `AV2_PROVARI=1` |

### 3.1 The trusted accounts

v1's `manage.py atomicdb_trust add|remove` is gone with the cut-over (the v1
follower used to mirror v1's `TrustedAccount` rows). The operator changes
the list on the box with:

```
curl -s -X POST 'http://127.0.0.1:9187/admin/trust-add?username=NAME&note=owner+approved+DD-MMM'
curl -s -X POST 'http://127.0.0.1:9187/admin/trust-remove?username=NAME'
```

- Parameters are URL-encoded (`+` or `%20` for a space); the username is
  trimmed and **case-sensitive** (as v1's filter): `Torom` and `torom` are
  different accounts. An empty username is a 400.
- With `--django-db`, an add of a name that is not an active account in
  `auth_user` is refused (404) with the case-insensitive near-matches, e.g.
  `{"error":"no active account named \"neoarcturus\" (did you mean: neoarcturus42)"}`.
  Without `--django-db` the name is not checked.
- The answer is `{"ok":true,"username":...,"changed":true|false,"trusted":[...]}`
  with the whole list after the call. `changed:false` means nothing was
  logged: an add of an already trusted name, or a remove of a name not in
  the list (then with `"note"` and `"near"`, the list's near-matches).
- Each change is one logged people op (`MetaOp::TrustAdd` /
  `TrustRemove`): it survives a restart (`restart::restore_people`) and the
  projection's `meta.sqlite` follows it. The lander reads the same people
  tables at every preparation, so the next landing prepared after the
  answer is judged with the new list.

### 3.2 Stop and restart (SIGTERM drain)

`systemctl stop|restart atomicdb-v2` sends SIGTERM.  The service then
refuses new worker submits with `503 {"error":"server restarting, retry"}`
(`Retry-After: 5`; nothing is written, the worker retries the same result
after the restart), waits for the submits in flight and for every accepted
result to land, and exits 0.  The wait is bounded by `--drain-secs`
(default 20 s, inside the unit's `TimeoutStopSec=60`); the journal says
`drained in N s` or `drain deadline ...`.  A result still unlanded at the
deadline, or lost to a crash or `kill -9`, is not lost either: the frame
that accepted it also logged it for recovery (`landing_accepted.v1`), and
the next start re-lands it before the API serves (`re-landed N accepted
claims`).

### 3.3 Re-landing lost results (one-off, 4-Dec-2026)

Before the fix above, a restart lost the results accepted in about the last
second before it: the task is `COMPLETED` with `nodes_searched > 0` in
`meta.sqlite`, the log has no `SEARCH_LANDED` for it, and the ladder counts
the rung as bought, so the request door refuses the same budget
(production, 1-4 Dec: 35 results, all within 2 s before a stop).  The repair
re-lands each from the log (the submit's queue fact holds the whole result)
through the production lander.

A task is a candidate only when the log has no landing record for it
(`SEARCH_LANDED`, or `LANDING_FAILED`, which is settled) after its submit.
The graph does not decide: a landing on a position that closed while the
worker searched it (EXP-2.7, v1's `already-closed`) writes no visit and no
analysis, only `time_invested`, which is what the explorer shows as
"visits 0 · nodes 0 · 66.1s".  On 1-4 Dec about 4,600 USER results were
such skipped landings (a sibling's or the parent's mate line had closed the
position); re-landing one adds its time again.

Cost: the projection's `task` rows completed inside the window (an index
range), one forward read of the log from the segment before the oldest
row's frame to the end (an archived day is about 150 segments; only opaque
facts naming a landing are parsed), and one log segment per candidate.
Calls are serialised.

```
# 4-Dec-2026 17:55-18:05 UTC (around the 18:00:30 restart, if the journal is in UTC).
# 1. Dry run (the default): list the candidates, change nothing.
curl -s -X POST 'http://127.0.0.1:9187/admin/reland-lost?since_ms=1796406900000&until_ms=1796407500000' | jq .
# 2. Re-land them.
curl -s -X POST 'http://127.0.0.1:9187/admin/reland-lost?since_ms=1796406900000&until_ms=1796407500000&apply=1' | jq .
```

- `since_ms` / `until_ms`: completion times in Unix milliseconds (the
  `completed` column), both required; at most 7 days apart.  `until_ms` is
  pulled back to one minute before now (a younger result may still be on its
  way to the landers).  Take a few minutes around each restart from the
  journal (`journalctl -u atomicdb-v2 | grep -E 'Stopping|Started'`), e.g.
  `date -d '2026-12-04 17:55 UTC' +%s000`.
- `limit` (default 500, at most 5000) caps the candidates per call; when a
  call stops early, `resume_since_ms` is the `since_ms` of the next call.
- The answer: `found`, `scanned`, `already_landed`, `landing_failed`,
  `log_after` / `log_frames` (the log scan), `relanded`, `failed`,
  `missing_result` and one row per task (`task`, `pos`, `key`,
  `completed`, `budget`, `nodes`, `requested_by`, `delivered_by`, `visits`
  and `analysis` as the graph has them now, `outcome`).  `outcome` is
  `would re-land` in a dry run, `re-landed`, `failed (logged
  LANDING_FAILED): ...` (the landing refused it, deterministic), or `no
  stored result at or before its frame` (the submit's frame was not found;
  not touched).
- Idempotent: the re-landing logs its own `SEARCH_LANDED`, so the next call
  counts the task in `already_landed` and does not list it again.

## 4. Install

```
# on the box, as root, outside :02-:08
tar -xzf atomicdb-v2-<sha>-x86_64-linux-musl.tar.gz -C /root/
/root/atomicdb-v2-<sha>-x86_64-linux-musl/deploy/scripts/install.sh \
    --release /root/atomicdb-v2-<sha>-x86_64-linux-musl --bak /root/deployNNN/bak [--site]
```

It checks `SHA256SUMS`, copies the release under `/opt/atomicdb-v2/releases`
and points `current` at it, creates the user and directories, sets the read
ACLs on `/opt/openbench/db.sqlite3` (+ `-wal`/`-shm`) and
`Config/secret.key` for the site's session bridge, installs the env file
only if absent (a diff with the release's goes to the backup directory),
installs the units (daemon-reload; nothing enabled or started), the nginx
mode files, the upstreams and the mode link at `v1`, and with `--site` the
proposed site file (section 5). `nginx -t` must pass or everything is
undone. Every replaced file is saved first and `rollback.sh` is written next
to the backup directory, the production convention.

Before the first start the store must exist: it is loaded from a restored
backup (plan 8.1-8.3, `av2-load` and `av2-check`, never from the live
database), then follows v1 (plan 7.4).

## 5. nginx

Today every `/atomicdb/` request goes to gunicorn (`127.0.0.1:8000`)
through three locations (`goto|explore|lite|backed-source|proven-line-end`
with the crawler and anonymous-tree buckets, the rate-limited API, and
`location /` for the rest, the worker protocol included). The prepared
files keep all of that and add one level of indirection:

- `conf.d/atomicdb-upstreams.conf`: `upstream atomicdb_v1 { 127.0.0.1:8000 }`
  and `upstream atomicdb_v2 { 127.0.0.1:8090 }`. A group of one server is
  never marked down, so `proxy_pass http://$atomicdb_backend` behaves like
  today's `proxy_pass http://127.0.0.1:8000`.
- `conf.d/atomicdb-mode.conf` is a symlink to one of four mode files in
  `/etc/atomicdb-v2/nginx/modes/` (http-level `map`s):

| Mode | `/atomicdb/` goes to | Answered 503 by nginx | `/static/atomicdb/` from |
|---|---|---|---|
| `v1` | gunicorn | nothing | Django's collected files (as today) |
| `v2` | v2 | nothing | the v2 site |
| `maint-v1` | gunicorn | every non-GET/HEAD under `/atomicdb/`, the worker protocol (`api/lease` answers a GET too), `goto` (it creates positions) | Django's |
| `maint-v2` | v2 | same | the v2 site |

- The site file (`deploy/nginx/sites/openbench`) is production's of 26-Nov
  with: the three `/atomicdb/` locations proxying to `$atomicdb_backend`;
  `if ($atomicdb_block) { return 503; }` in each (a JSON body
  `{"error":"maintenance",...}`, `Retry-After: 30`; workers retry 5xx);
  `X-AtomicDB-Backend: <mode>` on every answer; two new locations, the
  worker protocol (still without a rate limit) and the rest of `/atomicdb/`;
  `/static/atomicdb/` served from `$atomicdb_static_root`. Rate limits,
  buckets, 429 bodies, the engines alias, `robots.txt`, OpenBench's routes
  and the timing log (`conf.d/atomicdb-timing.conf`) are untouched. With the
  mode at `v1` the site answers as today, plus the header.
- `deploy/scripts/switch-nginx.sh MODE`: replace the symlink atomically,
  `nginx -t` (on failure the previous link is put back and nothing is
  reloaded), reload, then check through nginx that `api/roots` carries
  `X-AtomicDB-Backend: MODE`. Back = the same script with the other mode.
- `deploy/nginx/test/check.sh` (CI, `ops-checks`): every mode passes
  `nginx -t`; a running nginx in front of two stand-in backends is switched
  through the four modes by symlink and reload, and 44 checks assert the
  routing of every location class, the blocking (status, JSON body,
  `Retry-After`), that OpenBench and `/static/` stay on gunicorn, that
  `/static/atomicdb/` follows the mode, the engines alias, and the API's
  429 with its JSON body after 100 requests.

## 6. Backup

Plan 3.5: the archive of facts plus a periodic graph copy taken while the
service runs. `backup.sh` (daily, `atomicdb-v2-backup.timer`, 03:30 UTC;
refuses to start inside `AV2_QUIET_WINDOWS`, default 04:30-07:15):

1. `POST /admin/backup?name=graph-<stamp>`: the service pins the log,
   checkpoints, copies the live prefix of every graph file and every log
   segment from the checkpoint on into `backup/graph-<stamp>/`
   (`Store::backup`, store.md 6), and answers `{dest, checkpoint_seq,
   graph_bytes, log_bytes, segments, seconds}`, kept as `backup.json`.
   Opening the copy replays its log: restore is recovery. The writer keeps
   committing during the copy.
2. `restic backup --tag av2-archive $AV2_DB/archive` every day: closed log
   segments, facts only, zstd, append-only. It is the system of record and
   it only grows, so each snapshot holds all of it and restic deduplicates
   it to the day's new segments. Before that, `recompress-archive.sh` packs
   the new segments again with the `zstd` tool at level 12: the writer's
   pure-Rust encoder works at about level 1, and the files come out at about
   half (1.4 s each, one at a time, idle priority). Each result is
   decompressed and compared before it replaces the original, and
   `<home>/recompress/done.list` holds the finished names.
   `AV2_ARCHIVE_RECOMPRESS=0` skips the step.
3. `restic backup --tag av2-graph backup/graph-<stamp>` every
   `AV2_RESTIC_GRAPH_EVERY_DAYS` days (7), or with `--ship-graph`.
4. `meta.sqlite` (the projection: task history, events, notices, names,
   leaderboards; projection.md) copied next to the graph copy with SQLite's
   online backup (consistent while the projector writes, `quick_check`ed)
   and shipped every day, tag `av2-meta`. It can be rebuilt from the v1
   export + the archive, but that takes hours; the copy is the fast path.
5. The one-time v1 CSV export the projection was imported from
   (`AV2_V1_EXPORT`, projection.md 7) shipped once, tags `av2-v1-export` and
   `av2-keep` (again only if its listing changes), so the history v1 kept
   survives after v1's own backups age out. Keep it on disk until v1 is
   retired.
6. Local copies beyond `AV2_BACKUP_KEEP` (2) are deleted, oldest first.
   With `AV2_BACKUP_PRUNE_FIRST=1` the old copies go before the new one is
   taken, so the disk never holds KEEP+1 copies (16-Dec-2026).

**No local copy (`AV2_BACKUP_KEEP=0`, production since 17-Dec-2026).** The
copy lives on the Storage Box only. The graph copy is shipped every day;
once restic has it, its `graph/` and `log/` are deleted, and only then is
`meta.sqlite` copied, shipped and deleted. The disk therefore holds at most
the larger of the two (the graph, ~125G on 17-Dec) for a few hours a night,
and nothing during the day. The newest `graph-<stamp>/` keeps only
`backup.json`, and `backup/.last-ok` is touched when the run succeeds
(monitoring reads it). If a ship fails the script stops with the local
copy still in place. `KEEP=0` with `--no-restic` is refused. Restore then
always goes through `restic restore` (section 7).

**Retention of the graph and meta snapshots.** Their path is new every day
(`graph-<stamp>/`), and `offsite_backup.sh`'s `forget` groups by host and
paths, so on its own it would keep every one of them. `backup.sh` therefore
runs `forget --tag av2-graph|av2-meta --group-by host,tags` after each ship
with `AV2_RESTIC_GRAPH_KEEP` (`--keep-daily 3 --keep-weekly 2`) and
`AV2_RESTIC_META_KEEP` (`--keep-daily 7 --keep-weekly 4`), without
`--prune`; the daily `offsite_backup.sh` prune frees the data. A failed
`forget` (lock held) is logged and left for the next night.

restic is production's: `/root/restic_env.sh` (repository on the Storage
Box over SFTP port 23, password file in `/root/.config/restic`, the same
`--limit-upload 60000` as `offsite_backup.sh`). Retention needs nothing new:
`offsite_backup.sh` runs `forget --prune --keep-daily 7 --keep-weekly 4`
over the whole repository every day, grouped by host and paths, so the v2
snapshots get 7 daily + 4 weekly. `keep-daily` keeps the newest snapshot of each
group, so the single v1-export snapshot is never forgotten; to make that explicit,
add `--keep-tag av2-keep` to that `forget` line (a change to production's
script, not made here). Add `/etc/atomicdb-v2` to
`offsite_backup.sh`'s path list at install time (it already ships
`/etc/systemd/system` and `/etc/nginx`).

Sizes at today's shape (plan 3.2): graph files ~63 B a position, ~13 GB at
200M positions, so a local copy is ~13 GB plus up to 256 MB of log; the
archive grows by the facts only (searches ~1.3 kB raw each, zstd).

**Disaster with no graph copy** (plan 3.5): rebuild by replaying the facts
of `archive/` + `log/` through the rules (`av2-replay facts --log DIR --out
NEW`). Today that tool feeds the facts through the `LogOnly` placeholder;
it becomes the real rebuild when the batch pipeline replays facts (the
recascade path of the plan). Until then a graph copy is the restore path.

## 7. Restore and the restore drill

Restore, by hand:

```
systemctl stop atomicdb-v2
mv /var/lib/atomicdb-v2/db /var/lib/atomicdb-v2/db.broken
cp -a /var/lib/atomicdb-v2/backup/graph-<stamp> /var/lib/atomicdb-v2/db   # or restic restore
# keep the facts: the archive of the broken store is the system of record
cp -an /var/lib/atomicdb-v2/db.broken/archive/. /var/lib/atomicdb-v2/db/archive/ 2>/dev/null || true
/opt/atomicdb-v2/current/bin/av2-ops restore-verify --db /var/lib/atomicdb-v2/db --structure
chown -R atomicdb-v2: /var/lib/atomicdb-v2/db
systemctl start atomicdb-v2
```

What the copy does not hold (batches after its log) is lost from the
graph; those batches' facts are in the broken store's `log/` if it is
readable (`av2-replay dump --log db.broken/log --from <copy's last_seq>`).

`restore-drill.sh --from restic` (monthly timer) or `--from DIR`:

1. restores the newest `av2-graph` and `av2-archive` snapshots into a
   scratch directory (refuses without 1.2x the restore size free);
2. `av2-ops restore-verify --db COPY --expect-seq <backup.json
   checkpoint_seq> --structure [--digest]`: opens the copy (recovery
   replays its log), scrubs the page checksums against the manifest, walks
   every edge and parent, checks `last_seq` against the checkpoint the
   backup recorded;
3. checks that the archive and the copy's log meet (archive starts at the
   first frame, no gap before the copy's first log frame): the facts alone
   would rebuild everything;
4. checks the live service is not behind the copy (`/status`);
5. checks the `meta.sqlite` copy (restored with the graph copy, or the newest
   `av2-meta` snapshot) with SQLite's `quick_check`;
6. appends one JSON verdict to `drills/drills.jsonl`, deletes the scratch.

`av2-ops restore-verify` exits 1 on any problem; its report gives the
recovery numbers (`frames_replayed`, `torn_tail_bytes`, `recovery_ms`), the
scrub counts and, with `--digest`, a hash of the whole logical content
(equal digests = equal graphs; tested: a copy taken after the last commit
has the original's digest).

## 8. Cut-over

Plan 8.5. Preconditions (all checked by `cutover.sh`'s preflight, which is
also its dry run):

- the store loaded from a restored backup and checked (plan 8.1-8.3);
- v2 following v1 and seconds behind: `atomicdb-v2-follow` active (plan 7.4,`av2-follow`), its cursor in the store's log (`av2-ops follow-cursor --store`); the script refuses without a cursor unless `--no-follow-check` (rehearsals only);
- `atomicdb-v2` NOT running (the follower owns the store), `atomicdb-v2-web` active, the listener answering, av2-web answering `/atomicdb/`;
- nginx mode `v1`, `nginx -t` clean, a graph copy younger than 26 h;
- **disk**: free space of at least twice the graph plus 10 GB. A checkpoint
  keeps every log segment written since the previous one (up to
  `ckpt_bytes`, 256 MB) and writes the archive; a key-map compaction writes a
  new arena beside the old one; graph files grow in 1 GiB steps; a backup
  copies the whole graph (`/status.graph_bytes`);
- **memory**: the writer's budget is `MemoryHigh=24G` (`AV2_MEM_CAP_GB`),
  with ~14 GB taken from the start and ~0.5 GB more a day as measured on the
  box; the preflight reads the follower's `MemoryCurrent` and refuses with
  less than `AV2_MEM_MIN_DAYS` (30) days of headroom at that rate (raise the
  cap, or plan the next box, first);
- not in the pg_dump window (04:30-07:15 UTC) nor in minutes :02-:08;
- the owner's go (plan 9, phase 6), and the API changes announced on
  Discord (decisions listed in api-contract.md 10);
- **the projection's bulk** (`projection-import.sh status`): v1's task
  history, events, provenance, notifications, names, campaigns and Alice
  games exported from the live v1 and imported into the staged
  `meta.import.sqlite`, at most 12 h old (projection.md 7.1). Run it hours
  before, outside 04:30-07:15:
  `deploy/scripts/projection-import.sh bulk` (asks "yes"). Without it the
  writer starts with empty leaderboards, history and notices; `--no-projection`
  accepts that explicitly.

```
deploy/scripts/projection-import.sh bulk  # hours before: the live v1, read-only snapshot
deploy/scripts/cutover.sh                 # preflight only
deploy/scripts/cutover.sh --execute       # asks "yes"; --yes for unattended
```

| Step | What | Expected time |
|---|---|---|
| 0 | projection, **before the pause**: `projection-import.sh refresh-until` (the delta of step 5b on the live v1, committed; repeated until one takes under a minute) | one refresh: ~N x 3.5 min after a bulk N hours old, then under a minute (projection.md 7.1); before the pause |
| 1 | nginx -> `maint-v1`: reads on v1, writes 503 | seconds |
| 2 | v1's other writers stop (`V1_OTHER_WRITERS`: selector, planner, the timers that write), then v1 drains: open `IngestJob`s and `PropagationSeed`s to 0, its ingest units and drainer still running | the queue's tail: the baseline's p99 is ~30 s |
| 3 | the ingest units and the drainer stop (`V1_INGEST_UNITS`); which units were active is recorded | seconds |
| 4 | v1's marks: max ids of `ingestjob`, `analysistask`, `edge`, `dbevent` (primary-key reads) | ms |
| 5 | the follower's cursor (`av2-ops follow-cursor`: `edge`, `job`, `event`) reaches the marks | seconds (it polls every 2 s) |
| 5b | projection, **in the pause**: `projection-import.sh delta --seq <follower's last_seq>` (rows changed since step 0, v1's exact counts) into the staged file in one transaction, then `install` as `AV2_META` (the old file to `cutover/meta-before-*`), before the writer starts; a failure aborts like steps 2-6 | ~30-60 s: delta export ~11 s measured on production for a 5-minute window, import ~20-40 s |
| 6 | the follower stops, `atomicdb-v2` starts on the same store (recovery: well under a second), then the record `cutover/cutover-<stamp>.json` (+ `latest.json`): v2's `last_seq` (the rollback's starting point: the follower's frames, whose `SearchLanded` facts carry v1's job payloads, are all before it), the marks, the units | seconds |
| 6a | v1's queue (docs/queue.md 15): `v1-queue-export.sh` (read-only; one sequential scan of `atomicdb_analysistask`, ~3.5 GB), `av2-queue-import --dry-run` then the import into the stopped store (`Delta::Reset` + v1's rows, verified through the restart load), v1's live PENDING/LEASED counts compared with the imported ones (abort if different); files in `cutover/queue-<stamp>/`. Needs `<store>/v1prio.col` (preflight) | the export's scan (tens of seconds) + a few seconds
| 7 | nginx -> `v2`, checked through nginx | seconds |
| 8 | `av2-compat replay --mode live --rate 2 --limit 60` against the public host; first worker inputs on v2 within 10 min; then `projection-import.sh check` (v1 frozen: its event, provenance and first-request counts against the import; a difference is a warning, pages only) | minutes |

A failure in steps 2-6 aborts by itself: nginx back to `v1`, the stopped
units started again (and, if the writer had started, the writer stopped and
the follower started again). After step 7 the way back is the rollback. Gunicorn
keeps running throughout: it serves OpenBench and accounts.

Known gap of the follower (retired at the 30-Nov cut-over, not fixed): `mirror.rs` copies v1's new edges into a parent v2 already holds but never re-reads that parent's row, so v1's `expanded = t` set without a search landing on the parent (a request that expands an unsearched node) never reached v2; 11 positions were left unexpanded (partial coverage kept their own eval) and were repaired on 30-Nov through `request-children` (`Door::Complete`, EXP-1.2), record in `/root/repair-expanded-1130/` on the box. A follower run again must re-read `expanded` of the parents of each poll's edges.

The same blind spot left other v1 writes to held positions out of v2 (child closures from a parent's mate line, shorter mate distances, and the searches that landed between the dump's snapshot and the follower's first job, 04:38-04:44 on 30-Nov). The one-off repair is `POST /admin/reconcile?file=NAME&mark=SEQ[&dry=1][&chunk=N]` on the service listener (loopback only, `crates/av2-server/src/reconcile.rs`): files of v1 rows (`COPY` text in `reconcile::COLS` order) under `<home>/reconcile/`; each row goes onto its position only if v2 has not written it since `mark` (the cut-over's seq) and it differs, never as a downgrade (v2 closed and v1 open, or the other way round, is left alone), `expanded` only with an edge for every legal move; then the climb from every position written. `dry=1` classifies without writing. Scripts and logs of the 30-Nov run: `/root/reconcile-1130/` on the box.

## 9. Observability

- **Prometheus**: `/metrics` (section 3). Confirmed served and scraped in
  the tests (`crates/av2-server/tests/service.rs`, `ops.rs`).
- **Perf sink, v1-compatible** (`--perf-dir`, `perf.rs`): v1's baseline
  writes `job` and `drain` lines into `/var/lib/atomicdb-perf/events-*.jsonl`
  and its report computes the tables of docs/atomicdb/v2-baseline.md from
  them. v2 appends the same kinds to the same files, `"src":"v2"`:
  - `job` per search submit (inputs the service's classifier counts:
    `Service::start_classified`; queue inputs such as leases are not jobs):
    `ms` submit to visible, `created_t`, `visible_t`, a negative `job` id
    (`-(seq*65536+index)`, never a v1 `IngestJob` id);
  - `drain` per batch: `ms` (batch start to acknowledgement), `climb_ms`
    (the rules' compute: in v2 landing and climb are one batch), `settled`,
    `commit_t`, `jobs`, plus `inputs`, `fsync_ms`, `apply_ms`, `seq`;
  - `av2_sample` once a minute: positions, graph/log/archive bytes, bytes per
    position, queue depth, last seq.
  `deploy/perf/av2_perf_report.py` runs v1's own `atomicdb_perf_report.py`
  over any window: v1 jobs get their times from Postgres as before, v2 jobs
  from their events, so "searches applied per second", "submit to own
  result visible", "submit to climbed", "climb batch latency" and "landings
  per batch" are the same numbers computed by the same code; CPU/RAM by
  unit and HTTP latency by route class come unchanged from v1's sampler and
  the nginx timing log. A last table gives v2's store numbers.
- **explain** (plan 3.6; `explain.rs`): `GET /explain?key=<64 hex>` (or a
  24-hex fingerprint, or `id=N`) returns the position's current values
  (v1 column names: status, closure, proof, eval, backed value and move,
  best move, plies, mate distance, slack, flags, version; the ext record;
  edges and parents) and **the batch that produced them**: the record's
  `version` is the sequence number of the last batch that wrote its core,
  so the frame is found by reading one segment (`log/` or `archive/`,
  named by first sequence number); every fact of that batch is listed with
  `mentions: true` on those that name the position. `history=1` walks the
  whole log and archive for every fact naming it (bounded by `limit`). The
  values are read in one consistent snapshot, the segments after it, so a
  long history walk never blocks or repeats under the writer. On a stopped
  store or a backup copy: `av2-ops explain --db DIR --key HEX [--history]`.
  Limit: a batch that wrote only the ext record (no core write) does not
  move `version`; `history` shows it. Cost: one segment read for the batch
  (up to 64 MB; 2.2 s cold on the tower), the whole log and archive for
  `history` (section 12).

## 10. Rollback

Plan 8.6: v2's log holds every raw payload it accepted; switching nginx
back and feeding those payloads into v1's `IngestJob` queue brings v1 up to
date with its own code.

```
deploy/scripts/rollback.sh --record /var/lib/atomicdb-v2/cutover/latest.json            # checks
deploy/scripts/rollback.sh --record /var/lib/atomicdb-v2/cutover/latest.json --execute  # [--inline]
```

1. nginx -> `maint-v2` (reads on v2, writes 503).
2. v2 finishes its queue (`/status.queue_depth` 0) and stops.
3. `av2-ops rollback-export --store $AV2_DB --after-seq <record v2_seq> --out
   payloads.jsonl --others not-replayed.jsonl`: every `SearchLanded` after
   the cut-over, in commit order, with the submit body, account, machine,
   task, position key and FEN (from the graph), and the task's
   `RequestQueued` fact when v2 created the task.
4. v1's ingest units start.
5. `manage.py atomicdb_v2_replay payloads.jsonl --v1-max-task-id <record
   v1_marks.analysistask>`: per line, in one transaction, what
   `views.api_submit` writes for the same form: the task claimed
   (`COMPLETED`, machine, completion time = v2's receipt time, nodes,
   elapsed, account, engine, net), the `IngestJob` with `api_submit`'s exact
   payload (same parsing and clamps, imported constants), the machine's
   `WorkerPing` counters. The ingest units apply the jobs in id order = v2's
   order, with v1's code (`--inline` applies each one in the command).
   - A task id up to the cut-over's max is v1's row, claimed. A larger id
     is v2's: never looked up (v1's sequence reuses those numbers), a new
     row is created of the kind its `RequestQueued` says (source, arm,
     requester, route, budget, MultiPV), at the position's next generation.
   - A position only v2 had appears in v1 when the job expanding its parent
     is applied: the command waits for v1's queue to drain and looks again;
     still missing, it is created from its FEN by
     `ingest.get_or_create_position`.
   - Idempotent: a state file records every line done; a `COMPLETED` v1 task
     is a duplicate (as `api_submit` answers `dup`); a v2 task whose row
     already exists (same position, account, machine, nodes, completion
     time) is a duplicate. Rerunning the same command retries what failed.
   - A form `api_submit` would have refused (malformed lines, bad `tb_wdl`)
     is reported `malformed` and skipped.
6. v1 drains; 7. nginx -> `v1`, checked; 8. v1's other units start,
   `atomicdb-v2-web` stops; `rollback-<stamp>/rollback.json` sums it up.

**Contract with v2's submit handler** (not written yet; phase 4): for the
rollback to work, the `SearchLanded` fact must carry in `payload` the
submit's form fields as a JSON object of strings (`task_id`, `lines`,
`nodes`, `elapsed`, `machine`, `engine_sha`, `net_sha`, `tb_wdl`, `tb_dtz`,
`searchmoves`), **without** `password` and `lease_token`, and fill
`account` with the authenticated user and `received_unix_ms` with the
receipt time. A payload whose `lines` is already a list is not handled
(it would be v1's job format, not a form); the export of such a fact would
be reported `malformed`.

**What the rollback does not carry back** (counted in `export.json`, kept
verbatim in `not-replayed.jsonl`): requests and queue actions made on v2
(`request_queued` for tasks that never landed, `request_changed`), lease
events, explorer clicks that created positions (`edges_added` with origin
`click`), proofs v2 accepted from SOLVE submits, opaque facts (votes,
names...). Leases held when v2 stops are lost as at any restart: the
workers' submits for them get `stale-lease`/`not-leased` from v1 and the
tasks are leased again. Searches and the closures they cause are the bulk
of the work and are replayed; the rest is listed for the owner.

**Searches on positions already closed** (EXP-2.7): the writer logs their
`SearchLanded` fact too (nothing is written to the graph), so the rollback
replays them; v1 applies such a job as it applies a submit on a closed
position (task COMPLETED, job DONE, credit; test
`test_a_search_on_an_already_closed_position_is_replayed`).

## 11. Rehearsal

Local, on the tower (`deploy/rehearsal/rehearse.ps1 -Work <scratch>
-V1Report <spell-runner Scripts/atomicdb_perf_report.py>`): a local v1
(fresh SQLite, `manage.py runserver`, v1's `process_ingest_queue`) and a
small v2 store, ten steps, a JSON report. What is real and what is
simulated is in the script's header: the worker submits v2 accepted after
the cut-over are written into the store with `av2-ops inject` because v2's
worker protocol does not exist yet; nginx is tested by `check.sh` in CI.
Results of the run of 28-Nov are in section 12.

On production, before the real cut-over (owner's go for each):

1. `install.sh` (no `--site`), then `install.sh --site` at a quiet hour:
   mode `v1` must change nothing but the `X-AtomicDB-Backend` header
   (check: `av2-compat replay --mode live --rate 2` against the public host
   before and after, identical verdicts).
2. Load a store from a restored backup into a scratch directory, start the
   writer on it with another `--listen` port, run `backup.sh --no-restic`
   and `restore-drill.sh --from <copy>`.
3. `switch-nginx.sh maint-v1` for a minute and back to `v1` (workers see
   503 and retry; measure their recovery in the perf events).
4. `cutover.sh` dry run until clean (needs the follower).
5. The rollback drill: after a real cut-over, `rollback.sh --execute` in
   the first hours, while v1 is warm; or on a staging copy.

### 11.1 Rehearsal on the box (`deploy/rehearsal/onbox.sh`)

On production itself, without touching v1 or nginx; it also prepares the
cut-over's store for real (the store it loads and follows is the store the
writer opens on the day):

| Step | What | Safety |
|---|---|---|
| `fetch` | newest `pgdump` snapshot -> `$AV2_HOME/rehearsal/atomicdb-pg.dump` (`restic --no-lock dump`, size and `PGDMP` checked) | 1 GB cap, nice 19, idle I/O; needs the dump + 60 GB free |
| `load` | `av2-load --pgdump` into `$AV2_DB` (refuses a non-empty store), `av2-check --pgdump --sample-ppm 1000` | 20 GB / 8 GB caps, idle I/O |
| `perf` | `av2-perf` on an online copy: backup time at full scale, explorer read latency (1 and 8 readers, with a writer at full speed), recovery; copy deleted | 16 GB cap |
| `follow` | `atomicdb-v2-follow` (hybrid, `--host local`: psql through sudo, no ssh) from the dump's ids, until fewer than 100 ids behind | the unit's own caps (MemoryHigh 24 GB) |
| `backup` | `backup.sh --no-restic` (the follower's listener takes the copy), `restore-drill.sh --from` it | as in production |
| `cutover` | `cutover.sh --rehearsal`: v1's marks (read-only), follower to the marks, follower stops, store handed to the writer's user, writer starts on it, record `cutover-rehearsal-*.json`, `/status`, writer stops, follower starts again | v1 and nginx untouched |
| `rollback` | `rollback.sh --dry-run` from a seq before the rehearsal: export from the log files only (`--no-graph`, safe beside the follower), v1's replay `--dry-run` (lookups only); the follower's own landings, already in v1, must all be `duplicate` | read-only |

**v1 comes first.** `onbox.sh guard` (first step of `all`) starts
`v1_guard.py` as a transient unit (10 h, single instance): every minute it
compares the median request time of v1's explorer pages and worker lease
(nginx's timing log, v1's own route classes) with the median of the hour
before; if either stays above 2x for 5 minutes (at least 20 requests a
minute) it stops the rehearsal's units (the follower, the load, check and perf
scopes), writes `PAUSED` with the reason and exits; every step then refuses
to run until a person removes `PAUSED`.  The heavy steps run in named scopes
with `IOWeight=10` and a CPU quota; the follower gets a rehearsal drop-in
(`MemoryHigh=12G`, `MemoryMax=16G`, `IOWeight=10`, `CPUQuota=400%`,
nice 10) removed by `onbox.sh cleanup`.

Every step refuses 04:30-07:15 UTC; `onbox.sh status` shows where things are;
`onbox.sh cleanup` deletes the dump file.  The follower then keeps running as
the on-box shadow until the cut-over.

### 11.2 Preparers on Linux

The preparer pool (stage (a) outside the writer) was measured on the tower
(`docs/landing.md` 7, `docs/proofs-perf.md`): Windows' heap and the C++
library's locale lock limited it to 4-6 threads.  On the static musl build
the C++ library allocates through musl's malloc whatever Rust uses, so the
`perf-bins` job builds the two benchmarks (`proof_threads`, `prepare_threads`)
with musl's malloc, mimalloc for Rust, and mimalloc overriding malloc for the
whole binary (`--features mimalloc-override`), measured on production at
4/6/8/12 threads (29-Nov-2026, 15:52 UTC, load average 12-22 from v1):

| Allocator | landings prepared/s, 1 / 4 / 6 / 8 / 12 threads | proof steps/s, 1 / 4 / 6 / 8 / 12 threads | peak RSS |
|---|---|---|---:|
| musl malloc | 1,609 / 1,627 / 1,537 / 1,313 / 1,272 | 45,776 / 40,973 / 32,276 / 32,853 / 30,753 | 96 MB |
| mimalloc, Rust only | 1,165 / 1,415 / 1,164 / 1,073 / 1,432 | 41,142 / 47,101 / 53,363 / 39,052 / 44,975 | 119 MB |
| **mimalloc for the whole binary** | **4,129 / 10,623 / 12,756 / 13,013 / 11,277** | **83,249 / 262,350 / 411,152 / 384,849 / 440,923** | 126 MB |

- On musl the C++ library's allocations serialise every preparer (system
  time above user time; the threads wait for musl's malloc lock).  Mimalloc
  as Rust's allocator alone changes nothing: the C++ side still uses musl.
- With mimalloc replacing malloc everywhere: 2.6x faster on one thread,
  3.1x the preparation and 4.9x the proofs at 6 threads.
- **Decisions taken here**: `av2-server` and `av2-follow` are built with
  `--features av2-server/mimalloc-override` in the release (CI fails if
  `mi_malloc` is missing from either binary); the preparer pool is 6 threads
  on production's 12 (`AV2_FOLLOW_ARGS`, and the writer's preparers when it
  takes the worker protocol).  Production's need (`fullscale.md` 10, about
  130,000 proof steps/s) is met by 4 threads with room to spare.

**fsync and group commit on production's disk** (installed release
7723cbb, 29-Nov 15:44 UTC, scratch store, load average 15-21):

| Clients | inputs/s | mean batch | fsync mean | submit-to-visible mean |
|---:|---:|---:|---:|---:|
| 1 | 98 | 1 | 9.1 ms | 10.2 ms |
| 16 | 682 | 8 | 10.2 ms | 23.3 ms |
| 64 | 1,780 | 32 | 12.8 ms | 35.8 ms |
| 64, real batch pipeline | 1,547 | 32 | 12.2 ms | 41.2 ms |

Production's peak is about 13 searches a second: more than 100x headroom.
## 12. Results

**Rehearsal of 28-Nov-2026 on the tower** (`rehearse.ps1`, all ten steps
passed):

- v1: fresh SQLite, root expanded, two AUTO tasks, leased by two worker
  machines through v1's own `api/lease`.
- v2: store with the same three positions; `av2-server` with
  `--backup-root --perf-dir`; `POST /admin/backup` while running (0.14 s);
  `/status` reported `last_seq 3` from the start; `explain` of A pointed at
  batch 2 with the one fact naming it.
- Cut-over record: v2 seq 3, v1 max task id 2. After it, v2 "accepted"
  (`av2-ops inject`) the searches of both v1 tasks, a USER request + search
  on A1 (a child of A that v1 only creates when it applies A's search; not
  in the v2 store, so exported without FEN), a v2 task on X (a position
  only v2 had) and a lease event.
- Restore drill on the backup copy: `ok`, recovery 46 ms.
- Rollback: export 4 searches (2 with their request), 4 facts reported as
  not replayed (2 `request_queued`, 1 `position_created`, 1 `lease_event`);
  replay into v1 with v1's `process_ingest_queue` running: 4 `replayed`,
  exit 0, 39 s (it waited for A's job to be applied before A1's line, as
  designed). v1 afterwards: tasks 1-4 `COMPLETED` (3 and 4 new rows, 3 with
  `source USER`), jobs 1-4 `DONE` with 0 failed attempts, A, B, A1 and X
  searched and expanded (visits 1, nodes 900k/800k/7M/500k), and v1's
  public `api/query` answering them (A: 20 moves, A1: 19, X: 6).
- Rerun of the replay: `already-done 4`, nothing written.
- Perf: a 5 s `av2-server` bench (16 clients, 16 ms simulated fsync)
  wrote v1-format events; v1's own `atomicdb_perf_report.py` (through
  `av2_perf_report.py`) produced its tables from them: 2,096 searches,
  34.9 a second over the busy minute, submit to visible p50 38 ms / p99
  46 ms, 262 batches of up to 15.

**Online backup under load** (tower, `av2-server` bench, 64 clients, 16 ms
simulated fsync, stub landings, 870k positions at the end): a backup taken
10 s into a 20 s run took 1.24 s (85 MB of graph, one 64 MB log segment)
and the run's throughput was 1,507 inputs/s against 1,523 without it (-1%),
submit-to-visible mean 42.4 ms against 42.0 ms. `restore-verify` on the
copy: checkpoint 465, recovered to seq 518 (53 frames, 10.7 MB replayed)
in 0.53 s, 479,603 positions, structure clean. Note that a copy holds the
log segments whole (64 MB preallocated each).

**explain** on that store: 2.2 s for the first call (it reads one 64 MB
log segment cold); a `history=1` walk over all 944 frames (128 MB of log,
warm) 0.29 s. `/status` ~1 ms.

**Release build**: pure-Rust binaries cross-compiled to musl on the tower
with `rust-lld` in 3 min (`-j 6`): `av2-server` 23.9 MB, `av2-ops` 10.8 MB,
`av2-replay` 8.7 MB, `av2-load` 8.1 MB (release profile with line tables).
The full artifact (with `av2-web` and `av2-compat`, which need a musl C
compiler) is built by CI.

**Tests**: `cargo test -p av2-server -p av2-ops` (perf lines, civil
dates, status/explain/backup/perf end to end with a backup taken while 120
landings commit, admin refusals, `/status` from the start, rollback export
order and bounds, verify of a backup copy with equal digests); `manage.py
test atomicdb.test_v2_rollback_replay` (7 tests: the replayed job equals
the job `api_submit` writes for the same form; odd values parsed like the
view; idempotence; v2 tasks; positions from FEN; `--inline` applies with
v1's code; the required max task id). CI adds the nginx test, shellcheck
and `systemd-analyze verify`.

## 13. Production's nightly dump (proposal, not applied)

Read-only findings of 29-Nov-2026 (`/root/backup_dbs.sh`,
`/root/pgdump_to_restic.sh`, their logs):

- The streamed `pg_dump --format=custom atomicdb | restic backup --stdin`
  ran 04:40:33 to 08:18:01: **38.2 GB in 3 h 37 min, 2.9 MB/s**, past the
  07:15 off-site run (which waits for it up to 3 h). The database is 255 GB.
- `--format=custom` compresses with zlib at its default level on **one
  core**; restic then tries to compress already-compressed data. The box has
  12 threads, the restic repository is format **version 2** (compression
  supported), and `zstd` is installed; `pg_dump` is 16.15 (zstd support in
  the custom format).
- **Today's off-site backup failed**: `offsite_backup.log` ends with
  "repository is already locked by PID 1244007 ... lock was created at
  2026-11-29 08:18:13". 08:18 is the dump's verification step
  (`R dump SNAP /atomicdb-pg.dump | head -c 256MiB | pg_restore --list`):
  `head` closes the pipe after 256 MiB and the `restic dump` still holding its
  lock outlived the check, so the 07:15 run (started at 08:18 when the flock
  freed) found the repository locked.

Proposal, in order (each needs the owner's go; measure 1 first):

1. **Measure** at a quiet hour, idle I/O, read-only:
   `pg_dump -Fc -Z0 atomicdb | pv -a > /dev/null` (how fast Postgres can
   stream when nothing compresses) and the same with `-Z zstd:1`. This says
   whether the night is CPU-bound (zlib on one core, likely) or bound by
   md2, which is 85% busy on average.
2. **`pg_dump -Fc -Z0` + restic's compression** (`restic backup --stdin
   --compression auto`): zstd on several cores inside restic, and, because
   the stream is no longer compressed, restic's content-defined chunking
   deduplicates it against last night's dump, so only changed chunks go to
   the Storage Box (today every night uploads all 38 GB). The TOC check, the
   size guard (restore size becomes the raw size: the first night passes the
   90% guard trivially, later nights compare like with like) and `restic dump |
   pg_restore` restores keep working unchanged. Drop-in change: one argument
   in `backup_dbs.sh` (`--format=custom` -> `--format=custom --compress=0`)
   and `--compression auto` in `pgdump_to_restic.sh`.
   Smaller step if 2 is not wanted: `--compress=zstd:1` (several times faster
   than zlib-6 on one core, no cross-night deduplication).
3. **The lock**: two small changes. In `pgdump_to_restic.sh`, read the first
   256 MiB of the archive into a file (`timeout 600 R dump SNAP FILE | head
   -c 268435456 > "$work/head.dump"`, then `pg_restore --list` on that file)
   so the check cannot leave a `restic dump` behind holding the lock. In
   `offsite_backup.sh`, run `R unlock` first (it removes only stale locks:
   those of processes that no longer exist on this host) and retry the
   `restic backup` once after 10 minutes on "repository is already locked".4. Not proposed: `--format=directory -j N` (parallel, but needs the local
   dump space that disk1128 freed).

## 14. Community announcement (draft for the owner)

For the owner to edit and post (Discord #announcements of the AtomicDB
category; API changes are announced before they ship, as agreed after #222).
Nothing here is posted by an agent.

> **AtomicDB moves house on Tuesday**
>
> On Tuesday 1 December, during the day (UTC), AtomicDB switches from its old
> Django + Postgres backend to v2: one Rust service built for this tree and
> nothing else.
>
> - **A few minutes of maintenance.** Workers get a "maintenance" answer and
>   retry on their own; the explorer and the API keep answering. Don't restart
>   anything.
> - **Same URLs, same API, same worker.** No update needed, with one exception:
>   worker builds older than July (no lease tokens) are asked to update.
> - **Faster.** The explorer reads the tree from memory instead of asking a
>   database twenty questions per page.
>
> If a number moved or a page looks wrong afterwards, post the position link in
> #bugs. The old house stays standing for four weeks and every result sent to
> the new one can be replayed into it, so nothing you compute is lost either
> way.
>
> The House always wins. It just moved to a bigger building.

## 15. Scheduled maintenance (v1's timers and cron, inside the writer)

v1 ran four maintenance commands on timers and cron; v2 runs the same work
inside `av2-server` (`crates/av2-server/src/maintenance/`), each job on its
own thread, its reads on the store's reader and its writes as bounded writer
inputs (`PipelineInput::Maint`).  Between two inputs a job rests at least as
long as the last one took (maintenance holds the writer at most half the
time), no job starts an input while `POST /admin/backup` is copying the store,
and a run never overlaps itself (v1: advisory lock, `flock`).

| Job | v1 | v2 default | Flags |
|---|---|---|---|
| `sweep_stale_backed` (BKD-12.2) | `atomicdb-backed-sweep.timer`: 10 min after boot, then every 15 min | on, same cadence | `--no-maint-sweep`, `--maint-sweep-every-secs 900`, `--maint-sweep-first-secs 600`, `--maint-sweep-dry-run` |
| `recertify_mates` (CMD-2) | root's crontab, 03:10 UTC, `flock` | on, 03:10 UTC | `--no-maint-recertify`, `--maint-recertify-at HH:MM`, `--maint-recertify-budget N`, `--maint-recertify-limit N`, `--maint-recertify-include-missing`, `--maint-recertify-revoke-unwitnessed` |
| `backfill_reachable` (POS-5.1) | `atomicdb-backfill-reachable.timer`, 03:30 UTC, stopped since 5-Oct-2026 | off | `--maint-reachable`, `--maint-reachable-at HH:MM` |
| `recascade_backed --chunk 2000` (BKD-12.3) | `atomicdb-recascade.timer`, 04:30 UTC, stopped since 5-Oct-2026 | off | `--maint-recascade`, `--maint-recascade-at HH:MM` |
| `backlog_refill` (Q-10: `atomicdb_backlog tier-clear-wins`, `load-clear-wins`, `scan-shallow`, `load-deep-wins`) | run by hand | off | `--maint-backlog`, `--maint-backlog-every-secs 3600`, `--maint-backlog-first-secs 900`, `--maint-backlog-max-writes 50000`, `--maint-backlog-scan-steps 5000`, `--maint-backlog-quiet 04:30-07:15` (or `off`), `--maint-backlog-below-mate`, `--maint-backlog-held-every-secs 86400` (0 = off: the walk of the `held-replies` list, `av2_queue::held`, millions of positions in short reads), `--maint-backlog-main-every-secs 0` (0 = off: the walk of the `main-lines` list, `av2_queue::main_lines`) |

After a change of a value rule, the rows known to be wrong need not wait for the
sweep's weekly rotation: write their keys (hex, one per line) to
`<db>/recheck.keys`, owned by the service's user. Each run checks up to 1,500 of
them and repairs the stale ones for up to 10 minutes in all (the settle
included), with the writer busy about half of that; the change and cut valves are
off while the file is there. It goes away when it is done; remove it to stop. The
`BACKED_SWEEP` receipt says `recheck: {keys, known, left}`.

`--no-maint` turns every job off; a run with `--bench-secs` starts none.

Clear-wins re-searches (the sweep16 arm, `ATOMICDB_SWEEP16_SHARE`, 0.14 by
default) run only when no user request is waiting (community poll,
3-Dec-2026): a lease that could serve a user request always gets the request,
and the share applies only to the leases that could not.  The other backlog
arms, and the rows people adopt from any backlog, are unchanged
(`docs/queue.md` §9).
Each job has its own thread: no job waits for another, so a sweep running back to back never delays a daily job.  `maint-runs.json` next to the store records when each job last started and finished a run.  A daily slot the process missed, or a daily run a restart cut short (1-Dec-2026: `recertify_mates` started at 03:10 and the 05:15 restart cut it short), is caught up once, 5 minutes after the next start (systemd's `Persistent=true`).  A job with no record yet waits for its slot.  The journal says `maintenance <job>: started` at the start of every run, and `recertify_mates` logs its progress every 20,000 witnesses.
The jobs read their history from the projection's `db_event` (`--meta`): the
sweep's last `BACKED_SWEEP` receipt (cursors and pending keys, v1's events
included), the `BACKED_GUARD` frontiers since it, the `MATE_RECERTIFIED`
budgets of a key.  Without `--meta` the history is the process's own.

The sweep's receipt hands two lists to the next run (7-Dec-2026): `pending`,
keys to check again, and `pending_guard`, the continuations of cut ascents a
valve (`max-changes`, `max-cut`, `max-seconds`, a stop) held back, by the
generation of their cut.  They go on with the `BACKED_GUARD` feed, so
`max_generation` (2) still ends a cascade carried from run to run; before,
they came back as plain pending keys, were checked and relaunched as
generation 1, and the cascade climbed for ever (`pending_in` 2,000 and the
`max-changes` valve every run since 4-Dec).  `pending_over_generation`
counts the keys left to the rotation instead: carried ones at or above
`max_generation`, and, once, the `pending` keys of a receipt written before
`pending_guard` (their generation is unknown).  The check decides a level
with the same `RulesConfig` as the repair ascents (`early_loop_echo` off
since 1-Dec), so what it finds stale, and the number it reports as decided,
is what the repair writes.  Neither changes a value the repair writes.

What each run writes: the sweep, one `BACKED_SWEEP` event and backed rows
(`open_only` ascents of at most 50 confirmed keys, or 2,000 frontier keys);
`recertify_mates`, the proof column, `MATE_RECERTIFIED` /
`MATE_PROOF_DISPUTED` / `CLOSURE_REVOKED` and the cascade of what it proves;
`backfill_reachable`, the `reachable` flag in batches of 4,096 ids;
`recascade_backed`, backed rows, 2,000 seeds per ascent.  Each run logs one
line (`journalctl -u atomicdb-v2 | grep maintenance`), and `/metrics` has
`av2_maint_{runs,failures,inputs,written,checked}_total`,
`av2_maint_writer_seconds_total`, `av2_maint_running`,
`av2_maint_last_start_seconds` and `av2_maint_last_duration_seconds`, all with
`job="..."`.

`backlog_refill` (`maintenance/backlog.rs`, `av2_queue::backlog_refill`) refills the community backlogs with v1's loaders: each run tiers every open and held clear win (held rows that climbed to the floor are opened), loads the +16 sweep's list once per build, then walks the completed searches for the shallow and deep-wins lists in laps (the first lap from the newest task down to 0, each later one down to where the previous lap began), loading the shallow finds per step and the deep finds, highest value first, when a lap ends.  The cursors are in `backlog-refill.json` next to the store.  Reads are on the store's reader over a copy of the queue (needs `--api`) and the task history (needs `--meta`; without it the scans are skipped); writes are queue inputs of at most 2,000 rows, paced like the other jobs, at most `--maint-backlog-max-writes` rows per run, none inside the quiet window.  The `main-lines` list (math_god, 28-Dec-2026; off by default) is what the new net has not searched where both sides play well: from the start position each side plays its best known move and every move at most 0.50 worse, by the evals the pages show, and the run lists the open positions nobody searched, those whose eval is from a search of another net (no `F_NEW_NET`), and Black's replies there without a search or an eval.  It is made again every `--maint-backlog-main-every-secs`, so it follows the evals; a search from it is never smaller than the shown one (EXP-2.6), and a position leaves it once the new net, or this list, has searched it.  The backlog page shows the list once it has rows.  `POST /admin/backlog-refill` on the listener starts a run now (409 while one runs); `POST /admin/backlog-refill?dry_run=1` reads only and answers what a run would write: for the main lines, `main_again` is the positions to search again by the size of their old search, `main_first` those never searched, `main_listed` all of them with Black's replies.  Not wired: `load-lost-lines` (a file of keys someone hands over) and `load-best-line` / `load-deep-wins --tree` (a walk of up to 5M positions, too long for one seqlock read of the live store).

Not ported, because the single writer makes them provably redundant
(`maintenance/tests.rs`, `landings_that_meet_at_a_parent_cannot_lose_an_update`):
the sweep's feed 2 (merge points of overlapping ingests), its closure check of
those merge points, and its hold-off of positions with an ingest in flight;
all three answer READ COMMITTED races between v1's ingest writers.  The
sweep's `--keys` mode (a person's request) and `recascade_proof` (PN-10.5,
never on a timer in v1) are not wired.

After the cut-over v1's own timers and cron line must stay off: `cutover.sh`
stops the timers (`V1_OTHER_WRITERS`); the `recertify_mates` crontab line is
root's and is not in that list.
