#!/usr/bin/env bash
# The on-box rehearsal of the cut-over (docs/ops.md, "Rehearsal on the box").
# It prepares the production store for real (the store it loads and follows
# IS the store of the cut-over) and rehearses every step up to, not including,
# the nginx switch.  v1 and nginx are never touched.
#
#   onbox.sh fetch      newest `pgdump` snapshot: restic dump -> $R/atomicdb-pg.dump
#   onbox.sh load       av2-load --pgdump into $AV2_DB (must be empty), then
#                       av2-check against the archive (--sample-ppm 1000)
#   onbox.sh perf       av2-perf on an online copy of the loaded store: backup time
#                       at full scale, explorer read latency (1/N readers, with a
#                       writer at full speed), recovery; the copy is deleted after
#   onbox.sh follow     start atomicdb-v2-follow (hybrid, --host local) from the
#                       dump's ids; wait until it is caught up
#   onbox.sh backup     backup.sh --no-restic, then restore-drill.sh --from the copy
#   onbox.sh cutover    cutover.sh --rehearsal --yes
#   onbox.sh rollback   rollback.sh --dry-run on the rehearsal record, after a seq
#                       taken before the cut-over rehearsal (the follower's own
#                       facts: every line must be a duplicate)
#   onbox.sh guard      start the v1 guard (v1_guard.py, transient unit, 10 h):
#                       stops the rehearsal's units if v1's explorer or lease
#                       p50 stays above 2x its baseline for 5 minutes
#   onbox.sh status     where everything is
#   onbox.sh cleanup    delete the dump file (the store stays: it is production's)
#   onbox.sh all        guard fetch load perf follow backup cutover rollback
#
# Every step refuses 04:30-07:15 UTC, runs heavy work under systemd-run with a
# memory cap, nice and idle I/O, and logs to $R/onbox.log; results go to
# $R/<step>.json.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
scripts=${AV2_SCRIPTS:-/opt/atomicdb-v2/current/deploy/scripts}
# shellcheck source=../scripts/common.sh
. "$scripts/common.sh"
R=${AV2_REHEARSAL_DIR:-${AV2_HOME:-/var/lib/atomicdb-v2}/rehearsal}
DUMP="$R/atomicdb-pg.dump"
mkdir -p "$R"
exec > >(tee -a "$R/onbox.log") 2>&1
capped() {  # NAME MEMORY_MAX CPU_QUOTA cmd...  (a named scope the guard can stop)
  local name=$1 m=$2 cpu=$3; shift 3
  systemd-run --scope --quiet --unit="av2-rehearsal-$name" -p MemoryMax="$m" -p IOWeight=10 \
    -p CPUQuota="$cpu" nice -n 10 ionice -c3 "$@"
}
[ -f "$R/PAUSED" ] && die "paused by the v1 guard: $(cat "$R/PAUSED") (remove $R/PAUSED to go on)"
in_quiet_window && die "inside a quiet window ($AV2_QUIET_WINDOWS UTC)"

