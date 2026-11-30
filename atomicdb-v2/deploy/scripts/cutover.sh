#!/usr/bin/env bash
# AtomicDB v1 -> v2 cut-over (plan section 8 step 5; runbook: docs/ops.md,
# "Cut-over").  Without --execute it only runs the preflight and prints the
# plan.  With --execute:
#
#   1. nginx -> maint-v1: reads stay on v1, every write under /atomicdb/ is
#      answered 503 (workers retry 5xx by design);
#   2. v1's other writers stop (selector, planner, the timers that write),
#      then v1 drains: open IngestJobs and PropagationSeeds reach 0, with
#      its ingest units and drainer still running;
#   3. the ingest units and the drainer stop; which units were active is
#      recorded;
#   4. v1's high-water marks (max ids of ingestjob, analysistask, edge,
#      dbevent) are read by primary key;
#   5. v2's follower (atomicdb-v2-follow, plan 7.4) catches up to them: its
#      cursor in the store's log (`av2-ops follow-cursor`) reaches every mark;
#   6. the follower stops and the writer (atomicdb-v2) starts on the same store;
#      the cut-over record is written: v2's last_seq (the rollback replays what
#      comes after it), the marks, the units;
#   7. nginx -> v2, checked through nginx (X-AtomicDB-Backend: v2);
#   8. verification: av2-compat replay in live mode against the public host
#      (2 requests a second), and the first worker inputs on v2.
#
# A failure in steps 2-6 aborts by itself: nginx back to v1, v1's units
# restarted.  After step 7 the way back is rollback.sh with the record.
#
#   cutover.sh [--execute] [--yes] [--no-follow-check] [--drain-timeout 1800] [--follow-timeout 900] [--no-projection]
#   cutover.sh --rehearsal [--yes]
#
# The projection (meta.sqlite: task history, leaderboards, names, notices,
# campaigns, Alice games) is imported by projection-import.sh: its bulk runs
# on the live v1 BEFORE this script (`projection-import.sh bulk`, checked by
# the preflight), and step 5b, in the pause, exports the delta, imports it
# into the staged file and installs it as AV2_META before the writer starts
# (docs/projection.md 7.1).  --no-projection skips both (the writer then
# starts with an empty projection).
#
# --rehearsal runs on the real store and follower but never touches v1 or
# nginx: no maintenance mode, no drain, no v1 unit stopped, no switch.  It
# reads v1's marks (read-only), waits for the follower to reach them, stops it,
# starts the writer on the same store, writes cutover-rehearsal-<stamp>.json
# (not latest.json), checks /status, then stops the writer and starts the
# follower again so the shadow keeps following.
set -euo pipefail
. "$(dirname "$0")/common.sh"
here=$(cd "$(dirname "$0")" && pwd)

execute=0; follow_check=1; drain_timeout=1800; rehearsal=0; projection=1; follow_timeout=900
while [ $# -gt 0 ]; do
  case "$1" in
    --execute) execute=1; shift ;;
    --no-projection) projection=0; shift ;;
    --rehearsal) rehearsal=1; execute=1; shift ;;
    --yes) export AV2_YES=1; shift ;;
    --no-follow-check) follow_check=0; shift ;;
    --drain-timeout) drain_timeout=$2; shift 2 ;;
    --follow-timeout) follow_timeout=$2; shift 2 ;;
    *) die "unknown option $1" ;;
  esac
done

v1_open_jobs() { v1_sql "SELECT count(*) FROM atomicdb_ingestjob WHERE state IN ('PENDING','PROCESSING')"; }
v1_seeds() { v1_sql "SELECT count(*) FROM atomicdb_propagationseed"; }
v1_drained() { [ "$(v1_open_jobs)" = 0 ] && [ "$(v1_seeds)" = 0 ]; }

# ---------------------------------------------------------------- preflight
problems=()
in_quiet_window && problems+=("inside a quiet window ($AV2_QUIET_WINDOWS UTC)")
in_deploy_minutes && problems+=("inside the deploy-forbidden minutes (:02-:08)")
for u in atomicdb-v2-follow atomicdb-v2-web; do
  [ "$rehearsal" = 1 ] && [ "$u" = atomicdb-v2-web ] && continue
  "$AV2_SYSTEMCTL" is-active --quiet "$u" || problems+=("$u is not active")
