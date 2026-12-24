#!/bin/sh
# Stop an exit from accepting MPTCP connections. Runs on the exit, as root.
#
#   disable-node-mptcp.sh --check   read-only: report MPTCP and the kernel fix
#   disable-node-mptcp.sh           turn MPTCP off; restart Xray only if it still
#                                   listens with MPTCP (drops live sessions once)
#   disable-node-mptcp.sh --defer-restart
#                                   turn MPTCP off and leave the restart to
#                                   enable-tono-exit-metering.sh, run right after
#
# Go listens with MPTCP by default, and an MPTCP listener is the demonstrated
# path for CVE-2026-98432. This narrows that path. It does not fix the kernel:
# the bug is in IPv4 TCP itself, so the kernel update and reboot are still needed.
#
# --check exits 1 while any service still listens with MPTCP.
set -eu

SERVICE=tono-xray.service
DROPIN=/etc/sysctl.d/99-tono-mptcp.conf
CVE=CVE-2026-98432

fail() { echo "disable-node-mptcp: $1" >&2; exit 1; }

command -v ss >/dev/null 2>&1 || fail "ss is required"

listeners() { ss -H -lnMp || fail "ss could not list MPTCP listeners"; }

kernel_status() {
  release=$(uname -r)
  for log in "/usr/share/doc/linux-image-$release/changelog.Debian.gz" \
             "/usr/share/doc/linux-image-$release/changelog.gz"; do
    if [ -f "$log" ] && gzip -dc "$log" | grep -q "$CVE"; then
      echo "kernel $release: package changelog lists the $CVE fix"
      return
    fi
  done
  # An absent or trimmed changelog proves nothing either way.
  echo "kernel $release: $CVE fix NOT CONFIRMED; check the vendor tracker, update and reboot"
}

kernel_status
found=$(listeners)

if [ "${1:-}" = "--check" ]; then
  [ -z "$found" ] || { echo "MPTCP listeners:"; echo "$found"; exit 1; }
  echo "no MPTCP listeners"
  exit 0
fi
defer=no
case "${1:-}" in
  "") ;;
  --defer-restart) defer=yes ;;
  *) fail "unknown argument: $1" ;;
esac
[ "$(id -u)" = 0 ] || fail "must run as root"

if [ ! -e /proc/sys/net/mptcp/enabled ]; then
  echo "this kernel has no MPTCP; nothing to do"
  exit 0
fi
umask 022
printf 'net.mptcp.enabled = 0\n' > "$DROPIN.new"
mv -f "$DROPIN.new" "$DROPIN"
sysctl -qw net.mptcp.enabled=0 || fail "could not turn MPTCP off"

if [ "$defer" = yes ]; then
  echo "MPTCP is off for new listeners; restart $SERVICE, then run --check"
  exit 0
fi

# Listeners opened before the change keep MPTCP until their process restarts.
# Another service's listener is no reason to disconnect customers.
if echo "$found" | grep -q '"xray"' && systemctl is-active --quiet "$SERVICE"; then
  echo "restarting $SERVICE (this drops live sessions on this node)"
  systemctl restart "$SERVICE" || fail "$SERVICE did not restart"
  sleep 3
  systemctl is-active --quiet "$SERVICE" || fail "$SERVICE did not stay running"
fi
found=$(listeners)
[ -z "$found" ] || { echo "$found" >&2; fail "another service still listens with MPTCP; restart it"; }
echo "MPTCP is off and no listener uses it"
