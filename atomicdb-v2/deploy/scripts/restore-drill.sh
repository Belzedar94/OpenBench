#!/usr/bin/env bash
# AtomicDB v2 restore drill (docs/ops.md, "Restore drill").
#
#   restore-drill.sh --from restic        newest av2-graph and av2-archive snapshots
#   restore-drill.sh --from DIR [--archive DIR]   a local graph copy (and archive)
#   options: --keep (leave the scratch directory), --digest (hash the whole graph)
#
# Steps: restore into $AV2_DRILL_DIR/drill-<stamp>; open the graph copy with
# `av2-ops restore-verify` (recovery replays the copy's log over its
# checkpoint; scrub; structure walk; last_seq >= the checkpoint the backup
# recorded); check that the archive and the copy's log meet (no gap: a
# store rebuilt from facts alone would be complete); compare with the live
# service (/status); write one JSON verdict to
# /var/lib/atomicdb-v2/drills/drills.jsonl; delete the scratch directory.
# Exit 0 only when every check passed.
#
# From restic the pieces come one after the other: the graph copy and the
# archive are deleted before meta.sqlite is restored (190, 28 and 126 GB on
# 29-Dec-2026), and each one only starts with room for it.  The download is
# held at AV2_RESTIC_LIMIT_DOWNLOAD KiB/s (40000), so the disk has time for
# the live service.  A piece that restic does not have fails the drill.
set -euo pipefail
. "$(dirname "$0")/common.sh"

from=""; archive=""; keep=0; digest=""
while [ $# -gt 0 ]; do
  case "$1" in
    --from) from=$2; shift 2 ;;
    --archive) archive=$2; shift 2 ;;
    --keep) keep=1; shift ;;
    --digest) digest=--digest; shift ;;
    *) die "unknown option $1" ;;
  esac
done
[ -n "$from" ] || die "--from restic|DIR"
in_quiet_window && die "inside a quiet window ($AV2_QUIET_WINDOWS UTC): not starting"

stamp=$(date -u +%Y%m%dT%H%M%SZ)
work="${AV2_DRILL_DIR:-/var/lib/atomicdb-v2/drill}/drill-$stamp"
mkdir -p "$work"
cleanup() { [ "$keep" = 1 ] || rm -rf --one-file-system "$work"; }
trap cleanup EXIT
t0=$(date +%s)
problems=()
# back SNAPSHOT TAG-FILTER... -- DIR: one snapshot into $work/DIR, if there is room.
back() {
  local what=() need free
  while [ "$1" != -- ]; do what+=("$1"); shift; done
  need=$(R stats "${what[@]}" --mode restore-size --json | json_get total_size)
  free=$(df --output=avail -B1 "$work" | tail -n 1)
  [ "${need:-0}" -gt 0 ] || { log "restic has no ${what[*]}"; return 1; }
  [ "$free" -gt $(( need * 11 / 10 )) ] || die "need $need bytes (+10%) under $work, $free free"
  log "restic restore: ${what[*]} ($need bytes)"
  R restore "${what[@]}" --target "$work/$2" --quiet --limit-download "${AV2_RESTIC_LIMIT_DOWNLOAD:-40000}"
}

