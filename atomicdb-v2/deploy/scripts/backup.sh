#!/usr/bin/env bash
# AtomicDB v2 backup (docs/ops.md, "Backup"), run daily by
# atomicdb-v2-backup.timer:
#
#   1. a graph copy while the writer runs: POST /admin/backup -> the service
#      checkpoints, copies graph/ and the log from the checkpoint on into
#      $AV2_BACKUP_ROOT/graph-<stamp>/ (store.md 6; opening it = recovery);
#      the answer is kept next to it as backup.json;
#   2. the facts archive ($AV2_DB/archive: closed log segments, facts only,
#      zstd, append-only) to restic, tag av2-archive, every day, after
#      recompress-archive.sh has halved the new segments;
#   3. the newest graph copy to restic, tag av2-graph, every
#      $AV2_RESTIC_GRAPH_EVERY_DAYS days (or with --ship-graph);
#   4. the projection (`meta.sqlite`: task history, events, names,
#      leaderboards) copied with SQLite's online backup next to the graph copy
#      and shipped every day, tag av2-meta;
#   5. the one-time v1 export the projection was imported from
#      (`AV2_V1_EXPORT`) shipped once, tags av2-v1-export and av2-keep, so the
#      history survives after v1's own backups age out;
#   6. local graph copies beyond $AV2_BACKUP_KEEP deleted (oldest first);
#   7. the measurements of past days ($AV2_PERF_DIR) compressed, those older
#      than $AV2_PERF_DAYS days deleted.
#
# With AV2_BACKUP_KEEP=0 no copy stays on the local disk (17-Dec-2026, the
# owner's call: the copy lives on the Storage Box).  The graph copy is shipped
# every day, its graph/ and log/ are deleted as soon as restic has them, and
# only then is meta.sqlite copied, shipped and deleted, so the disk holds at
# most the larger of the two at a time.  backup.json stays as the record.
# If a ship fails the script stops with the local copy still there.
#
# With AV2_BACKUP_LIVE=1 (needs restic) nothing is copied locally: restic reads
# the live files.  The graph goes in two snapshots with the same graph-<stamp>
# tag: av2-graph, the files of graph/ read while the writer runs, and
# av2-graph-log, the checkpoint they are at least as new as and the log since
# then, taken after them; the service holds the log in between.  The first one
# is called av2-graph-part until the second is safe.  meta.sqlite goes with its
# WAL under a read transaction (sqlite-held.py).  restore-drill.sh puts the
# pieces together.
#
# Retention: the graph and meta snapshots live under a new path every day
# (graph-<stamp>/), and offsite_backup.sh's `forget` groups by host and paths,
# so it would keep each of them for ever.  backup.sh therefore forgets its
# own av2-graph and av2-meta snapshots grouped by tag
# (AV2_RESTIC_GRAPH_KEEP / AV2_RESTIC_META_KEEP); offsite_backup.sh's daily
# `--prune` frees the data.  The archive is the system of record: every
# snapshot holds all of it, and it only grows.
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
keep=${AV2_BACKUP_KEEP:-2}
# KEEP=0 means "no local copy": only with restic, or the copy would be lost.
offsite=0
if [ "$keep" = 0 ]; then
  [ "$restic" = 1 ] || die "AV2_BACKUP_KEEP=0 needs restic: the copy would not be kept anywhere"
  offsite=1
fi
# Directories kept at the end: with offsite=1 the newest one only holds
# backup.json, as the record of the last copy.
keep_dirs=$keep; [ "$offsite" = 1 ] && keep_dirs=1

