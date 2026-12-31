# AtomicDB v2: the website

Owner decision of 28-Nov-2026 (closes plan question D6): the whole AtomicDB
website moves to Rust with v2. Pages are rendered by Leptos on the server,
inside the same binary as the graph. WASM is used only for the interactive
pieces ("islands"). Django keeps OpenBench (SPRT) and the logins. v2 reads
Django's session, so signed-in visitors stay signed in. Every URL stays the
same.

This document has three parts:

1. The inventory of what v1 serves today, with measured latency.
2. The target design, and what crate `av2-web` already implements.
3. How to build, run, test and measure it.

The numbers and the open decisions are at the end.

## 1. Inventory of v1 (28-Nov-2026)

The sources are `atomicdb/urls.py`, `atomicdb/views.py` and its sibling
modules, the templates in `atomicdb/templates/atomicdb/` and the assets in
`atomicdb/static/atomicdb/`. No AtomicDB template uses the project-level
`Templates/` directory.

All URLs below are under `/atomicdb/`. Line numbers are in `views.py` unless
another file is named.

Abbreviations in the cache column:

- **SWR**: `page_cache.stale_while_revalidate`. A copy is fresh for 15 s; after
  that an expired copy is served for up to 600 s while one thread rebuilds it.
- **VC**: `vary_on_cookie(csrf_protect(...))`.
- **LFM**: `_live_for_members`. Anonymous visitors get `cache_page(15)` with VC;
  signed-in visitors are served uncached.

### 1.1 HTML pages