if [ "$from" = restic ]; then
  # shellcheck disable=SC1090
  . "${AV2_RESTIC_ENV:-/root/restic_env.sh}"
  # One snapshot from here on: a newer one may arrive while this restores.
  read -r snap name < <(R snapshots --json --latest 1 --tag av2-graph --group-by host | python3 -c '
import json, sys
s = max((s for g in json.load(sys.stdin) for s in g["snapshots"]), key=lambda s: s["time"])
print(s["id"], next((t for t in s["tags"] if t.startswith("graph-")), "-"))')
  [ -n "$snap" ] || die "no av2-graph snapshot"
  back "$snap" -- g
  back latest --tag av2-archive -- a || problems+=("no archive from restic")
  copy=$(dirname "$(find "$work/g" -name backup.json -print -quit)")
  if [ "$copy" = . ]; then
    # AV2_BACKUP_LIVE=1: the files of graph/ alone.  Their checkpoint and log
    # are in the av2-graph-log snapshot with the same graph-<stamp> tag.
    [ "$name" != - ] || die "snapshot $snap has no backup.json and no graph-<stamp> tag"
    back latest --tag "av2-graph-log,$name" -- l
    copy=$(dirname "$(find "$work/l" -name backup.json -print -quit)")
    files=$(dirname "$(find "$work/g" -name core.col -print -quit)")
    mv "$files"/* "$copy/graph/"
  fi
  archive=$(find "$work/a" -type d -name archive -print -quit 2>/dev/null || true)
else
  [ -f "$from/backup.json" ] || [ -d "$from/graph" ] || die "$from is not a graph copy"
  log "copying $from"
  cp -a "$from" "$work/copy"
  copy="$work/copy"
fi
[ -n "$copy" ] && [ -d "$copy/graph" ] || die "no graph copy restored"
ckpt=$(json_get checkpoint_seq < "$copy/backup.json" 2>/dev/null || echo 0)

log "restore-verify $copy (expect >= $ckpt)"
set +e
"$AV2_BIN/av2-ops" restore-verify --db "$copy" --expect-seq "${ckpt:-0}" --structure $digest > "$work/verify.json"
vrc=$?
set -e
copy_last=$(json_get last_seq < "$work/verify.json")

# The archive and the copy's log meet.
[ "$vrc" = 0 ] || problems+=("restore-verify: $(json_get problems < "$work/verify.json")")
copylog_first=$("$AV2_BIN/av2-replay" stats --log "$copy/log" | json_get first_seq)
arch_first=""; arch_last=""
if [ -n "$archive" ] && [ -d "$archive" ]; then
  "$AV2_BIN/av2-replay" stats --log "$archive" > "$work/archive.json"
  arch_first=$(json_get first_seq < "$work/archive.json")
  arch_last=$(json_get last_seq < "$work/archive.json")
  if [ "${arch_last:-0}" -gt 0 ] && [ $(( arch_last + 1 )) -lt "${copylog_first:-0}" ]; then
    problems+=("gap between the archive (last $arch_last) and the copy's log (first $copylog_first)")
  fi
  if [ "${arch_last:-0}" -gt 0 ] && [ "${arch_first:-0}" -gt 1 ]; then
    problems+=("the archive starts at $arch_first, not at the first frame")
  fi
fi

# The projection: the copy restored with the graph (or the newest av2-meta
# snapshot) opens and passes SQLite's quick_check.
meta=""
if [ -f "$copy/meta.sqlite" ]; then
  meta="$copy/meta.sqlite"
elif [ "$from" = restic ]; then
  [ "$keep" = 1 ] || rm -rf --one-file-system "$work/g" "$work/l" "$work/a"
  back latest --tag av2-meta -- m || problems+=("no meta.sqlite from restic")
  # With its WAL beside it when it was read live: SQLite replays it on open.
  meta=$(find "$work/m" -name meta.sqlite -print -quit 2>/dev/null || true)
fi
meta_check="absent"
if [ -n "$meta" ]; then
  meta_check=$(python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); print(c.execute("PRAGMA quick_check").fetchone()[0])' "$meta" 2>&1 | tail -n 1)
  [ "$meta_check" = ok ] || problems+=("meta.sqlite fails quick_check: $meta_check")
fi

# The live service is ahead of (or equal to) the copy.
live_last=$(admin GET /status 2>/dev/null | json_get last_seq || true)
if [ -n "$live_last" ] && [ "$live_last" -lt "$copy_last" ]; then
  problems+=("the copy (last_seq $copy_last) is ahead of the live service ($live_last)")
fi

ok=true; [ ${#problems[@]} -eq 0 ] || ok=false
verdict=$(AV2_META_CHECK="$meta_check" python3 - "$work/verify.json" "$ok" "$from" "$ckpt" "$copylog_first" "$arch_first" "$arch_last" "$live_last" "$(( $(date +%s) - t0 ))" "${problems[@]+"${problems[@]}"}" <<'EOF'
import json, os, sys
v = json.load(open(sys.argv[1]))
a = sys.argv
print(json.dumps({"stage": "restore_drill", "ok": a[2] == "true", "from": a[3],
                  "backup_checkpoint_seq": int(a[4] or 0), "copy_log_first_seq": a[5] or None,
                  "archive_first_seq": a[6] or None, "archive_last_seq": a[7] or None,
                  "live_last_seq": a[8] or None, "seconds": int(a[9]),
                  "meta_sqlite": os.environ.get("AV2_META_CHECK"),
                  "problems": a[10:], "verify": v}, sort_keys=True))
EOF
)
mkdir -p /var/lib/atomicdb-v2/drills
echo "$verdict" >> /var/lib/atomicdb-v2/drills/drills.jsonl
echo "$verdict"
[ "$ok" = true ] || die "restore drill FAILED: ${problems[*]}"
log "restore drill OK"
