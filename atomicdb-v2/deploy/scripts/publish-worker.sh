#!/bin/bash
# Publish the AtomicDB worker, the file that people download and that running
# workers update themselves to:
#
#   publish-worker.sh check FILE     what would happen
#   publish-worker.sh publish FILE   FILE is Client/atomicdb_worker.py of the release
#   publish-worker.sh rollback       the file that was live before
#
# As root, on the box.  Publish after the server release that the new worker
# needs.  A running worker takes only a higher build, so a rollback changes
# what new downloads get; workers that updated already keep their build until a
# higher one comes.
set -euo pipefail

DIR="${ATOMICDB_ENGINES_DIR:-/var/www/atomicdb-engines}"
KEEP="${ATOMICDB_WORKER_KEEP:-/var/backups/atomicdb-worker}"
LIVE="$DIR/atomicdb_worker.py"

die() { echo "publish-worker.sh: $*" >&2; exit 1; }
build() { sed -n 's/^ATOMICDB_WORKER_BUILD *= *\([0-9]\+\).*/\1/p' "$1" | head -n 1; }

parses() {
  python3 - "$1" <<'EOF'
import ast, sys
ast.parse(open(sys.argv[1], encoding='utf-8').read())
EOF
}

# In one step: a worker never downloads half a file.
put() {
  local new="$DIR/.worker.$$"
  install -m 644 "$1" "$new"
  cmp -s "$1" "$new" || { rm -f "$new"; die "the copy differs"; }
  mv -f "$new" "$LIVE"
  echo "live: build $(build "$LIVE"), sha256 $(sha256sum "$LIVE" | cut -d' ' -f1)"
}

what="${1:-}"
case "$what" in
  check | publish)
    file="${2:?FILE}"
    parses "$file" || die "$file is not valid Python"
    new="$(build "$file")"
    [ -n "$new" ] || die "$file has no ATOMICDB_WORKER_BUILD"
    if [ -f "$LIVE" ]; then
      old="$(build "$LIVE")"
      cmp -s "$file" "$LIVE" && { echo "already live: build $old"; exit 0; }
      [ "$new" -gt "${old:-0}" ] || die "build $new is not higher than the live $old: no worker would take it"
      echo "build $old -> $new"
    fi
    [ "$what" = publish ] || exit 0
    if [ -f "$LIVE" ]; then
      install -d -m 755 "$KEEP"
      cp -p "$LIVE" "$KEEP/previous.py"
    fi
    put "$file"
    ;;
  rollback)
    [ -f "$KEEP/previous.py" ] || die "no earlier file in $KEEP"
    put "$KEEP/previous.py"
    ;;
  *) die "check FILE | publish FILE | rollback" ;;
esac