if [ "${AV2_BACKUP_PRUNE_FIRST:-0}" = 1 ]; then
  keep_before=$(( keep - 1 )); [ "$keep_before" -lt 0 ] && keep_before=0
  mapfile -t copies < <(find "$AV2_BACKUP_ROOT" -mindepth 1 -maxdepth 1 -type d -name 'graph-*' | sort)
  n=${#copies[@]}
  if [ "$n" -gt "$keep_before" ]; then
    for old in "${copies[@]:0:$((n - keep_before))}"; do
      log "making room: deleting old local copy $old before the new one"
      rm -rf --one-file-system "$old"
    done
  fi
fi

# A restic that was killed leaves its lock behind, and `tag` and `forget` need
# the store to themselves: on 31-Dec-2026 the lock of a drill stopped the day
# before failed the backup after an hour of reading.  `unlock` only removes
# locks that nobody holds any more.  Not fatal: the steps below wait and say so.
if [ "$restic" = 1 ]; then
  # shellcheck disable=SC1090
  . "${AV2_RESTIC_ENV:-/root/restic_env.sh}"
  restic -o sftp.command="$SFTP_CMD" unlock --quiet || log "restic unlock failed (going on)"
fi

stamp=$(date -u +%Y%m%dT%H%M%SZ)
name="graph-$stamp"
live=${AV2_BACKUP_LIVE:-0}
if [ "$live" = 1 ]; then
  [ "$restic" = 1 ] || die "AV2_BACKUP_LIVE=1 needs restic"
  log "graph $name: read where it lies"
  dest="$AV2_BACKUP_ROOT/$name"
  trap 'admin POST "/admin/backup/release?name=$name" >/dev/null 2>&1 || true' EXIT
  AV2_ADMIN_TIMEOUT=600 admin POST "/admin/backup?name=$name&hold=1" > "/tmp/av2-backup-$stamp.json"
  graph=$(json_get graph < "/tmp/av2-backup-$stamp.json")
  except=()
  for f in $(json_get except < "/tmp/av2-backup-$stamp.json" | tr -d '[]",'); do except+=(--exclude "$graph/$f*"); done
  [ ${#except[@]} -ge 6 ] || die "the service did not say which files to leave out"
  rm -f "/tmp/av2-backup-$stamp.json"
else
  log "graph copy $name"
  AV2_ADMIN_TIMEOUT=7200 admin POST "/admin/backup?name=$name" > "/tmp/av2-backup-$stamp.json"
  dest=$(json_get dest < "/tmp/av2-backup-$stamp.json")
  [ -d "$dest" ] || die "the service answered but $dest is not there"
  mv "/tmp/av2-backup-$stamp.json" "$dest/backup.json"
  log "graph copy done: $(tr -d '\n' < "$dest/backup.json")"
fi

# restic with the same sftp command as R() in restic_env.sh: R() is a shell
# function, so nice/ionice cannot exec it (first nightly run on production, 1-Dec).
ship() {  # ship TAG... -- PATH
  local tags=() a
  while [ "$1" != -- ]; do tags+=(--tag "$1"); shift; done; shift
  nice -n 10 ionice -c2 -n7 restic -o sftp.command="$SFTP_CMD" backup --quiet --retry-lock 30m "${tags[@]}" \
    --limit-upload "${AV2_RESTIC_LIMIT_UPLOAD:-60000}" "$@"
}
# Retention of one tag, whatever the paths (each day's is new, see the top).
# Not fatal: offsite_backup.sh may hold the lock; the next night forgets.
forget_tag() {  # forget_tag TAG POLICY
  # shellcheck disable=SC2086
  nice -n 10 restic -o sftp.command="$SFTP_CMD" forget --quiet --tag "$1" --group-by host $2 \
    || log "restic forget --tag $1 failed (left for the next night)"
}

if [ "$live" = 1 ]; then
  # shellcheck disable=SC1090
  . "${AV2_RESTIC_ENV:-/root/restic_env.sh}"
  # --force: read every file; writes through a memory map need not show in its times.
  ship av2-graph-part "$name" -- --force "${except[@]}" "$graph"
  AV2_ADMIN_TIMEOUT=1200 admin POST "/admin/backup/finish?name=$name" > "$dest/backup.json"
  trap - EXIT
  log "graph read, log copied: $(tr -d '\n' < "$dest/backup.json")"
  ship av2-graph-log "$name" -- "$dest"
  restic -o sftp.command="$SFTP_CMD" tag --quiet --retry-lock 30m --tag "av2-graph-part,$name" --set "av2-graph,$name"
  rm -rf --one-file-system "$dest/graph" "$dest/log"
  forget_tag av2-graph "${AV2_RESTIC_GRAPH_KEEP:---keep-daily 3 --keep-weekly 2}"
  forget_tag av2-graph-log "${AV2_RESTIC_GRAPH_KEEP:---keep-daily 3 --keep-weekly 2}"
  forget_tag av2-graph-part "--keep-within 2d"
fi
if [ "$restic" = 1 ]; then
  # shellcheck disable=SC1090
  . "${AV2_RESTIC_ENV:-/root/restic_env.sh}"
  if [ -d "$AV2_DB/archive" ]; then
    # First halve the day's new segments (docs/ops.md): restic then ships and
    # keeps the small ones.  Not fatal: a segment left out keeps its original.
    if [ "${AV2_ARCHIVE_RECOMPRESS:-1}" = 1 ]; then
      bash "$(dirname "$0")/recompress-archive.sh" "$AV2_DB/archive" "$(dirname "$AV2_DB")/recompress" --max 1000 >&2 \
        || log "recompress-archive.sh failed (left for the next night)"
    fi
    log "restic: facts archive"
    ship av2-archive -- "$AV2_DB/archive"
  fi
  last_ship="$AV2_BACKUP_ROOT/.last-graph-ship"
  due=$ship_graph
  [ "$offsite" = 1 ] && due=1
  [ "$live" = 1 ] && due=0
  if [ "$due" = 0 ] && [ "$live" = 0 ]; then
    if [ ! -f "$last_ship" ] || [ $(( ($(date +%s) - $(stat -c %Y "$last_ship")) / 86400 )) -ge "${AV2_RESTIC_GRAPH_EVERY_DAYS:-7}" ]; then
      due=1
    fi
  fi
  if [ "$due" = 1 ]; then
    log "restic: graph copy $name"
    ship av2-graph -- "$dest"
    touch "$last_ship"
    forget_tag av2-graph "${AV2_RESTIC_GRAPH_KEEP:---keep-daily 3 --keep-weekly 2}"
  fi
  if [ "$offsite" = 1 ] && [ "$live" = 0 ]; then
    log "the graph copy is on the Storage Box: deleting its local graph/ and log/"
    rm -rf --one-file-system "$dest/graph" "$dest/log"
  fi
fi

# The projection, consistent while the projector writes (SQLite online backup,
# WAL included).  It can be rebuilt from the v1 export + the archive
# (projection.md 6), but that takes hours: the copy is the fast path.
# Copied after the graph is shipped, so with offsite=1 the two copies never
# share the disk.
if [ "$live" = 1 ] && [ -n "${AV2_META:-}" ] && [ -f "$AV2_META" ]; then
  log "restic: meta.sqlite and its WAL, read where they lie"
  nice -n 10 ionice -c2 -n7 python3 "$(dirname "$0")/sqlite-held.py" "$AV2_META" \
    restic -o sftp.command="$SFTP_CMD" backup --quiet --retry-lock 30m --force --tag av2-meta \
    --limit-upload "${AV2_RESTIC_LIMIT_UPLOAD:-60000}" "$AV2_META" "$AV2_META-wal"
  forget_tag av2-meta "${AV2_RESTIC_META_KEEP:---keep-daily 7 --keep-weekly 4}"
elif [ -n "${AV2_META:-}" ] && [ -f "$AV2_META" ]; then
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

if [ "$restic" = 1 ] && [ -f "$dest/meta.sqlite" ]; then
  log "restic: meta.sqlite"
  ship av2-meta -- "$dest/meta.sqlite"
  forget_tag av2-meta "${AV2_RESTIC_META_KEEP:---keep-daily 7 --keep-weekly 4}"
  if [ "$offsite" = 1 ]; then
    log "meta.sqlite is on the Storage Box: deleting the local copy"
    rm -f "$dest/meta.sqlite"
  fi
fi
# The v1 export of the migration, once (and again only if its listing changes).
if [ "$restic" = 1 ] && [ -n "${AV2_V1_EXPORT:-}" ] && [ -d "$AV2_V1_EXPORT" ]; then
  mark="$AV2_BACKUP_ROOT/.v1-export-shipped"
  listing=$(cd "$AV2_V1_EXPORT" && find . -type f -printf '%p %s %T@\n' | sort | sha256sum | cut -c1-64)
  if [ "$(cut -d' ' -f1 "$mark" 2>/dev/null)" != "$listing" ]; then
    log "restic: the v1 export $AV2_V1_EXPORT (once)"
    ship av2-v1-export av2-keep -- "$AV2_V1_EXPORT"
    echo "$listing $(date -u +%FT%TZ)" > "$mark"
  fi
fi

# Keep the newest AV2_BACKUP_KEEP local copies (one record directory with
# KEEP=0).
mapfile -t copies < <(find "$AV2_BACKUP_ROOT" -mindepth 1 -maxdepth 1 -type d -name 'graph-*' | sort)
n=${#copies[@]}
if [ "$n" -gt "$keep_dirs" ]; then
  for old in "${copies[@]:0:$((n - keep_dirs))}"; do
    log "deleting old local copy $old"
    rm -rf --one-file-system "$old"
  done
fi

# The measurements (crates/av2-server/src/perf.rs) are 0.6 GB a day.  Never
# today's file; not fatal: what is left waits for the next night.
if [ -d "${AV2_PERF_DIR:-}" ]; then
  find "$AV2_PERF_DIR" -maxdepth 1 -name '*-[0-9]*.jsonl' ! -name "*-$(date -u +%Y%m%d).jsonl" -mmin +60 \
    -exec nice -n 19 ionice -c3 zstd -q -f --rm {} + || log "compressing $AV2_PERF_DIR failed (left for the next night)"
  find "$AV2_PERF_DIR" -maxdepth 1 -name '*-[0-9]*.jsonl.zst' -mtime "+${AV2_PERF_DAYS:-30}" -delete || true
fi
# Monitoring reads this, not the copy directories, which come and go.
touch "$AV2_BACKUP_ROOT/.last-ok"
log "backup OK"