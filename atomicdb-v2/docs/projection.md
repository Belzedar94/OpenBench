# AtomicDB v2: the relational projection (`meta.sqlite`)

Owner decision D7 (plan sections 3.1 and 3.2): everything relational that v1
keeps in Postgres apart from the graph lives in SQLite (`meta.sqlite`, WAL)
inside the service. A projector tails v2's log and writes it. It can lag and
can be rebuilt. Nothing waits for it, and **it never decides anything the
writer reads**.

Crate: `crates/av2-projection`.

| Piece | What |
|---|---|
| `schema.sql`, `schema.rs` | the tables (v1 names), pragmas, version check |
| `project.rs` | `Projector`: log facts to SQL, idempotent, restartable from `applied_seq` |
| `tail.rs` | `LogTail`: reads frames from a sequence number on, across `log/` and `archive/`, while the writer appends |
| `query.rs` | `MetaReader`: the helpers the site and the API read (section 5) |
| `import.rs` | the migration import of v1's tables from the CSV export of a restored backup |
| `bin/av2-projection.rs` | `import`, `catch-up [--follow]`, `stats`, `bench` |

## 1. Every v1 model, and where it goes

`atomicdb/models.py` defines 34 models (plus the `Status`, `Closure` and
`Proof` choices, which are enums). Accounts (`auth.User`, `Profile`) stay in
Django (D6). The projection keeps account **names** only, as v1 does: no
foreign key crosses the two databases.

"Writer state" means the writer reads the table to decide something. The
writer then owns it, logs every change as a fact, and the projection mirrors
those facts. "Projection" means only pages read the table, so the projection
may derive it.