done
"$AV2_SYSTEMCTL" is-active --quiet atomicdb-v2 && problems+=("atomicdb-v2 is running: before the cut-over the follower owns the store")
status=$(admin GET /status 2>/dev/null || true)
[ -n "$status" ] || { problems+=("the follower's listener does not answer on $AV2_ADMIN_LISTEN"); status="{}"; }
cursor() { "$AV2_BIN/av2-ops" follow-cursor --store "$AV2_DB" | json_get "cursor.$1.last"; }
mode=$(readlink "${AV2_NGINX_MODE_LINK:-/etc/nginx/conf.d/atomicdb-mode.conf}" 2>/dev/null || true)
if [ "$rehearsal" = 0 ]; then
  case "$mode" in */v1.conf) ;; *) problems+=("nginx mode is '${mode:-unset}', not v1 (install.sh sets it)") ;; esac
  "$AV2_NGINX" -t -q 2>/dev/null || problems+=("nginx -t fails")
fi
newest=$(find "${AV2_BACKUP_ROOT:-/var/lib/atomicdb-v2/backup}" -mindepth 2 -maxdepth 2 -name backup.json -printf '%T@\n' 2>/dev/null | sort -n | tail -n 1)
if [ -z "$newest" ] || [ $(( $(date +%s) - ${newest%.*} )) -gt 93600 ]; then
  problems+=("no v2 graph copy younger than 26 h (backup.sh)")
fi
# Disk: a checkpoint keeps every log segment since the previous one (up to
# ckpt_bytes, 256 MB) and writes the archive; a key-map compaction writes a
# new arena beside the old one; files grow in 1 GiB steps; a backup copies
# the whole graph.  Require twice the graph plus 10 GB free.
free_b=$(df --output=avail -B1 "${AV2_HOME:-/var/lib/atomicdb-v2}" | tail -n 1)
graph_b=$(echo "$status" | json_get graph_bytes); graph_b=${graph_b:-0}
need_b=$(( graph_b * 2 + 10000000000 ))
[ "$free_b" -ge "$need_b" ] || problems+=("disk: $((free_b / 1000000000)) GB free, need $((need_b / 1000000000)) GB (2x the graph + 10 GB) for checkpoints, compaction, growth and a backup")
# Memory: the writer's cgroup (graph pages included) against its MemoryHigh,
# at the measured growth (~14 GB constant, +0.5 GB a day).
mem_b=$("$AV2_SYSTEMCTL" show -p MemoryCurrent --value atomicdb-v2-follow 2>/dev/null || echo "")
case "$mem_b" in ''|*[!0-9]*) mem_b=0 ;; esac
mem_days=$(python3 -c 'import sys; cap, cur, g = float(sys.argv[1]), int(sys.argv[2]), float(sys.argv[3]); print(int((cap * 2**30 - cur) / (g * 2**30)))' \
  "${AV2_MEM_CAP_GB:-24}" "$mem_b" "${AV2_MEM_GROWTH_GB_PER_DAY:-0.5}")
log "memory: $((mem_b / 1073741824)) GiB now, cap ${AV2_MEM_CAP_GB:-24} GiB, ~${mem_days} days of headroom at ${AV2_MEM_GROWTH_GB_PER_DAY:-0.5} GB/day"
[ "$mem_days" -ge "${AV2_MEM_MIN_DAYS:-30}" ] || problems+=("memory: ~${mem_days} days before MemoryHigh (${AV2_MEM_CAP_GB:-24} GiB); raise the cap or plan the next box first")
if [ "$rehearsal" = 0 ]; then
  "$AV2_CURL" -fsS -o /dev/null --max-time 10 "http://${AV2_WEB_LISTEN:-127.0.0.1:8090}/atomicdb/" || problems+=("av2-web does not answer /atomicdb/")
