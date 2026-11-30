#!/usr/bin/env bash
# v1's live queue to CSV for the cut-over queue import (docs/queue.md
# section 15; cutover.sh step 6a; read by `av2-queue-import`).
#
#   v1-queue-export.sh OUT_DIR [--no-current]
#
# Read-only (default_transaction_read_only, statement_timeout).  Every
# statement but one reads by index or a small table:
#   analysistask_queue.csv   PENDING, LEASED, CANCELLED, COMPLETED in the last hour (state index, state/completed index)
#   analysistask_current.csv COMPLETED rows that never searched (absorbed), for the
#                            revivable slot holders (generation >= visits, filtered
#                            by the importer against v2's visits).  This one is a
#                            sequential scan of atomicdb_analysistask (~3.5 GB, 7M
#                            rows; NOT position/edge); --no-current skips it.
#   solvetask.csv (no certificate bytes), workerping.csv, contributorpref.csv,
#   workerserving.csv, backlogitem.csv, backlogsubscription.csv
#   arm_searched.csv, arm_created.csv (arm indexes)
#   state/  v1's arm state files from ATOMICDB_STATE_DIR
#   v1_counts.csv  live PENDING/LEASED counts by state/source, read right after
#                  the export (v1 is stopped at the cut-over: they must match).
set -euo pipefail
. "$(dirname "$0")/common.sh"

out=${1:?usage: v1-queue-export.sh OUT_DIR [--no-current]}
current=1
[ "${2:-}" = --no-current ] && current=0
mkdir -p "$out/state"

copy() {  # FILE TIMEOUT SELECT
  local file=$1 timeout=$2 sql=$3
  if [ -n "${AV2_PSQL_COPY:-}" ]; then "$AV2_PSQL_COPY" "$sql" > "$out/$file"; return; fi
  # The file is written by this (root) shell on purpose: postgres only reads.
  # shellcheck disable=SC2024
  sudo -u postgres psql -d atomicdb -AqX -v ON_ERROR_STOP=1 \
    -c "SET default_transaction_read_only = on" -c "SET statement_timeout = '$timeout'" -c "SET TIME ZONE 'UTC'" \
    -c "\\copy ($sql) TO STDOUT WITH (FORMAT csv, HEADER true)" > "$out/$file"
}

t0=$(date +%s)
task_cols="id, position_id, generation, state, source, arm, budget_nodes, multipv, route, then_verify, requested_by, also_requested_by, backers, lane_account, queue_seq, background, machine, leased_at, lease_heartbeat_at, lease_token, lease_session, attempts, nodes_searched, elapsed_seconds, delivered_by, engine_sha, net_sha, created, requested_at, completed"
copy analysistask_queue.csv 120s "SELECT $task_cols FROM atomicdb_analysistask WHERE state IN ('PENDING', 'LEASED', 'CANCELLED') OR (state = 'COMPLETED' AND completed >= now() - interval '1 hour') ORDER BY id"
if [ "$current" = 1 ]; then
  copy analysistask_current.csv 600s "SELECT $task_cols FROM atomicdb_analysistask WHERE state = 'COMPLETED' AND nodes_searched = 0 AND machine = '' ORDER BY id"
fi
copy solvetask.csv 60s "SELECT id, position_id, campaign_id, goal, budget_stage, budget_nodes, state, machine, leased_at, lease_heartbeat_at, lease_token, lease_session, attempts, outcome, certificate_bytes, certificate_nodes, certificate_format, survival_tau, survival_states, verified, reject_reason, advisory_pn, advisory_dn, searched_nodes, elapsed_seconds, solver_build, telemetry, arm, created, completed FROM atomicdb_solvetask ORDER BY id"
copy workerping.csv 60s "SELECT * FROM atomicdb_workerping ORDER BY id"
copy contributorpref.csv 30s "SELECT * FROM atomicdb_contributorpref ORDER BY id"
copy workerserving.csv 30s "SELECT * FROM atomicdb_workerserving ORDER BY id"
copy backlogitem.csv 120s "SELECT * FROM atomicdb_backlogitem ORDER BY id"
copy backlogsubscription.csv 30s "SELECT * FROM atomicdb_backlogsubscription ORDER BY id"
copy arm_searched.csv 120s "SELECT DISTINCT position_id, arm FROM atomicdb_analysistask WHERE arm IN ('repair', 'deep25') AND state = 'COMPLETED' AND nodes_searched > 0 ORDER BY 1, 2"
copy arm_created.csv 120s "SELECT 'task' AS tbl, arm, (extract(epoch FROM created) * 1000)::bigint AS created_ms FROM atomicdb_analysistask WHERE arm <> '' AND created >= now() - interval '1 hour' UNION ALL SELECT 'solve', arm, (extract(epoch FROM created) * 1000)::bigint FROM atomicdb_solvetask WHERE arm <> '' AND created >= now() - interval '1 hour' ORDER BY 3"
copy v1_counts.csv 60s "SELECT state || '/' || source AS kind, count(*) AS n FROM atomicdb_analysistask WHERE state IN ('PENDING', 'LEASED') GROUP BY 1 ORDER BY 1"
for f in sweep16.json sweep16_cursor.json idle_repair.json autosolve.json; do
  [ -f "${ATOMICDB_STATE_DIR:-/var/lib/atomicdb}/$f" ] && cp "${ATOMICDB_STATE_DIR:-/var/lib/atomicdb}/$f" "$out/state/"
done
log "v1 queue exported to $out in $(( $(date +%s) - t0 )) s: $(wc -l < "$out/analysistask_queue.csv") queue lines; live: $(tail -n +2 "$out/v1_counts.csv" | tr '\n' ' ')"
