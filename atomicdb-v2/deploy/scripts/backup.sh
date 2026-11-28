#!/usr/bin/env bash
# AtomicDB v2 backup (docs/ops.md, "Backup"), run daily by
# atomicdb-v2-backup.timer:
#
#   1. a graph copy while the writer runs: POST /admin/backup -> the service
#      checkpoints, copies graph/ and the log from the checkpoint on into
#      $AV2_BACKUP_ROOT/graph-<stamp>/ (store.md 6; opening it = recovery);
#      the answer is kept next to it as backup.json;
#   2. the facts archive ($AV2_DB/archive: closed log segments, facts only,
#      zstd, append-only) to restic, tag av2-archive, every day;
#   3. the newest graph copy to restic, tag av2-graph, every
#      $AV2_RESTIC_GRAPH_EVERY_DAYS days (or with --ship-graph);
#   4. local graph copies beyond $AV2_BACKUP_KEEP deleted (oldest first).
#
# Retention in the repository is offsite_backup.sh's daily
# `forget --prune --keep-daily 7 --keep-weekly 4`, which groups by host and
# paths and so covers these snapshots too.  The archive is the system of
# record: every snapshot holds all of it, and it only grows.
#
#   backup.sh [--ship-graph] [--no-restic]
set -euo pipefail
. "$(dirname "$0")/common.sh"

ship_graph=0; restic=1
for a in "$@"; do
  case "$a" in
    --ship-graph) ship_graph=1 ;;
    --no-restic) restic=0 ;;
    *) die "unknown option $a" ;;
  esac
done
in_quiet_window && die "inside a quiet window ($AV2_QUIET_WINDOWS UTC): not starting"
exec 9>/run/lock/atomicdb-v2-backup.lock
flock -n 9 || die "another backup is running"

stamp=$(date -u +%Y%m%dT%H%M%SZ)
name="graph-$stamp"
log "graph copy $name"
AV2_ADMIN_TIMEOUT=7200 admin POST "/admin/backup?name=$name" > "/tmp/av2-backup-$stamp.json"
dest=$(json_get dest < "/tmp/av2-backup-$stamp.json")
[ -d "$dest" ] || die "the service answered but $dest is not there"
mv "/tmp/av2-backup-$stamp.json" "$dest/backup.json"
log "graph copy done: $(tr -d '\n' < "$dest/backup.json")"

if [ "$restic" = 1 ]; then
  # shellcheck disable=SC1090
  . "${AV2_RESTIC_ENV:-/root/restic_env.sh}"
  if [ -d "$AV2_DB/archive" ]; then
    log "restic: facts archive"
    nice -n 10 ionice -c2 -n7 R backup --quiet --tag av2-archive \
      --limit-upload "${AV2_RESTIC_LIMIT_UPLOAD:-60000}" "$AV2_DB/archive"
  fi
  last_ship="$AV2_BACKUP_ROOT/.last-graph-ship"
  due=$ship_graph
  if [ "$due" = 0 ]; then
    if [ ! -f "$last_ship" ] || [ $(( ($(date +%s) - $(stat -c %Y "$last_ship")) / 86400 )) -ge "${AV2_RESTIC_GRAPH_EVERY_DAYS:-7}" ]; then
      due=1
    fi
  fi
  if [ "$due" = 1 ]; then
    log "restic: graph copy $name"
    nice -n 10 ionice -c2 -n7 R backup --quiet --tag av2-graph \
      --limit-upload "${AV2_RESTIC_LIMIT_UPLOAD:-60000}" "$dest"
    touch "$last_ship"
  fi
fi

# Keep the newest AV2_BACKUP_KEEP local copies.
keep=${AV2_BACKUP_KEEP:-2}
mapfile -t copies < <(find "$AV2_BACKUP_ROOT" -mindepth 1 -maxdepth 1 -type d -name 'graph-*' | sort)
n=${#copies[@]}
if [ "$n" -gt "$keep" ]; then
  for old in "${copies[@]:0:$((n - keep))}"; do
    log "deleting old local copy $old"
    rm -rf --one-file-system "$old"
  done
fi
log "backup OK"