fi
follow=$(cursor job 2>/dev/null || true)
if [ "$follow_check" = 1 ] && [ -z "$follow" ]; then
  problems+=("no follower cursor in $AV2_DB's log: the follower (plan 7.4) must have run")
fi
# The queue import (step 6a) orders AUTO/FILL leases and reads tombstones
# from v1prio.col (written by av2-load, or av2-v1prio for an older store).
[ -s "$AV2_DB/v1prio.col" ] || [ "${AV2_ALLOW_NO_V1PRIO:-0}" = 1 ] ||
  problems+=("no $AV2_DB/v1prio.col: run av2-v1prio --pgdump <the archive the store came from> --store $AV2_DB with the follower stopped (or AV2_ALLOW_NO_V1PRIO=1)")
[ -x "$AV2_BIN/av2-queue-import" ] || problems+=("no $AV2_BIN/av2-queue-import (step 6a)")
# Dry run of step 6a's read side: v1's queue counted from a read-only export
# (no sequential scan here: --no-current); the store side runs at 6a.
if [ "$execute" = 0 ] && [ -x "$AV2_BIN/av2-queue-import" ]; then
  qdry=$(mktemp -d)
  if "$here/v1-queue-export.sh" "$qdry" --no-current && "$AV2_BIN/av2-queue-import" --csv "$qdry" --json "$qdry/count.json" >/dev/null; then
    log "preflight: v1 queue now: $(tail -n +2 "$qdry/v1_counts.csv" | tr '\n' ' ')(export of $(du -sh "$qdry" | cut -f1))"
  else
    problems+=("v1 queue export / count failed (step 6a)")
  fi
  rm -rf "$qdry"
fi
# ---- projection: the bulk must be ready (projection-import.sh, docs/projection.md 7.1)
if [ "$projection" = 1 ]; then
  "$here/projection-import.sh" status || problems+=("projection: the bulk is not ready (above): run projection-import.sh bulk first, or --no-projection")
