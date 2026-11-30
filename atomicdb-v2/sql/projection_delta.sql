-- AtomicDB v1 -> v2 cut-over: DELTA export of the projection's tables
-- (docs/projection.md 7.1): every row changed since the previous export's
-- watermarks.  The final one runs IN THE WRITE PAUSE, after v1 has drained
-- and its writers have stopped (cutover.sh, step 5b); `refresh` runs the
-- same file on the live v1 just before the pause (one consistent snapshot,
-- read-only), so that the final one carries only minutes of changes.  Run
-- by deploy/scripts/projection-import.sh, which copies the previous
-- export's task_open.csv next to this file's output and replaces the @...@
-- marks with its watermarks.csv (literals, so that the planner sees them):
--
--   @FLOOR_TASK@ @FLOOR_EVENT@ @FLOOR_NOTIF@ @FLOOR_REQLOG@  first ids to re-read
--   @MARGIN_MS@                                            margin_ts, Unix ms
--
-- Every query is a primary-key range, an index range or a small table; no
-- statement reads atomicdb_position or atomicdb_edge.  The cost is the
-- provenance: one primary-key probe per position closed since the
-- watermark (~2,100 a minute on production, ~1-2 ms each cold), so the
-- watermark must be minutes old at the pause: `projection-import.sh
-- refresh` (this same file on the live v1) runs right before it
-- (docs/projection.md 7.1 has the measurements).

SET statement_timeout = '600s';
SET lock_timeout = '30s';
SET extra_float_digits = 3;
SET application_name = 'av2-projection-delta';

-- The tasks open in the bulk: re-read by id whatever became of them.
CREATE TEMP TABLE av2_open (id bigint PRIMARY KEY);
\copy av2_open FROM 'task_open.csv' WITH (FORMAT csv, HEADER true)
ANALYZE av2_open;
-- The staged file's unseen notifications below the watermark, per (account,
-- block of ids) (`av2-projection meta-unseen`), and the blocks that differ.
CREATE TEMP TABLE av2_meta_unseen (username text, b bigint, n bigint);
\copy av2_meta_unseen FROM 'meta_unseen.csv' WITH (FORMAT csv, HEADER true)
CREATE TEMP TABLE av2_changed (username text, lo bigint, hi bigint);

BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY;

-- First statement: this snapshot's own watermarks (projection_bulk.sql's
-- statement), so that a delta taken on the live v1 (`projection-import.sh
-- refresh`, just before the pause) moves the next delta's start forward.
\copy (WITH m AS (SELECT least(now(), coalesce((SELECT min(xact_start) FROM pg_stat_activity WHERE backend_xid IS NOT NULL AND pid <> pg_backend_pid()), now())) - interval '2 minutes' AS t) SELECT (extract(epoch FROM now()) * 1000)::bigint AS snapshot_ms, (extract(epoch FROM m.t) * 1000)::bigint AS margin_ms, (SELECT coalesce(max(id), 0) FROM atomicdb_analysistask) AS max_task, (SELECT coalesce(max(id), 0) FROM atomicdb_dbevent) AS max_event, (SELECT coalesce(max(id), 0) FROM atomicdb_requestnotification) AS max_notif, (SELECT coalesce(max(id), 0) FROM atomicdb_requestlog) AS max_reqlog, coalesce((SELECT id FROM atomicdb_analysistask WHERE created < m.t ORDER BY id DESC LIMIT 1), 0) AS floor_task, coalesce((SELECT id FROM atomicdb_dbevent WHERE ts < m.t ORDER BY id DESC LIMIT 1), 0) AS floor_event, coalesce((SELECT id FROM atomicdb_requestnotification WHERE created < m.t ORDER BY id DESC LIMIT 1), 0) AS floor_notif, coalesce((SELECT id FROM atomicdb_requestlog WHERE created < m.t ORDER BY id DESC LIMIT 1), 0) AS floor_reqlog FROM m) TO 'watermarks_next.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT id FROM atomicdb_analysistask WHERE state IN ('PENDING', 'LEASED') ORDER BY id) TO 'task_open_next.csv' WITH (FORMAT csv, HEADER true)

-- Tasks: written since the margin, open now, finished (completed or
-- cancelled) since the margin, or open in the bulk.  Absent from this file
-- and open in the bulk = deleted by v1 (`withdraw_pending`).
\copy (SELECT id, position_id, generation, state, source, arm, budget_nodes, multipv, route, then_verify, requested_by, also_requested_by, backers, lane_account, queue_seq, background, machine, leased_at, lease_heartbeat_at, attempts, nodes_searched, elapsed_seconds, delivered_by, engine_sha, net_sha, created, requested_at, completed FROM atomicdb_analysistask WHERE id IN (SELECT id FROM atomicdb_analysistask WHERE id >= @FLOOR_TASK@ UNION SELECT id FROM atomicdb_analysistask WHERE state IN ('PENDING', 'LEASED') UNION SELECT id FROM atomicdb_analysistask WHERE state IN ('COMPLETED', 'CANCELLED') AND completed >= to_timestamp(@MARGIN_MS@ / 1000.0) UNION SELECT id FROM av2_open) ORDER BY id) TO 'analysistask.csv' WITH (FORMAT csv, HEADER true)

