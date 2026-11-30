#!/usr/bin/env bash
# AtomicDB v2 -> v1 rollback (plan section 8 step 6; runbook: docs/ops.md,
# "Rollback").  Without --execute it checks and prints the plan.  With it:
#
#   1. nginx -> maint-v2: reads stay on v2, every write is answered 503;
#   2. v2's writer finishes what it holds (/status.queue_depth 0) and stops;
#   3. `av2-ops rollback-export` reads from v2's log and archive every worker
#      payload accepted after the cut-over's seq (the record's v2_seq);
#   4. v1's ingest units start again (those the cut-over stopped);
#   5. `manage.py atomicdb_v2_replay` turns each payload into the IngestJob
#      `api_submit` would have written (tasks claimed or created, positions
#      created from their FEN when only v2 had them), in v2's order; the
#      ingest units apply them with v1's own code (or --inline here);
#   6. v1 drains (open jobs and seeds to 0);
#   7. nginx -> v1, checked through nginx;
#   8. v1's other units start again, atomicdb-v2-web stops; a rollback
#      record lists what was replayed and what v1 does not take back.
#
#   rollback.sh --record /var/lib/atomicdb-v2/cutover/latest.json [--execute] [--yes] [--inline]
#   rollback.sh --record FILE --dry-run [--after-seq N]
#
# --dry-run touches neither nginx nor any unit: it exports the payloads after
# the record's seq (or --after-seq) from the log files without opening the store
# (--no-graph: safe beside a running follower or writer), and runs v1's replay
# command with --dry-run (lookups only).  The rehearsal uses it with the
# follower's own facts, which v1 already applied: every line is a duplicate.
set -euo pipefail
. "$(dirname "$0")/common.sh"
here=$(cd "$(dirname "$0")" && pwd)

record=""; execute=0; inline=""; dry=0; after=""
while [ $# -gt 0 ]; do
  case "$1" in
    --record) record=$2; shift 2 ;;
    --execute) execute=1; shift ;;
    --yes) export AV2_YES=1; shift ;;
    --inline) inline=--inline; shift ;;
    --dry-run) dry=1; shift ;;
    --after-seq) after=$2; shift 2 ;;
    *) die "unknown option $1" ;;
  esac
done
[ -f "$record" ] || die "--record FILE (the cut-over record, e.g. $AV2_CUTOVER_DIR/latest.json)"
rec() { json_get "$1" < "$record"; }
v2_seq=$(rec v2_seq); max_task=$(rec v1_marks.analysistask)
ingest_units=$(python3 -c 'import json,sys; print(" ".join(json.load(open(sys.argv[1]))["v1_ingest_units_active"]))' "$record")
other_units=$(python3 -c 'import json,sys; print(" ".join(json.load(open(sys.argv[1]))["v1_other_units_active"]))' "$record")
[ -n "$v2_seq" ] && [ -n "$max_task" ] || die "the record lacks v2_seq or v1_marks.analysistask"

v1_open_jobs() { v1_sql "SELECT count(*) FROM atomicdb_ingestjob WHERE state IN ('PENDING','PROCESSING')"; }
v1_seeds() { v1_sql "SELECT count(*) FROM atomicdb_propagationseed"; }
v1_drained() { [ "$(v1_open_jobs)" = 0 ] && [ "$(v1_seeds)" = 0 ]; }
v2_idle() { [ "$(admin GET /status | json_get queue_depth)" = 0 ]; }