step_fetch() {
  # shellcheck disable=SC1090
  . "${AV2_RESTIC_ENV:-/root/restic_env.sh}"
  local snap size free
  snap=$(R --no-lock snapshots --tag pgdump --latest 1 --json | python3 -c 'import json,sys; s=json.load(sys.stdin); print(s[-1]["id"] if s else "")')
  [ -n "$snap" ] || die "no pgdump snapshot"
  size=$(R --no-lock stats --json --mode restore-size "$snap" | json_get total_size)
  free=$(df --output=avail -B1 "$R" | tail -n 1)
  [ "$free" -gt $(( size * 3 / 2 + 60000000000 )) ] || die "need the dump ($size B) + 60 GB for the store, $free free"
  if [ -f "$DUMP" ] && [ "$(stat -c %s "$DUMP")" = "$size" ]; then log "fetch: $DUMP already there ($size B)"; return; fi
  log "fetch: snapshot $snap, $size bytes -> $DUMP"
  local t0; t0=$(date +%s)
  # `restic restore` fetches packs over several SFTP connections: ~50 MB/s from
  # the Storage Box on 30-Nov against ~9 MB/s for the single stream of
  # `restic dump` (a 100 GB dump: ~35 min instead of ~3 h).
  local part="$R/fetch-part"
  rm -rf "$part"; mkdir -p "$part"
  timeout 14400 systemd-run --scope --quiet -p MemoryMax=2G nice -n 19 ionice -c3 \
    restic -o sftp.command="$SFTP_CMD" -o sftp.connections="${AV2_FETCH_CONNECTIONS:-8}" --no-lock \
    restore "$snap" --target "$part" --include /atomicdb-pg.dump
  [ "$(stat -c %s "$part/atomicdb-pg.dump")" = "$size" ] || die "fetched $(stat -c %s "$part/atomicdb-pg.dump") bytes, restic says $size"
  [ "$(head -c 5 "$part/atomicdb-pg.dump")" = "PGDMP" ] || die "not a pg_dump archive"
  mv "$part/atomicdb-pg.dump" "$DUMP"
  rm -rf "$part"
  echo "{\"stage\":\"fetch\",\"snapshot\":\"$snap\",\"bytes\":$size,\"secs\":$(( $(date +%s) - t0 ))}" | tee "$R/fetch.json"
}

step_load() {
  [ -f "$DUMP" ] || die "no dump: onbox.sh fetch"
  if [ -n "$(ls -A "$AV2_DB" 2>/dev/null)" ]; then die "$AV2_DB is not empty: the load writes a new store"; fi
  "$AV2_SYSTEMCTL" is-active --quiet atomicdb-v2-follow && die "the follower is running"
  "$AV2_SYSTEMCTL" is-active --quiet atomicdb-v2 && die "the writer is running"
  mkdir -p "$R/tmp"
  log "load: av2-load --pgdump $DUMP --out $AV2_DB"
  local t0; t0=$(date +%s)
  capped load 20G 200% "$AV2_BIN/av2-load" --pgdump "$DUMP" --out "$AV2_DB" --tmp "$R/tmp" --json "$R/load.json"
  rm -rf "$R/tmp"
  log "load: $(( $(date +%s) - t0 )) s"
  log "check: av2-check --pgdump (1,000 ppm sample)"
  capped check 8G 200% "$AV2_BIN/av2-check" --db "$AV2_DB" --pgdump "$DUMP" --sample-ppm 1000 --json "$R/check.json"
  chown -R atomicdb-v2:atomicdb-v2 "$AV2_DB"
}

step_perf() {
  "$AV2_SYSTEMCTL" is-active --quiet atomicdb-v2-follow && die "stop the follower first (av2-perf opens the store)"
  local w="$R/perf-work"
  rm -rf "$w"
  log "perf: av2-perf on an online copy of $AV2_DB"
  capped perf 16G 400% "$AV2_BIN/av2-perf" --src "$AV2_DB" --work "$w" --readers 8 --secs 10 --b1 200 --b32 50 \
    --recovery-frames 500 --json "$R/perf.json" || log "perf: av2-perf failed (see the log)"
  rm -rf "$w"
}

step_follow() {
  local d=/etc/systemd/system/atomicdb-v2-follow.service.d
  mkdir -p "$d"
  # First start: the dump's largest ids (read only while the store has no cursor).
  printf '[Service]\nEnvironment="AV2_FOLLOW_START=--start-dump %s"\n' "$DUMP" > "$d/50-start.conf"
  # Tighter than the unit while v1 is production (onbox.sh cleanup removes it).
  printf '[Service]\nMemoryHigh=12G\nMemoryMax=16G\nIOWeight=10\nCPUQuota=400%%\nNice=10\n' > "$d/60-rehearsal-caps.conf"
  "$AV2_SYSTEMCTL" daemon-reload
  "$AV2_SYSTEMCTL" start atomicdb-v2-follow
  log "follow: started; waiting until it is caught up (ids behind < 100)"
  caught_up() {
    local l; l=$(tail -n 1 "${AV2_FOLLOW_JSON:-/var/log/atomicdb-v2/follow.jsonl}" 2>/dev/null || true)
    [ -n "$l" ] && echo "$l" | python3 -c 'import json,sys; d=json.loads(sys.stdin.read()); b=d.get("behind_ids") or [1e9]; sys.exit(0 if max(b) < 100 else 1)'
  }
  wait_until 7200 "follower caught up" caught_up || die "follower not caught up after 2 h"
  tail -n 1 "${AV2_FOLLOW_JSON:-/var/log/atomicdb-v2/follow.jsonl}" | tee "$R/follow.json"
  admin GET /status | tee "$R/follow-status.json"
}