| v1 model | v2 home | Fed by | Notes |
|---|---|---|---|
| `Position` | graph | | `updated`: replaced by `version`. `priority`: dropped (D5; `v1prio.col` until computed priority is switched on). `campaign`: a graph column (`ext`). |
| `Edge` | graph | | |
| `Campaign` | writer state + projection mirror | meta `campaign_propose`, `campaign_state` | The selector's `CAMPAIGN_BONUS` reads state and votes. Ids are the writer's: positions carry them. `CAMPAIGN_CLOSED` arrives as an event. |
| `CampaignVote` | projection; the writer keeps the count | meta `campaign_vote`, `campaign_unvote` | `Campaign.votes` is recounted, never incremented (v1 docstring). |
| `ContributorPref` | writer state (queue `Pref`) + mirror | queue `Delta::Pref`; meta `notify_pref` | `notify_ready` is not in the queue's `Pref`: only notifications read it, so it is a meta op. `serve_others_first` is kept equal to `serve_order == "others"`. |
| `WorkerServing` | writer state (queue) + mirror | queue `Delta::Serving` | `mode` `account` is written `''` as in v1. |
| `AnalysisTask` | writer (live rows) + projection (**whole history**) | queue `Delta::Task` | The queue forgets old rows (`DropTask`). The projection keeps every row; that history is what contributors, queues and served lists read. No lease token or session is projected. |
| `ProofCampaign` | writer configuration (av2-proof) + mirror | meta `proof_campaign` | |
| `ProofNode` | **dropped** | | D5: proof numbers are computed in memory. |
| `IngestJob` | **dropped** | | The raw payload is the queue `submit` input / `SearchLanded` fact, in the log and the archive. The "write backlog" of the queue page becomes the writer's input-queue depth, a metric. |
| `PropagationSeed` | **dropped** | | Plan 2.2.3: a batch runs to rest. |
| `SolveTask` | writer (live rows) + projection (history) | queue `Delta::Solve` | The queue rows do not carry `certificate`, `telemetry` or the advisory pn/dn (open question 1). |
| `DBEvent` | projection | `Opaque` facts with an upper-case kind; queue `events`; `Closure` facts | Section 3. |
| `TrustedAccount` | writer state (trust gate) + mirror | meta `trust_add`, `trust_remove` | |
| settings `ATOMICDB_CLOSURE_TRUST_GATE`, `ATOMICDB_TB_TRUSTED`, `User.is_staff` | writer state (`PeopleState::trust_set`) + mirror `trust_setting` | meta `trust_gate`, `tb_trusted`, `staff_flag` | |
| `PendingClaim` | projection | meta `claim_stored`, `claim_refuted`; `Closure` facts | `CONFIRMED`/`CONTRADICTED` are derived from the closure (v1 `_resolve_pending_claims`). |
| `ClosureProvenance` | projection | `Closure` facts | One row per key; the latest closure wins (v1 `_record_provenance`). |
| `PlannerShadowCycle`, `PlannerShadowPick` | **dropped** | | v1's planner shadow tooling. Nothing reads them, and v2 has no shadow planner. |
| `RequestLog` | **dropped** from the projection | | The hour dedup (Q-6.25) is writer state (queue `Receipt`). The log keeps every request input with its address. |
| `ApiRequestLog` | **dropped** | | Write-only since the cap was removed (17-Aug). The log keeps every request input. A cap that comes back will be writer state. |
| `RequestNotification` | projection | derived on landing; meta `notices_seen` | Section 4. |
| `OpeningNameSuggestion` | writer state (moderation) + mirror | meta `name_suggest`, `name_suggest_edit`, `name_resolve` | The moderation decides from the rows (`moderation.rs`). |
| `OpeningRoute` | writer state (moderation) + mirror | meta `route_set`, `route_clear` | |
| `OpeningNameVote` | writer state (moderation) + mirror | meta `name_vote`, `name_unvote` | Tallies, caps and the review flag are decided from the rows. |
| `OpeningNameFlag` | writer state (moderation) + mirror | meta `name_flag`, `name_flag_update` | The Discord poster's fields stay logged as given. |
| `WorkerPing` | writer state (queue) + mirror | queue `Delta::Ping` | |
| `ProgressSnapshot` | projection | meta `progress` (measured by the writer) | Stored as a JSON row with v1's column names. |
| `MainLineSnapshot` | projection | meta `main_line` | |
| `RootExtreme` | projection | meta `root_extreme` | The writer sees every value change of a watched key and replaces v1's Postgres trigger. |
| `RootRecord` | projection | meta `root_record` | |
| `WatchedKey` | writer state + mirror | meta `watch_key` | The extremes need the list. |
| `AliceGame` | writer state (people door, `alice.rs`) + mirror | meta `alice_game` (whole-row upsert) | Each game request is decided against the rows (v1 locks the row); a change logs the whole row. |
| `BacklogItem` | writer state (queue, Q-6.42) + mirror | queue `Delta::BacklogItem` | The queue names the position by id; the projection stores the key. |
| `BacklogSubscription` | writer state (queue, Q-6.45) + mirror | queue `Delta::BacklogSub` | |

The writer does not read any of the projection's derived rows
(notifications, claim resolutions, per-account totals, event feeds).

## 2. Facts

New kinds in `av2-facts`. Kind codes are never reused.

| Code | Kind | Payload | Written by |
|---|---|---|---|
| 11 | `Queue` | `{"input", "deltas", "events"}` (`av2-queue::fact`) | the writer, one per queue input (queue agent) |
| **12** | `Closure` | `{key, status, closure, proof, source, task, account, engine_sha, extra}` | the writer, for every `Effects::node_closed` (CAS-7.1), in the batch that closed the position |
| **13** | `Meta` | `{"op": ..., "at": ms, ...}`, kept verbatim; typed view `av2_facts::meta::MetaOp` | the writer: the ops of writer-owned tables as it changes them, the others as inputs from the HTTP layer, logged unchanged |
| **14** | `Clock` | `{ms}` | the writer, once per frame |
| 10 | `Opaque` with an upper-case kind | a v1 `DBEvent` payload | the rules (`av2-rules::effects::Event::to_fact`) |

**Meta ops.** Field names are v1 column names. Positions are named by key,
never by v2 id, so an op means the same thing before and after a re-import.
An op this build does not know parses as `Unknown`: it is skipped, counted in
`skipped`, and the fact is still copied byte for byte. The ops are:

