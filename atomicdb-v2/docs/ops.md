# AtomicDB v2 operations

How v2 is built, laid out on the production box, backed up, restored,
watched, cut over to and rolled back from (plan `docs/atomicdb/v2-plan.md`,
sections 3.5, 3.6 and 8). Everything here is prepared and rehearsed
locally; nothing in this document has been applied to production.

| What | Where |
|---|---|
| Release build (CI) | `.github/workflows/atomicdb-v2-release.yml` |
| systemd units (writer, site, backup, drill), env file, users, directories | `atomicdb-v2/deploy/{systemd,etc,sysusers,tmpfiles}/` |
| nginx: upstreams, modes, proposed site file, test | `atomicdb-v2/deploy/nginx/` |
| Ops scripts | `atomicdb-v2/deploy/scripts/` (`install`, `switch-nginx`, `backup`, `restore-drill`, `publish-worker`) |
| Operator's tools | `crates/av2-ops` (`restore-verify`, `explain`) |
| Service listener: `/status`, `/explain`, `/admin/backup`, perf sink | `crates/av2-server` (`lib.rs`, `explain.rs`, `perf.rs`, `http.rs`) |

## 1. Release build

The workflow builds, on every push or PR touching `atomicdb-v2/` (and on
tags `av2-*`), the artifact `atomicdb-v2-<sha12>-x86_64-linux-musl.tar.gz`:

```
bin/            static x86_64-unknown-linux-musl binaries (no interpreter, no NEEDED):
                av2-server (built with --features web) av2-web av2-ops
                av2-compat av2-replay av2-crashtest av2-perf av2-climb av2-impact av2-shown
                av2-projection (mimalloc, like av2-server)
site/           the assembled site (av2-web assemble: v1's static files + v2's islands)
deploy/         this directory's units, nginx files, env file and scripts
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
| "Prove here" | `AV2_PROVE_HERE="/atomicdb/engines/provari-web/<version>/ <MB>"`: the folder with provari's browser build (`web/build.sh` of its release) and what a first visit downloads. Unset, the position page has no such line. nginx must send that folder with `Cross-Origin-Embedder-Policy: require-corp`, or the browser refuses the worker; the position page gets its two headers from the server. A proof found there comes in through `api/proof` like any uploaded file. |
| "Search here" | `AV2_SEARCH_HERE="/atomicdb/engines/engine-web/5701bce1/ 98"`: the folder with the engine's browser build (`tests/wasm-browser/build.py` of Atomic-Stockfish) and the network its `manifest.json` names, with the same header as "Prove here". With `AV2_SEARCH_ON_PAGE=1` as well, a signed-in browser takes the search of the position page it shows through the workers' doors (`only`, with the session instead of a password); without it the position page has no such button. The page "Run a worker" gets a worker in the browser with it: one search after another of up to 128M nodes, until Stop. The fingerprint of its `.wasm` belongs in `av2-model/src/nets.rs`, or its searches show no net name. |
| Proofs that end in our own pawn tables | `AV2_PROVARI_OWN_BIN`, `AV2_PROVARI_OWN_SHA256`: the provari 0.10.0 that reads them (GPLv3, our patch); `AV2_PROVARI_OWN_TABLES=folder;folder`. Only for the operator's files (`/admin/proof-file`). The proof closes the position without a mate length and says provari 0.10.0+own. Unset: they are refused. |
| Notes on positions without a black queen or with 16 pieces at most | `AV2_NOTES=account,account`: the accounts whose notes come first. After them count the trusted accounts, then every account, then visitors without one (they cannot write a reason; 60 notes an hour from one address). When two of the group that speaks differ, no note counts there, and the Endgames page lists the position. "Next one" reads `notes-next.keys` (one key per line) next to the store at the start. Unset: no notes on any page. |
| fewer lines with White to move | `AV2_WHITE_LINES=1`: a search goes out with at most 2 lines from 128M on and 1 from 2B on (`budget::white_lines`); 64M, Black to move and "Lost lines" keep theirs. Undo: take it out and restart; the lines saved meanwhile stay as they are. |
| searches only for the new net | `AV2_NEW_NET_ONLY=1`: a worker whose engine has a net from before 27-Dec-2026 (`av2_model::nets`) gets `400 upgrade-required` for a lease and no next search after a submit; what it had in hand still counts. Without the switch an old net gets searches of at most 64M and its own requests. Undo: take it out and restart. |
| the main lines that end in an old eval | `AV2_MAIN_LINES="3600 200"`: every hour (at least one refill run apart) the list `main-lines` is made again, with at most 200 centipawns given away on a line by both sides together (section "backlog_refill"). Undo: take it out and restart; its rows stay on the page until somebody takes them. |
| the server searches lists itself | `AV2_HOUSE_LISTS="main-lines held-replies"`: each selector pass (120 s) takes rows from the first of these lists that has any, as FILL searches of nobody, until `AV2_HOUSE_WAITING` (2000) of them wait. They run first on machines set to "House first", elsewhere only when no request waits. Undo: take it out and restart; what waits is still searched. |
| the main lines get a part of the searches | `AV2_MAIN_LINES_EVERY=20`: one lease in 20 takes a search of the list `main-lines`, whatever else waits. Not before the requests an account put first for its workers, and not on machines that work for one account or one campaign only. Needs `main-lines` in `AV2_HOUSE_LISTS`. Undo: take it out and restart. |
| provari in the workers | `AV2_WORKER_PROVARI=10`: thread-seconds after a search that ends with a win (`docs/specs/provari-certificates.md`, Doors). Before it is set, `/atomicdb/engines/provari.json` and the files it names must be there |
| Phone app | `AV2_PHONE_APP=try`: only for who opens its link, `/atomicdb/app/`, which also says how to put it on the home screen. `AV2_PHONE_APP=1`: every page offers it, a phone can add the site to its home screen (`static/atomicdb/app.webmanifest` and its icons). Opened from there, a position fills the screen (`phone.js`, the `.ph-` rules at the end of `atomicdb.css`); browser tabs do not change. To see it in a tab: `localStorage["atomicdb-app"] = "1"` and a window of at most 820 px |
| Proof cache | `AV2_PROOF_CACHE_GB=10`: "Open the proof" unpacks an uploaded proof (up to 1M positions with the winner to move, about 25 seconds and 1 GB of memory for the largest, one at a time) into `/var/lib/atomicdb-v2/proof-cache/`, 24 bytes a position. The position pages then show the mates of all its moves; the tree gets a position only when somebody goes to it. Over the size, the proof nobody looked at for the longest time leaves; the uploaded proofs stay. The folder can be deleted while the server is stopped. It is not in the backup |
| Shown wins for provari | `AV2_PROVE_WINS="60 20"`: one lease in 20 brings a worker whose provari has nothing to do the next open position of `/var/lib/atomicdb-v2/prove-wins/list.txt` (key and group; `av2-tree-sizes --tops`; Black wins in a group `b-…`), for 60 thread-seconds. With `AV2_PROVE_NEXT=1` the browser line offers the same list to who is signed in ("Prove the next one"). A worker of a trusted account with `--provari-only` takes up to 64 at a time (`api/prove-list`). `given.txt` has what went out and `state.json` how far the list is; a new `list.txt` starts from its top, without a restart. They are not in the backup |
| Quick looks | `/var/lib/atomicdb-v2/looks/` (`AV2_LOOK_BLOCKS`): `looks.bin` (sparse, two bytes a position), `mates.txt`, `state.json`; no rule reads them and they are not in the backup. The replies below positions whose own search shows a mate go first (`first` in `state.json`; 18446744073709551615: that round is over). With `AV2_LOOK_MATES=N` the mates in `mates.txt` close their positions once proven, at most N a second; `mates.at` says how far that came |
| Perf events | `/var/lib/atomicdb-perf/events-YYYYMMDD.jsonl`; past days `.jsonl.zst`, 30 days (`backup.sh`, `AV2_PERF_DAYS`) |
| Logs | journald (`journalctl -u atomicdb-v2`); `/var/log/atomicdb-v2/` for script output |
| Service listener | `127.0.0.1:9187` (never proxied) |
| Site and API | `127.0.0.1:8090` (`atomicdb-v2-web.service`, nginx upstream `atomicdb_v2`) |

Units (`deploy/systemd/`), installed stopped and disabled:

| Unit | What | Resources |
|---|---|---|
| `atomicdb-v2.service` | the writer and its listener (`av2-server --db --listen --max-batch --rules --backup-root --perf-dir --meta --measure`); `--measure` takes over v1's hourly capture and root extremes (projection.md 6.1), whose v1 timer the cut-over stops | `MemoryHigh=24G`, `MemoryMax=32G` (the graph is mmapped: its pages are page cache charged to the unit, reclaimed under `MemoryHigh`), `CPUWeight=500`, `IOWeight=500`, `LimitNOFILE=65536`; writes only `/var/lib/atomicdb-v2` and the perf directory (`ProtectSystem=strict`) |
| `atomicdb-v2-web.service` | the site and public API (`av2-web serve`) as its own process; the release's `av2-server` is built with `--features web` (the site over the store, docs/web.md); when that site is complete the same flags go on `atomicdb-v2.service` (`--web 127.0.0.1:8090 ...`) and this unit goes (plan 3.1); reads Django's SQLite and secret key for sessions (ACLs set by `install.sh`) | `MemoryMax=6G`, `CPUWeight=500` |
| `atomicdb-v2.service.d/20-site-api.conf` | the drop-in that makes the writer the site, the public API and the worker protocol on `AV2_WEB_LISTEN` (`--web` = `--api`, `--web-writes`, site root, origin, Django's SQLite and key, opening catalogue, server tablebases and trusted accounts as v1's `ATOMICDB_TB_*`, 6 landing threads, engine gate files, `api/map/v1` snapshot rebuilt at 05:30); installed by `install.sh`. `cutover.sh` stops `atomicdb-v2-web` (same address) just before the writer starts and seeds the map snapshot from v1's; `rollback.sh` sends reads to v1 (`maint-v1`) as soon as the writer stops | as the writer |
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
| `GET /status` | JSON for scripts: `last_seq` (the store's, from the start), `applied_seq`, `positions`, `queue_depth`, `inputs_total`, `batches_total`, `rejected_total`, `uptime_seconds`, log/archive bytes, checkpoints, the configured directories; `follow` is always `null` |
| `GET /explain?key=HEX` or `?id=N` [`&history=1&limit=200&edges=64`] | section 9 |
| `POST /admin/backup[?name=NAME]` | section 6; loopback peers only (403 otherwise); 403 without `--backup-root`; 409 if NAME exists or a backup is running |
| `POST /admin/backup?name=NAME&hold=1`, then `/admin/backup/finish?name=NAME` or `/admin/backup/release?name=NAME` | section 6, "Nothing copied locally"; a held backup is given up after 6 h |
| `POST /admin/trust-add?username=NAME[&note=TEXT]` | adds NAME to the trusted accounts (REV-2.1, the closure trust gate); loopback peers only; see below |
| `POST /admin/trust-remove?username=NAME` | removes NAME from the trusted accounts; loopback peers only; see below |
| `POST /admin/clear-queue?username=NAME[&budget=NODES][&apply=1]` | counts (without `apply=1`) or withdraws the waiting requests of one account (with `budget` only those of that size), as its own "Clear my queue" does: a request that others asked for too goes to them, running searches go on. For an account the owner blocks (`auth_user.is_active = 0` in Django's database, which stops new requests only) |
| `POST /admin/reland-lost?since_ms=A&until_ms=B[&limit=N][&apply=1]` | lists (dry run) or re-lands COMPLETED results that never landed; loopback peers only; needs `--meta`; section 3.3 |
| `POST /admin/proof-file?file=NAME` | checks `NAME.pvr` for the position in `NAME.fen` (both in `proof-files/`, next to the store) and applies it as an upload by `AtomicDB`, without the limit of checks an hour and with 30 minutes for a check instead of 270 s; loopback peers only; needs `AV2_PROVARI=1` |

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

While one process ends and the next one opens the store (about 35 s), systemd
holds the website's port (`src/listen.rs`; `NotifyAccess=main` and
`FileDescriptorStoreMax=1` in the unit): up to 4,096 connections wait for the
new process instead of failing. The journal then says `its port open since
before the restart`. `systemctl stop` lets go of the port.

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

Before the first start the store must exist: restored from a backup (section
7), or an empty one made with `av2-server --create`.

### 4.1 The worker

`Client/atomicdb_worker.py` is not part of the release archive. nginx serves
it, with the engines and their manifests, from `/var/www/atomicdb-engines/`;
people download it there and running workers update themselves from it.
After the server release it needs is live, as root:

```bash
deploy/scripts/publish-worker.sh check   /root/atomicdb_worker.py   # old build -> new build
deploy/scripts/publish-worker.sh publish /root/atomicdb_worker.py
deploy/scripts/publish-worker.sh rollback                           # the file before it
```

A worker takes only a higher `ATOMICDB_WORKER_BUILD`: raise it with every
change, or nobody gets the new file.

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
   and shipped every day, tag `av2-meta`. To rebuild it from
   the v1 export (restic, tag `av2-v1-export`) and the archive, build
   `av2-projection` at commit dfd6781f, which still has the import; it takes hours.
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

**Nothing copied locally (`AV2_BACKUP_LIVE=1`).** On 29-Dec-2026 the graph
copy was 185 GB and the disk 94% full at its peak. In this mode restic reads
the live files:

1. `POST /admin/backup?name=graph-<stamp>&hold=1` checkpoints, holds the log
   and writes `graph/ckpt` and `graph/ctl` of that moment to
   `backup/graph-<stamp>/`.
2. restic reads `$AV2_DB/graph` except `ctl`, `ckpt` and `manifest` (tag
   `av2-graph-part`). The writer goes on, so what it reads is ahead of the
   checkpoint, more in one file than in another; replaying the log over any
   newer state gives the same store (store.md 1.3).
3. `POST /admin/backup/finish?name=graph-<stamp>` copies the log since the
   checkpoint (about 1 GB an hour) next to them and lets go of it. That
   directory is shipped with the tag `av2-graph-log`, and only then is the
   first snapshot renamed `av2-graph`. Both carry the tag `graph-<stamp>`.
4. `meta.sqlite` and `meta.sqlite-wal` are read while `sqlite-held.py` keeps a
   read transaction open; the drill runs `quick_check` on the copy.

`restore-drill.sh --from restic` puts the pieces together, in this mode or the
other.

**Retention of the graph and meta snapshots.** Their path is new every day
(`graph-<stamp>/`), and `offsite_backup.sh`'s `forget` groups by host and
paths, so on its own it would keep every one of them. `backup.sh` therefore
runs `forget --tag av2-graph|av2-graph-log|av2-meta --group-by host` after each ship
with `AV2_RESTIC_GRAPH_KEEP` (`--keep-daily 3 --keep-weekly 2`) and
`AV2_RESTIC_META_KEEP` (`--keep-daily 7 --keep-weekly 4`), without
`--prune`; the daily `offsite_backup.sh` prune frees the data. A failed
`forget` (lock held) is logged and left for the next night.

A run starts with `restic unlock`, which removes only the locks of processes
that are gone (a stopped drill left one on 30-Dec-2026, and the next backup
failed at its `tag`), and waits up to 30 minutes for a lock that is held.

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
   scratch directory (each one only with 1.1x its size free, at
   `AV2_RESTIC_LIMIT_DOWNLOAD`, 40000 KiB/s);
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
   `av2-meta` snapshot, once the graph and the archive are deleted) with
   SQLite's `quick_check`; a piece restic does not have is a failure;
6. appends one JSON verdict to `drills/drills.jsonl`, deletes the scratch.

`av2-ops restore-verify` exits 1 on any problem; its report gives the
recovery numbers (`frames_replayed`, `torn_tail_bytes`, `recovery_ms`), the
scrub counts and, with `--digest`, a hash of the whole logical content
(equal digests = equal graphs; tested: a copy taken after the last commit
has the original's digest).

## 8. Cut-over

Done on 30-Nov-2026.  v1 is gone since 8-Dec-2026.  What brought its data over and compared the two
(the follower, the shadow, the golden replays, the Python shim, the queue import
and the cut-over scripts) left the repository on 29-Dec-2026; commit 2322ceec is
the last one with it.  The way back to v1 (`rollback.sh`), the import of its tables
and v1's own code followed on 30-Dec-2026; commit 9293d343 is the last one with them.  The loader of its dump, the import of
its tables into `meta.sqlite` and the repairs of November left the Rust code after
that; commit dfd6781f is the last one with them.

## 9. Observability

- **Prometheus**: `/metrics` (section 3). Confirmed served and scraped in
  the tests (`crates/av2-server/tests/service.rs`, `ops.rs`).
- **Perf sink** (`--perf-dir`, `perf.rs`): lines of three kinds in
  `/var/lib/atomicdb-perf/events-*.jsonl`, 0.6 GB a day, compressed the night
  after (read them with `zstdcat`):
  - `job` per search submit (inputs the service's classifier counts:
    `Service::start_classified`; queue inputs such as leases are not jobs):
    `ms` submit to visible, `created_t`, `visible_t`, a negative `job` id
    (`-(seq*65536+index)`);
  - `drain` per batch: `ms` (batch start to acknowledgement), `climb_ms`
    (the rules' compute: in v2 landing and climb are one batch), `settled`,
    `commit_t`, `jobs`, plus `inputs`, `fsync_ms`, `apply_ms`, `seq`;
  - `av2_sample` once a minute: positions, graph/log/archive bytes, bytes per
    position, queue depth, last seq.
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

A release goes back to the one before it: the `rollback.sh` that `install.sh`
writes next to its backup (section 4). There is no way back to v1 (section 8).

Going back to a release from before 31-Dec-2026: `systemctl stop`, then
`start`, not `restart`. Those releases cannot take over the port that systemd
holds over a restart (section 3.2) and would not start.

## 11. Measured on the box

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
  takes the worker protocol).  Production's need (measured 29-Nov-2026, about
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
`av2-replay` 8.7 MB (release profile with line tables).
The full artifact (with `av2-web` and `av2-compat`, which need a musl C
compiler) is built by CI.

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
| `backlog_refill` (Q-10: `atomicdb_backlog tier-clear-wins`, `load-clear-wins`, `scan-shallow`, `load-deep-wins`) | run by hand | off | `--maint-backlog`, `--maint-backlog-every-secs 3600`, `--maint-backlog-first-secs 900`, `--maint-backlog-max-writes 50000`, `--maint-backlog-scan-steps 5000`, `--maint-backlog-quiet 04:30-07:15` (or `off`), `--maint-backlog-below-mate`, `--maint-backlog-held-every-secs 86400` (0 = off: the walk of the `held-replies` list, `av2_queue::held`, millions of positions in short reads), `AV2_MAIN_LINES` (off) (0 = off: the walk of the `main-lines` list, `av2_queue::main_lines`) |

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

`backlog_refill` (`maintenance/backlog.rs`, `av2_queue::backlog_refill`) refills the community backlogs with v1's loaders: each run tiers every open and held clear win (held rows that climbed to the floor are opened), loads the +16 sweep's list once per build, then walks the completed searches for the shallow and deep-wins lists in laps (the first lap from the newest task down to 0, each later one down to where the previous lap began), loading the shallow finds per step and the deep finds, highest value first, when a lap ends.  The cursors are in `backlog-refill.json` next to the store.  Reads are on the store's reader over a copy of the queue (needs `--api`) and the task history (needs `--meta`; without it the scans are skipped); writes are queue inputs of at most 2,000 rows, paced like the other jobs, at most `--maint-backlog-max-writes` rows per run, none inside the quiet window.  The `main-lines` list (math_god, 28 and 31-Dec-2026; off by default) moves the ends of the main lines from the old net to the new one: from the start position, by the evals the pages show, it follows every line on which both sides together gave away at most the second number of `AV2_MAIN_LINES`, and under each position whose own search is the old net's it lists the moves nobody searched: White's best move, or the Black replies that keep the line within the limit (one without an eval counts as the last line of that search plus 1).  Nothing is searched again.  It holds the best 50,000 and is made again every so many seconds (the first number), so it follows the evals.  The backlog page shows the list once it has rows.  `POST /admin/backlog-refill` on the listener starts a run now (409 while one runs); `POST /admin/backlog-refill?dry_run=1` reads only and answers what a run would write: for the main lines, `main_old` is the positions with a search of the old net, `main_absent` those of them with replies that are not in the tree, `main_found` the moves to search, `main_listed` those the list holds.  Not wired: `load-lost-lines` (a file of keys someone hands over) and `load-best-line` / `load-deep-wins --tree` (a walk of up to 5M positions, too long for one seqlock read of the live store).

Not ported, because the single writer makes them provably redundant
(`maintenance/tests.rs`, `landings_that_meet_at_a_parent_cannot_lose_an_update`):
the sweep's feed 2 (merge points of overlapping ingests), its closure check of
those merge points, and its hold-off of positions with an ingest in flight;
all three answer READ COMMITTED races between v1's ingest writers.  The
sweep's `--keys` mode (a person's request) and `recascade_proof` (PN-10.5,
never on a timer in v1) are not wired.
