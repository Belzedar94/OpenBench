-- meta.sqlite: the relational projection of the AtomicDB v2 log (plan D7).
--
-- Conventions (docs/projection.md):
--   * table and column names are v1's (`atomicdb_<model>` without the
--     prefix, Django field names) where they mean the same thing;
--   * every time is INTEGER Unix milliseconds, UTC;
--   * booleans are INTEGER 0/1, JSON is TEXT;
--   * positions are referred to by KEY (64 hex), the public identity;
--     `pos_id` (the v2 id) is kept where the log gives it, for joins with
--     the graph, and may be NULL on imported rows;
--   * no secret is projected: lease tokens and sessions stay in the writer.
--
-- Every table is a function of (v1 import, log facts up to `applied_seq`):
-- delete the file and replay to rebuild it.

CREATE TABLE IF NOT EXISTS meta (
    name  TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;

-- v2 id -> key, only for a projector whose resolver does not know every id
-- (`Resolver::answers_all`).  The service reads the key from the graph and
-- leaves this empty.
CREATE TABLE IF NOT EXISTS pos_key (
    id  INTEGER PRIMARY KEY,
    key TEXT NOT NULL
);

-- AnalysisTask: the whole history (the queue keeps only live rows in memory).
CREATE TABLE IF NOT EXISTS task (
    id              INTEGER PRIMARY KEY,
    pos_id          INTEGER,
    key             TEXT,
    generation      INTEGER NOT NULL DEFAULT 0,
    state           TEXT NOT NULL,
    source          TEXT NOT NULL DEFAULT 'AUTO',
    arm             TEXT NOT NULL DEFAULT '',
    budget_nodes    INTEGER NOT NULL DEFAULT 0,
    multipv         INTEGER NOT NULL DEFAULT 5,
    route           TEXT NOT NULL DEFAULT '',
    then_verify     INTEGER NOT NULL DEFAULT 0,
    requested_by    TEXT NOT NULL DEFAULT '',
    also_requested_by TEXT NOT NULL DEFAULT '[]',
    backers         INTEGER NOT NULL DEFAULT 0,
    lane_account    TEXT NOT NULL DEFAULT '',
    queue_seq       INTEGER NOT NULL DEFAULT 0,
    background      INTEGER NOT NULL DEFAULT 0,
    machine         TEXT NOT NULL DEFAULT '',
    leased_at       INTEGER,
    lease_heartbeat_at INTEGER,
    attempts        INTEGER NOT NULL DEFAULT 0,
    nodes_searched  INTEGER NOT NULL DEFAULT 0,
    elapsed_seconds REAL NOT NULL DEFAULT 0,
    delivered_by    TEXT NOT NULL DEFAULT '',
    engine_sha      TEXT NOT NULL DEFAULT '',
    net_sha         TEXT NOT NULL DEFAULT '',
    created         INTEGER NOT NULL DEFAULT 0,
    requested_at    INTEGER,
    completed       INTEGER,
    seq             INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS task_state_done ON task(state, completed);
-- An account's queue lists and counts (source and completed inside: the
-- served list is ordered by completion and counted without table reads).
CREATE INDEX IF NOT EXISTS task_requester ON task(requested_by, source, state, completed);
CREATE INDEX IF NOT EXISTS task_key ON task(key, id);
CREATE INDEX IF NOT EXISTS task_pos ON task(pos_id);

-- How many requests an account has made (withdrawn ones aside), how many are
-- served, and its first one.  Counting them when a profile opens took 15 s for
-- an account with 9 million (Max, 28-Dec-2026).  The triggers keep a row equal
-- to the count over `task` whatever writes there; an account without a row is
-- counted (`query::request_totals`).  `schema::migrate` fills the table once.
-- (No OR IGNORE in a trigger: the upsert that fires it has its own rule for
-- conflicts, and that one wins.)
CREATE TABLE IF NOT EXISTS request_total (
    account TEXT PRIMARY KEY,
    asked   INTEGER NOT NULL,
    done    INTEGER NOT NULL,
    first   INTEGER
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS request_total_insert AFTER INSERT ON task
WHEN NEW.source = 'USER' AND NEW.requested_by <> '' BEGIN
    INSERT INTO request_total(account, asked, done)
        SELECT NEW.requested_by, 0, 0 WHERE NEW.source = 'USER' AND NEW.requested_by <> ''
            AND NOT EXISTS (SELECT 1 FROM request_total WHERE account = NEW.requested_by)
            AND NOT EXISTS (SELECT 1 FROM task WHERE requested_by = NEW.requested_by AND source = 'USER' AND id <> NEW.id);
    UPDATE request_total SET asked = asked + (NEW.state <> 'CANCELLED'), done = done + (NEW.state = 'COMPLETED'),
            first = MIN(COALESCE(first, NEW.id), NEW.id)
        WHERE account = NEW.requested_by AND NEW.source = 'USER';
END;
CREATE TRIGGER IF NOT EXISTS request_total_update AFTER UPDATE OF state, source, requested_by ON task
WHEN OLD.state <> NEW.state OR OLD.source <> NEW.source OR OLD.requested_by <> NEW.requested_by BEGIN
    UPDATE request_total SET asked = asked - (OLD.state <> 'CANCELLED'), done = done - (OLD.state = 'COMPLETED'),
            first = CASE WHEN first = OLD.id AND (NEW.source <> 'USER' OR OLD.requested_by <> NEW.requested_by)
                THEN (SELECT MIN(id) FROM task WHERE requested_by = OLD.requested_by AND source = 'USER') ELSE first END
        WHERE account = OLD.requested_by AND OLD.source = 'USER';
    INSERT INTO request_total(account, asked, done)
        SELECT NEW.requested_by, 0, 0 WHERE NEW.source = 'USER' AND NEW.requested_by <> ''
            AND NOT EXISTS (SELECT 1 FROM request_total WHERE account = NEW.requested_by)
            AND NOT EXISTS (SELECT 1 FROM task WHERE requested_by = NEW.requested_by AND source = 'USER' AND id <> NEW.id);
    UPDATE request_total SET asked = asked + (NEW.state <> 'CANCELLED'), done = done + (NEW.state = 'COMPLETED'),
            first = MIN(COALESCE(first, NEW.id), NEW.id)
        WHERE account = NEW.requested_by AND NEW.source = 'USER';
END;
CREATE TRIGGER IF NOT EXISTS request_total_delete AFTER DELETE ON task
WHEN OLD.source = 'USER' AND OLD.requested_by <> '' BEGIN
    UPDATE request_total SET asked = asked - (OLD.state <> 'CANCELLED'), done = done - (OLD.state = 'COMPLETED'),
            first = CASE WHEN first = OLD.id
                THEN (SELECT MIN(id) FROM task WHERE requested_by = OLD.requested_by AND source = 'USER') ELSE first END
        WHERE account = OLD.requested_by AND OLD.source = 'USER';
END;

-- Completed-task totals by (machine, delivered_by): all time, and per UTC
-- day.  Maintained with every task upsert (old contribution out, new in),
-- so they always equal the GROUP BY of `task` (contributors._totals).
CREATE TABLE IF NOT EXISTS contrib_total (
    machine      TEXT NOT NULL,
    delivered_by TEXT NOT NULL,
    nodes        INTEGER NOT NULL DEFAULT 0,
    tasks        INTEGER NOT NULL DEFAULT 0,
    seconds      REAL NOT NULL DEFAULT 0,
    PRIMARY KEY (machine, delivered_by)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS contrib_day (
    day          INTEGER NOT NULL,   -- Unix day (UTC midnight / 86400000)
    machine      TEXT NOT NULL,
    delivered_by TEXT NOT NULL,
    nodes        INTEGER NOT NULL DEFAULT 0,
    tasks        INTEGER NOT NULL DEFAULT 0,
    seconds      REAL NOT NULL DEFAULT 0,
    -- The first completion seen in the cell (a minimum: only absorbed rows,
    -- machine '', are ever revived, and nobody reads their first stamp).
    first_completed INTEGER,
    PRIMARY KEY (day, machine, delivered_by)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS contrib_day_machine ON contrib_day(machine, day);

-- SolveTask (without the certificate blob, which is not in the queue rows).
CREATE TABLE IF NOT EXISTS solve_task (
    id              INTEGER PRIMARY KEY,
    pos_id          INTEGER,
    key             TEXT,
    campaign_id     INTEGER,
    goal            TEXT NOT NULL,
    budget_stage    TEXT NOT NULL DEFAULT 'F4',
    budget_nodes    INTEGER NOT NULL DEFAULT 0,
    state           TEXT NOT NULL,
    machine         TEXT NOT NULL DEFAULT '',
    leased_at       INTEGER,
    lease_heartbeat_at INTEGER,
    attempts        INTEGER NOT NULL DEFAULT 0,
    outcome         TEXT NOT NULL DEFAULT '',
    verified        INTEGER NOT NULL DEFAULT 0,
    reject_reason   TEXT NOT NULL DEFAULT '',
    searched_nodes  INTEGER NOT NULL DEFAULT 0,
    elapsed_seconds REAL NOT NULL DEFAULT 0,
    solver_build    TEXT NOT NULL DEFAULT '',
    arm             TEXT NOT NULL DEFAULT '',
    certificate_bytes INTEGER NOT NULL DEFAULT 0,
    certificate_nodes INTEGER NOT NULL DEFAULT 0,
    certificate_format TEXT NOT NULL DEFAULT '',
    created         INTEGER NOT NULL DEFAULT 0,
    completed       INTEGER,
    seq             INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS solve_state ON solve_task(state, created);
CREATE INDEX IF NOT EXISTS solve_key ON solve_task(key);

-- WorkerPing.
CREATE TABLE IF NOT EXISTS worker_ping (
    machine        TEXT NOT NULL,
    user           TEXT NOT NULL,
    threads        INTEGER NOT NULL DEFAULT 0,
    hash_mb        INTEGER NOT NULL DEFAULT 0,
    os             TEXT NOT NULL DEFAULT '',
    tasks_done     INTEGER NOT NULL DEFAULT 0,
    current_task_id INTEGER,
    last_nps       INTEGER NOT NULL DEFAULT 0,
    nps_updated    INTEGER,
    last_seen      INTEGER NOT NULL DEFAULT 0,
    last_result_at INTEGER,
    worker_build   INTEGER,
    PRIMARY KEY (machine, user)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS worker_user ON worker_ping(user, last_seen);
CREATE INDEX IF NOT EXISTS worker_seen ON worker_ping(last_seen);

-- ContributorPref and WorkerServing.
CREATE TABLE IF NOT EXISTS contributor_pref (
    account            TEXT PRIMARY KEY,
    lifo_queue         INTEGER NOT NULL DEFAULT 0,
    notify_ready       INTEGER NOT NULL DEFAULT 1,
    serve_others_first INTEGER NOT NULL DEFAULT 0,
    serve_order        TEXT NOT NULL DEFAULT 'own',
    serve_for          TEXT NOT NULL DEFAULT '',
    serve_campaign     INTEGER
) WITHOUT ROWID;
-- The account's default for "Request N unanalysed" (seaside_cliff,
-- 9-Dec-2026; `MetaOp::RequestDefault`).  A table of its own so that an
-- existing meta.sqlite gains it without a rebuild; no row: all replies.
CREATE TABLE IF NOT EXISTS request_pref (
    account    TEXT PRIMARY KEY,
    unanalysed INTEGER
) WITHOUT ROWID;
-- "Discreet requests" (jean_heibig, 21-Dec-2026; `MetaOp::Discreet`): one
-- row per account that turned it on, since when (ms).  A table of its own,
-- as request_pref.
CREATE TABLE IF NOT EXISTS discreet_account (
    account TEXT PRIMARY KEY,
    since   INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS worker_serving (
    account  TEXT NOT NULL,
    machine  TEXT NOT NULL,
    mode     TEXT NOT NULL DEFAULT '',
    campaign INTEGER,
    updated  INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account, machine)
) WITHOUT ROWID;

-- DBEvent.  `key` and `source` are copied out of the payload for the feeds
-- and the attribution counts (v1 extracts them with KT() at query time).
CREATE TABLE IF NOT EXISTS db_event (
    id      INTEGER PRIMARY KEY,
    ts      INTEGER NOT NULL,
    kind    TEXT NOT NULL,
    key     TEXT,
    source  TEXT,
    payload TEXT NOT NULL DEFAULT '{}',
    seq     INTEGER NOT NULL DEFAULT 0
);
-- Covering for the attribution counts (kind, window, source).
CREATE INDEX IF NOT EXISTS event_kind_ts ON db_event(kind, ts, source);
CREATE INDEX IF NOT EXISTS event_ts ON db_event(ts);
CREATE INDEX IF NOT EXISTS event_key ON db_event(key) WHERE key IS NOT NULL;

-- The closings (kind NODE_CLOSED), packed (`closing.rs`): one row for the
-- event and its provenance.  Ids are db_event's numbering; `key` is the 32
-- bytes of the hash; `extra` the payload's fields that have no column.
CREATE TABLE IF NOT EXISTS closing (
    id      INTEGER PRIMARY KEY,
    ts      INTEGER NOT NULL,
    key     BLOB NOT NULL,
    kind    INTEGER NOT NULL,
    mate_in INTEGER,
    task_id INTEGER,
    extra   TEXT
);
-- Eight bytes find the key; the row has the rest.
CREATE INDEX IF NOT EXISTS closing_key ON closing(substr(key, 1, 8));
-- Covering for the attribution counts (window, kind).
CREATE INDEX IF NOT EXISTS closing_ts ON closing(ts, kind);
CREATE TABLE IF NOT EXISTS closing_kind (
    id         INTEGER PRIMARY KEY,
    status     TEXT NOT NULL,
    closure    TEXT NOT NULL,
    proof      TEXT NOT NULL,
    source     TEXT NOT NULL,
    account    TEXT NOT NULL,
    engine_sha TEXT NOT NULL,
    UNIQUE (status, closure, proof, source, account, engine_sha)
);
-- What the searches of each account closed, hour by hour (the contributors
-- page): how many, and the longest mate among them, in plies (0: none).
CREATE TABLE IF NOT EXISTS solved_hour (
    account TEXT NOT NULL,
    hour    INTEGER NOT NULL,
    n       INTEGER NOT NULL,
    mate    INTEGER NOT NULL,
    key     BLOB NOT NULL,
    PRIMARY KEY (account, hour)
) WITHOUT ROWID;

-- ClosureProvenance (one row per closed position, latest closure wins) up to
-- 31-Dec-2026.  Nothing is added: newer closings are in `closing`.
CREATE TABLE IF NOT EXISTS closure_provenance (
    key        TEXT PRIMARY KEY,
    closed_at  INTEGER NOT NULL,
    status     TEXT NOT NULL,
    closure    TEXT NOT NULL DEFAULT '',
    proof      TEXT NOT NULL DEFAULT '',
    source     TEXT NOT NULL DEFAULT '',
    task_id    INTEGER,
    account    TEXT NOT NULL DEFAULT '',
    engine_sha TEXT NOT NULL DEFAULT ''
) WITHOUT ROWID;

-- TrustedAccount and PendingClaim.
CREATE TABLE IF NOT EXISTS trusted_account (
    username TEXT PRIMARY KEY,
    note     TEXT NOT NULL DEFAULT '',
    added    INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
-- The rest of the trust state (`TrustGate`, `TbTrusted`, `StaffFlag`):
-- name 'gate' ('0'/'1'), 'tb_trusted' (JSON list), 'staff:<username>' ('1').
CREATE TABLE IF NOT EXISTS trust_setting (
    name  TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS pending_claim (
    id           INTEGER PRIMARY KEY,
    position_key TEXT NOT NULL,
    parent_key   TEXT NOT NULL,
    task_id      INTEGER,
    account      TEXT NOT NULL,
    engine_sha   TEXT NOT NULL DEFAULT '',
    kind         TEXT NOT NULL,
    winner       TEXT NOT NULL,
    pv           TEXT NOT NULL,
    created      INTEGER NOT NULL,
    resolved     INTEGER,
    resolution   TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS claim_pos_open ON pending_claim(position_key, resolved);

-- Campaign and CampaignVote.
CREATE TABLE IF NOT EXISTS campaign (
    id             INTEGER PRIMARY KEY,
    name           TEXT NOT NULL UNIQUE,
    root_key       TEXT NOT NULL,
    line_san       TEXT NOT NULL DEFAULT '',
    active         INTEGER NOT NULL DEFAULT 0,
    state          TEXT NOT NULL DEFAULT 'PROPOSED',
    votes          INTEGER NOT NULL DEFAULT 0,
    proposed_by    TEXT NOT NULL DEFAULT '',
    proposed_token TEXT NOT NULL DEFAULT '',
    proposed_ip    TEXT NOT NULL DEFAULT '',
    activated_at   INTEGER,
    created        INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS campaign_state ON campaign(state);
CREATE INDEX IF NOT EXISTS campaign_root ON campaign(root_key);
CREATE TABLE IF NOT EXISTS campaign_vote (
    id          INTEGER PRIMARY KEY,
    campaign_id INTEGER NOT NULL,
    token       TEXT NOT NULL,
    name        TEXT NOT NULL DEFAULT '',
    created     INTEGER NOT NULL DEFAULT 0,
    UNIQUE (campaign_id, token)
);

-- ProofCampaign (configuration of av2-proof; proof numbers are computed in
-- memory, D5, so ProofNode is not projected).
CREATE TABLE IF NOT EXISTS proof_campaign (
    id                INTEGER PRIMARY KEY,
    name              TEXT NOT NULL,
    root_key          TEXT NOT NULL,
    goal              TEXT NOT NULL DEFAULT 'WHITE_WIN',
    active            INTEGER NOT NULL DEFAULT 1,
    algorithm_version INTEGER NOT NULL DEFAULT 1,
    repertoire_policy TEXT NOT NULL DEFAULT '{}',
    created           INTEGER NOT NULL DEFAULT 0,
    updated           INTEGER NOT NULL DEFAULT 0
);

-- RequestNotification.
CREATE TABLE IF NOT EXISTS notification (
    id       INTEGER PRIMARY KEY,
    username TEXT NOT NULL,
    key      TEXT NOT NULL,
    task_id  INTEGER,
    route    TEXT NOT NULL DEFAULT '',
    created  INTEGER NOT NULL,
    seen     INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS notification_per_task ON notification(task_id, username) WHERE task_id IS NOT NULL;
-- The bell: unseen first, newest first (no sort), and the unseen count.
CREATE INDEX IF NOT EXISTS notification_unseen ON notification(username, seen, created DESC, id DESC);
CREATE INDEX IF NOT EXISTS notification_user ON notification(username, created);

-- What the bell shows since 27-Dec-2026 (`notification` above is v1's, one
-- row per analysis, kept as history): `mate` (the position was solved),
-- `eval` (it moved), `batch` (`count` analyses are done, no key),
-- `single` (one analysis, for the accounts that want them) and `workers`
-- (`count` of its computers stopped since the minute `before` and are still
-- silent; `status` is the name of the only one).
CREATE TABLE IF NOT EXISTS news (
    id       INTEGER PRIMARY KEY,
    username TEXT NOT NULL,
    kind     TEXT NOT NULL,
    key      TEXT NOT NULL DEFAULT '',
    first    TEXT NOT NULL DEFAULT '',   -- a batch: the position of its first request
    route    TEXT NOT NULL DEFAULT '',   -- a batch: the moves all its requests start with
    status   TEXT NOT NULL DEFAULT '',
    before   INTEGER,
    after    INTEGER,
    count    INTEGER NOT NULL DEFAULT 1,
    created  INTEGER NOT NULL,
    seen     INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS news_unseen ON news(username, seen, created DESC, id DESC);
CREATE INDEX IF NOT EXISTS news_batch ON news(username) WHERE kind = 'batch' AND seen = 0;
CREATE TABLE IF NOT EXISTS notice_pref (
    account TEXT PRIMARY KEY,
    mate    INTEGER NOT NULL,
    eval    INTEGER NOT NULL,
    eval_cp INTEGER NOT NULL,
    batch   INTEGER NOT NULL,
    single  INTEGER NOT NULL,
    workers INTEGER NOT NULL DEFAULT 1,
    mate_min INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
-- The positions an account follows (Max, 27-Dec-2026): what the page showed
-- when it began, what the bell told last, and that notice's row of `news`.
CREATE TABLE IF NOT EXISTS follow (
    account     TEXT NOT NULL,
    key         TEXT NOT NULL,
    route       TEXT NOT NULL DEFAULT '',
    since       INTEGER NOT NULL,
    value       INTEGER,
    status      TEXT NOT NULL DEFAULT 'UNKNOWN',
    told_value  INTEGER,
    told_status TEXT NOT NULL DEFAULT 'UNKNOWN',
    notice      INTEGER,
    PRIMARY KEY (account, key)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS follow_key ON follow(key);
-- What players say of endgames (jean_heibig, 29-Dec-2026; `MetaOp::Note`).
CREATE TABLE IF NOT EXISTS note (
    key     TEXT NOT NULL,
    account TEXT NOT NULL,
    result  TEXT NOT NULL,
    sure    INTEGER NOT NULL,
    tags    TEXT NOT NULL DEFAULT '',
    why     TEXT NOT NULL DEFAULT '',
    created INTEGER NOT NULL,
    updated INTEGER NOT NULL,
    PRIMARY KEY (key, account)
) WITHOUT ROWID;
-- The requests an account made on the site one after another, while any of
-- them waits or runs, and which batch each of those requests is in.
CREATE TABLE IF NOT EXISTS batch (
    id      INTEGER PRIMARY KEY,
    account TEXT NOT NULL,
    last    INTEGER NOT NULL,
    open    INTEGER NOT NULL DEFAULT 0,
    done    INTEGER NOT NULL DEFAULT 0,
    first   TEXT NOT NULL DEFAULT '',   -- the position of its first request
    route   TEXT NOT NULL DEFAULT ''    -- the moves all its requests start with
);
CREATE INDEX IF NOT EXISTS batch_account ON batch(account, last);
CREATE TABLE IF NOT EXISTS batch_task (
    task  INTEGER PRIMARY KEY,
    batch INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS batch_task_batch ON batch_task(batch);

-- OpeningNameSuggestion, OpeningRoute, OpeningNameVote, OpeningNameFlag.
CREATE TABLE IF NOT EXISTS name_suggestion (
    id            INTEGER PRIMARY KEY,
    key           TEXT NOT NULL,
    proposed_name TEXT NOT NULL DEFAULT '',
    kind          TEXT NOT NULL DEFAULT 'NEW',
    previous_name TEXT NOT NULL DEFAULT '',
    comment       TEXT NOT NULL DEFAULT '',
    suggested_by  TEXT NOT NULL DEFAULT '',
    ip            TEXT NOT NULL DEFAULT '',
    created       INTEGER NOT NULL DEFAULT 0,
    status        TEXT NOT NULL DEFAULT 'PENDING',
    resolved_by   TEXT NOT NULL DEFAULT '',
    resolved_at   INTEGER,
    line          TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS suggestion_state ON name_suggestion(status, created);
CREATE INDEX IF NOT EXISTS suggestion_by ON name_suggestion(suggested_by, created);
CREATE INDEX IF NOT EXISTS suggestion_key ON name_suggestion(key);
-- The descriptions of openings: at most one APPROVED per position.
CREATE TABLE IF NOT EXISTS opening_description (
    id           INTEGER PRIMARY KEY,
    key          TEXT NOT NULL,
    text         TEXT NOT NULL,
    link         TEXT NOT NULL DEFAULT '',
    suggested_by TEXT NOT NULL DEFAULT '',
    ip           TEXT NOT NULL DEFAULT '',
    created      INTEGER NOT NULL,
    status       TEXT NOT NULL DEFAULT 'PENDING',
    resolved_by  TEXT NOT NULL DEFAULT '',
    resolved_at  INTEGER
);
CREATE INDEX IF NOT EXISTS description_key ON opening_description(key);
CREATE TABLE IF NOT EXISTS opening_route (
    key      TEXT PRIMARY KEY,
    line     TEXT NOT NULL,
    line_san TEXT NOT NULL DEFAULT '',
    set_by   TEXT NOT NULL DEFAULT '',
    set_at   INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS name_vote (
    key     TEXT NOT NULL,
    voter   TEXT NOT NULL,
    name    TEXT NOT NULL,
    value   INTEGER NOT NULL,
    ip      TEXT,
    minted  INTEGER NOT NULL DEFAULT 0,
    created INTEGER NOT NULL DEFAULT 0,
    updated INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (key, voter)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS name_vote_pos ON name_vote(key, name);
CREATE INDEX IF NOT EXISTS name_vote_ip ON name_vote(ip, created);
CREATE TABLE IF NOT EXISTS name_flag (
    id                 INTEGER PRIMARY KEY,
    key                TEXT NOT NULL,
    name               TEXT NOT NULL,
    catalogue_name     TEXT NOT NULL DEFAULT '',
    named_by           TEXT NOT NULL DEFAULT '',
    community          INTEGER NOT NULL DEFAULT 0,
    up                 INTEGER NOT NULL DEFAULT 0,
    down               INTEGER NOT NULL DEFAULT 0,
    flagged_at         INTEGER NOT NULL DEFAULT 0,
    discord_message_id TEXT NOT NULL DEFAULT '',
    discord_thread_id  TEXT NOT NULL DEFAULT '',
    posted_at          INTEGER,
    post_attempts      INTEGER NOT NULL DEFAULT 0,
    post_error         TEXT NOT NULL DEFAULT '',
    resolution         TEXT NOT NULL DEFAULT '',
    resolved_by        TEXT NOT NULL DEFAULT '',
    resolved_at        INTEGER,
    UNIQUE (key, name)
);

-- BacklogItem and BacklogSubscription.
CREATE TABLE IF NOT EXISTS backlog_item (
    id         INTEGER PRIMARY KEY,
    backlog    TEXT NOT NULL,
    key        TEXT NOT NULL,
    state      TEXT NOT NULL DEFAULT 'open',
    reason     TEXT NOT NULL DEFAULT '',
    adopted_by TEXT NOT NULL DEFAULT '',
    adopted_at INTEGER,
    task_id    INTEGER,
    added      INTEGER NOT NULL DEFAULT 0,
    UNIQUE (backlog, key)
);
CREATE INDEX IF NOT EXISTS backlog_state ON backlog_item(backlog, state, id);
CREATE TABLE IF NOT EXISTS backlog_subscription (
    id            INTEGER PRIMARY KEY,
    username      TEXT NOT NULL,
    backlog       TEXT NOT NULL,
    batch_size    INTEGER NOT NULL DEFAULT 50,
    active        INTEGER NOT NULL DEFAULT 1,
    created       INTEGER NOT NULL DEFAULT 0,
    checked_at    INTEGER,
    last_status   TEXT NOT NULL DEFAULT '',
    adopted_total INTEGER NOT NULL DEFAULT 0,
    UNIQUE (username, backlog)
);

-- Hourly and per-change observations (append-only except root_extreme).
CREATE TABLE IF NOT EXISTS progress_snapshot (
    bucket_start INTEGER PRIMARY KEY,
    row          TEXT NOT NULL            -- every v1 column, as JSON
);
CREATE TABLE IF NOT EXISTS main_line_snapshot (
    bucket_start INTEGER PRIMARY KEY,
    captured_at  INTEGER NOT NULL DEFAULT 0,
    value        INTEGER,
    status       TEXT NOT NULL DEFAULT 'UNKNOWN',
    plies        INTEGER NOT NULL DEFAULT 0,
    moves        TEXT NOT NULL DEFAULT '',
    san          TEXT NOT NULL DEFAULT '',
    end_key      TEXT NOT NULL DEFAULT '',
    end_value    INTEGER,
    end_status   TEXT NOT NULL DEFAULT 'UNKNOWN',
    end_reason   TEXT NOT NULL DEFAULT 'NO_MOVE'
);
CREATE TABLE IF NOT EXISTS root_extreme (
    key          TEXT PRIMARY KEY,
    best_value   INTEGER NOT NULL,
    best_status  TEXT NOT NULL,
    best_at      INTEGER NOT NULL,
    worst_value  INTEGER NOT NULL,
    worst_status TEXT NOT NULL,
    worst_at     INTEGER NOT NULL,
    last_value   INTEGER NOT NULL,
    last_status  TEXT NOT NULL,
    changed_at   INTEGER NOT NULL,
    changes      INTEGER NOT NULL DEFAULT 0,
    since        INTEGER NOT NULL
) WITHOUT ROWID;
-- The last value of each day a watched position's value changed (UTC days
-- since 1970), for the openings page (Max, 28-Dec-2026).
CREATE TABLE IF NOT EXISTS root_day (
    key    TEXT NOT NULL,
    day    INTEGER NOT NULL,
    value  INTEGER NOT NULL,
    status TEXT NOT NULL,
    PRIMARY KEY (key, day)
) WITHOUT ROWID;
-- The mate lengths (plies) of `root_extreme`'s solved positions: the
-- shortest and longest recorded and the last seen.  A table of its own, so
-- that a release without it can still read and write this file.
CREATE TABLE IF NOT EXISTS root_mate (
    key          TEXT PRIMARY KEY,
    short_mate   INTEGER,
    short_at     INTEGER NOT NULL DEFAULT 0,
    long_mate    INTEGER,
    long_at      INTEGER NOT NULL DEFAULT 0,
    last_mate    INTEGER
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS root_record (
    id          INTEGER PRIMARY KEY,
    key         TEXT NOT NULL,
    value       INTEGER NOT NULL,
    status      TEXT NOT NULL DEFAULT 'UNKNOWN',
    at          INTEGER NOT NULL,
    captured_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS root_record_key_at ON root_record(key, at);
-- RequestLog, reduced to what any reader asks of it: the first request of
-- each position (`metrics.human_close_latency`).  From the queue's
-- `req:<ip>:<pos>` receipts, and imported as `MIN(created)` per position.
CREATE TABLE IF NOT EXISTS request_first (
    key   TEXT PRIMARY KEY,
    first INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS watched_key (
    key    TEXT PRIMARY KEY,
    source TEXT NOT NULL,
    added  INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;

-- AliceGame (Fun side quests), imported and upserted whole.
CREATE TABLE IF NOT EXISTS alice_game (
    id           INTEGER PRIMARY KEY,
    white_token  TEXT NOT NULL UNIQUE,
    black_token  TEXT NOT NULL UNIQUE,
    white_name   TEXT NOT NULL DEFAULT '',
    black_name   TEXT NOT NULL DEFAULT '',
    white_joined INTEGER NOT NULL DEFAULT 0,
    black_joined INTEGER NOT NULL DEFAULT 0,
    state        TEXT NOT NULL DEFAULT 'waiting',
    afen         TEXT NOT NULL DEFAULT '',
    moves        TEXT NOT NULL DEFAULT '',
    ply          INTEGER NOT NULL DEFAULT 0,
    seen         TEXT NOT NULL DEFAULT '',
    result       TEXT NOT NULL DEFAULT '',
    reason       TEXT NOT NULL DEFAULT '',
    draw_offer   TEXT NOT NULL DEFAULT '',
    version      INTEGER NOT NULL DEFAULT 0,
    creator_ip   TEXT,
    created      INTEGER NOT NULL DEFAULT 0,
    updated      INTEGER NOT NULL DEFAULT 0
);

-- What the projector skipped (unknown kinds and ops, undecodable records),
-- counted per name: a reader that silently drops data would be a liar.
CREATE TABLE IF NOT EXISTS skipped (
    name  TEXT PRIMARY KEY,
    count INTEGER NOT NULL DEFAULT 0,
    last_seq INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
