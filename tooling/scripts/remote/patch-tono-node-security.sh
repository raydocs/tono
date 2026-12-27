#!/bin/bash
# Close two security problems on a deployed exit without changing its Xray
# version. Runs on the exit, as root.
#
#   patch-tono-node-security.sh check      read-only; exit 0 only when patched
#   patch-tono-node-security.sh apply
#   patch-tono-node-security.sh rollback
#   patch-tono-node-security.sh kernel     install the newest kernel, no reboot
#
# `apply` stops customers from reaching the node's own management API and local
# networks (exit_metering_config.py), stops Xray from listening with MPTCP
# (disable-node-mptcp.sh, CVE-2026-98432), and installs the exit agent beside
# this script. Xray restarts once, so live sessions drop once.
#
# Everything is checked before anything running is touched. After that, any
# failure puts the old state back (exit 1). Exit 2: going back failed as well.
# The kernel update is what fixes the CVE; it needs a reboot of its own.
set -euo pipefail
umask 077

HERE=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=tooling/scripts/remote/tono-node-lib.sh
source "$HERE/tono-node-lib.sh"

CONFIG="$ROOT/current/config.json"
SAVED="$ROOT/security-patch"
MPTCP_DROPIN="/etc/sysctl.d/99-tono-mptcp.conf"
NEW_AGENT="$HERE/reconcile_and_report.py"

# Prints the patched configuration for the one on stdin.
patched_config() {
  local options=()
  if [[ -n $(config_fact "$CONFIG" node-home) ]]; then options+=(--node-home); fi
  python3 "$HERE/exit_metering_config.py" "${options[@]}"
}

same_json() {
  python3 -c 'import json,sys; a,b=(json.load(open(p)) for p in sys.argv[1:]); sys.exit(a != b)' "$1" "$2"
}

mptcp_off() {
  [[ ! -e /proc/sys/net/mptcp/enabled || $(cat /proc/sys/net/mptcp/enabled) == 0 ]] &&
    ! xray_listens_with_mptcp
}

xray_listens_with_mptcp() { ss -H -lnMp | grep '"xray"' >/dev/null; }

check() {
  local ok=yes tag work
  work=$(mktemp -d)
  # shellcheck disable=SC2064
  trap "rm -rf '$work'" EXIT
  say "$("$ROOT/current/xray" version | head -1)"
  if healthy; then say "OK    Xray runs and its management API answers"; else ok=no; say "FAIL  Xray is not healthy"; fi
  patched_config <"$CONFIG" >"$work/config.json" || fail "the configuration could not be read"
  if same_json "$CONFIG" "$work/config.json"; then
    say "OK    customers cannot reach the management API or local networks"
  else ok=no; say "TODO  customers can reach the management API or local networks"; fi
  if mptcp_off; then say "OK    Xray does not listen with MPTCP"; else ok=no; say "TODO  MPTCP is on"; fi
  if ! agent_installed; then
    say "note  no exit agent on this node"
  else
    if cmp -s "$NEW_AGENT" "$AGENT"; then say "OK    the exit agent is current"; else ok=no; say "TODO  the exit agent is not the one being shipped"; fi
    if [[ $(systemctl show "$AGENT_SERVICE" -p Result --value) == success ]] && agent_timer_runs; then
      say "OK    the exit agent's last round succeeded and its timer runs"
    else ok=no; say "FAIL  the exit agent failed or its timer is stopped"; fi
  fi
  tag=$(config_fact "$CONFIG" tag)
  say "accounts: $(accounts "$tag")"
  if systemctl cat tono-hy2.service >/dev/null 2>&1; then
    if systemctl is-active --quiet tono-hy2.service; then say "OK    hy2 runs"; else ok=no; say "FAIL  hy2 is stopped"; fi
  fi
  say "$(sh "$HERE/disable-node-mptcp.sh" --check | awk 'NR == 1')"
  [[ $ok == yes ]] || { say "not fully patched"; return 1; }
  say "patched"
}

# Puts back what `apply` saved. Prints nothing on success.
restore() {
  local ok=yes
  install_as "$CONFIG" "$SAVED/config.json" || ok=no
  if [[ -f $SAVED/agent.py ]]; then install_as "$AGENT" "$SAVED/agent.py" || ok=no; fi
  if [[ -f $SAVED/mptcp-was-on ]]; then
    rm -f "$MPTCP_DROPIN"
    sysctl -qw net.mptcp.enabled=1 || ok=no
  fi
  systemctl reset-failed "$SERVICE" >/dev/null 2>&1 || true
  systemctl restart "$SERVICE" || ok=no
  # Not `healthy`: a node that never had the management API must still go back.
  wait_listening t "$(config_fact "$CONFIG" port)" || ok=no
  resume_agent || say "note: the agent round after going back failed; check tono-exit-agent"
  [[ $ok == yes ]]
}

# Replaces $1 with the content of $2 in one step, keeping $1's owner and mode.
install_as() {
  install -o "$(stat -c %U "$1")" -g "$(stat -c %G "$1")" -m "$(stat -c %a "$1")" "$2" "$1.new" &&
    mv -f "$1.new" "$1"
}

rollback() {
  [[ -f $SAVED/config.json ]] || fail "nothing to go back to"
  [[ ! -f $ROOT/current/upgrade.json ]] || fail "undo the Xray upgrade first"
  trap '' HUP PIPE
  say "going back to the state before the patch (this drops live sessions on this node)"
  pause_agent || say "note: the last agent round before the restart failed"
  restore || { say "FAILED to go back cleanly; fix this node by hand now" >&2; exit 2; }
  mv "$SAVED" "$SAVED.undone.$(date -u +%Y%m%dT%H%M%SZ)"
  say "back to the state before the patch"
}