- campaigns: `campaign_propose`, `campaign_state`, `campaign_vote`, `campaign_unvote`
- names: `name_suggest`, `name_resolve`, `route_set`, `route_clear`, `name_vote`, `name_unvote`, `name_flag`, `name_flag_update`
- notifications: `notices_seen`, `notify_pref`
- trust and claims: `trust_add`, `trust_remove`, `trust_gate`, `tb_trusted`, `staff_flag`, `claim_stored`, `claim_refuted`
- snapshots: `progress`, `main_line`, `root_extreme`, `root_record`, `watch_key`
- other: `proof_campaign`, `alice_game`

**What the projector ignores.** It reads none of these:

- `EdgesAdded`;
- `ProofAccepted` and `ProofRevoked`: their effects arrive as a `Closure`
  fact and a `CLOSURE_REVOKED` event;
- `RequestQueued`, `RequestChanged` and `LeaseEvent`: the queue logs kind 11
  instead.

`PositionCreated` fills `pos_key` (id to key). `Genesis` is recorded in
`meta`.

**The log clock.** A frame's time is its `Clock` fact. Without one, it is the
latest time any fact of the log carried so far: a queue input's `now`, a
landing's `received_unix_ms`, a lease event, a meta op's `at`. Rows the
projection stamps itself use it: `DBEvent.ts`, `RequestNotification.created`,
`ClosureProvenance.closed_at`, claim resolutions. A replay gives the same
stamps.

**What the writer emits** (`av2-server`, `pipeline.rs` with the helpers of
`projection.rs`):

1. One `Clock` per frame: the batch's latest input time (`now`, the HTTP
   layer's wall clock), so a replay stamps the same rows. Done.
