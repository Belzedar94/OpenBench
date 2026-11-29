#!/usr/bin/env bash
# Point /atomicdb/ at a backend: v1, v2, maint-v1 or maint-v2 (docs/ops.md,
# "nginx").  Atomic: one symlink, `nginx -t`, reload; a failing test puts the
# previous symlink back and reloads nothing.  Then checks, through nginx,
# that the answer carries `X-AtomicDB-Backend: <mode>`.
#
#   switch-nginx.sh MODE [--no-check]
#
# Rollback of this script: switch-nginx.sh <previous mode>.
set -euo pipefail
. "$(dirname "$0")/common.sh"

mode=${1:-}
case "$mode" in v1|v2|maint-v1|maint-v2) ;; *) die "usage: switch-nginx.sh v1|v2|maint-v1|maint-v2 [--no-check]";; esac
modes=${AV2_NGINX_MODES:-/etc/atomicdb-v2/nginx/modes}
link=${AV2_NGINX_MODE_LINK:-/etc/nginx/conf.d/atomicdb-mode.conf}
[ -f "$modes/$mode.conf" ] || die "$modes/$mode.conf missing (install.sh)"

prev=$(readlink "$link" 2>/dev/null || true)
ln -sfn "$modes/$mode.conf" "$link.new"
mv -Tf "$link.new" "$link"
if ! "$AV2_NGINX" -t -q; then
  log "nginx -t failed with mode $mode: putting $prev back"
  if [ -n "$prev" ]; then ln -sfn "$prev" "$link"; else rm -f "$link"; fi
  exit 1
fi
"$AV2_SYSTEMCTL" reload nginx
log "nginx: /atomicdb/ -> $mode (was ${prev:-none})"

[ "${2:-}" = --no-check ] && exit 0
sleep 1
host=${AV2_PUBLIC_HOST:-belzedar.duckdns.org}
got=$("$AV2_CURL" -sk -o /dev/null -D - --max-time 20 --resolve "$host:443:127.0.0.1" \
        "https://$host/atomicdb/api/roots" | tr -d '\r' | awk 'tolower($1)=="x-atomicdb-backend:" {print $2}')
[ "$got" = "$mode" ] || die "through nginx the backend header says '$got', not '$mode'"
log "checked: X-AtomicDB-Backend: $got"