apply() {
  local tag before after stage="$SAVED.new"
  [[ -f $CONFIG && ! -L $CONFIG && -x $ROOT/current/xray ]] || fail "no Xray release at $ROOT/current"
  [[ -f $NEW_AGENT ]] || fail "reconcile_and_report.py must sit beside this script"
  systemctl is-active --quiet "$SERVICE" || fail "$SERVICE is not running; repair it first"
  tag=$(config_fact "$CONFIG" tag)

  if ! pause_agent; then
    resume_agent || true
    fail "$AGENT_SERVICE already fails on this node; repair it first. Nothing was changed"
  fi
  # Until the switch, a failure only has to start the timer again.
  trap 'rm -rf "$SAVED.new"; resume_agent || true' EXIT
  rm -rf "$stage"
  install -d -m 0700 "$stage"
  cp "$CONFIG" "$stage/config.json"
  patched_config <"$stage/config.json" >"$stage/patched.json" || fail "the configuration could not be prepared"
  "$ROOT/current/xray" run -test -config "$stage/patched.json" >/dev/null 2>&1 ||
    fail "Xray rejects the patched configuration; nothing was changed"
  if agent_installed; then cp "$AGENT" "$stage/agent.py"; fi
  if [[ -e /proc/sys/net/mptcp/enabled && $(cat /proc/sys/net/mptcp/enabled) != 0 ]]; then : >"$stage/mptcp-was-on"; fi

  if same_json "$stage/config.json" "$stage/patched.json" && mptcp_off &&
     { ! agent_installed || cmp -s "$NEW_AGENT" "$AGENT"; }; then
    say "already patched; nothing was restarted"
    return 0
  fi
  # Something besides the agent may write this file (the ops hub did).
  cmp -s "$CONFIG" "$stage/config.json" || fail "the configuration changed meanwhile; run this again. Nothing was changed"

  # A second run keeps the first saved state: that is the one to go back to
  # for good. This run's own failure goes back to where it started.
  local first=""
  if [[ -d $SAVED.first ]]; then
    first="$SAVED.first"; rm -rf "$SAVED"  # a run that was killed left it here
  elif [[ -d $SAVED ]]; then
    first="$SAVED.first"; mv "$SAVED" "$first"
  fi
  mv "$stage" "$SAVED"
  before=$(accounts "$tag")
  trap '' HUP PIPE
  # shellcheck disable=SC2064
  trap "trap - EXIT; say 'the patch did not finish; going back' >&2
        if restore; then rm -rf '$SAVED'; [[ -z '$first' ]] || mv '$first' '$SAVED'
          say 'back to the state before the patch' >&2; exit 1; fi
        say 'FAILED to go back cleanly; fix this node by hand now' >&2; exit 2" EXIT
  say "patching (this drops live sessions on this node)"
  if agent_installed; then install_as "$AGENT" "$NEW_AGENT"; fi
  install_as "$CONFIG" "$SAVED/patched.json"
  sh "$HERE/disable-node-mptcp.sh" --defer-restart >/dev/null
  systemctl restart "$SERVICE"
  healthy || exit 1
  mptcp_off || { say "Xray still listens with MPTCP"; exit 1; }
  resume_agent || { say "the exit agent could not finish a round"; exit 1; }
  after=$(accounts "$tag")
  # A few accounts may really have been removed meanwhile; none at all is a fault.
  if [[ ${before:-0} -gt 0 && ${after:-0} -eq 0 ]]; then say "the accounts did not come back"; exit 1; fi
  trap - EXIT
  if [[ -n $first ]]; then rm -rf "$SAVED"; mv "$first" "$SAVED"; fi
  say "patched, with ${after:-unknown} accounts (before: ${before:-unknown})"
  say "now connect with a real client; the kernel still needs its update"
}

# The distribution's own kernel package, whichever flavour this node follows.
kernel() {
  local packages
  command -v apt-get >/dev/null 2>&1 || fail "only Debian and Ubuntu are supported"
  packages=$(dpkg-query -W -f '${db:Status-Abbrev} ${Package}\n' 'linux-image-*' 2>/dev/null |
    awk '$1 == "ii" && $2 !~ /^linux-image-(unsigned-)?[0-9]/ {print $2}')
  [[ -n $packages ]] || fail "no kernel metapackage is installed; update this kernel by hand"
  export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=l
  apt-get -qq update || fail "apt-get update failed"
  # shellcheck disable=SC2086
  apt-get -qq -y -o Dpkg::Options::=--force-confold install --only-upgrade $packages >/dev/null ||
    fail "the kernel update failed; do not reboot before checking dpkg"
  say "running $(uname -r); newest installed $(find /boot -maxdepth 1 -name 'vmlinuz-*' -printf '%f\n' | sed 's/^vmlinuz-//' | sort -V | tail -1)"
  say "the old kernel stays installed; reboot to start the new one"
}

require_node awk cmp install python3 ss sysctl systemctl flock
mode=${1:-}
case "$mode" in
  check) check ;;
  apply) apply ;;
  rollback) rollback ;;
  kernel) kernel ;;
  *) fail "expected check, apply, rollback or kernel" ;;
esac