| URL | View | Template | Auth | v1 cache | Data the page needs | v2 status |
|---|---|---|---|---|---|---|
| `` (home) | `home` l.6496 | home.html, _board, _contrib_rows | anon | SWR + VC | `metrics.tree_totals` and `activity_totals`; the start position with `_child_moves`; live `WorkerPing` and leased `AnalysisTask` (up to 5); up-next positions by priority; line labels and openings; `worker_metrics`; root pn/dn; campaign cards; leaderboard | **ported** (step 2; the staff-only campaign buttons step 8) |
| `explore/<key>/` | `explore` l.9586 | explore.html, _board, missing | anon; signed in also marks notifications seen | none | Position (all fields); up to 8 parents; `?play=` route and lineage; `_child_moves` with search depth and pending marks; off-tree legal moves and SAN; opening (catalogue or community); won line / witness; raw analysis lines; provenance; request ladder; PV-verify lines; depth rungs (signed in); live request; queue bump and withdraw (own task); name suggestion; campaign credit | **ported** for anonymous visitors, with in-place navigation (section 2.8); signed-in parts todo |
| `lite/` | `lite.lite` lite.py:161 | lite.html | anon | cache_page(15) | position by key or FEN; `_child_moves`; arrow move; won line SAN; first engine line | **ported** (step 3) |
| `map/` | `conquest_map` l.10128 | map.html | anon | cache_page(30) + VC | root key and FEN; `conquest-map.js` fetches `api/map/v1` | **ported** (static shell, v1 JS) |
| `endgames/`, `endgames/<ending>/`, `endgames/look/` | new (Max, 29-Dec-2026) | `pages/endgames.rs`, `assets/endgame.js` | anon | fresh | the finished tables of `AV2_ENDGAMES_DIR` (`av2-tb/src/endings.rs`); `look/?fen=` answers `{now, men, play}`: every man on every square, and the legal moves (captures need `AV2_ENDGAMES_SYZYGY`) | new |
| `proof/<key>/`, `proof/<key>/look/` | new (math_god and jean_heibig, 31-Dec-2026) | `pages/proof_walk.rs`, `assets/proof-walk.js` | anon | fresh | the uploaded proof of a position, when it reaches at most 1,000,000 positions with the winner to move; `look/?play=` (UCI moves, comma separated) answers `{fen, winner, length, table, line, moves: [[uci, san, length]]}`: the winner's move, or every reply with the moves that are left after it, the longest first. 202 `{wait: true}` while the proof is being unpacked (`store_site/shelf.rs`: at most 3M positions stay in memory, 30 minutes after the last click) | new |
| `roots/` | `roots.roots_page` roots.py:932 | roots.html, _root_chart | anon | SWR + VC (30 s) | `WatchedKey`, `RootExtreme`, first-move table, named openings, `MainLineSnapshot` and daily history, `root_chart`, vote minimum, `?sort` | **ported** (step 2: chart, main line by day) |
| `queue/` | `queue_page` l.7908 | queue.html, backlog box | anon | LFM | the viewer's own requests and when they will be done; a bar with the shares of the last hour; `lanes.queue_table` (per account: waiting, share, oldest); ingest backlog; propagation lag; nodes in the last hour; backlog box | **ported** (step 2: backlog box, adopt buttons for accounts; receipts todo) |
| `queue/anonymous/` | `queue_anonymous` l.7963 | queue_anonymous.html | anon | LFM | `contributors.present_anonymous` | **ported** (step 3) |
| `queue/<user>/` | `queue_user` l.7972 | queue_user.html | anon (owner controls) | LFM | `contributors.present_queue`, own subscriptions | **ported** (step 3; the subscriptions block todo) |
| `user/<user>/` | `contributor` l.8345 | contributor.html | anon (owner controls) | none | worker pings, queue rows, fleet snapshot, suggestions, badges, sparkline | **ported** (step 4): owner controls post to v1 URLs |
| `user/<user>/workers/` (fragment) | `contributor_workers` l.8386 | _contributor_workers.html | anon | cache_page(30) | every `WorkerPing` of the account and the fleet snapshot | **ported** (step 4) |
| `workers/` | `active_workers.workers_page` active_workers.py:378 | workers.html, _workers_rows | anon | cache_page(15) + VC | live `WorkerPing`, current leases, speeds, line labels | **ported** (step 4) |
| `contributors/` | `contributors_page` l.6694 | contributors.html | anon | cache_page(30) + VC | `contributors.leaderboard` (today, 24 h, all time) | **ported** |
| `clubs/`, `clubs/<slug>/` | `clubs_page` l.6714 | clubs.html | anon | cache_page(30) + VC | `contributors.present_clubs` | **ported** (step 4) |
| `proofs/`, `proofs/<user>/` | none (v2 only, 23-Dec-2026) | none | anon (a discreet account's own page: the account) | page cache | `PROVARI_ACCEPTED` / `PROVARI_REJECTED` events (50 rows) | new |
| `milestones/` | `milestones_page` l.6731 | milestones.html | anon | cache_page(15) + VC | `DBEvent` feed (12 rows) | **ported** (step 2) |
| `campaigns/` | `campaigns` l.8959 | campaigns.html | anon (staff buttons) | none | waiting `Campaign`s, reach, root pn/dn | **ported** (step 2; staff buttons step 8) |
| `docs/`, `docs/<slug>/` | `docs`, `docs_page` l.10094 | docs.html, docs/*.html | anon | cache_page(30) + VC | constants only | **ported** (step 2: v1 bodies extracted by `pages/docs/extract.py`) |
| `notifications/` | `notifications_page` l.8077 | notifications.html | login | none | `RequestNotification` (50) | **ported** (step 2), and the bell in every header |
| `notifications/settings/` | preferences.py:256 | notification_settings.html | login | none | `ContributorPref`, `WorkerServing`, pings, campaigns | **ported** (step 4 GET, step 6 POST) |
| `suggestions/` | `suggestions` l.8004 | suggestions.html | approver | none | pending and resolved suggestions, flags, hidden names, routes | **ported** (step 4, GET; step 8, the forms' POSTs and the rows from the projection) |
| `fun/`, `fun/alice-atomic/`, `fun/tictactoedb/`, `fun/alice-atomic/play/<token>/` | funquests/views.py | funquests/*.html | anon / token | cache_page(30) | static, or `AliceGame` | **ported** (step 4; `play/<token>/` and the game API in section 2.15) |
| `method/`, `me/`, `user/<u>/queue/` | redirects | | | | | **ported** (step 3) |
| `sitemap.xml` | `sitemap` l.10150 | XML | anon | cache_page(3600) | catalogue and community keys present in the tree | **ported** (step 2) |

### 1.2 Write endpoints

These are POST, with session and CSRF unless stated. Django keeps serving
them until v2 ports them, and the v2 pages post to the same URLs.

| URL | Auth | What it writes |
|---|---|---|
| `request/<key>/` | anon or session | `_queue_request` (AnalysisTask, RequestLog); 503 `busy` with `Retry-After` |
| `request-unexplored/<key>/` | anon or session | `enqueue_unexplored_children` |
| `request-moves/<key>/` | login | up to 64 moves |
| `pv-verify/<key>/` | anon or session | `enqueue_pv_verification` |
| `goto/<key>/<uci>/` (GET) | anon | materialises the child and redirects |
| `fen/` | anon | opening search or FEN/PGN jump; may create a Position |
| `backed-source/`, `proven-line-end/`, `borrowed-source/` (GET) | anon | walk a chain and redirect (read-only except `proven-line-end`) |
| `suggest/<key>/`, `campaign/propose/`, `campaign/<id>/vote/` | anon (voter cookie) | suggestions, campaigns, votes (**ported**: the vote in step 6, the others in step 8) |
| `campaign/<id>/state/` | staff | activate, pause or finish a campaign (**ported**, step 8) |
| `names/vote/<key>/` | anon (voter cookie) | `OpeningNameVote` (**ported**, step 8) |
| `suggestions/`, `suggestions/flags/`, `suggestions/hide/`, `suggestions/line/` | approver | name review (**ported**, step 8) |
| `notifications/` (POST), `notifications/settings/` | login | marks notifications seen; preferences (**ported**, step 6) |
| `queue/bump/<id>/`, `queue/cancel/<id>/`, `queue/clear/`, `queue/lifo/` | login | own queue (**ported**, step 5) |
| `queue/adopt/`, `queue/subscribe/` | login | backlog adoption and subscriptions |
| `fun/alice-atomic/api/...` | token | game state (**ported**, section 2.15) |

### 1.3 Public JSON API

None of these are cached, unless stated.

- `api/query`
- `api/principal-variations`
- `api/backed-source`
- `api/frontier/<key>/`
- `api/live-request/<key>/` (ported to v2: section 2.6)
- `api/roots` (SWR 30 s)
- `api/map/v1` (snapshot file with ETag)
- `names/votes/`
- `api/request`, `api/request-children`, `api/my-queue`, `api/my-workers`,
  `api/queue-bump/<id>`, `api/queue-cancel/<id>`: csrf-exempt, credentials in
  the body.

The read API (`api/query` and its siblings) belongs to the API agent's
golden file (plan phase 5). The pages call it by URL, so it can move
independently.

### 1.4 Worker protocol

`api/lease`, `api/heartbeat`, `api/submit`, `api/release`,
`api/solve/acquire`, `api/solve/heartbeat` and `api/solve/submit`. They are
out of scope here.

### 1.5 Shared template, assets and settings

**base.html.** Every page except lite and the partials extends it. It
provides:

- a pre-paint script (theme, notation, hidden columns, board colours) that
  runs before first paint;
- the header and nav (three groups);
- the identity zone: sign-in links, or the account's name, the notification
  bell (10 rows plus the unseen count) and a link to account settings;
- the settings panel;
- the footer;
- three inline scripts at the end: notation swap, eval mode and column
  toggles.

**Assets.** CSS and JS loaded on every page:

- `atomicdb.css` (88 KB)
- the Chessground base, brown and cburnett CSS
- `theme.js`, `notifications.js` and `settings.js` (deferred)

Assets loaded by one page only:

- **explorer:** `board.js` plus Chessground 10.1.1 (vendored ESM, 32 KB) and
  about 60 KB of inline scripts;
- **map:** `conquest-map.css`, `conquest-map.js`, d3 7.9.0 (280 KB);
- **roots:** `name-votes.js`;
- **fun pages:** their own JS.

**Legal moves.** The explorer computes them on the server with pyffish and
embeds them as JSON. A move on the board navigates to `goto/<key>/<uci>/`,
which applies it on the server and redirects. No client-side move generation
exists today: no ffish.js, no WASM.

**Settings.** These were read on production on 28-Nov-2026, read-only:

- Django 4.2.30, gunicorn with 5 gthread workers × 8 threads.
- `SESSION_ENGINE` is the default `django.contrib.sessions.backends.db`.
  Sessions live in the default database, which on production is the SQLite
  file `/opt/openbench/db.sqlite3` (about 1,329 rows). AtomicDB's data lives
  in Postgres.
- The cookie is `sessionid` (two weeks, HttpOnly, SameSite=Lax), with the
  JSON serializer and no `SECRET_KEY_FALLBACKS`.
- `AUTHENTICATION_BACKENDS` is `ModelBackend`; `AUTH_USER_MODEL` is
  `auth.User`.
- The CSRF cookie is `csrftoken`, with `CSRF_USE_SESSIONS = False`.
- Context processor `atomicdb.notifications.identity`.
- HTML is minified by `django-htmlmin`; static files are served by
  whitenoise.

### 1.6 Measured latency of v1

All runs were on 28-Nov-2026, around 08:00 UTC, while the box was busy (load
average about 9). Every request was anonymous, one at a time, at most one per
second. Two measurements:

- **Server.** curl on the box against gunicorn at `127.0.0.1:8000`, so there
  is no network. This is the time to first byte (TTFB) in ms. The first
  request is the cold-cache visitor (no cookie, so `cache_page` never
  applies); requests 2 to 4 come with the cookie.
- **Wire.** From this tower (Spain) to `https://belzedar.duckdns.org`.
  Sizes are brotli, as sent; "raw" is the uncompressed HTML.

| Page | Server TTFB: first, then 2-4 (ms) | HTML on the wire / raw |
|---|---|---|
| home | 1,103, then 205 / 68 / 82 | 11.9 KB / 44.5 KB |
| explorer (start position) | 148, 226, 297, 164 (never cached) | 21.6 KB / 85.0 KB |
| roots | 1,221, then 7 / 4 / 3 (8.4 s cold seen from outside) | 75.2 KB / 835 KB |
| queue | 829, then 30 / 28 / 28 | 6.5 KB / 20.6 KB |
| contributors | 76 / 102 / 60 / 56 | 6.9 KB / 34.4 KB |
| map | 26 / 32 / 30 / 46 | 7.1 KB / 22.8 KB |
| workers | 1,168, then 463 / 472 / 395 | 27.7 KB / 232 KB |

## 2. Target design

### 2.1 Process and routing

`av2-web` is a library. The v2 server binary (the one that owns the graph)
mounts its axum router, and the crate's own `av2-web` binary serves the same
router over a fixture for development.

In production, nginx sends the ported page URLs (section 1.1) and
`/static/atomicdb/` to v2, and everything else to Django, as today. A page
moves by adding one `location` line, and moves back by removing it. Once all
AtomicDB pages are ported, `/atomicdb/` goes to v2 as a whole.

### 2.2 Reading the graph: `SiteRead`

The pages never see the store. They call `av2_web::read::SiteRead`
(`src/read.rs`). It is object-safe and `Send + Sync`, and it returns
page-shaped records whose semantics the rules have already decided: a row's
score, whether it is backed, borrowed or a repetition, its mate distance.
The web layer only formats them.

One naming note: the core crate already has `av2_model::GraphRead`, the
low-level trait the rules use (records, edges, keys). `SiteRead` sits on top
of it, so it gets its own name.

`SiteRead` methods:

- `explorer(key, route) -> ExplorerView`. This covers the position, its rows
  in display order, the legal moves with SAN, the line along the route, the
  opening, the parents, the request state and the live request.
- `roots()`, `queue()`, `leaderboard()`, `workers()`, `totals()`,
  `live_request(key)`, `root_key()`.
- `epoch()`, and `page_version(kind, key)` for caching (section 2.4).

**How the store implements it.**

- **Records and edges.** These come from the mapped columns through
  `GraphRead`: one contiguous read per position and its children.
- **Row semantics** (`views._child_moves`: rank, tier, backed, borrowed,
  repetition, returning lines). The rules agent writes these as pure
  functions over `GraphRead`, used both here and by `api/query`, so the
  explorer and the API can never disagree.
- **Legal moves and SAN.** These come from the move generator that the
  preparers already need (FFI to Fairy-Stockfish or a Rust port).
- **Queue, contributors and snapshots.** These come from the in-memory queue
  and the relational projection (plan D7).

`fixture::FixtureSite` implements `SiteRead` from real production data, so
the pages render today. It was taken from the public API through
`fixtures/build_fixture.py` and `build_site_fixture.py`:

- 41 positions (the start position, its 20 children and 1. Nf3's 20 children);
- the full `api/roots` (499 openings);
- the queue and the three leaderboards.

### 2.3 Rendering

Each page renders its `<main>` with Leptos `view!`, which escapes everything
it prints. The document around it is v1's `base.html`, ported byte for byte
in `pages/shell.rs`: the same head, header, nav, settings panel, footer and
inline scripts. The DOM, class names and texts are v1's, so `atomicdb.css`,
`theme.js`, `settings.js`, `notifications.js`, `name-votes.js` and
`conquest-map.js` work unchanged.

The visual check compared element boxes at 1280 × 900:

- **Explorer:** header, opening line, tools row, board, request row and all
  21 table rows are at identical positions and sizes in v1 and v2. The only
  difference is the request row's height, and it is a data difference: v1's
  page had a third PV line, which makes the select wrap.
- **Contributors:** every measured box is identical, down to the document
  height (1,808 px).

The explorer's small v1 scripts that need no server data were moved verbatim
into one deferred file, `assets/explore.js`. They cover the proposal tabs, the
stale-reload helper, play-a-line, keyboard shortcuts, FEN copy and folding of
unanalysed rows. One line changed: the tabs script now finds its row by
selector instead of through `document.currentScript`.

### 2.4 Caching, ETag and compression

**The page cache.** Rendered pages are cached by URL (path and query), keyed
on `SiteRead::page_version(kind, key)`.

`page_version` must not be the global commit epoch. The graph commits every
few milliseconds, so a page keyed on the global epoch would never hit the
cache. Instead:

- an explorer page's version is the largest record version
  (`av2_model::Core.version`, the batch sequence number of a record's last
  change) among the position, its children and its live request;
- the global pages (roots, queue, contributors) use the epoch of the
  snapshot they are built from, rebuilt every 15 to 60 s as in v1.

The fixture answers `epoch()` for everything.

**What a cache entry holds.** The two shared pieces of the page, before and
after the identity zone, plus the anonymous variant fully assembled and
precompressed: brotli quality 5 and gzip level 6. The anonymous variant
depends only on the URL, because the sign-in links carry the path. An
anonymous hit is a hash-map lookup and a refcounted `Bytes` clone.

**Signed-in visitors.** The account's identity zone is spliced between the two
cached pieces and gzip level 1 is applied on the fly: 175 µs at the median for the explorer.

**Headers.**

- `ETag` is `"<version>-<xxh3 of the anonymous body>"`, with `-u<id>` added
  for a signed-in variant. A matching `If-None-Match` gets a 304 without a
  body.
- `Cache-Control: public, no-cache` (`private` when signed in), so browsers
  always revalidate and get a 304 whenever the page has not changed.
- `Vary: Accept-Encoding, Cookie`.
- `Server-Timing: app;dur=…`.

**Static files.** `av2-web assemble` copies v1's static tree, the v2 assets,
OpenBench's `logo.svg` and the WASM bundle under `target/site/static/`. It
writes `.br` (quality 11) and `.gz` (level 9) siblings for text files. The
server loads all of it into memory at start and serves it with strong ETags:

- a `?v=<digest>` URL is `immutable` for a year;
- anything else (the islands bundle in `pkg/`) gets `no-cache`: it is revalidated with its ETag on every use. Step 2 changed this from `max-age=3600` after a stale bundle survived a rebuild in testing.

The `?v=` digest is v1's `static_version` idea: the first 10 hex characters
of a digest of the whole tree.

**Slow pages are rebuilt in the background (step 2).** Each route has a
policy:

- `Fresh` re-renders inline when its version changes (the explorer: 3 ms).
- `StaleWhileRevalidate` serves the outdated copy at once, for up to 600 s as
  in v1, while one blocking task rebuilds it (roots, home). One rebuild runs
  per URL; the `rebuilding` set dedupes them.
- `PerAccount` keeps one entry per account, for pages whose body depends on
  the visitor (the queue page's adopt buttons).

`Static` pages (docs) have version 0, so they render once per process.
### 2.5 CSRF without per-visitor HTML

v1 puts a per-visitor `csrfmiddlewaretoken` in every form, which is why its
pages vary by cookie. v2 keeps the HTML identical for every anonymous visitor
instead:

- the forms carry an empty token;
- a few lines in the base script fill it in from the `csrftoken` cookie.
  Django 4.1 and later accept the raw 32-character cookie secret as the form
  token;
- a visitor without the cookie gets one minted the way Django mints it.

The request island sends the same value in `X-CSRFToken`, as v1 does. The
cost is that a visitor without JavaScript cannot post the name-suggestion and
campaign forms (decision W2). When v2 serves its own write endpoints, it can
check `Origin` and `Sec-Fetch-Site` together with the SameSite cookies, which
works without JavaScript.

### 2.6 Islands, board and legal moves

There are two islands. Both are hydrated on idle by Leptos's island script,
so they are off the critical path: first paint never waits for WASM.

**`Board`** (`islands/board.rs`) replaces `board.js`.

- On the server, it renders v1's board `div` with its data attributes.
- In the browser, it mounts Chessground through a 60-line JS glue
  (`chessground_glue.js`; renamed from `board_glue.js` on 30-Nov so browsers holding a 30-day-cached copy load the new one) on v1's vendored build. Chessground is a JS library;
  there is no Rust equivalent worth the weight.
- The island owns the decisions: `from → [to]` destinations, promotion (queen
  by default, as in v1), the `goto` URL with the route, orientation in
  sessionStorage, the arrow colour from settings and its live update, and
  the reset when the page comes back from the back/forward cache.

**`RequestRow`** (`islands/request.rs`) replaces v1's 450-line request
script. It ports:

- the three POSTs (`request/`, `request-unexplored/`, `pv-verify/`) with
  every v1 answer text;
- the retry on a busy server (`Retry-After`, up to 9 attempts);
- the descent notes;
- the `api/query` watch that reloads when the analysis lands;
- the live line polled from `api/live-request/` (every 20 s, at most 200
  times, paused while the tab is hidden);
- the cascade line from `api/frontier/`;
- `then_verify`, a choice of the settings since the page of 30-Dec-2026.

**Legal moves.** The server keeps sending them, exactly as v1 does. The
owner's brief named ffish.js, but nothing in v1's user experience needs
client-side move generation: every move is a page load through `goto`, and
the v2 server needs a move generator anyway (SAN for the table and the
preparers' child keys).

The atomic-only ffish build from Atomic-Stockfish (`tests/js/dist`, 266 KB
WASM) would be loaded lazily, only by a feature that plays several moves
without a page load (an analysis board, for instance). None exists yet.
Decision W1.

### 2.7 Session bridge (`auth.rs`)

`DjangoSqliteSessions` opens Django's SQLite file read-only and does what
`AuthenticationMiddleware` does:

1. Read the `sessionid` cookie and find its `django_session` row, which must
   not be expired.
2. Verify `signing.loads` with salt `django.contrib.sessions.SessionStore`:
   HMAC-SHA256 over `SECRET_KEY`, base64, zlib when the payload starts with
   a dot, then parse the JSON.
3. Check that `_auth_user_backend` is `ModelBackend`, and that
   `_auth_user_id` points to an active `auth_user`.
4. Check that `_auth_user_hash` equals `salted_hmac` of the stored password.
   A password change therefore signs every session out, as in Django.

Answers are cached for 10 s per session key, and the bridge never writes.
The tests use vectors that Django 4.2.30 itself produced with a test key.

Step 2 ported the notification bell: list, unseen badge (`99+` above 99) and "mark all read", from `SiteRead::notices`. Not ported yet: the approver flag, which needs `OpenBench_profile.approver`; and
`SECRET_KEY_FALLBACKS`, which production does not use.

### 2.8 In-place navigation in the explorer (step 2)

Owner decision W3 (28-Nov): keep the islands and go further. Moving through
the tree must not reload the page.

- **Server.** `GET /atomicdb/nav/explore/<key>/?play=…` returns the explorer
  page as JSON: `{url, title, description, canonical, main}`. `main` is the
  page's exact `<main>` content, rendered once and cached per page version
  like the page itself, precompressed (5.9 KB brotli against 11.6 KB for the
  whole page). A test checks that the JSON's `main` is byte-for-byte the
  page's `<main>`. This is a new, v2-only URL; no v1 URL changes.
- **Client (`assets/explore-nav.js`, 150 lines).**
  - It intercepts clicks on explorer links (move table, line box,
    transpositions, opening name) and on board moves (`atomicdbNavigate`,
    called by the board island).
  - It fetches the JSON, swaps the content of `<main>` and pushes the URL.
  - The mounted board island is moved into the new content and told the new
    position (`window.__av2BoardUpdate`): Chessground is never torn down.
  - Other islands in the new content are hydrated with Leptos's own
    `__hydrateIsland`.
  - The kept v1 behaviours rerun (`atomicdbExploreInit`: tabs, play-a-line,
    FEN copy, row folding), as do notation, eval mode and CSRF fill.
  - The first move of the table is loaded 200 ms after a position opens, and
    hovering a link loads it after 60 ms, at once on touch: 64 answers are
    kept, for a minute each. An early load sends `X-Early: 1` and leaves the
    position's notices unread; the click then counts the visit. A `goto/` link is never prefetched, because it
    writes.
  - Back and forward replay through `popstate`.
- **Cleanup.** The old position's timers stop: the request row compares
  `window.__av2Gen` before every poll, and play-a-line listens for
  `atomicdb-leave`.
- **Fallback.** Anything unexpected falls back to v1's full page load: the
  WASM not yet loaded, a fetch error, a missing board, a modified click.
- **`goto/` moves.** These need the server to create the child first. The
  navigator follows the redirect, then loads the JSON of the final URL, so
  there is no page load there either.

Measured in headless Chrome against the local release server, fixture data,
8 moves each:

| | In-place navigation | Full page load (v2, localhost) | Full page load (v1, production) |
|---|---|---|---|
| Click, not prefetched | 7.4 to 27.6 ms (median about 16 ms; includes the server's render and compression on a miss) | first paint 88 to 188 ms | first paint 352 to 600 ms |
| Click after hover (prefetched) | **3.2 to 4.9 ms** | | |
| Back | 3.4 to 8.0 ms | | |
| Navigation JSON time to first byte (loopback HTTP) | 1.2 ms p50, 1.6 ms p90 | | |
### 2.9 The real store behind `SiteRead`, inside av2-server (step 3)

**One binary.** Per the plan, the website runs in the process that owns the
graph. av2-server has a `web` cargo feature. With it, the flag `--web ADDR`
starts a tokio runtime on its own thread that serves `av2_web::server::router`.
The `/metrics` endpoint stays on its own std thread.

```
cargo build --release -p av2-server --features web
av2-server --db DIR --rules pipeline --web 127.0.0.1:3000 --site-root target/site \
    --origin https://belzedar.duckdns.org [--django-db /opt/openbench/db.sqlite3 --secret-file .../secret.key]
```

The store allows one writer per directory and has no read-only open, so a
separate web process cannot read it. The website therefore lives in the
writer's process, and reads through the same `av2_store::Reader` the writer
publishes.

**`StoreSite`** (`src/store_site.rs`, feature `store`) implements `SiteRead`
from these sources:

- **The explorer** comes from one `Reader::read` call per page, a seqlock
  that never mixes two commits. The closure copies the position, its edges
  with their children's `Core`/`Ext`, the parents and the route walk.
  - Values: `av2_rules::conv::best_known_eval`, flipped to the side to move.
  - Backed: `backed_plies` and `backed()`; walked when the position has no
    `nodes_invested` and no `backed_nodes`.
  - Mate: `mate_in`, plus one for the parent's move.
  - Raw lines: the `analysis` blob's `raw` and `prior_pass`.
  - Won line: the `won_line` blob, with SAN played out by av2-chess.
- **Legal moves and SAN** come from av2-chess. Step 3 added
  `av2_chess::san` (a shim export of Fairy-Stockfish's `SAN::move_to_san`,
  as pyffish's `get_san`). It is tested equal to pyffish on the 800 or so
  moves of the fixture.
- **pn/dn** come from `av2_proof::SharedProofs::numbers_for`. The home
  page's root pn/dn come from `headline_numbers`.
- **Queue marks, the live request and the request ladder** come from a read
  copy of the writer's `QueueState`. `PipelineRules::publish` is a new hook,
  called in `after_commit` and outside the batch's decisions. av2-server
  uses it to clone the queue into an `Arc<RwLock<QueueCopy>>` at most once a
  second. The copy feeds `live_tasks_of` (queued or running marks, the live
  line), `searched_budget` (depth column) and `completed_max_budget` (the
  next rung).
- **Page version.** The largest `Core.version` among the position and its
  children, combined with the queue copy's generation. A commit elsewhere in
  the graph leaves the page cached.
- **Pages whose data has no v2 source yet** come from the fixture handed in
  as `rest`. These are the relational projection of plan D7: openings,
  contributors, queue lanes, snapshots, milestones, campaigns, notices and
  account queues. Each method says so in a comment.

**Not exact yet.**

- Rows come from `av2_view::explorer::explorer_table`, the one explorer-row
  function `api/query` also uses: v1's order `(-rank, floor, …)`, values,
  `borrowed`, `claim`, `repetition`, `blocked`, `returns`, pn/dn, pending
  marks, the arrow, `_moves_summary`.  The active route is the validated
  `?play=`, else the canonical line from the start position (v1
  `_canonical_route`); the breadcrumb shows that line too.  The page draws
  v1's chips from them: `returns after …Bf8 Bh6 Be7` / `in 3` with the exit
  in the tooltip, `repetition`, `repeat = draw` on a blocked repetition that
  is the arrow, the `unconfirmed mate` / `unconfirmed win` claim mark, and a
  blocked move has no link.  v1's `writing` mark has no v2 counterpart (no
  ingest queue: group commit applies a submit with its batch).
- **Open claims (contract with the landing agent).** `StoreSite::with_claims`
  takes an `OpenClaims` = `Arc<dyn Fn(PosId) -> Option<av2_view::source::ClaimKind>
  + Send + Sync>`.  The server wires it to the writer's claim book (D4,
  `av2_closure::ClaimBook::open_on(position)`, a published read copy like the
  queue's), answering `Mate` when any open claim of the position is a mate
  claim, else `Tb`, `None` without an open claim (v1 `_open_claims`; only
  open rows are asked).  Unwired, no row shows a claim mark.
- The live line uses the short wording ("Waiting for a worker · N nodes",
  "Searching now on M · N nodes"). v1's place-in-queue and time estimates
  are not ported yet (`queue_ahead` is available on the copy).

**Feature flag and tests.** Without `store`, nothing above is compiled: CI's
default build and the pages' tests keep using the fixture. With it,
`cargo test -p av2-web --features store` builds a real store in a temporary
directory (the start position and its 20 children, through
`Store::batch()`/`commit`). It checks the rows, the order, SAN, the route,
the parents and the page version, and renders the explorer page from it.

### 2.10 The remaining pages (step 4)

Step 4 ports every v1 AtomicDB page that was left, except the Alice Atomic
game page and its API (below). Each page renders from a new `SiteRead`
method that returns v1's data with v1's names; the page module does the
formatting and, where v1 computes something from those rows, the same
computation:

| URL | `SiteRead` | Page module | Cache | v1 equivalent |
|---|---|---|---|---|
| `workers/` | `workers()`: the live pings with their task and speed, and the quiet slots of the same accounts | `pages::workers` (groups by account and server: `active_workers._groups`, `_servers`, `_natural`, `server_of`, ported) | `Fresh` | `cache_page(15)` |
| `user/<u>/` | `contributor(u, every_worker)`; `account_named_any_case(u)` | `pages::contributor` (`_spark` geometry, `_badges`, `_queue_receipt`) | `PerAccount`: one shared copy per URL, plus one per account looking at its own page | none |
| `user/<u>/workers/` | `contributor(u, true)` | `contributor::workers_table` (bare fragment) | `Fresh` | `cache_page(30)` |
| `clubs/`, `clubs/<slug>/` | `clubs()` | `pages::clubs` (shared places on ties) | `Fresh` | `cache_page(30)` |
| `notifications/settings/` | `account_settings(u)` | `pages::settings` (`_worker_label`, the serve-order names) | never cached (`private, no-store`) | none |
| `suggestions/` | `suggestions()` | `pages::suggestions` (outcome sentences) | never cached | none |
| `fun/`, `fun/alice-atomic/`, `fun/tictactoedb/` | none | `pages::fun` | `Static` (version 0) | `cache_page(30)` |
| `new/` | new: what changed, a line per change (`CHANGES`; each release adds its lines and pictures) | `pages::whats_new` | `Static` (version 0) | none |

**v1 rules kept.**

- `user/<u>/`: a name typed in another case redirects to the account's page
  when exactly one account matches; a name with no activity is a 404 ("No
  AtomicDB activity under that name (yet)."), except for the visitor's own
  account, whose page exists from the first visit; usernames are cut at 64
  characters. The titles say "Your" only to the account itself, and only
  there do the withdraw buttons, "Clear my queue" and the receipt of a queue
  button (`?cancelled=<id>`, `?cleared=N&handed=M`, ...) appear.
- `clubs/<slug>/`: the slug is lower-cased and cut at 16 characters; an
  unknown one is a 404 ("There is no club with that name.").
- `notifications/settings/`: anonymous visitors are sent to
  `/login/?next=...`.
- `suggestions/`: anonymous visitors go to `/login/`, accounts that are not
  approvers to `/index/` (v1 `_approver_gate`). The session bridge now reads
  `OpenBench_profile.approver` (`User.approver`).
- The Alice Atomic page reads its CSRF token from `data-csrf`: the shell's
  token script now fills `[data-csrf]` too (decision W2).

**What stays on Django.** The forms of these pages post to v1's URLs, so
nginx has to send the POSTs of `notifications/settings/` and `suggestions/`
to Django while their GETs go to v2 (a `map` on `$request_method`; snippet in
the step-4 PR; step 6 moves the settings POST to v2, section 2.12).
`fun/alice-atomic/play/<token>/` and `fun/alice-atomic/api/*` read and
write `AliceGame` rows: section 2.15 ports them.

**Data sources.** Every new method is answered by the fixture for now, in
the `FixtureSite` and in `StoreSite` (through `rest`). The fixture comes from
production pages read anonymously on 28-Nov-2026
(`fixtures/build_people_fixture.py`: the workers page, Torom's page and
workers fragment, the six clubs), plus `fixtures/account.json`, made up, for
the two signed-in pages. The real sources, once `av2-projection` is merged:

- `workers()`: `MetaReader::live_pings(now, LIVE_SECONDS)` and the quiet pings
  of the same accounts (no helper yet: `WorkerPing` heard in the last day,
  not in the live window), each ping's task from the queue copy
  (`current_task_id`, else the tokenless lease of its machine) with its line
  label from the graph, and the speeds (`contributors.speeds`).
- `contributor()`: `MetaReader::contributor(u, now, every_worker)`; the places
  of the waiting rows from the queue copy (`queue_ahead`); the line labels from
  the graph; the "3 minutes ago" words with `time::ago` (Django's `timesince`,
  ported).
- `clubs()`: `MetaReader::clubs(now)` as it is.
- `account_settings()`: `Pref` and `Serving` from the queue copy, the pings,
  `notify_ready` from the projection, the open campaigns.
- `suggestions()`: `MetaReader::suggestions`, `open_flags`,
  `community_names`, `routes`, with line labels from the graph.

### 2.11 The signed-in explorer and the site's write doors (step 5)

**What a signed-in visitor gets on the explorer** (v1 explore.html under
`viewer`), from `SiteRead::viewer(key, user, is_staff) -> ViewerExplorer`
and `pages::viewer`:

- the depth slider of the request button (`depth.context`), for staff and
  for accounts that ran a worker in the last seven days (`may_choose`). It is
  part of the `RequestRow` island: the stop goes out as `budget`, the last
  stop (the searches below the position) after `window.confirm` with
  `confirm=1`, index 0 sends nothing; the tooltip and the button follow the
  slider as in v1;
- "Your request here is #N in the visitor queue", "Move to front" and
  "Withdraw" for the account's own PENDING request (`bump_control`,
  `withdraw_control`: the place is not repeated when the live line already
  narrates that request);
- the receipt of a queue button and its Undo (`_queue_receipt`, the same
  function as the account page);
- the multi-select: a checkbox in the chip cell of every row that can be
  requested (open, not blocked; off-tree replies count as unanalysed), the
  bar under the table and its depth choice (`depth.bar_context`). v1's script
  is `assets/multiselect.js`, verbatim apart from reading the cap, key and FEN
  from the bar's data attributes and stopping its poll after an in-place
  navigation;
- the account's pending name suggestion prefills the form ("Edit your pending
  suggestion", "Update suggestion"). The anonymous variant of v1 (the pending
  row of the visitor's IP address) is not ported: it would make the shared
  anonymous page differ per visitor (owner decision W7, 29-Nov: dropped;
signed-in prefill only).

These parts differ by account, so a signed-in visitor's explorer (page and
navigation JSON) is cached per account and URL (`Policy::PerAccount`); the
anonymous copy is untouched (test `signed_in_explorer`).

**Notices seen on visit** (v1 `notifications.mark_position_seen`): a
signed-in visit hands `MetaWrite::NoticesSeen { username, key }` to the
writer when the account has an unseen notice on that position. av2-server
hands it to the people door (`PipelineInput::People`, `PeopleInput::notices_seen`,
#411) without waiting for the commit.

**The write doors** (`write.rs`, `server.rs`): `queue/bump/<id>/`,
`queue/cancel/<id>/` (and `undo=1`), `queue/clear/` (`confirm=1`) and
`queue/lifo/`, ported from v1's views line by line: POST only, a session
(else the login, or 401 JSON for the switch), Django's CSRF (cookie secret
against the form token or `X-CSRFToken`, masked or not, plus `Origin`, else
`Referer`, for HTTPS), `back` only when it is a path of this site, the
receipt in the query of the page the click came back to. They call
`SiteWrite::queue`, which av2-server implements over its service as
`PipelineInput::Queue(Input::Bump | Withdraw | Undo | ClearQueue | SetPref)`
(the switch reads the account's current `Pref` from the queue copy and
changes one field). `queue/clear/` is not one input: a 40,000-request clear
made a 24.5 MB record, over the 16 MB log frame, and the writer refused it
(2-dec). av2-server sends `ClearQueue { max: CLEAR_CHUNK }` (2,000) again
until nothing waits (`av2_server::queue_clear`); each chunk commits on its
own. A refused first chunk goes back to the page with `?clear_failed=1`
(JSON: 503 `busy`); a refused later one with `?cleared=N&handed=M&left=K`,
"Withdrew X of Y ... Try again" (JSON: 503 `partial` with `left`). They are
mounted only with a writer: `av2-server --web ADDR --web-writes`. Without the flag, and until nginx sends these POSTs to
v2, Django serves them.

**Store side** (`StoreSite::viewer`): one `Reader::read` snapshot with the
queue copy: `completed_max_budget`, the first rung above it, the account's
PENDING USER task on the position, `front_of_own_queue`, `queue_ahead`
(over `GraphEnv`), `ran_a_worker`; the pending suggestion from the
projection (`MetaReader::suggestions`). Not checked yet: v1's
`Profile.enabled` half of `may_choose` (the accounts' table).

### 2.12 The people doors and the projection-backed pages (step 6)

**More write doors**, mounted with the queue doors (`--web-writes`):

| URL | v1 view | Writer input | Answer |
|---|---|---|---|
| `notifications/` (POST) | `notifications_page` | `PeopleInput::notices_seen(now, user, None)` (not waited) | `back` if it starts with `/atomicdb/`, else the notifications page; JSON `{ok, seen}` without `back` |
| `notifications/settings/` (POST) | `preferences.notification_settings` | `MetaOp::NotifyPref`, `MetaOp::RequestDefault` (field `unanalysed`), `MetaOp::Discreet` (field `discreet`, only when the form carries it), `Input::SetPref` (the fields present, merged with the queue copy's `Pref`), one `Input::SetServing` per machine the page listed | `?saved=1`; anonymous visitors to the login |
| `campaign/<id>/vote/` | `campaign_vote` | `MetaOp::CampaignVote` (people door, waited) | JSON `{status, votes}`, or the home / campaigns page with `?campaign=voted|already|unknown-campaign` and v1's sentence |

The settings form keeps v1's rules: the last value of a repeated field wins
(the hidden `0` before each checkbox), `serve_order` (or the older `serve`),
`parse_serve_for`, `_parse_pick` for the campaigns (`''` follows the account
on a machine row). The vote reads the `atomicdb_voter` cookie (16 to 64
characters of `[A-Za-z0-9_-]`) or mints one (400 days, `HttpOnly`,
`SameSite=Lax`), as v1's `_voter_token`.

**Pages from the projection** (`StoreSite`, with `--meta FILE`):

- `notices(user, limit)`: `MetaReader::notices`, each row labelled by
  `av2_view::lineage` (`route_reading` when the notice's route still
  validates, else the canonical line; "the start position" otherwise). The
  bell asks for 10 rows, the page for 50.
- `account_queue(u)` (and the anonymous queue): `MetaReader::account_queue` /
  `anonymous_queue`, worded as `present_queue` (`… nodes on <machine> ·
  started …`, `· asked …`, `· N more people asked for this`), the waiting
  rows' places from the queue copy (`queue_ahead` + 1).
- `contributor(u)`: `MetaReader::contributor`, the same rows, the workers with
  what they search (labelled), the suggestions (labelled), ranks, spark.
- `campaigns()`: `MetaReader::campaigns("PROPOSED")`, most voted first.
- `account_settings(u)`: `Pref`, the pings and `servings()` from the queue
  copy, `notify_ready` and the ACTIVE/PAUSED campaigns from the projection.

Left out of these rows for now: the opening of a waiting line (needs the
opening catalogue on the web side), a campaign's reach and its root's proof
numbers (a walk of its subtree), the unsolved-root filter of
`_campaign_choices`, and the milestones' wording (still the fixture).

**nginx.** See sections 2.14, 2.15 and 2.17 for the routing after step 8.


### 2.13 No sample data in production; the backlog doors (step 7)

**No fixture in av2-server.** `StoreSite::new(reader, proofs, queue)` holds
no sample data; `with_fixture` adds it for development and tests only. A
page with no real source yet renders empty (the "No events yet." of each
feed) instead of showing the fixture's rows. What now has a real source:

| Data | Source |
|---|---|
| milestones | `MetaReader::milestones(12)`, worded as v1 `_friendly_events` (`Solved: <status> via <closure>`, `Campaign <n> SOLVED: <status>`, else the kind), lines from `av2_view::lineage` |
| the queue table | v1 `lanes.measure_queue`: per account the USER rows PENDING or LEASED on open positions (queue copy) and the nodes served in the last hour (`MetaReader::served_by_requester`), busiest first |
| the backlog box | `QueueState::backlog_counts` (left, held, adopted, adopters), v1's titles and texts (`pages::backlog::BACKLOGS`) |
| the home meters | `MetaReader::worker_metrics` (workers, cores, nodes/s, positions/min), `activity().analyses`, "in queue" from the queue copy |
| open campaigns | PROPOSED and PAUSED, most voted then newest (v1 `WAITING_CAMPAIGN_STATES`); the home shows six and counts the rest |
| opening names | `--openings` (the catalogue) plus, with the `api` feature, the projection's community layer (`api::openings::Openings::current`): the explorer's opening, the opening of a waiting request's line |

Still empty in production after step 7: the roots page, the workers page,
the home's "Now analyzing" / "Up next", progress, proof health,
attribution and active campaign cards, the moderation page's rows, and a
proposed campaign's reach and proof numbers.  Section 2.16 gives all of
them except the moderation rows their real sources; section 2.17 gives the
moderation rows theirs.

**The backlog doors** (v1 `backlog.api_adopt`, `api_subscribe`), with the
other queue doors (`--web-writes`): CSRF, then a session (`format=json`:
401 `{status: sign-in}`, else the login with `next=/atomicdb/queue/%23backlog`).

| URL | Writer input | Answer |
|---|---|---|
| `queue/adopt/` | `Input::BacklogAdopt { backlog, size }` (`size` as Python `int`, 0 when unreadable; 1 to 10,000, one input per 100, for up to 30 seconds) | `/atomicdb/queue/?adopt=<status>&backlog=&n=&dropped=#backlog`, or JSON `{status, adopted, dropped}` (400 `bad-request`, 429 `queue-full` with `Retry-After`) |
| `queue/subscribe/` | `BacklogSubscribe { backlog, size }` (no `size`: the backlog's middle one), or `BacklogUnsubscribe` with `action=unsubscribe` | `?sub=<status>&backlog=#backlog`, or JSON `{status}` |

The box (`pages::backlog`) now shows, to a signed-in visitor:
- the receipt of the click, with v1's sentences (`backlog.receipt`,
  `subscription_receipt`);
- each subscription ("Subscribed, N at a time" and Unsubscribe; "Your
  subscription ended when this list ran out.");
- the places its waiting adopted requests take (`adopted_waiting`), from
  `SiteRead::backlog_viewer`, which reads the queue copy.

**The approvers' "Suggestions (N)" link** (v1 `_suggestions_badge`): a
third per-visitor piece. A page whose `Meta.suggestions_link` is set (the
six v1 views that pass it: home, explorer, contributors, contributor,
clubs, milestones) carries `<!--av2:suggestions-->` in its shared head, on
v1's own line of the nav. `Rendered::with_identity` replaces it with the
link for an approver (`Identity.suggestions_pending`, from
`SiteRead::suggestions_pending`: `MetaReader::pending_suggestions_count`)
and with nothing for everybody else, so the cached copy stays shared. A
signed-in visitor's ETag now also carries the unseen notices and that count
(`-u<id>-n<unseen>-s<pending>`), so a new notice or suggestion is not
answered 304.

### 2.14 The site's request doors (av2-server `api/site.rs`)

Owner decision (29-Nov): v2 takes over only when everything is ported. The
explorer's request doors are ported from v1's session views into
av2-server's API module, which answers them with the same handler as
`/atomicdb/api/` (and on the combined `--web`/`--api` listener the router
sends these paths to it):

| URL | v1 view | Writer step | Answer |
|---|---|---|---|
| `request/<key>/` (POST) | `api_request`, `_api_request_once`, `_queue_request` | `DoorInput::SiteRequest`: the `expect` / chosen-rung target against `completed_max`, then the queue's `Request` (expanding what a walk asks for), `ahead`, `then_verify` | v1's body: `status`, the outcome's own detail (`adopted`, `completed_budget`, the walk counters), `message` of a subtree request, `ahead`, `then_verify`; 404 `unknown-position`, 400 `bad-budget` / `confirm-10b`, 429 `queue-full-account` with `Retry-After: 300`, 503 `busy` with `Retry-After: 2` |
| `request-unexplored/<key>/` (POST) | `api_request_unexplored` | `DoorInput::SiteUnexplored`: solved check, `AccountCap` (receipt), `unexplored_children`, `BulkChildren`, `RequestReceipt`, `BULK_REQUEST` | `{status, queued, candidates}`, `nothing-to-do`, `already-solved`, 429 |
| `request-moves/<key>/` (POST, signed in) | `api_request_moves`, `_request_moves` | `DoorInput::SiteMoves`: `AccountCap`, per move `Door::Click` (no completion) and `Request` with `one_search` (a chosen rung as `only_if_missing`), one `Door::Complete`, `BULK_REQUEST` (`via: moves`). `search=0`: the moves (none given: every legal move, repetitions included) only enter the tree, no cap, no request, statuses `added` / `in-tree`, `via: add` | `{status, counts, moves, ignored, left_out}`; 403 `login-required`, 400 `bad-budget` / `top-rung-single` / `no-moves` / `too-many` |
| `pv-verify/<key>/` (POST) | `api_pv_verify`, `_pv_verify_payload`, `_pv_verify_message` | `DoorInput::SiteVerify`: `AccountCap`, then `Door::VerifyPv` (walk prepared off the writer) | `{status, queued, line, from_tree, plies, covered_plies, message}` with v1's sentences; 400 `unknown-line` |
| `goto/<key>/<uci>/` | `goto`, `_materialise_child` | `Door::Click` with the parent's moves (completes it, EXP-1.2) | 302 to the child with `?play=` or a signed `opening` anchor; the route's loop and repetition guards; 400/409 text of a bad route |
| `fen/` (POST) | `fen_jump`, `_opening_jump`, `_parse_public_position` | `DoorInput::SiteSeed` (with `RequestLog` and `SEEDED` from the box; none from the one-result opening jump) | 302 to the explorer, the opening list, or v1's `missing.html` sentences (400) |
| `backed-source/<key>/`, `borrowed-source/<key>/<uci>/` | `backed_source`, `borrowed_source` | none (reads) | 302 `no-store` with `repetition=1` / `incomplete=1`; 404 missing page |
| `proven-line-end/<key>/` | `proven_line_end`, `_walk_proven_line(materialise=True)` | `DoorInput::SiteProvenLine` only when the read-only walk stops on a ply it would build (`materialise_won_line`, then the cascade of what it closed) | 302 `no-store` |

Rules kept from v1: none of these views is `csrf_exempt` (Django's check:
the `csrftoken` cookie against `csrfmiddlewaretoken` or `X-CSRFToken`, masked
or not, `Origin`/`Referer` against `--origin` over HTTPS), the account is the
session's (`sessionid`), `may_choose` for a chosen rung, the per-account cap
with its `LANE_CAP_HIT` receipt (new queue input `AccountCap`), the hour
receipt of `request-unexplored/` (`RequestReceipt`), the 64-ply route limit,
`?play=` validated move by move against the tree. The opening anchors are
Django-signed with `SECRET_KEY` (`--secret-file`), so a v1 link keeps working.

The two HTML answers (`missing.html` with `fen_error` / `missing_note`, and
`opening_search.html`) render through `ApiState::pages` when a shell is
plugged in, else as a plain page with v1's markup inside (`site::plain_page`).

**nginx.** These paths go to v2 (they need `--api` on the website's address,
or a `location` to the API's listener):

```
location ~ ^/atomicdb/(request|request-unexplored|request-moves|pv-verify|backed-source|proven-line-end)/[^/]+/$ { proxy_pass http://av2; }
location ~ ^/atomicdb/(goto|borrowed-source)/[^/]+/[^/]+/$ { proxy_pass http://av2; }
location = /atomicdb/fen/ { proxy_pass http://av2; }
```

### 2.15 The Alice Atomic game between two people

v1 `funquests/views.py`: a game is two private links, one per side.  Same
URLs, same answers byte for byte, same rules.

| URL | Method | v2 |
|---|---|---|
| `fun/alice-atomic/play/<token>/` | GET | the Alice page with `data-token`, the setup cards hidden and `noindex, nofollow`; "Game not found" (404) for an unknown token. Rendered per request, `private, no-store` |
| `fun/alice-atomic/api/create` | POST (`color`) | 201 `{color, your_url, invite_url}`; 400 bad colour; 429 after 30 games in an hour from one address |
| `fun/alice-atomic/api/<token>/join` | POST | the game (`_respond`: ETag `"<version>"`, `no-store`) |
| `fun/alice-atomic/api/<token>/state` | GET (`since`) | the game; `{"version": N, "changed": false}` when `since` is current; 304 on a matching `If-None-Match` |
| `fun/alice-atomic/api/<token>/move` | POST (`move`, `ply`) | the game, or v1's 400/409 with its `error` sentence |
| `fun/alice-atomic/api/<token>/resign`, `.../draw` | POST (`action`) | the game, or 409 |

**Rules.** Crate `av2-alice`, `rules.rs`: v1's `alice_atomic.py` ported line
by line (v1 does not use pyffish or Fairy-Stockfish for this variant: the
server's rules are its own Python, the browser's `alice_atomic.js`).  Checked
against v1's shared vectors (`atomicdb/funquests/alice_atomic_vectors.json`:
legal moves, a digest of every move's resulting position, check and outcome
for each position), v1's perft counts (20, 400, 9,388, 219,784) and every v1
rules test.  A further 7,803 positions from random games written with v1's
Python rules agree too (`AV2_ALICE_VECTORS=<file>`, not committed).

**Games.** `AliceGame` rows are writer state.  Each API request that may
change a game is one people-door input, `PeopleInput::Alice(av2_alice::Request)`
(av2-server `alice.rs`), decided by `av2_alice::Games::apply` (the views'
logic; v1's row lock becomes the writer's serial order).  A changed game is
logged whole as `MetaOp::AliceGame`; the projection upserts `alice_game`, and
`PeopleState::load` reads them back with `MetaReader::alice_games()`.  The
HTTP side supplies what v1 read from the request and the clock: the method,
Django's CSRF check, the account name, the client address (the last
`X-Forwarded-For` entry), `now`, and for a new game the two tokens
(`token_hex(12)` from the system's random source) and the colour drawn for
`random`.  So the decision is pure and a replay gives the same rows.  The
state poll and the game page read the writer's shared copy without an input;
only a game due to be abandoned (`_expire` on a read) is sent to the writer.

**Byte-compatible.** `av2-alice/tests/data/v1_api_golden.json` holds 24
answers of v1 on production (29-Nov-2026, anonymous, about one request per
second: one game created, both joins, every refusal, moves, draw offers, a
resignation, the 304).  The test replays the 22 the decisions answer with v1's tokens (the two 405s are the HTTP test's)
and compares status, ETag and body byte for byte.  Headers as v1: `Vary:
Cookie` on create and join (v1 read the session there), `X-Frame-Options:
DENY`, the 405 with `Allow` and django-htmlmin's empty page.

**Differences.** None in the answers.  New ids continue from the largest
imported one (v1: the Postgres sequence).  Without an `X-Forwarded-For`
header no address is recorded and the cap does not apply (v1 falls back to
`REMOTE_ADDR`, the loopback behind nginx).

**nginx**, with `--web --web-writes`:

```
location ~ ^/atomicdb/fun/alice-atomic/(play/[^/]+/|api/) { proxy_pass http://av2; }
```

**Before routing it.** The games live in the writer's memory and come back
after a restart only through `PeopleState::load` from the projection.  The
server binary does not call it yet (true for every people table): wire the
startup reload before sending these URLs to v2, or every open game answers
"No such game." after a restart.

### 2.16 The live pages from their real sources (web4)

The pages and sections that rendered empty after step 7 now read the
queue copy, the projection, the graph and v1's stored priority
(`store_site/live.rs`).  The moderation rows are another agent's.

| Page or section | v1 | v2 source |
|---|---|---|
| `workers/` | `active_workers.present` | live pings (heartbeat in the last 180 s) and the quiet slots of the same accounts (the last day) from the queue copy; each ping's task: its heartbeat's `current_task` among the current leases, else its machine's tokenless lease; the speeds from the projection (`MetaReader::speeds`, the searches finished in the last hour); lines from `av2_view::lineage` |
| home "Now analyzing" | `views.home` | the same current leases (a token lease heartbeated, else leased, within `LEASE_MINUTES`; a tokenless one leased in the last hour), the live pings by machine, then the other tokenless leases; five shown |
| home "Up next" | `Position.priority`, top 12 open, leased skipped, 5 shown | v1's stored priority (`v1prio.col`, `--db`), as the lease reads it: a tombstone at `DEAD`, a revived position at 0; the open ones (graph status) by priority then id; the source and route of each one's first PENDING row |
| home counters | `metrics.tree_totals` | the latest `ProgressSnapshot` while younger than 135 minutes, else a census of the graph, with the time it was taken |
| home progress | first moves solved, `closed/total`, `activity_totals` | the start position's children, the counters above, `MetaReader::activity` |
| home proof health | `_proof_health` | the latest `ProgressSnapshot` (`frontier_*`, `human_close_*`) |
| home attribution | `metrics.attribution_windows` | `MetaReader::attribution` (shown when the week has a labelled closure) |
| home campaign cards | `_campaign_context` | ACTIVE campaigns, most voted then id, two shown; their counts (positions, explored, solved) from the census of the positions carrying the campaign label |
| `roots/` | `roots.page_context`, `root_chart.measure` | watch list, records, community names, declared routes, votes, open flags, main-line snapshots and root records from the projection; current values from the graph; the catalogue in its order (`--openings`) |
| `campaigns/` reach | `proposed_campaigns` (daily timer, `MAX_NODES` 300,000) | the same capped walk of the subtree (it does not go below a solved position), a batch of parents per store read, measured off the request once a day |
| `campaigns/` proof | `_campaign_proof_numbers` | `Proofs::numbers_for` of each root (only where the table has a row) |

**What is measured off the request.** v1 keeps its expensive aggregates in a
shared cache (`metrics.shared_snapshot`) refreshed by a timer or the
selector's cycle.  `live::Snap` is that cache: fresh for a while, an outdated
copy served while one background thread rebuilds it, and the first value
measured inline where v1 measures it inline (`required=True`):

| Snapshot | Fresh for | First value |
|---|---|---|
| census of the graph (totals when the hourly capture is old, campaign counts) | 90 s (`PUBLIC_FRESH_SECONDS`) | inline |
| activity (`activity_totals`) | 90 s | inline |
| attribution | 90 s | background (the block is hidden until then, as in v1) |
| roots page rows | 30 s (`PAGE_CACHE_SECONDS`) | inline |
| reach of the proposed lines | 24 h (the timer is daily) | background (no reach shown until then) |
| top 8,192 stored priorities | the process (`v1prio.col` never changes; rescanned with twice as many when their open rows run out) | inline |

The census and the reach walk read the store in short slices: each
`Reader::read` is a seqlock that re-runs when a batch lands, so a long read
would starve.

**Page versions.** The global pages were keyed on the commit epoch, which
changes every few milliseconds, so they were never served from the cache.
The home and the workers page are now versioned on a 15-second clock and the
roots page on a 30-second clock, v1's own cache periods.

**Wording fixed on the way** (compared with production v1 on 29-Nov):
`positions / min` with one decimal below 100; the proof-health block only
with a measured frontier, and the visitor-close sentence only with samples;
`_human` for the campaign counts and the frontier counts; `∞` for an infinite
proof number; the proposed campaign's line hidden when it is its title and
"anonymous" for an unsigned one; the history preview's no-break space; the
roots table's sorting, links and arrows as `roots._sorted`; the main line's
last-position link with its `?play=`.

**Numbers** (29-Nov, this tower, release build, `examples/live_bench.rs`:
2.0M positions, 280 live workers with their leases, 10,000 waiting
requests, the real catalogue, 500 watched positions, 720 hourly snapshots,
14,000 searches in the last hour, 1M closure events in the week):

| Block | Time | Production scale |
|---|---|---|
| census of the graph | 7 ms per 2.0M positions | about 0.8 s for 220M, every 90 s while needed, off the request |
| top 8,192 stored priorities | 11 ms per 2.0M | about 1.2 s for 220M, once per process |
| reach walk of one line | 16 ms (171,200 positions) | about 30 ms at the 300,000 cap, daily |
| attribution query | 333 ms per 1M events | about 6 s for production's 19M events a week, every 90 s, off the request |
| activity query | 7 ms | |

| Page | First request (render + compress) | HTML / brotli | Cached hit p50 / p99 | v1 TTFB from this tower (29-Nov, three samples) |
|---|---|---|---|---|
| `workers/` | 120 ms (lineage labels of 280 leases) | 264 KB / 45 KB | 2.7 / 4.2 µs | 1.72, 1.25, 0.78 s |
| home | 17 ms (35 ms with the first census inline) | 45 KB / 12 KB | 2.7 / 3.0 µs | 5.97, 1.82, 0.65 s |
| `roots/` | 14 ms | 644 KB / 40 KB | 2.5 / 2.8 µs | 3.44, 9.44, 0.24 s |
| `campaigns/` | 1.9 ms | 21 KB / 5 KB | 2.6 / 5.3 µs | 0.38, 0.28, 0.32 s |

A cached hit is what nearly every visitor gets: the home and the workers page
are rebuilt at most once per 15 s and the roots page once per 30 s (the home
and roots in the background, serving the previous copy).

**Not ported yet:** the roots page's "suggested for review" hint
(`name_review.suggested`: needs every account's username) and the "Discord
poll" link of a name under review.

**The doors' HTML pages in the shell.** `av2_web::server::shell_page(state,
title, body, cookies, path)` wraps a `<main>` rendered elsewhere in the site's
document for that visitor (identity zone, bell, sign-in links carrying the
path). av2-server plugs it into `ApiState::pages` when `--web` runs in the
same process, so the request doors' `missing.html` and `opening_search.html`
(section 2.14) get v1's header and footer; until the website is up they stay
on `site::plain_page`.

**Found on the way:** `api/roots` printed the projection's millisecond times
as microseconds (`best_at` of 1970); fixed in the same PR.

### 2.17 The moderation and campaign doors (step 8)

The people door got v1's moderation and campaign decisions in #430
(`av2-server/src/moderation.rs`, `docs/projection.md` section 2). The web
side is a thin layer: `av2_web::people_doors`, mounted with the other write
doors (`--web-writes`). It hands a `PeopleWrite` to `SiteWrite::people`;
av2-server turns that into a `PeopleInput` in `av2_server::web_people`.

| URL | v1 view | Writer input | Answer |
|---|---|---|---|
| `suggest/<key>/` | `suggest_opening_name` | `Suggest` (account, last `X-Forwarded-For` entry) | the explorer, its `play` route revalidated (`SiteRead::validated_play`), `?suggested=<outcome>`; `missing` is v1's 404; a GET goes to the explorer |
| `describe/<key>/` | new (seaside_cliff, 29-Dec-2026) | `Describe`: a text of 10 to 400 characters and an optional `https` link about an opening | the explorer, `?described=<outcome>`; `missing` is a 404; a GET goes to the explorer |
| `suggestions/` (POST) | `suggestions` | `Moderate`, only for `approve`/`reject` with a readable id | `/atomicdb/suggestions/` |
| `suggestions/flags/` | `flag_action` | `ReviewFlag` when `flag` reads | `?review=<outcome>#review` |
| `suggestions/hide/` | `hide_action` | `HideName` for `hide`/`show` | `?hide=<outcome>#hidden` |
| `suggestions/line/` | `line_action` | `DeclareLine` (`clear` = `action == 'clear'`) | `?line=<outcome>#lines` |
| `suggestions/description/` | new | `ModerateDescription` for `approve`/`reject`/`remove` with a readable id | `/atomicdb/suggestions/#descriptions` |
| `names/vote/<key>/` | `name_vote_views.vote` | `NameVote` (voter `u:<account>` or `t:<cookie>`, the cookie merged into a signed-in account) | v1's JSON (404 `unnamed`, 400 `invalid`, 429 `rate-limited`) when the request asks for it (`X-Requested-With: fetch` or `Accept: application/json`), else `/atomicdb/roots/?voted=<status>[&sort=]#op-<key>` |
| `names/votes/` (GET, mounted without a writer too) | `name_vote_views.votes` | none: `SiteRead::name_votes`, from the projection (`name_tallies`, the new `name_votes_of`, `open_flag_rows`) | `{votes: {key: [up, down]}, mine, under_review, min_votes}` for the names shown now, `no-store`; the visitor is the account, else a well-formed voter cookie (none minted) |
| `campaign/propose/` | `campaign_propose` | `ProposeCampaign` (`_campaign_credit`) | JSON `{status, id}` (404, 429, 409 as v1), or with `back` the home page (`back=campaigns`: the campaigns page) `?campaign=<status>#campaigns` |
| `campaign/<id>/state/` | `campaign_state` | `CampaignAction`, staff only | 403 `forbidden` before the writer, 404 `unknown-campaign`, 400 `bad-action` (never redirected), else like the proposal |

Every door checks Django's CSRF first, as the middleware does before the
view. The three review doors then run v1's `_approver_gate`: `/login/`
without a session, `/index/` without `Profile.approver`. Their GETs pass the
same gate and then go to their section of the moderation page. The voter
cookie is v1's `atomicdb_voter`: read, or minted on the answer.

**Writer side** (`web_people.rs`): the two things the people door leaves to
its caller.

- **Campaign label.** `line_san` is v1 `_campaign_line_san`: the
  24-ply preview of `av2_view::lineage::line_labels`, or `start position`.
- **Positions along a declared line, in one writer step.** v1's
  `set_route` makes every ply of the line in the transaction that writes the
  route. Here a `DeclareLine`, or an `approve` whose row carries a line,
  travels as `PeopleInput::WithLine`. It carries the decision and the line's
  movegen, prepared off the writer (`PreparedLine`: the start position, then
  every ply's child and both move lists). Inside the step the writer runs
  the decision's own checks again (`people::line_to_declare`):
  - for a declaration: the line parses and replays, it ends on the position
    given, and that position has a name;
  - for an approval: the row is PENDING, a NEW or EDIT, not a NEW over a
    visible catalogue name, and its line still reaches the position.

  When the checks still hold for that exact line, the writer creates the
  start position if it is missing and runs one `Door::Click` per ply
  (`parent_moves` set, `_materialise_child`'s default). Then it decides, all
  in the same batch (`PipelineRules::people_step`). Otherwise it only
  decides, so a refusal makes nothing.
`--web-writes` also loads the opening catalogue (`--openings`) into the
people state. Without it, `resolve_suggestion` cannot tell a NEW name over a
catalogue name.

**Pages.**

- **The explorer** shows the suggestion box's answer (`?suggested=`, v1
  `SUGGESTION_MESSAGES`). The box opens on a refusal.
  A thank-you stands in the row of tools, its box closed.
- **The description of an opening** stands under the name, only on the
  position the name belongs to (`ExplorerView::description`). "Suggest a
  description" is offered there only; the account's own waiting text comes
  back in the form.
- **The Openings page** shows the answer of a vote sent without the script
  (`?voted=`, v1 `roots.VOTE_MESSAGES`).
- **Campaign buttons.** The campaign owner's buttons are on the home page
  (Pause and Close on a running campaign, Activate and Pause on a proposed
  one) and on the campaigns page (Activate and Pause). They post to
  `campaign/<id>/state/` with `back=1`. A staff visitor's copy of these two
  pages is cached per account (`Policy::PerAccount`). Every other visitor
  shares the usual copy.
- **"Suggestions (N)" nav link.** The approvers' link reuses the splice point
  of section 2.13.

**The moderation page's rows** (`StoreSite::suggestions`, with `--meta`) come
from the projection's copy of the people door's name tables. Two new
`MetaReader` queries feed them: `moderation_suggestions(100, 20)` and
`open_flag_rows()`. They follow v1 `views.suggestions` and
`name_vote_views.flags_context`, `hidden_context` and `routes_context`:

- **Pending.** At most 100 rows, oldest first, each with its address. A
  pending EDIT or HIDE whose name has changed since it was filed shows the
  name now, or `(no name)`.
- **History.** The 20 most recently resolved rows.
- **Flags.** At most 100 open flags, the widest margin of thumbs down
  first. The tallies count the votes on the name shown now
  (`name_tallies`), not the flag's stored counts. Each flag gets
  `can_restore`, `can_remove` and `can_hide`, its link (the declared line,
  else the catalogue's line), and the Discord poll link built from v1's
  default guild and channel.
- **Hidden names.** At most 100, newest first.
- **Declared lines.** At most 200, newest first, each with the name it opens.

A position's name is computed as v1's `current_name`. The catalogue comes
from `with_names`. The community layer and the hides come from
`community_names()`, read at that moment. The labels use the same lineage
reading as the other pages. Without `--meta`, the page reads the fixture in
development and is empty in production.

**The review threshold** is v1's `ATOMICDB_NAME_REVIEW_MIN_VOTES`, read from
the environment (`deploy/etc/atomicdb-v2.env`, default 4, at least 1,
`moderation::min_votes_setting`). The writer uses it where the review flag
is born, and the pages show it (`StoreSite::with_min_votes`: the moderation
page, the Openings page, `names/votes/`).

**Names in cached pages** (v1 `name_votes.invalidate_names`). The
projection's `names_epoch()` changes with every approved name, hide or
removal, and with every declared line set or cleared. `api::openings::Openings`
checks it at most once a second (`CHECK`) and reads the community layer
again when it moves, instead of once a minute. The website folds
`Openings::epoch` into the version of the explorer, home and roots pages
(`StoreSite::with_names_epoch`), and so into their ETag. A cached page is
therefore rebuilt within a second or so of the decision reaching the
projection. The roots page's rows have their own 30-second snapshot, the
same period as v1's page cache, so they can lag by that much, as in v1.
**nginx.** With `--web --web-writes --meta`, nginx can send to v2 every GET of
section 1.1 and these POSTs:

```
location ~ ^/atomicdb/(queue/(bump/\d+|cancel/\d+|clear|lifo|adopt|subscribe)|notifications(/settings)?|campaign/(\d+/(vote|state)|propose)|suggest/[0-9a-f]{64}|suggestions(/(flags|hide|line))?|names/votes?(/[^/]+)?)/$ { proxy_pass http://av2; }
```

The GETs of `suggestions/flags/`, `hide/` and `line/` (v1's gate and
redirect) and of `suggest/<key>/` are served by v2 as well, so these
locations need no `$request_method` split any more.

With sections 2.14, 2.15 and this one (2.16 only reads), nothing under
`/atomicdb/` that writes is left on Django. Once every location above is in
place, `/atomicdb/` can go to v2 as a whole (section 2.1). `names/votes/`
also hands the Openings page's script the poll link of each name under
review (`under_review`), which section 2.16 lists as missing from the page.

## 3. Build, run, test

```
cd atomicdb-v2
rustup target add wasm32-unknown-unknown
cargo install cargo-leptos --version 0.3.12 --locked

# server (ssr) + islands (wasm32, opt-level z, wasm-opt) -> target/site, target/release/av2-web
(cd crates/av2-web && cargo leptos build --release)

# v1 static tree + v2 assets + OpenBench logo + pkg -> target/site/static, with .br/.gz
./target/release/av2-web assemble --v1-static ../atomicdb/static/atomicdb \
    --assets crates/av2-web/assets --logo ../OpenBench/static/logo.svg --site-root target/site

./target/release/av2-web serve --addr 127.0.0.1:3000 --site-root target/site \
    [--django-db /opt/openbench/db.sqlite3 --secret-file /opt/openbench/Config/secret.key]

./target/release/av2-web bench --site-root target/site      # in-process timings
cargo test -p av2-web
cargo clippy -p av2-web --lib --target wasm32-unknown-unknown --no-default-features --features hydrate
```

The server can also be built without cargo-leptos (`cargo build -p av2-web`,
or av2-server with `--features web`, as the release does). Leptos would then
ask for `av2_web_bg.wasm`; `server::hydration_scripts` pins the name to
`av2_web.wasm`, the file cargo-leptos writes, whatever built the server
(test `hydration_asks_for_the_wasm_file_the_build_writes`). The nginx alias
from `av2_web_bg.wasm` to `av2_web.wasm` on the box (PR #462) is no longer
needed but harmless: pages served before the fix may still ask for it.

On its first run, cargo-leptos downloads the `wasm-bindgen` CLI that matches
`Cargo.lock` (0.2.130) and `wasm-opt` (binaryen version_123).

CI is the job `web` in `.github/workflows/atomicdb-v2.yml`: clippy for the
hydrate build, `cargo leptos build --release`, assemble, and a report of the
bundle size. The main job's clippy and tests already cover the ssr build,
because `av2-web` is a default member.

## 4. Numbers (28-Nov-2026, this tower, fixture data)

### In-process

These are the router's own timings: no network, brotli requested.

| Page | Render + compress on a miss | HTML raw | HTML br | Cached hit p50 / p99 |
|---|---|---|---|---|
| explorer, start position | 2.9 ms | 56.6 KB | 11.6 KB | 2.9 / 3.2 µs |
| explorer, after 1. Nf3 | 2.5 ms | 49.1 KB | 10.7 KB | 3.7 / 4.1 µs |
| home | 2.9 ms | 56.4 KB | 11.7 KB | 2.4 / 4.4 µs |
| roots | 20.0 ms | 760 KB | 54.7 KB | 2.5 / 2.7 µs |
| queue | 1.2 ms | 17.9 KB | 5.3 KB | 2.4 / 2.9 µs |
| contributors | 1.7 ms | 35.0 KB | 6.5 KB | 2.4 / 3.1 µs |
| map | 1.7 ms | 26.0 KB | 7.1 KB | 2.4 / 2.7 µs |

A signed-in hit (the identity zone spliced into the cached explorer, gzip level 1 on the fly) takes 175 µs at the median and 357 µs at p99.

### Over HTTP

curl on the loopback, 200 requests, including the TCP connect on Windows:

| URL | p50 | p90 |
|---|---|---|
| explorer | 0.94 ms | 1.27 ms |
| roots | 0.96 ms | 1.17 ms |
| queue | 0.96 ms | 1.21 ms |
| static css | 0.80 ms | 1.05 ms |

The v1 server times, measured on the box, are in section 1.6: 28 ms to
1.2 s, and 150 to 300 ms for the explorer, which v1 never caches.

### First contentful paint

Headless Chrome 1280 × 900, cold cache, three runs (`fcp.ps1` over CDP).
v1 is measured over the internet and v2 on localhost, so compare FCP minus
TTFB (the client's own work) and the bytes.

| Page | v1 TTFB / FCP (ms) | v2 TTFB / FCP (ms) | Transferred, all resources: v1 / v2 |
|---|---|---|---|
| explorer | 245 to 470 / 352 to 600 | 2 / 88 to 188 | 76 KB / 179 KB, of which 106 KB is the WASM bundle (loaded on idle, after FCP) |
| roots | 94 to 316 / 336 to 568 | 2 / 184 to 224 | 116 KB / 91 KB |
| queue | 74 to 611 / 232 to 768 | 2 / 68 to 72 | 43 KB / 35 KB |
| contributors | 100 to 140 / 248 to 296 | 2 / 56 to 228 | 44 KB / 37 KB |

**The WASM bundle.** It is 283 KB raw, 105 KB brotli and 126 KB gzip
(Leptos 0.8.23, wasm-bindgen 0.2.130, `opt-level = "z"`, LTO, wasm-opt).
`av2_web.js` adds 5.2 KB brotli. In step 2 the bundle grew to 300 KB raw and 111 KB brotli, with the board's update hook and the request row's generation check. v1's equivalent (`board.js`, Chessground
and the inline request script) is about 15 KB brotli. See decision W3.

## 5. Decisions (owner, 28-Nov-2026)

- **W1.** Legal moves stay server-sent for now. ffish is not loaded.
- **W2.** Yes: CSRF tokens are filled in by JavaScript.
- **W3.** Keep the islands, and add in-place navigation (section 2.8).
- **W4.** Port v1's home-page sections as they are: done in step 2.
- **W5.** Port everything eventually, low-traffic pages last.
- **W6.** Accepted.

### Step 3 (this PR)

- Ported:
  - `lite/`, standalone and without JavaScript;
  - `queue/<user>/` and `queue/anonymous/`;
  - the redirects `method/`, `me/` and `user/<u>/queue/`.
- `StoreSite` and the av2-server `web` feature (section 2.9).
- `av2_chess::san`.

### Step 4

- Ported: `workers/`, `user/<u>/` and its workers fragment, `clubs/` and
  `clubs/<slug>/`, `notifications/settings/` (GET), `suggestions/` (GET),
  `fun/`, `fun/alice-atomic/`, `fun/tictactoedb/` (section 2.10).
- `User.approver` from `OpenBench_profile`; `time::timesince`/`ago` (Django's
  `timesince` with depth 1).

### Still to port after step 4

- **Done in step 5 (section 2.11):** the signed-in explorer (depth slider,
  multi-select bar, move to front / withdraw, receipts, the pending name
  suggestion, notices seen on visit) and the queue doors.
- **Done in step 6 (section 2.12):** notifications and settings POSTs, the
  campaign vote, and notices, account queues, contributor pages, campaigns
  and settings from the projection.
- **Done in section 2.14:** the request doors, `goto/`, `fen/` and the chain
  redirects, answered by av2-server's API handler.
- **Done in section 2.15:** the Alice Atomic game page and API.
- **Done in step 7 (section 2.13):** the backlog doors with their receipts
  and subscriptions, milestones, the queue table, the home meters, opening
  names, the approvers' "Suggestions (N)" link, and no sample data in
  production.
- **Done in section 2.16:** the roots and workers pages, the home's feeds,
  counters, progress, health, attribution and active campaign cards, the
  campaigns' reach and proof numbers.
- **Done in step 8 (section 2.17):** the moderation and campaign POSTs, the
  staff campaign buttons, the moderation page's rows from the projection,
  and `names/votes/`.
- **Still Django:** nothing that writes (section 2.17, nginx).
