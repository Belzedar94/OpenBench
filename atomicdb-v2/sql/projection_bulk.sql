-- AtomicDB v1 -> v2 cut-over: BULK export of the projection's tables
-- (meta.sqlite, docs/projection.md 7.1).  Run by
-- deploy/scripts/projection-import.sh bulk, ON THE LIVE v1, hours before the
-- write pause, from the directory that receives the CSV files:
--
--   sudo -u postgres psql -d atomicdb -X -v ON_ERROR_STOP=1 -f projection_bulk.sql
--
-- Unlike export.sql it never reads atomicdb_position or atomicdb_edge (the
-- graph comes from the follower), so it is safe on the live box: one
-- sequential reader in a REPEATABLE READ READ ONLY transaction (one
-- consistent snapshot for every file, no locks beyond ACCESS SHARE; the
-- script lowers the backend's CPU and I/O priority).  Sizes and times on
-- production: docs/projection.md 7.1.
--
-- watermarks.csv records where the next delta (projection_delta.sql) starts:
-- for each append-mostly table the last id written before `margin_ts`,
-- which is two minutes before the snapshot or before the start of the
-- oldest transaction that was writing then (pg_stat_activity backend_xid),
-- whichever is earlier.  A row whose transaction committed after the
-- snapshot was stamped (auto_now_add, inside that transaction) after the
-- transaction began, so it is never older than margin_ts; the two minutes
-- cover a stamp taken in Python just before the transaction's first
-- statement.  The delta re-reads from there (an overlap of rows, harmless:
-- it upserts).  task_open.csv: the tasks open in this snapshot, which the
-- delta re-reads by id whatever happened to them (finished or deleted).
--
-- Columns are found by name by `av2-projection import`; the file names and
-- column lists are export.sql's.

SET statement_timeout = 0;
SET lock_timeout = '30s';
SET idle_in_transaction_session_timeout = 0;
SET extra_float_digits = 3;
SET application_name = 'av2-projection-bulk';

BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY;

-- First statement: the snapshot and pg_stat_activity are both taken here.
-- (The same statement opens projection_delta.sql, into watermarks_next.csv.)
\copy (WITH m AS (SELECT least(now(), coalesce((SELECT min(xact_start) FROM pg_stat_activity WHERE backend_xid IS NOT NULL AND pid <> pg_backend_pid()), now())) - interval '2 minutes' AS t) SELECT (extract(epoch FROM now()) * 1000)::bigint AS snapshot_ms, (extract(epoch FROM m.t) * 1000)::bigint AS margin_ms, (SELECT coalesce(max(id), 0) FROM atomicdb_analysistask) AS max_task, (SELECT coalesce(max(id), 0) FROM atomicdb_dbevent) AS max_event, (SELECT coalesce(max(id), 0) FROM atomicdb_requestnotification) AS max_notif, (SELECT coalesce(max(id), 0) FROM atomicdb_requestlog) AS max_reqlog, coalesce((SELECT id FROM atomicdb_analysistask WHERE created < m.t ORDER BY id DESC LIMIT 1), 0) AS floor_task, coalesce((SELECT id FROM atomicdb_dbevent WHERE ts < m.t ORDER BY id DESC LIMIT 1), 0) AS floor_event, coalesce((SELECT id FROM atomicdb_requestnotification WHERE created < m.t ORDER BY id DESC LIMIT 1), 0) AS floor_notif, coalesce((SELECT id FROM atomicdb_requestlog WHERE created < m.t ORDER BY id DESC LIMIT 1), 0) AS floor_reqlog FROM m) TO 'watermarks.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT id FROM atomicdb_analysistask WHERE state IN ('PENDING', 'LEASED') ORDER BY id) TO 'task_open.csv' WITH (FORMAT csv, HEADER true)

-- The large tables (the delta carries only their changes).
\copy (SELECT id, position_id, generation, state, source, arm, budget_nodes, multipv, route, then_verify, requested_by, also_requested_by, backers, lane_account, queue_seq, background, machine, leased_at, lease_heartbeat_at, attempts, nodes_searched, elapsed_seconds, delivered_by, engine_sha, net_sha, created, requested_at, completed FROM atomicdb_analysistask ORDER BY id) TO 'analysistask.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT id, ts, kind, payload FROM atomicdb_dbevent ORDER BY id) TO 'dbevent.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_closureprovenance) TO 'closureprovenance.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_requestnotification ORDER BY id) TO 'requestnotification.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT position_id AS key, MIN(created) AS first FROM atomicdb_requestlog GROUP BY position_id) TO 'requestfirst.csv' WITH (FORMAT csv, HEADER true)

-- The small tables (the delta exports them whole again; here so that the
-- bulk file is a complete projection on its own).
\ir projection_small.sql

COMMIT;