2. One `Closure` per `node_closed`, at the three places the pipeline reports
   closures (the stand-in landing, the climb, stage (a)'s doors). This
   replaces the `Opaque` `NODE_CLOSED` it used to log, and carries the proof
   and the provenance besides v1's payload. Done.
3. The meta ops of the tables it owns, in the frame where its state changes,
   through `projection::meta_fact`:
   - `campaign_*` (the closing door ends a campaign with `campaign_state DONE`
     and a `CAMPAIGN_CLOSED` event);
   - `trust_*`;
   - `watch_key`;
   - `proof_campaign`;
   - the hourly `progress` and `main_line`;
   - `root_extreme` and `root_record`.

   These go through the people door (below). The writer keeps campaigns,
   trust and watched keys in `PeopleState`. The hourly snapshots and the
   extremes are measured outside the writer, because a snapshot scans the
   graph, and the measurer hands them in as rows.
4. For every landing, the queue's `landed` input or the pipeline's
   `SEARCH_LANDED` record: either one triggers the notifications. Done.

**The people door** (`av2-server/src/people.rs`, `PipelineInput::People`).
Every page or tool write of the people side is one writer input, and the
writer logs it as one `Meta` fact:

```rust
use av2_server::people::PeopleInput;
use av2_facts::meta::MetaOp;
svc.submit_wait(PipelineInput::People(Box::new(PeopleInput::notices_seen(now, user, Some(key)))));  // explorer visit; None = the button
svc.submit_wait(PipelineInput::People(Box::new(PeopleInput::Meta { now, op: MetaOp::NotifyPref { account, notify_ready } })));
svc.submit_wait(PipelineInput::People(Box::new(PeopleInput::ProposeCampaign { now, name, root, line_san, proposed_by, token, ip })));
// -> PipelineOutput::People(PeopleOutput { status, campaign })
```

Writer-owned ops are validated against `PeopleState` (`SharedPeople`, also
`PipelineRules::people`). They are logged only when they change something:

| Op | Logged when | Otherwise `status` |
|---|---|---|
| `ProposeCampaign` | the name is new and no open campaign has the root; the writer assigns the id | `duplicate-name`, or `exists` with the open campaign's id |
| `campaign_state` | the campaign exists and the state is one of the four | `unknown-campaign`, `bad-state` |
| `campaign_vote` | the token has not voted for it | `already-voted`, `unknown-campaign` |
| `campaign_unvote` | the token had voted for it | `not-voted`, `unknown-campaign` |
| `watch_key` | the key is not watched yet | `exists` |
| `trust_add`, `trust_remove` | always | |
| `trust_gate`, `tb_trusted`, `staff_flag` | always | |
| `Alice` (the Alice Atomic game API, `alice.rs`) | the request changed a game: the whole row as `alice_game` | `unchanged`; the answer is in `data` |

Every other op is logged as given: `notices_seen`, `notify_pref`, the
`name_*` and `route_*` ops, flags and hides (`name_flag`,
`name_flag_update`, and `name_suggest` with kind `HIDE` or `DEL`),
`progress`, `main_line`, `root_extreme`, `root_record` and the claims. The
HTTP layer has already validated those, as v1's views do. An op this build
does not know answers `unsupported`.

**v1's moderation and community doors** (`moderation.rs`). v1 decides these
inside one transaction from the rows' current state: a PENDING suggestion, an
open flag, the approvals that make the names in force, the votes on a name,
the routes. So those four tables are writer state too (`PeopleState::names`).

Each input takes the raw form fields, the account, the address and the voter
token, normalises and validates them as v1's view did, and answers v1's
outcome word (and v1's JSON where the door has one):

| Input | v1 | Outcomes |
|---|---|---|
| `Suggest` | `suggest/<key>/` | `ok`, `hide-ok`, `updated`, `duplicate`, `rate-limited`, `invalid`, `unchanged`, `hide-why`, `hide-unnamed`, `line-invalid`, `missing` (404); words in `moderation::suggestion_message` |
| `Moderate` | `suggestions/` POST | `APPROVED` / `REJECTED` (a NEW over a visible catalogue name is rejected; over a hidden one it becomes an EDIT), `ignored` |
| `ReviewFlag` | `suggestions/flags/` | `kept`, `restored`, `removed`, `renamed`, `hidden`, `invalid`, `moved`, `done` |
| `HideName` | `suggestions/hide/` | `hidden`, `shown`, `unnamed`, `not-hidden`, `invalid` |
| `DeclareLine` | `suggestions/line/` | `set`, `cleared`, `unchanged`, `invalid`, `elsewhere`, `unnamed`, `missing` |
| `NameVote` | `names/vote/<key>/` | `data` = `{status, up, down, mine, under_review}`, with status `voted`, `withdrawn`, `unnamed`, `invalid` or `rate-limited`; the review flag is born here |
| `ProposeCampaign` | `campaign/propose/` | `data` = `{status, id}`, with status `ok`, `exists`, `rate-limited`, `unknown-position` or `name-taken` |
| `VoteCampaign` | `campaign/<id>/vote/` | `data` = `{status, votes}`, with status `voted`, `already` or `unknown-campaign` |
| `CampaignAction` | `campaign/<id>/state/` | `data` = v1's JSON, with status `activated` (plus `tagged` and `visited`), `paused`, `done`, `forbidden`, `unknown-campaign` or `bad-action` |

The approver gate (`Profile.approver`) and the campaign owner gate
(`is_staff`, passed as `staff`) are checked by the handler from the Django
session, as in v1. The caller also does two things:

- **Campaign label.** It computes `line_san`, the root's lineage label,
  where the labels are read.
- **Positions along a declared line.** It creates them first, with one
  `Door::Click` per ply. v1's `set_route` clicks them in the same
  transaction.

v1's last-resort campaign name ends in a random suffix. Here the suffix is
derived from `now`, so a replay gives the same name.

At startup, once the projection has caught up with the log, the writer
reloads its state with `PeopleState::load(&meta_reader)` (the moderation
tables included). Facts logged after that are applied with
`PeopleState::replay`.

**Other `Opaque` kinds the projector reads:**

| Kind | Logged by | Becomes |
|---|---|---|
| `SEARCH_LANDED` | `pipeline::search` | a landing (notifications); never an event, although its kind is upper case |
| `pending_claim.v1`, `pending_claim_refuted.v1` | `pipeline::search` (CLM-4.1, CLM-4.3) | the same rows as `claim_stored` / `claim_refuted` |
| `disputed_reanalysis.v1` | `pipeline::search` (REV-3.1) | nothing (no v1 row) |
| `v1.dbevent` | the v1 follower (`mirror.rs`) | the v1 event with its own id and time (`INSERT OR IGNORE`, so an event both imported and followed is one row) |
| `v1.cursor` | the v1 follower | nothing |

## 3. Events (`DBEvent`)

| Source | Becomes |
|---|---|
| `Opaque` fact whose kind is upper snake case | one event, payload verbatim |
| queue record `events` | one event each. A payload that names a position by v2 id (`"pos"`) is rewritten to v1's `"key"`, so the feeds read the same shape. |
| `Closure` | `NODE_CLOSED` with v1's payload `{key, status, closure, source, **extra}` |

`key` and `source` are copied out of the payload into columns. The milestones
feed reads `key`; the attribution counts read `source`. v1 extracts both with
`KT()` at query time.

## 4. Notifications

v1 creates them when the ingest job is applied (`_notify_requester`). The
projection creates them when it reads the landing: the queue's `landed`
input or a `SearchLanded` fact. Each account that asked for the task gets
one notice:

- the order is the author, then `also_requested_by`, de-duplicated, empty
  names skipped;
- only when `notification_deserved(source, budget)` holds;
- not when the account set `notify_ready` off;
- the route is the task's route;
- `UNIQUE (task, username)` makes a second landing fact harmless.

Visiting a position marks its notices seen, and so does the button: both are
`notices_seen` ops. These are page views that write, so they become log
inputs, as decided.

Two deviations from v1, both invisible on a page. The owner accepted both on
28-Nov-2026:

- v1 checks that the account exists in `auth_user`. The projection cannot
  read Django's database. Every name came from a signed-in session, so the
  only difference is a deleted account, whose notices nobody can see.
- v1 reads the task as it was at submit. The projection reads it as it is at
  landing. An account that joins between the submit and the landing is also
  notified.

## 5. The read API (`MetaReader`) for `web` and `api`

`MetaReader::open(path)` returns a reader that is `Send + Sync` and keeps a
small pool of read-only connections. Every helper runs in one read
transaction and takes `now_ms`.

Each helper returns raw numbers, keys and Unix milliseconds. The caller
supplies:

- the wording (`human`, "3 minutes ago");
- the SAN labels, from the graph and the move generator;
- the live queue (place in line, what is charged now), from the writer's
  memory.

| Helper | v1 |
|---|---|
| `fleet(now)` | `contributors.measure_fleet` (machines and accounts, all time, 24 h, today UTC; owner inference for unstamped rows) |
| `leaderboard(now, limit, all_time_limit, with_today)` | `contributors.leaderboard` / `_standings` (shared places, share, unclaimed) |
| `clubs(now)` | `contributors.clubs` (each account in its highest club only; summed over its pings, like a profile) |
| `contributor(user, now, every_worker)` | `contributors.present`: queue lists, workers table (speed, current search), totals, ranks, badge, suggestions, first date, 14-day spark |
| `account_queue(user, now)` | `contributors.present_queue` (lists and served in the last hour) |
| `anonymous_queue(now)` | `contributors.present_anonymous` |
| `workers_of(user, now)` | `contributors.all_workers` / `my_workers` |
| `has_activity(user)` | `contributors.has_activity` |
| `live_pings(now, seconds)`, `worker_metrics(now)` | `metrics._compute` |
| `activity(now)`, `pending_user_requests()` | `metrics._measure_activity`. `requested` = pending USER rows on open positions: the caller asks the graph. |
| `attribution(now)` | `metrics.attribution_windows` (24 h and 7 d by source) |
| `served_by_requester(now)`, `fleet_nodes_last_hour(now)` | `lanes._served_by_requester`, `lanes.fleet_nodes_last_hour`. The charged half of the queue table is the live queue. |
| `notices(user, limit)`, `notify_ready(account)` | `notifications._rows` + `unseen_count` (`DROPDOWN_ROWS`, `PAGE_ROWS`); `Notices::badge` |
| `milestones(limit)`, `events(kinds, limit)`, `events_of(key, limit)` | the milestones feed (`FEED_HIDDEN_KINDS`), any feed, a position's events |
| `task_history(key, limit)`, `task(id)` | the queue history of a position |
| `provenance(key)`, `claims(key)`, `trusted()` | `ClosureProvenance`, `PendingClaim`, `TrustedAccount` |
| `campaigns(state)`, `campaign(id)`, `open_campaign_at(key)`, `votes_of(token)`, `proposals_by(token, ip)` | campaigns pages and the proposal checks |
| `community_names()` | `community_names._load` (names in force, hidden; latest approval wins) |
| `name_tally(key, name)`, `name_tallies()`, `name_vote_of(key, voter)`, `open_flags()` | name votes and review flags |
| `suggestions(status, limit, oldest_first)`, `pending_suggestions_count()`, `routes()` | moderation page |
| `moderation_suggestions(pending, history)`, `open_flag_rows()`, `name_votes_of(voter)` | the moderation page's rows (`views.suggestions`, `flags_context`): suggestions with their address, open flags with their poll and post fields, one voter's votes (`names/votes/`) |
| `backlogs()`, `backlog_open(backlog, n)`, `subscriptions(user)` | backlog box (the top-up itself is queue state) |
| `alice_games()` | every `AliceGame` row, for `PeopleState::load` |
| `progress_latest()`, `progress_since(ms)`, `main_line_latest()`, `main_line_by_day(days)`, `root_extremes()`, `root_records(key)`, `watched_keys()` | roots page, home counters, root chart |
| `applied_seq()`, `clock_ms()` | the version of the pages built from it (`SiteRead::page_version`) and the projection's lag |
| `skipped()` | what the projector did not understand |

## 6. Running it

**In the service.** `av2_server::projection::Projection` runs the projector
on its own thread:

```rust
let p = Projection::start(ProjectionConfig::new(meta_path, store_dir), svc.reader())?;
svc.add_metrics(...p.metrics_text()...);   // av2_projection_* gauges on /metrics
let meta: Arc<MetaReader> = p.reader();    // what the site and the API read
p.status();                                // applied_seq, writer_seq, lag(), errors, failed
```

The binary does the same with `av2-server --rules pipeline|landing --meta
FILE`.

- `upto` is the writer's applied sequence number (`Reader::applied_seq`), so
  a frame written but not yet durable is never projected.
- The resolver is the graph (`key_from_graph`: `sha256` of the stored FEN).
- It commits every 512 frames and sleeps 250 ms when caught up.
- An error is logged, counted, and retried after 5 s from the file's
  checkpoint. A hole in the log stops the projector (`failed`) until the
  projection is rebuilt.
- It may lag: nothing waits for it. `/metrics` shows
  `av2_projection_lag_frames`.

**Standalone.** `av2-projection catch-up --store DIR --db meta.sqlite
[--follow]` reads `log/` and `archive/` without opening the store. Without
the graph, v2 ids resolve only through `PositionCreated` facts and the rows
the import loaded.

**Restart.** The projector continues from `applied_seq`, which is written in
the same transaction as the rows. A crash loses only the open transaction,
and the log has those frames again.

**Rebuild.** Delete the file, run `import` on the v1 export of the migration,
then `catch-up`. This needs the archive (`Archive::Facts` or `FactsIn`, the
default). A store configured with `Archive::Delete` loses the history, and
the tail then reports `Gap`.

**Schema changes.** Bump `SCHEMA_VERSION` and rebuild. A view is not
migrated.

## 7. Migration import

1. On a **restored backup** (never the live box), run
   `psql -d atomicdb -f atomicdb-v2/sql/export.sql`. This PR adds every
   AnalysisTask (without lease tokens), DBEvent, RequestNotification, the
   name tables, backlog, snapshots, root tables and AliceGame.
2. `av2-projection import --csv DIR --db meta.sqlite --seq N`, where `N` is
   the sequence number of the v2 log's genesis frame. The import:
   - finds columns by name;
   - parses Postgres booleans and `timestamptz` text;
   - recomputes the per-account totals from the tasks;
   - copies event keys and sources out of the payloads;
   - sets `applied_seq = N`.
3. The projector continues from `N + 1`.

## 8. Numbers

`av2-projection bench` writes a synthetic log with production's shape and
measures projector throughput, `meta.sqlite` bytes per task, and the latency
of the page queries on the result. The synthetic log:

- every task goes request, lease, submit, landing;
- each task has a ping, about 2 events and, for USER tasks, a notice;
- one closure every 20 tasks and the people ops now and then;
- 8 inputs per frame, the way group commit batches them.

Measured on 28-Nov-2026 on this tower (5950X, NVMe), with 1.5M tasks over
30 days, which is production's 50k tasks a day, plus 200 accounts and 400
machines:

| | |
|---|---|
| Synthetic log | 6.86M facts, 3.76 GB |
| Projector | 11.5k facts/s, 7.6k task rows/s (19k facts/s on a 0.37 GB file) |
| Projector peak memory | 465 MB |
| `meta.sqlite` | 1.86 GB, about 1.24 kB per task with its events and notices |

At 200k queue facts a day, the projector needs about 20 s of work per day.
Rebuilding a year of log takes about 2 hours. Nothing waits for it.

| Query (1.5M tasks) | p50 ms | p99 ms |
|---|---:|---:|
| fleet snapshot, measured once per 60 s (v1 does the same) | 33.9 | 67.5 |
| leaderboard, with the snapshot cached | 0.06 | 0.15 |
| clubs | 0.13 | 0.21 |
| contributor page (*) | 1.3 | 1.7 |
| account queue | 0.68 | 1.0 |
| anonymous queue | 0.10 | 0.13 |
| workers of an account | 1.3 | 2.7 |
| notices (bell) | 0.04 | 0.20 |
| milestones | 0.17 | 0.19 |
| worker metrics | 0.05 | 0.09 |
| activity | 4.9 | 8.6 |
| attribution 24 h / 7 d | 4.6 | 5.7 |
| served by requester | 0.58 | 0.81 |
| task history of a position | 0.04 | 0.08 |

(*) Measured on a 300k-task run with 40 accounts, so the rows per account
match the 1.5M run.

For comparison, v1 serves the contributors page in 56 to 102 ms and the
queue page in 28 to 829 ms (web.md 1.6).

The page queries are measured on the projection file itself, without the
production box's I/O. The measured fleet snapshot spends almost all of its
time scanning a day of completed tasks. Hourly buckets (`contrib_hour`)
would make it constant if it ever matters.

## 9. Open questions

1. **SolveTask certificates** (the queue agent is adding the columns). Where
   the compressed certificate lives:
   - Not in `meta.sqlite`. The certificate is the evidence of a closure
     (re-verification, revocation). The projection is a view that can be
     deleted, so it must never hold the only copy.
   - Recommendation: in the store's blob arena (`GraphWrite::put_blob`). The
     queue's `SolveTask` carries the `BlobRef` with `certificate_bytes`,
     `certificate_nodes`, `certificate_format`, `survival_tau`,
     `survival_states`, `advisory_pn`/`advisory_dn` and `telemetry`, and the
     submit's queue record logs them.
   - The projection then mirrors every column except the blob, whose
     reference it keeps so a page can link the certificate. `solve_task`
     already has the size and format columns.

   Earlier note, kept for context: v1 keeps the compressed certificate in the row.
   The queue's `SolveTask` does not carry it. Where it lives in v2 is for the
   queue or stage agent: a blob reference in a fact, or the store's blob
   arena. The projection keeps the sizes and the format.
2. **Notification deviations** (section 4): accepted by the owner, 28-Nov.
3. **Writer-owned tables** (section 2): `Clock` and `Closure` are emitted.
   The meta ops wait for the writer state they describe (campaign votes,
   trust, watched keys, snapshots), which nobody has built yet.