step_backup() {
  log "backup: backup.sh --no-restic (POST /admin/backup on the follower's listener)"
  "$scripts/backup.sh" --no-restic
  local copy; copy=$(find "${AV2_BACKUP_ROOT:-/var/lib/atomicdb-v2/backup}" -mindepth 1 -maxdepth 1 -type d -name 'graph-*' | sort | tail -n 1)
  log "drill: restore-drill.sh --from $copy"
  "$scripts/restore-drill.sh" --from "$copy" | tail -n 1 | tee "$R/drill.json"
}

step_cutover() {
  admin GET /status | json_get last_seq > "$R/seq-before-cutover"
  log "cutover: cutover.sh --rehearsal --yes (seq before: $(cat "$R/seq-before-cutover"))"
  "$scripts/cutover.sh" --rehearsal --yes
  ls -t "$AV2_CUTOVER_DIR"/cutover-rehearsal-*.json | head -n 1 | tee "$R/cutover-record"
}

step_rollback() {
  local rec after
  rec=$(cat "$R/cutover-record"); after=$(cat "$R/seq-before-cutover")
  # Rewind a little so the export holds some of the follower's landings.
  after=$(( after > 2000 ? after - 2000 : 0 ))
  log "rollback: rollback.sh --dry-run --record $rec --after-seq $after"
  "$scripts/rollback.sh" --record "$rec" --dry-run --after-seq "$after"
}

step_guard() {
  "$AV2_SYSTEMCTL" is-active --quiet av2-rehearsal-guard && { log "guard: already running"; return; }
  systemd-run --unit=av2-rehearsal-guard -p RuntimeMaxSec=36000 --description='AtomicDB v2 rehearsal: v1 latency guard' \
    python3 "$here/v1_guard.py" --log "$R" \
    --victims atomicdb-v2-follow.service,av2-rehearsal-load.scope,av2-rehearsal-check.scope,av2-rehearsal-perf.scope
  sleep 3
  tail -n 1 "$R/guard.jsonl"
}

step_status() {
  for u in atomicdb-v2-follow atomicdb-v2 atomicdb-v2-web; do echo "$u: $("$AV2_SYSTEMCTL" is-active "$u" 2>/dev/null || true)"; done
  admin GET /status 2>/dev/null || echo "listener: not answering"
  tail -n 1 "${AV2_FOLLOW_JSON:-/var/log/atomicdb-v2/follow.jsonl}" 2>/dev/null || true
  "$AV2_SYSTEMCTL" show -p MemoryCurrent atomicdb-v2-follow atomicdb-v2 2>/dev/null || true
  du -sh "$AV2_DB" "$R" 2>/dev/null || true
  df -h "$AV2_HOME"
}

step_cleanup() {
  rm -f "$DUMP" "$DUMP.part" "$DUMP.av2-offsets"
  rm -f /etc/systemd/system/atomicdb-v2-follow.service.d/60-rehearsal-caps.conf
  "$AV2_SYSTEMCTL" daemon-reload
  "$AV2_SYSTEMCTL" stop av2-rehearsal-guard 2>/dev/null || true
  log "cleanup: dump removed; the store in $AV2_DB stays (it is the cut-over's store)"
}

case "${1:-}" in
  guard|fetch|load|perf|follow|backup|cutover|rollback|status|cleanup) "step_$1" ;;
  all) for s in guard fetch load perf follow backup cutover rollback; do "step_$s"; done ;;
  *) die "usage: onbox.sh guard|fetch|load|perf|follow|backup|cutover|rollback|status|cleanup|all" ;;
esac
log "onbox.sh ${1:-}: done"
