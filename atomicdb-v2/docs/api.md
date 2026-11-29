# AtomicDB v2 HTTP layer (`av2-server --api`)

The worker protocol and the public JSON API of plan section 6, served by the
writer's own process on axum (`crates/av2-server/src/api/`), byte-compatible
with v1 as `docs/api-contract.md` writes it down.  Rate limits stay in nginx
(contract 1.3); only the upstream of `/atomicdb/` changes at the cut-over.

```
av2-server --db DIR --api 127.0.0.1:8100 \
    --django-db /opt/openbench/db.sqlite3 --secret-file /opt/openbench/Config/secret.key \
    [--gate-policy /etc/openbench/atomicdb-engine-policy.json --engines-dir /var/www/atomicdb-engines] \
    [--api-threads 4] [--listen 127.0.0.1:9187]
# local tests: a throwaway account file instead of Django's
av2-server --db DIR --create --api 127.0.0.1:8100 --test-accounts scenario_worker:pw
# the api-golden fixture loaded into a fresh store (snapshot replays)
av2-server --db DIR --create --fixture tests/golden/v1-20261128 --api 127.0.0.1:8100
```

## Shape

```
axum (tokio, --api-threads)  ->  serve_request  ->  spawn_blocking(handle)
                                                     | auth: Django's tables, read-only, 5-minute cache
                                                     | form: Django's QueryDict rules
                                                     v
   writes:  Service::submit(PipelineInput::Queue | PipelineInput::Api)  ->  Ack (durable and visible)
   reads:   av2-view over the store's lock-free Reader + the queue's read copy
   submit:  SubmitOut::Accepted { claim }  ->  Landings::accepted(AcceptedSearch)  (stage (a) plugs in)
```

- **One listener with the website.**  Built with `--features web` and given
  the same address for `--web` and `--api`, the website's listener routes
  `/atomicdb/api/{*rest}` to the API (`api::shared_router`, prefix kept) and
  everything else to `av2-web`; this is the single upstream nginx needs at
  the cut-over.  Both read copies of the queue are fed by one chained
  publisher (`api::install_publisher` keeps the website's).
- **Handlers** are plain functions `(&ApiState, &Req) -> Resp` (`worker.rs`,
  `public.rs`); `api::handle` is the router, `api::router`/`api::start` the
  axum glue, `api::serve_request` what a merged website router calls for
  `/atomicdb/api/...` (`api::is_api_path`).
- **Every answer** carries Django's security headers (`X-Frame-Options: DENY`,
  `X-Content-Type-Options: nosniff`, `Referrer-Policy: same-origin`,
  `Cross-Origin-Opener-Policy: same-origin`); JSON is written by
  `av2_view::json` exactly as `JsonResponse` does (separators, `ensure_ascii`,
  Python float repr, insertion order).
- **Writes** wait for the group commit: a lease is answered once the LEASED
  row and its token are in the log (`docs/queue.md`: a restarted server finds
  the same lease).  A writer failure answers 503 + `Retry-After: 2` (the
  worker retries a 5xx with the same nonce).
- **Reads** run inside `Reader::read` (one consistent snapshot) with the
  queue's read copy (`QueueCopy`, published after commits at most once a
  second; a commit inside the window marks it stale and a flusher thread
  submits a no-op so it catches up within about two seconds).

## Authentication (`api/django.rs`)

Production, checked read-only on 28-Nov-2026: Django 4.2.30, the default
database is SQLite `/opt/openbench/db.sqlite3` (gunicorn runs without
`OPENBENCH_POSTGRES_DB`, so the PostgreSQL branch of `settings.py` is off),
`ModelBackend`, 103 accounts all `pbkdf2_sha256` at 600,000 iterations, 101
enabled profiles, `OpenBench_profile(user_id, enabled)`.