fi
# ---- end projection
log "preflight: v2 last_seq=$(echo "$status" | json_get last_seq) follower job cursor=${follow:-none}; v1 open jobs=$(v1_open_jobs) seeds=$(v1_seeds); nginx mode=${mode##*/}"
if [ ${#problems[@]} -gt 0 ]; then
  for p in "${problems[@]}"; do log "preflight: $p"; done
  [ "$execute" = 1 ] && die "preflight failed"
  log "dry run: preflight has problems (above)"; exit 1
fi
if [ "$execute" = 0 ]; then
  log "dry run: preflight clean; run with --execute to cut over"
  exit 0
fi

# ------------------------------------------------------------------ execute
if [ "$rehearsal" = 1 ]; then confirm "Rehearse the cut-over (v1 and nginx untouched)?"; else confirm "Cut AtomicDB over to v2 now?"; fi
mkdir -p "$AV2_CUTOVER_DIR"
stamp=$(date -u +%Y%m%dT%H%M%SZ)
record="$AV2_CUTOVER_DIR/cutover-$stamp.json"
[ "$rehearsal" = 1 ] && record="$AV2_CUTOVER_DIR/cutover-rehearsal-$stamp.json"
stopped=""
switched=0
writer_started=0
web_stopped=0
# The writer serves the site and the API on AV2_WEB_LISTEN itself
# (atomicdb-v2.service.d/20-site-api.conf), the address atomicdb-v2-web holds
# until then: that unit stops just before the writer starts, and starts again
# whenever the writer is stopped to hand the store back to the follower.
web_back() {
  if [ "$web_stopped" = 1 ]; then
    "$AV2_SYSTEMCTL" start atomicdb-v2-web || log "could not restart atomicdb-v2-web"
    web_stopped=0
  fi
}
abort() {
  if [ "$rehearsal" = 1 ]; then
    log "rehearsal failed: writer stopped, follower started again (v1 and nginx were never touched)"
    "$AV2_SYSTEMCTL" stop atomicdb-v2 || true
    web_back
    "$AV2_SYSTEMCTL" start atomicdb-v2-follow || log "could not restart the follower"
    return
  fi
  [ "$switched" = 1 ] && { log "failed after the switch: nginx is on v2; the way back is rollback.sh --record $record"; return; }
  log "ABORT: nginx back to v1, v1's units restarted"
  "$here/switch-nginx.sh" v1 --no-check || log "could not switch nginx back: do it by hand"
  for u in $stopped; do "$AV2_SYSTEMCTL" start "$u" || log "could not start $u"; done
  if [ "$writer_started" = 1 ]; then
    "$AV2_SYSTEMCTL" stop atomicdb-v2 || true
    web_back
    "$AV2_SYSTEMCTL" start atomicdb-v2-follow || log "could not restart the follower"
  fi
}
on_exit() { [ "$1" -eq 0 ] || abort; }
trap 'on_exit $?' EXIT

# ---- projection, before the pause: refresh the staged file from the live v1
# until one refresh takes under a minute, so that the delta in the pause
# (5b) carries minutes of changes (projection-import.sh, docs/projection.md 7.1).
if [ "$projection" = 1 ]; then
  log "0/8 projection: refresh the staged meta.sqlite from the live v1 (before the pause)"
  "$here/projection-import.sh" refresh-until
fi
# ---- end projection
ingest_active=$(active_units "$V1_INGEST_UNITS")
other_active=$(active_units "$V1_OTHER_WRITERS")
if [ "$rehearsal" = 1 ]; then
  log "1-3/8 rehearsal: nginx, the drain and v1's units untouched (v1 open jobs $(v1_open_jobs), seeds $(v1_seeds); would stop: $other_active $ingest_active)"
else
  log "1/8 nginx -> maint-v1"
  "$here/switch-nginx.sh" maint-v1
  log "2/8 v1's other writers stop (selector, planner, timers), then v1 drains (open jobs and seeds to 0, up to ${drain_timeout}s)"
  for u in $other_active; do
    "$AV2_SYSTEMCTL" stop "$u"; stopped="$stopped $u"
  done
  wait_until "$drain_timeout" "v1 drained" v1_drained
  log "3/8 v1's ingest units stop"
  for u in $ingest_active; do
    "$AV2_SYSTEMCTL" stop "$u"; stopped="$stopped $u"
  done
  v1_drained || die "v1 took input after the drain"
fi
log "4/8 v1 high-water marks"
max_job=$(v1_sql "SELECT coalesce(max(id),0) FROM atomicdb_ingestjob")
max_task=$(v1_sql "SELECT coalesce(max(id),0) FROM atomicdb_analysistask")
max_edge=$(v1_sql "SELECT coalesce(max(id),0) FROM atomicdb_edge")
max_event=$(v1_sql "SELECT coalesce(max(id),0) FROM atomicdb_dbevent")
log "marks: ingestjob=$max_job analysistask=$max_task edge=$max_edge dbevent=$max_event"
if [ "$follow_check" = 1 ]; then
  log "5/8 waiting for v2's follower to reach the marks"
  caught_up() {
    [ "$(cursor job)" -ge "$max_job" ] 2>/dev/null &&
    [ "$(cursor edge)" -ge "$max_edge" ] 2>/dev/null &&
    [ "$(cursor event)" -ge "$max_event" ] 2>/dev/null
  }
  # --follow-timeout: 15 min after a short pause; hours when v1 is frozen with
  # a backlog the follower still has to land (the pause is the catch-up).
  wait_until "$follow_timeout" "v2 follower caught up" caught_up
else
  log "5/8 follower check skipped (--no-follow-check)"
fi
# ==== 5b/8 projection (meta.sqlite): in-pause delta + import, before the writer ====
# projection-import.sh, docs/projection.md 7.1.  v1 is quiescent here (drained,
# its writers stopped) and the follower holds v1's last rows: the delta
# (rows since the bulk's watermarks) is final.  It goes into the staged file
# in one SQLite transaction, checked against v1's exact counts, with
# applied_seq = the follower's last frame (the writer projects what comes
# after it); then the staged file becomes AV2_META.  A failure aborts like
# any step before 6 (the staged file is unchanged).  In a rehearsal v1 is
# live: the same delta, imported with --dry-run (rolled back), for the timings.
if [ "$projection" = 1 ]; then
  proj_seq=$(admin GET /status | json_get last_seq)
  if [ "$rehearsal" = 1 ]; then
    log "5b/8 rehearsal: projection delta export + import --dry-run (seq $proj_seq)"
    "$here/projection-import.sh" delta --seq "$proj_seq" --dry-run
  else
    log "5b/8 projection: delta export and import (applied_seq $proj_seq), install as ${AV2_META:-meta.sqlite}"
    "$here/projection-import.sh" delta --seq "$proj_seq"
    "$here/projection-import.sh" install
  fi
else
  log "5b/8 projection skipped (--no-projection): the writer starts with an empty ${AV2_META:-meta.sqlite}"
fi
# ==== end 5b/8 projection ====
log "6/8 the follower stops, the writer starts on the same store"
"$AV2_SYSTEMCTL" stop atomicdb-v2-follow
writer_started=1
# ------------------------------------------------- 6a/8 v1's queue import
# (docs/queue.md section 15).  v1's writers are stopped and the follower has
# drained and stopped: v1's live queue (pending and leased tasks, waiting
# USER requests, proof tasks, people tables, backlogs, the arms' memory) is
# exported read-only and logged into the store as the queue the writer
# starts with, replacing the follower's.  The live PENDING/LEASED counts of
# v1 must equal what was imported.
queue_dir="$AV2_CUTOVER_DIR/queue-$stamp"
log "6a/8 v1's queue: export to $queue_dir"
if [ "$rehearsal" = 1 ]; then "$here/v1-queue-export.sh" "$queue_dir" --no-current; else "$here/v1-queue-export.sh" "$queue_dir"; fi
"$AV2_BIN/av2-queue-import" --csv "$queue_dir" --store "$AV2_DB" --dry-run --allow-lost "${AV2_QUEUE_ALLOW_LOST:-0}" \
  --json "$queue_dir/import-dry-run.json" >/dev/null || [ "$rehearsal" = 1 ] || die "queue import dry run refused: $queue_dir/import-dry-run.json"
log "6a/8 dry run: $(python3 "$here/queue_counts.py" "$queue_dir/v1_counts.csv" "$queue_dir/import-dry-run.json" --summary)"
qallow=${AV2_QUEUE_ALLOW_LOST:-0}; [ "$rehearsal" = 1 ] && qallow=1000000
"$AV2_BIN/av2-queue-import" --csv "$queue_dir" --store "$AV2_DB" --allow-lost "$qallow" \
  --note "v1 live queue, cut-over $stamp" --json "$queue_dir/import.json" >/dev/null || die "queue import failed (see $queue_dir)"
if python3 "$here/queue_counts.py" "$queue_dir/v1_counts.csv" "$queue_dir/import.json"; then
  log "6a/8 queue imported: $(python3 "$here/queue_counts.py" "$queue_dir/v1_counts.csv" "$queue_dir/import.json" --summary)"
elif [ "$rehearsal" = 1 ]; then
  log "6a/8 rehearsal: counts differ (v1 is still running), see $queue_dir/import.json"
else
  die "6a/8 v1's live queue and the import differ: $(python3 "$here/queue_counts.py" "$queue_dir/v1_counts.csv" "$queue_dir/import.json" --summary)"
fi
# ------------------------------------------------- end of 6a/8
# The follower runs as root (it needs `sudo -u postgres psql`), the writer as
# atomicdb-v2: hand it the store (a few dozen files).
chown -R atomicdb-v2:atomicdb-v2 "$AV2_DB"
# api/map/v1 until the writer's first daily rebuild: v1's last snapshot.
if [ -n "${AV2_MAP_SNAPSHOT:-}" ] && [ ! -f "$AV2_MAP_SNAPSHOT" ] && [ -f "${V1_MAP_SNAPSHOT:-}" ]; then
  install -o atomicdb-v2 -g atomicdb-v2 -m 0640 "$V1_MAP_SNAPSHOT" "$AV2_MAP_SNAPSHOT" || log "could not seed $AV2_MAP_SNAPSHOT"
fi
if "$AV2_SYSTEMCTL" is-active --quiet atomicdb-v2-web; then
  "$AV2_SYSTEMCTL" stop atomicdb-v2-web
  web_stopped=1
fi
"$AV2_SYSTEMCTL" start atomicdb-v2
wait_until 120 "the writer answers /status" sh -c "$AV2_CURL -fsS http://$AV2_ADMIN_LISTEN/status >/dev/null"
if [ "$rehearsal" = 0 ]; then
  wait_until 120 "the writer serves /atomicdb/ on ${AV2_WEB_LISTEN:-127.0.0.1:8090}" \
    sh -c "$AV2_CURL -fsS -o /dev/null --max-time 10 http://${AV2_WEB_LISTEN:-127.0.0.1:8090}/atomicdb/"
fi
v2_seq=$(admin GET /status | json_get last_seq)
log "6/8 record $record (v2 seq $v2_seq)"
python3 - "$record" <<EOF
import json, sys
json.dump({"cutover_utc": "$stamp", "v2_seq": int("$v2_seq"),
           "v1_marks": {"ingestjob": int("$max_job"), "analysistask": int("$max_task"),
                        "edge": int("$max_edge"), "dbevent": int("$max_event")},
           "v1_ingest_units_active": "$ingest_active".split(),
           "v1_other_units_active": "$other_active".split(),
           "follow_checked": $( [ "$follow_check" = 1 ] && echo True || echo False )},
          open(sys.argv[1], "w"), indent=2)
EOF
if [ "$rehearsal" = 1 ]; then
  log "7/8 rehearsal: no switch. /status: $(admin GET /status | tr -d '\n')"
  "$AV2_SYSTEMCTL" stop atomicdb-v2
  writer_started=0
  web_back
  "$AV2_SYSTEMCTL" start atomicdb-v2-follow
  log "rehearsal done: record $record; the writer stopped, the follower follows again"
  exit 0
fi
ln -sfn "$record" "$AV2_CUTOVER_DIR/latest.json"
log "7/8 nginx -> v2"
"$here/switch-nginx.sh" v2
switched=1

log "8/8 verification"
if [ -x "$AV2_BIN/av2-compat" ]; then
  if "$AV2_BIN/av2-compat" replay --base-url "https://${AV2_PUBLIC_HOST}" --mode live --rate 2 --limit 60 \
    --golden "${AV2_GOLDEN:-/opt/atomicdb-v2/current/tests/golden/v1-20261128/responses.jsonl.gz}" \
    --rules "${AV2_GOLDEN_RULES:-/opt/atomicdb-v2/current/tests/golden/normalize.json}" \
    --report "$AV2_CUTOVER_DIR/compat-$stamp.jsonl" > "$AV2_CUTOVER_DIR/compat-$stamp.txt" 2>&1; then
    log "av2-compat live: clean"
  else
    log "av2-compat live: differences, see $AV2_CUTOVER_DIR/compat-$stamp.txt"
  fi
fi
before=$(admin GET /status | json_get inputs_total)
if wait_until 600 "first worker inputs on v2" sh -c "[ \"\$($AV2_CURL -fsS http://$AV2_ADMIN_LISTEN/status | python3 -c 'import json,sys; print(json.load(sys.stdin)[\"inputs_total\"])')\" -gt $before ]"; then
  log "workers reach v2"
else
  log "WARNING: no worker input on v2 in 10 minutes: check the worker protocol, consider rollback.sh $record"
fi
# ---- projection: the big tables' counts, now that v1 is frozen (docs/projection.md 7.1)
if [ "$projection" = 1 ]; then
  if "$here/projection-import.sh" check > "$AV2_CUTOVER_DIR/projection-check-$stamp.txt" 2>&1; then
    log "projection check: v1's event, provenance and first-request counts equal the import"
  else
    log "WARNING: projection check differs, see $AV2_CUTOVER_DIR/projection-check-$stamp.txt (pages only; the writer does not read these tables)"
  fi
fi
# ---- end projection
log "cut-over done.  Record: $record.  Rollback: $here/rollback.sh --record $record --execute"
