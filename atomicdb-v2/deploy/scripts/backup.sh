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
#   4. the projection (`meta.sqlite`: task history, events, names,
#      leaderboards) copied with SQLite's online backup next to the graph copy
#      and shipped every day, tag av2-meta;
#   5. the one-time v1 export the projection was imported from
#      (`AV2_V1_EXPORT`) shipped once, tags av2-v1-export and av2-keep, so the
#      history survives after v1's own backups age out;
#   6. local graph copies beyond $AV2_BACKUP_KEEP deleted (oldest first).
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

# With AV2_BACKUP_PRUNE_FIRST=1, make room before copying: keep only the
# newest AV2_BACKUP_KEEP-1 local copies, so the disk never holds KEEP+1
# copies at once.  Each copy is ~200G and grows ~11G/day; on 16-Dec-2026 the
# peak with two copies left 84G free.  Restic still holds meta.sqlite daily
# and the graph weekly while the new copy is written.
if [ "${AV2_BACKUP_PRUNE_FIRST:-0}" = 1 ]; then
  keep_before=$(( ${AV2_BACKUP_KEEP:-2} - 1 ))
  mapfile -t copies < <(find "$AV2_BACKUP_ROOT" -mindepth 1 -maxdepth 1 -type d -name 'graph-*' | sort)
  n=${#copies[@]}
  if [ "$n" -gt "$keep_before" ]; then
    for old in "${copies[@]:0:$((n - keep_before))}"; do
      log "making room: deleting old local copy $old before the new one"
      rm -rf --one-file-system "$old"
    done
  fi
fi

stamp=$(date -u +%Y%m%dT%H%M%SZ)
name="graph-$stamp"
log "graph copy $name"
AV2_ADMIN_TIMEOUT=7200 admin POST "/admin/backup?name=$name" > "/tmp/av2-backup-$stamp.json"
dest=$(json_get dest < "/tmp/av2-backup-$stamp.json")
[ -d "$dest" ] || die "the service answered but $dest is not there"
mv "/tmp/av2-backup-$stamp.json" "$dest/backup.json"
log "graph copy done: $(tr -d '\n' < "$dest/backup.json")"

# The projection, consistent while the projector writes (SQLite online backup,
# WAL included).  It can be rebuilt from the v1 export + the archive
# (projection.md 6), but that takes hours: the copy is the fast path.
if [ -n "${AV2_META:-}" ] && [ -f "$AV2_META" ]; then
  python3 - "$AV2_META" "$dest/meta.sqlite" <<'EOF'
import sqlite3, sys
src = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
dst = sqlite3.connect(sys.argv[2])
with dst:
    src.backup(dst)
ok = dst.execute("PRAGMA quick_check").fetchone()[0]
dst.close(); src.close()
if ok != "ok":
    sys.exit(f"meta.sqlite copy fails quick_check: {ok}")
EOF
  log "meta.sqlite copied ($(stat -c %s "$dest/meta.sqlite") bytes)"
fi

if [ "$restic" = 1 ]; then
  # shellcheck disable=SC1090
  . "${AV2_RESTIC_ENV:-/root/restic_env.sh}"
  # R() in restic_env.sh is a shell function: nice/ionice cannot exec it, so call
  # restic with the same sftp command (first nightly run on production, 1-Dec).
  if [ -d "$AV2_DB/archive" ]; then
    log "restic: facts archive"
    nice -n 10 ionice -c2 -n7 restic -o sftp.command="$SFTP_CMD" backup --quiet --tag av2-archive \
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
    nice -n 10 ionice -c2 -n7 restic -o sftp.command="$SFTP_CMD" backup --quiet --tag av2-graph \
      --limit-upload "${AV2_RESTIC_LIMIT_UPLOAD:-60000}" "$dest"
    touch "$last_ship"
  fi
fi

if [ "$restic" = 1 ] && [ -f "$dest/meta.sqlite" ]; then
  log "restic: meta.sqlite"
  nice -n 10 ionice -c2 -n7 restic -o sftp.command="$SFTP_CMD" backup --quiet --tag av2-meta \
    --limit-upload "${AV2_RESTIC_LIMIT_UPLOAD:-60000}" "$dest/meta.sqlite"
fi
# The v1 export of the migration, once (and again only if its listing changes).
if [ "$restic" = 1 ] && [ -n "${AV2_V1_EXPORT:-}" ] && [ -d "$AV2_V1_EXPORT" ]; then
  mark="$AV2_BACKUP_ROOT/.v1-export-shipped"
  listing=$(cd "$AV2_V1_EXPORT" && find . -type f -printf '%p %s %T@\n' | sort | sha256sum | cut -c1-64)
  if [ "$(cut -d' ' -f1 "$mark" 2>/dev/null)" != "$listing" ]; then
    log "restic: the v1 export $AV2_V1_EXPORT (once)"
    nice -n 10 ionice -c2 -n7 restic -o sftp.command="$SFTP_CMD" backup --quiet --tag av2-v1-export --tag av2-keep \
      --limit-upload "${AV2_RESTIC_LIMIT_UPLOAD:-60000}" "$AV2_V1_EXPORT"
    echo "$listing $(date -u +%FT%TZ)" > "$mark"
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