- Worker and script credentials: `_auth_pair` ported line by line.  A
  success is cached 300 s under `HMAC-SHA256(SECRET_KEY, user \0 password)`
  (the password is never stored); every hit re-checks in one query that the
  profile is enabled, the user active, the username the same and the SHA-256
  of the stored hash unchanged, so a password change or a disable acts on the
  next request.  Failures are never cached; an unknown user still runs the
  hasher once (Django's timing guard).  Failure is always `403 {"error":
  "bad credentials"}`.
- PBKDF2-HMAC-SHA256 is computed here (RFC 7914 vectors in the tests);
  other hashers answer false (none on production).  Not done: Django's
  rehash-on-login of outdated hashes (it writes; v2 never writes Django's
  file).
- Session doors (GET `my-queue`/`my-workers`, `live-request`): Django's
  database sessions decoded read-only, as `av2-web::auth` does.

## Worker protocol (contract 2) — `api/worker.rs`

| Door | Order of checks | Writer input |
|---|---|---|
| `lease` (any method) | 403, `max_budget` 400, D8 `upgrade-required` 400 (nothing written) | `Input::Lease` with a fresh `token_urlsafe(32)` |
| `heartbeat` | 405, 403, `invalid nps`, `invalid task_id` | `Input::Heartbeat` |
| `submit` | 403, `malformed: 'task_id'`/int text/`'lines'`/lines rules/JSON text, `invalid tb_wdl` | `Input::Submit` (gate verdict computed here, applied after the ownership checks) |
| `release` | 405, 403, `malformed: ...` (v1's sentences) | `Input::Release` |
| `solve/acquire` | 403, `max_budget` | `Input::SolveAcquire` |
| `solve/heartbeat` | 405, 403, `invalid task_id` | `Input::SolveHeartbeat` |
| `solve/submit` | 403, `malformed: task_id`, `malformed: outcome`, ownership (read copy, v1's order: dup first), 413 | `PipelineInput::Api(Solve)`: the queue's `SolveSubmit` with `prepare_solve`'s verdict, then for COMPLETED `apply_solve_result` under `SOLVE` |

The answers map one to one from `LeaseOut`/`HeartbeatOut`/`SubmitOut`/...
(`docs/queue.md` 6b).  A task id that Python's `int()` reads but no row can
have (negative, beyond 64 bits) is looked up as a missing task, as v1's
filter finds nothing.  The lease's `fen` and `searchmoves` (`_live_moves`)
are read from the committed graph right after the acknowledgement.

**Submit → landing.**  `SubmitOut::Accepted { claim }` becomes an
`AcceptedSearch { job, seq, received, fen, claim }` handed to
`api::landing::Landings` (`landing.rs`), and the worker gets v1's
`{"ok": true, "summary": {"queued": true, "ingest_job": N, "submit_timing_seconds": {...}}}`.
`ingest_job` is the task id (a task completes once).  The submit goes to the
writer as `DoorInput::Submit`: the queue's claim plus, when accepted,
`Fact::SearchLanded` with `payload` = the form's replayed fields as a JSON
object of strings (`task_id`, `lines`, `nodes`, `elapsed`, `machine`,
`engine_sha`, `net_sha`, `tb_wdl`, `tb_dtz`, `searchmoves`, those present),
never `password` or `lease_token`, `account` = the authenticated user and
`received_unix_ms` = the receipt time: the rollback's contract
(`docs/ops.md` section 10; test `an_accepted_submit_logs_the_form_for_the_rollback`).  The raw payload is
already a fact: the submit's `Fact::Queue` holds the whole `SubmitReq`
(lines text as received, nodes, elapsed, TB fields, shas, machine, account),
durable before the 200.  `av2-server --api` lands it with `LanderLandings`:
background threads (`--land-threads`, default 2) run the writer's stage (a)
(`crate::landing::Lander`: `prepare_claim` off the writer, then
`PipelineInput::Search`); `--no-land` keeps `RecordOnly` (recent claims in
memory, nothing landed; the tests use it).  The server's own tablebases
(TB-2.2, TB-2.3) come from `--tb-paths` (v1's `ATOMICDB_TB_PATHS`,`
`;`-separated: production `/opt/openbench/atomic-syzygy-345/;/opt/openbench/atomic-syzygy-6wdl/`),
opened memory-mapped (`av2_tb::Access::Mmap`) with `--tb-server-max-men`
(default 6) into `Lander::tables`; `Lander::tb_trusted` follows `--tb-trusted`.

