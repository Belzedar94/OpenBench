#!/usr/bin/env bash
# Install a v2 release on the production box WITHOUT starting or switching
# anything (docs/ops.md, "Install").  Idempotent.  Every file it replaces is
# saved under the backup directory first, and a rollback.sh is written there.
#
#   install.sh --release DIR [--bak /root/deployNNN/bak] [--site]
#
# DIR is an unpacked release artifact (bin/, site/, deploy/, tests/golden/,
# SHA256SUMS).  What it does:
#   * checks SHA256SUMS, copies DIR to /opt/atomicdb-v2/releases/<name>,
#     points /opt/atomicdb-v2/current at it;
#   * the atomicdb-v2 user and directories (sysusers.d, tmpfiles.d), read ACLs
#     on Django's SQLite file and secret key for the site's session bridge;
#   * /etc/atomicdb-v2/atomicdb-v2.env if absent (never overwritten);
#   * systemd units (daemon-reload; nothing enabled, nothing started);
#   * nginx: the mode files under /etc/atomicdb-v2/nginx/modes, the
#     upstreams in conf.d, the mode link at v1 if absent, the v1 static root;
#     with --site also the site file (production's current one is saved);
#     `nginx -t` must pass, then reload (mode v1 = today's routing).
set -euo pipefail
. "$(dirname "$0")/common.sh"

rel=""; bak=""; site=0
while [ $# -gt 0 ]; do
  case "$1" in
    --release) rel=$2; shift 2 ;;
    --bak) bak=$2; shift 2 ;;
    --site) site=1; shift ;;
    *) die "unknown option $1" ;;
  esac
done
[ -d "$rel/bin" ] && [ -f "$rel/SHA256SUMS" ] || die "--release DIR (an unpacked release artifact)"
[ "$(id -u)" = 0 ] || die "run as root"
in_deploy_minutes && die "no deploys at :02-:08"
bak=${bak:-/root/deploy-av2-$(date -u +%Y%m%d%H%M)/bak}
mkdir -p "$bak"
undo="$bak/../rollback.sh"
echo '#!/usr/bin/env bash' > "$undo"; echo 'set -x' >> "$undo"; chmod +x "$undo"
save() {  # PATH: back it up and add its restore (or removal) to rollback.sh
  local p=$1 b
  b="$bak$(dirname "$p")"; mkdir -p "$b"
  if [ -e "$p" ] || [ -L "$p" ]; then
    cp -a "$p" "$b/"
    echo "rm -rf '$p'; cp -a '$b/$(basename "$p")' '$p'" >> "$undo"
  else
    echo "rm -rf '$p'" >> "$undo"
  fi
}

(cd "$rel" && sha256sum -c --quiet SHA256SUMS) || die "SHA256SUMS does not match"
name=$(basename "$(cd "$rel" && pwd)")
dest=/opt/atomicdb-v2/releases/$name
mkdir -p /opt/atomicdb-v2/releases
[ -e "$dest" ] || cp -a "$rel" "$dest"
save /opt/atomicdb-v2/current
ln -sfn "$dest" /opt/atomicdb-v2/current
log "release $name -> /opt/atomicdb-v2/current"

d=$dest/deploy
save /etc/sysusers.d/atomicdb-v2.conf; install -m 0644 "$d/sysusers/atomicdb-v2.conf" /etc/sysusers.d/
save /etc/tmpfiles.d/atomicdb-v2.conf; install -m 0644 "$d/tmpfiles/atomicdb-v2.conf" /etc/tmpfiles.d/
systemd-sysusers /etc/sysusers.d/atomicdb-v2.conf
systemd-tmpfiles --create /etc/tmpfiles.d/atomicdb-v2.conf
# The site's session bridge reads Django's SQLite (and its WAL index) and the key.
setfacl -m u:atomicdb-v2:x /opt/openbench /opt/openbench/Config
setfacl -m u:atomicdb-v2:r /opt/openbench/db.sqlite3 /opt/openbench/Config/secret.key
for f in /opt/openbench/db.sqlite3-wal /opt/openbench/db.sqlite3-shm; do
  [ -e "$f" ] && setfacl -m u:atomicdb-v2:r "$f"
done
echo "setfacl -x u:atomicdb-v2 /opt/openbench /opt/openbench/Config /opt/openbench/db.sqlite3 /opt/openbench/Config/secret.key 2>/dev/null" >> "$undo"

mkdir -p /etc/atomicdb-v2/nginx
if [ ! -f /etc/atomicdb-v2/atomicdb-v2.env ]; then
  install -m 0644 "$d/etc/atomicdb-v2.env" /etc/atomicdb-v2/atomicdb-v2.env
  echo "rm -f /etc/atomicdb-v2/atomicdb-v2.env" >> "$undo"
  log "installed /etc/atomicdb-v2/atomicdb-v2.env"
else
  diff -u /etc/atomicdb-v2/atomicdb-v2.env "$d/etc/atomicdb-v2.env" > "$bak/env.diff" || \
    log "kept /etc/atomicdb-v2/atomicdb-v2.env; differences with the release's: $bak/env.diff"
fi

for u in "$d"/systemd/*.service "$d"/systemd/*.timer; do
  save "/etc/systemd/system/$(basename "$u")"
  install -m 0644 "$u" /etc/systemd/system/
done
systemctl daemon-reload
echo "systemctl daemon-reload" >> "$undo"
log "units installed (none enabled or started)"

save /etc/atomicdb-v2/nginx/modes
rm -rf /etc/atomicdb-v2/nginx/modes; cp -a "$d/nginx/modes" /etc/atomicdb-v2/nginx/modes
save /etc/nginx/conf.d/atomicdb-upstreams.conf
install -m 0644 "$d/nginx/conf.d/atomicdb-upstreams.conf" /etc/nginx/conf.d/
if [ ! -e /etc/nginx/conf.d/atomicdb-mode.conf ]; then
  save /etc/nginx/conf.d/atomicdb-mode.conf
  ln -s /etc/atomicdb-v2/nginx/modes/v1.conf /etc/nginx/conf.d/atomicdb-mode.conf
fi
mkdir -p /opt/atomicdb-v2/v1-static-root
ln -sfn /opt/openbench/staticfiles /opt/atomicdb-v2/v1-static-root/static
if [ "$site" = 1 ]; then
  save /etc/nginx/sites-enabled/openbench
  install -m 0644 "$d/nginx/sites/openbench" /etc/nginx/sites-enabled/openbench
  log "site file replaced (production's saved in $bak)"
fi
echo "nginx -t && systemctl reload nginx" >> "$undo"
if ! nginx -t; then
  log "nginx -t FAILS: undoing with $undo"
  bash "$undo"
  exit 1
fi
systemctl reload nginx
log "nginx reloaded (mode: $(readlink /etc/nginx/conf.d/atomicdb-mode.conf))"
log "install done; undo with $undo"