-- Events: append-only (no v1 code deletes them).
\copy (SELECT id, ts, kind, payload FROM atomicdb_dbevent WHERE id >= @FLOOR_EVENT@ ORDER BY id) TO 'dbevent.csv' WITH (FORMAT csv, HEADER true)

-- Provenance has no id or index on closed_at; its only writer
-- (ingest._record_provenance) runs right after the NODE_CLOSED event of the
-- same closure, in the same transaction (ingest.py, the single emitter of
-- NODE_CLOSED): the keys of the new NODE_CLOSED events are the changed rows.
-- LATERAL: one primary-key probe per key (a semi-join plan scans 28M rows).
\copy (SELECT cp.* FROM (SELECT DISTINCT payload->>'key' AS k FROM atomicdb_dbevent WHERE id >= @FLOOR_EVENT@ AND kind = 'NODE_CLOSED') e CROSS JOIN LATERAL (SELECT * FROM atomicdb_closureprovenance c WHERE c.key = e.k) cp) TO 'closureprovenance.csv' WITH (FORMAT csv, HEADER true)

-- Notifications: the rows from the watermark on, whole.  Below it rows are
-- never added and `seen` only goes from false to true, so the unseen
-- counts per (account, block of 65,536 ids) find the rows seen since: the
-- blocks whose count differs from the staged file's (meta_unseen.csv) and
-- the ids still unseen in them (exporting every unseen id instead, 2.5M on
-- 30-Nov, takes minutes; this takes ~4 s: an index-only scan of
-- atomic_notify_unseen, 45 accounts).
INSERT INTO av2_changed (username, lo, hi) SELECT m.username, m.b * 65536, least((m.b + 1) * 65536, @FLOOR_NOTIF@) FROM av2_meta_unseen m LEFT JOIN (SELECT username, id / 65536 AS b, count(*) AS n FROM atomicdb_requestnotification WHERE NOT seen AND id < @FLOOR_NOTIF@ GROUP BY 1, 2) v ON v.username = m.username AND v.b = m.b WHERE coalesce(v.n, 0) <> m.n;
\copy (SELECT username, lo, hi FROM av2_changed ORDER BY username, lo) TO 'notification_changed.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT r.id FROM av2_changed c JOIN atomicdb_requestnotification r ON r.id >= c.lo AND r.id < c.hi AND r.username = c.username WHERE NOT r.seen ORDER BY r.id) TO 'notification_unseen.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_requestnotification WHERE id >= @FLOOR_NOTIF@ ORDER BY id) TO 'requestnotification.csv' WITH (FORMAT csv, HEADER true)

-- RequestLog is insert-only: the first request of the positions requested
-- since the margin (the import keeps the earlier of the two).
\copy (SELECT position_id AS key, MIN(created) AS first FROM atomicdb_requestlog WHERE id >= @FLOOR_REQLOG@ GROUP BY position_id) TO 'requestfirst.csv' WITH (FORMAT csv, HEADER true)

\ir projection_small.sql

-- v1's exact counts in this snapshot, checked by `import-delta --counts`
-- inside its transaction.  dbevent and closureprovenance (25M+ rows each)
-- are counted after the switch instead (projection-import.sh check), when
-- v1 is frozen and the count costs nothing to the pause.
\copy (SELECT 'analysistask' AS "table", count(*) AS "rows" FROM atomicdb_analysistask UNION ALL SELECT 'requestnotification', count(*) FROM atomicdb_requestnotification UNION ALL SELECT 'campaign', count(*) FROM atomicdb_campaign UNION ALL SELECT 'campaignvote', count(*) FROM atomicdb_campaignvote UNION ALL SELECT 'pendingclaim', count(*) FROM atomicdb_pendingclaim UNION ALL SELECT 'trustedaccount', count(*) FROM atomicdb_trustedaccount UNION ALL SELECT 'proofcampaign', count(*) FROM atomicdb_proofcampaign UNION ALL SELECT 'solvetask', count(*) FROM atomicdb_solvetask UNION ALL SELECT 'workerping', count(*) FROM atomicdb_workerping UNION ALL SELECT 'contributorpref', count(*) FROM atomicdb_contributorpref UNION ALL SELECT 'workerserving', count(*) FROM atomicdb_workerserving UNION ALL SELECT 'openingnamesuggestion', count(*) FROM atomicdb_openingnamesuggestion UNION ALL SELECT 'openingroute', count(*) FROM atomicdb_openingroute UNION ALL SELECT 'openingnamevote', count(*) FROM atomicdb_openingnamevote UNION ALL SELECT 'openingnameflag', count(*) FROM atomicdb_openingnameflag UNION ALL SELECT 'backlogitem', count(*) FROM atomicdb_backlogitem UNION ALL SELECT 'backlogsubscription', count(*) FROM atomicdb_backlogsubscription UNION ALL SELECT 'progresssnapshot', count(*) FROM atomicdb_progresssnapshot UNION ALL SELECT 'mainlinesnapshot', count(*) FROM atomicdb_mainlinesnapshot UNION ALL SELECT 'rootextreme', count(*) FROM atomicdb_rootextreme UNION ALL SELECT 'rootrecord', count(*) FROM atomicdb_rootrecord UNION ALL SELECT 'watchedkey', count(*) FROM atomicdb_watchedkey UNION ALL SELECT 'alicegame', count(*) FROM atomicdb_alicegame) TO 'counts.csv' WITH (FORMAT csv, HEADER true)

COMMIT;