**SOLVE submissions (SOL-2.1, SOL-2.6, `docs/stage-a.md` 0b).**  The door
authenticates, parses (`PROVED`/`DISPROVED`/`UNKNOWN` only), answers the
ownership checks from the queue's read copy in v1's order (`dup` before the
lease checks), refuses a certificate above 4 MiB (413), then runs
`av2_prepare::verdict::prepare_solve` off the writer.  The writer input
`DoorInput::Solve` applies the queue's `SolveSubmit` (which re-checks
everything) and, for a COMPLETED submission only, `apply_solve_result`
under `SOLVE` attribution with `trusted_submitter = staff or
--tb-trusted` (`ATOMICDB_TB_TRUSTED`); its events, closures (`NODE_CLOSED`,
`PositionClosed`) and intents (`Revive`) are handled as a landing's.  The
answer is v1's `summary`: `{"rejected": true, "reason": ...}` or
`{"verified", "closed", "upgraded", "disputed", "certificate_nodes"}`.
The verdict carries `Prepared::task_fields` (queue #399); a verified
certificate is stored in the blob arena by the writer; advisory pn/dn and
the fortress telemetry are passed through.

## Public API (contract 3 and 4) — `api/public.rs`

| Endpoint | Source | State |
|---|---|---|
| `query`, `principal-variations`, `backed-source` | `av2_view::api::get` over the store + queue copy (`searched_budget`); `opening=1` names from the catalogue + the projection's community layer (`api/openings.rs`, refreshed every 60 s) | done; byte-identical on the fixture (below) |
| `frontier/<key>/` | graph + queue copy (USER rows on the children by state) | done |
| `live-request/<key>/` | graph + queue copy; `Vary: Cookie` | shape done; the sentence is a short form of `live_request.summary` (volatile in the contract) |
| `roots`, `roots/` | `api/roots.rs` over `MetaReader` (watch list, `root_extreme`, community names, routes, name votes) + the graph's values + the catalogue (`--openings`) | done (needs `--meta`); 30 s copy, `Cache-Control: max-age=30`, `Expires` |
| `map/v1` | `Projection::map` | query checks exact; `503 snapshot_unavailable` until a snapshot is published |
| `request` | `PipelineInput::Api(Request)`: seed (`Door::Create`: linked to existing children, settled) + `Input::Request` + `ahead` + task fields in one writer step | done (see gaps) |
| `request-children` (and `/`) | `PipelineInput::Api(Children)`: seed, per move the button's choice (or `select`), `Door::Click` without completing the parent for the off-tree ones, one `Door::Complete` (EXP-1.2), a `one_search` request per candidate (`only_unexplored` unless named), v1's statuses, rows, `counts` order, `BULK_REQUEST` fact | done |
| `queue-bump/<id>`, `queue-cancel/<id>` (`undo=1`) | `Input::Bump`, `Input::Withdraw`, `Input::Undo` | done |
| `my-queue`, `my-workers` | queue copy (+ graph for FEN/key) | done; `my-workers` totals only count the COMPLETED rows the queue still holds |

CSRF: a non-exempt view (`query`, `principal-variations`, `backed-source`,
`frontier`, `live-request`, `roots`, `map/v1`) answers an unsafe method with
a 403 HTML page; the script doors never read the session cookie.

## Finding for the queue (`searched_nodes` precision)

`api/query` shows `searched_nodes`, the budget of the deepest COMPLETED
search of each child, and v1 has budgets that are not whole thousands
(fixture: `128897612`, `128897576`).  The queue folds retired rows into the
ext ladder in 1,000-node units (`docs/queue.md` 7.2), so after retention v2
would answer `128897000`.  Found by the replay: loading the fixture's
budgets as ladders gave 213/216 instead of 216/216; the fixture now imports
them as COMPLETED rows (`api::fixture::import_searched`).  The ladder needs
exact nodes (or a separate exact `searched` field) for the VIEW to stay
byte-identical.

## Gaps (not done, with who owns them)

- `line` of a lease is always `""` (v1 fills it from label caches when they
  are warm; "" is a valid v1 answer).  Needs SAN labels (`av2_chess::san`,
  PR #372).
- `map/v1` body (the map port, another agent): 503 `snapshot_unavailable`.

Closed by the site-doors port (docs/web.md 2.14): `_api_moves_outcome`
writes the line onto a live request that has none (`Input::LabelRoute`, for
`request` and each row of `request-children`), a subtree answer with no live
task says `moves`, `request-children` writes the lane-cap receipt of a full
queue (`Input::AccountCap`), and a request whose walk reaches unexpanded
positions is expanded and applied again on the writer (docs/queue.md 8)
instead of failing.
- A heartbeat with an unparsable `nps` refreshes nothing in v2; v1 refreshed
  the WorkerPing before refusing (telemetry only).