mode=$(readlink "${AV2_NGINX_MODE_LINK:-/etc/nginx/conf.d/atomicdb-mode.conf}" 2>/dev/null || true)
log "record: v2 seq $v2_seq, v1 max task $max_task; nginx mode ${mode##*/}; v1 units to restart: $ingest_units | $other_units"
running=$(active_units "$ingest_units $other_units")
[ -z "$running" ] || log "WARNING: v1 units already running: $running"
if [ "$dry" = 1 ]; then
  stamp=$(date -u +%Y%m%dT%H%M%SZ)
  dir="$AV2_CUTOVER_DIR/rollback-dryrun-$stamp"
  mkdir -p "$dir"
  seq=${after:-$v2_seq}
  log "dry run: export after seq $seq (log files only), then v1's replay with --dry-run"
  "$AV2_BIN/av2-ops" rollback-export --store "$AV2_DB" --after-seq "$seq" --no-graph \
    --out "$dir/payloads.jsonl" --others "$dir/not-replayed.jsonl" > "$dir/export.json"
  log "export: $(cat "$dir/export.json")"
  chmod 0644 "$dir/payloads.jsonl"
  set +e
  v1_manage atomicdb_v2_replay "$dir/payloads.jsonl" --v1-max-task-id "$max_task" --dry-run > "$dir/replay.jsonl"
  rrc=$?
  set -e
  log "replay --dry-run (exit $rrc): $(tail -n 1 "$dir/replay.jsonl")"
  log "dry run done: $dir"
  exit 0
fi
if [ "$execute" = 0 ]; then
  log "dry run: run with --execute to roll back"
  exit 0
fi

confirm "Roll AtomicDB back to v1 now?"
stamp=$(date -u +%Y%m%dT%H%M%SZ)
dir="$AV2_CUTOVER_DIR/rollback-$stamp"
mkdir -p "$dir"

log "1/8 nginx -> maint-v2"
"$here/switch-nginx.sh" maint-v2
log "2/8 v2 finishes its queue and stops"
wait_until 120 "v2 queue empty" v2_idle || log "WARNING: v2 queue not empty after 120 s; stopping anyway (unacknowledged inputs were never accepted)"
last=$(admin GET /status | json_get last_seq)
"$AV2_SYSTEMCTL" stop atomicdb-v2
log "v2 stopped at seq $last"
# The writer was also the site (atomicdb-v2.service.d/20-site-api.conf):
# reads go back to v1 now (writes stay 503) while its queue is replayed.
"$here/switch-nginx.sh" maint-v1 || log "WARNING: could not switch nginx to maint-v1"

log "3/8 export the payloads accepted after seq $v2_seq"
"$AV2_BIN/av2-ops" rollback-export --store "$AV2_DB" --after-seq "$v2_seq" \
  --out "$dir/payloads.jsonl" --others "$dir/not-replayed.jsonl" > "$dir/export.json"
log "export: $(cat "$dir/export.json")"
chmod 0644 "$dir/payloads.jsonl"

log "4/8 v1 ingest units start"
for u in $ingest_units; do "$AV2_SYSTEMCTL" start "$u"; done

log "5/8 replay into v1's IngestJob queue"
set +e
v1_manage atomicdb_v2_replay "$dir/payloads.jsonl" --v1-max-task-id "$max_task" \
  --state "$dir/replay.state.jsonl" $inline > "$dir/replay.jsonl"
rrc=$?
set -e
log "replay: $(tail -n 1 "$dir/replay.jsonl")"
[ "$rrc" = 0 ] || log "WARNING: some payloads were not replayed (exit $rrc): see $dir/replay.jsonl; rerun the same command to retry them"

log "6/8 v1 drains"
wait_until 3600 "v1 drained" v1_drained || log "WARNING: v1 still has open jobs or seeds; it keeps applying them after the switch"

log "7/8 nginx -> v1"
"$here/switch-nginx.sh" v1

log "8/8 v1's other units, v2's site stops"
for u in $other_units; do "$AV2_SYSTEMCTL" start "$u" || log "could not start $u"; done
"$AV2_SYSTEMCTL" stop atomicdb-v2-web || true
python3 - "$dir" "$record" "$last" "$rrc" <<'EOF'
import json, sys
d, record, last, rrc = sys.argv[1:]
summary = json.loads(open(f"{d}/replay.jsonl").read().strip().splitlines()[-1])
export = json.load(open(f"{d}/export.json"))
json.dump({"cutover_record": record, "v2_last_seq": int(last or 0),
           "export": export, "replay": summary, "replay_exit": int(rrc)},
          open(f"{d}/rollback.json", "w"), indent=2)
EOF
log "rollback done: $dir/rollback.json; facts v1 does not take back: $dir/not-replayed.jsonl"
