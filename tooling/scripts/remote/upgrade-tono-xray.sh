#!/bin/bash
# Move one deployed exit to a newer Xray, and back. Runs on the exit, as root.
#
#   upgrade-tono-xray.sh apply --artifact ZIP --clients-ready [--move-hy2]
#   upgrade-tono-xray.sh rollback
#   upgrade-tono-xray.sh status        read-only
#
# DO NOT run `apply` while customers still use a build with sing-box older than
# 1.15.0-beta.5: from v26.9.8 Xray refuses their Reality handshake, and every one
# of them loses this exit. That is what --clients-ready asserts. It happened on
# three nodes in November 2026.
#
# The new release is a new directory; `current` is switched to it in one step and
# the old directory stays, so going back is the same switch. Everything is checked
# before anything running is touched. After that, any failure switches back.
# Live sessions on this exit drop once, for each direction.
#
# --move-hy2 also serves Hysteria 2 from Xray, with the certificate, port and
# bandwidth of tono-hy2.service, which is stopped but stays installed. Not
# recommended with v26.12.22: a customer whose account is removed and later
# restored stays offline on hy2 until they reconnect (NODE_PROVISIONING.md).
set -euo pipefail
umask 077

VERSION="v26.12.22"
# The official release zips; the same digests as the .dgst files beside them.
SHA256_X86_64="70d9c5eaee8950b117c1a00ee118ae1e65d3bfd4217c7447a4b37b0cb9d7d34e"
SHA256_AARCH64="8285bb6947cd549abdee391ec022860bdf1230a410b4fc57bd2ecbedbe9c4bd6"

SERVICE="tono-xray.service"
SERVICE_USER="tono-xray"
ROOT="/opt/tono-xray"
HY2_SERVICE="tono-hy2.service"
HY2_ROOT="/opt/tono-hy2"
AGENT="/opt/tono-exit-agent/reconcile_and_report.py"
AGENT_SERVICE="tono-exit-agent.service"
AGENT_TIMER="tono-exit-agent.timer"
API="127.0.0.1:10085"
LOCK="/run/lock/tono-xray-upgrade.lock"
SETTLE=${TONO_UPGRADE_SETTLE_SEC:-3}
HERE=$(cd "$(dirname "$0")" && pwd)

# A dropped SSH session must not stop the script half way through a switch.
say() { printf 'upgrade-tono-xray: %s\n' "$1" || true; }
fail() { printf 'upgrade-tono-xray: %s\n' "$1" >&2; exit 1; }

current_release() { readlink -f "$ROOT/current"; }

# Accounts an inbound holds; prints nothing when it cannot be asked.
accounts() {
  "$ROOT/current/xray" api inbounduser --server="$API" --tag="$1" 2>/dev/null |
    python3 -c '
import json, sys
try:
    document = json.load(sys.stdin)
except ValueError:
    raise SystemExit(0)
print(len(document.get("users") or document.get("user") or []))' || true
}

# Reads one fact from a release's config.json.
config_fact() {
  python3 - "$1" "$2" <<'PY'
import json, sys
config = json.load(open(sys.argv[1], encoding="utf-8"))
inbounds = config.get("inbounds") or []
rules = (config.get("routing") or {}).get("rules") or []
vless = [i for i in inbounds if i.get("protocol") == "vless"]
hy2 = [i for i in inbounds if i.get("tag") == "tono-hy2"]
if sys.argv[2] in ("tag", "port") and len(vless) != 1:
    raise SystemExit("expected exactly one vless inbound")
print({
    "tag": lambda: vless[0].get("tag") or "",
    "port": lambda: vless[0]["port"],
    "hy2-port": lambda: hy2[0]["port"] if hy2 else "",
    "node-home": lambda: "yes" if any(r.get("ruleTag") == "tono-home-catchall" for r in rules) else "",
}[sys.argv[2]]())
PY
}

# The old service's settings, from the template manage-tono-hy2-node.sh writes.
# Anything it does not recognise is refused rather than guessed.
read_hy2_settings() {
  python3 - "$1" "$2" <<'PY'
import json, pathlib, re, sys

text = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8")
def one(pattern, what):
    found = re.findall(pattern, text, re.M)
    if len(found) != 1:
        raise SystemExit(f"tono-hy2 config: {what} is missing or not in the known form")
    return found[0]
def mbps(name):
    return int(one(rf"^bandwidth:[ \t]*\n(?:  \w+:.*\n)*?  {name}: (\d+) mbps[ \t]*$", f"bandwidth.{name}"))
if re.search(r"^(obfs|outbounds|resolver|sniff|speedTest):", text, re.M):
    raise SystemExit("tono-hy2 config has settings this move does not carry over")
ipv6 = pathlib.Path("/proc/net/if_inet6")
json.dump({
    # hysteria listens on both families; "::" fails where IPv6 is off.
    "listen": "::" if ipv6.exists() and ipv6.read_text().strip() else "0.0.0.0",
    "port": int(one(r"^listen: :(\d+)[ \t]*$", "listen")),
    "certificate": one(r"^  cert: (/\S+)[ \t]*$", "tls.cert"),
    "key": one(r"^  key: (/\S+)[ \t]*$", "tls.key"),
    "masquerade": one(r"^    url: (https://\S+)[ \t]*$", "masquerade"),
    "ignoreClientBandwidth": "true" in re.findall(r"^ignoreClientBandwidth: (true|false)[ \t]*$", text, re.M),
    "upMbps": mbps("up"),
    "downMbps": mbps("down"),
}, open(sys.argv[2], "w", encoding="utf-8"))
PY
}

agent_installed() { systemctl cat "$AGENT_TIMER" >/dev/null 2>&1; }

pause_agent() {
  agent_installed || return 0
  systemctl stop "$AGENT_TIMER"
  # One last round, so usage since the previous one is not lost to the restart.
  systemctl start "$AGENT_SERVICE" >/dev/null 2>&1
}

# Xray forgets every account when it restarts; the agent puts them back.
resume_agent() {
  agent_installed || return 0
  local status=0
  systemctl start "$AGENT_SERVICE" >/dev/null 2>&1 || status=1
  systemctl start "$AGENT_TIMER" || status=1
  return $status
}

switch_to() {
  ln -sfn "$1" "$ROOT/current.new" && mv -Tf "$ROOT/current.new" "$ROOT/current"
}

wait_listening() {
  local flag=$1 port=$2 _
  for _ in $(seq 1 50); do
    if systemctl is-active --quiet "$SERVICE" &&
       ss -H "-ln$flag" "sport = :$port" 2>/dev/null | grep -q .; then return 0; fi
    sleep 0.2
  done
  return 1
}

# The running release serves its ports, stays up and answers its API.
healthy() {
  local config="$ROOT/current/config.json" port hy2_port pid
  port=$(config_fact "$config" port) || return 1
  hy2_port=$(config_fact "$config" hy2-port) || return 1
  wait_listening t "$port" || { say "Xray does not listen on TCP $port"; return 1; }
  [[ -z $hy2_port ]] || wait_listening u "$hy2_port" || { say "Xray does not listen on UDP $hy2_port"; return 1; }
  pid=$(systemctl show "$SERVICE" -p MainPID --value)
  sleep "$SETTLE"
  systemctl is-active --quiet "$SERVICE" && [[ $(systemctl show "$SERVICE" -p MainPID --value) == "$pid" ]] ||
    { say "Xray did not stay running"; return 1; }
  "$ROOT/current/xray" api statsquery --server="$API" >/dev/null 2>&1 || { say "the management API does not answer"; return 1; }
}

# Back to release $1; $2 is "yes" when tono-hy2.service must serve hy2 again.
go_back() {
  local old=$1 hy2=$2 ok=yes
  switch_to "$old" || ok=no
  systemctl reset-failed "$SERVICE" >/dev/null 2>&1 || true
  # Xray first: it must let go of the UDP port.
  systemctl restart "$SERVICE" || ok=no
  if [[ $hy2 == yes ]]; then systemctl enable --now "$HY2_SERVICE" >/dev/null 2>&1 || ok=no; fi
  healthy || ok=no
  if [[ $hy2 == yes ]]; then systemctl is-active --quiet "$HY2_SERVICE" || ok=no; fi
  resume_agent || say "note: the agent round after going back failed; check tono-exit-agent"
  [[ $ok == yes ]]
}

status() {
  local release
  release=$(current_release)
  say "$("$release/xray" version | head -1), release $(basename "$release")"
  if [[ -f $release/upgrade.json ]]; then say "can go back to $(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["previous"])' "$release/upgrade.json")"; fi
  say "hy2 served by: $(if [[ -n $(config_fact "$release/config.json" hy2-port) ]]; then echo Xray; elif systemctl is-active --quiet "$HY2_SERVICE"; then echo "$HY2_SERVICE"; else echo nothing; fi)"
}

rollback() {
  local release previous hy2
  release=$(current_release)
  [[ -f $release/upgrade.json ]] || fail "the current release was not installed by this script; nothing to go back to"
  read -r previous hy2 < <(python3 -c '
import json, sys
record = json.load(open(sys.argv[1]))
print(record["previous"], "yes" if record["movedHy2"] else "no")' "$release/upgrade.json")
  [[ -x $previous/xray && -f $previous/config.json ]] || fail "the previous release $previous is gone"
  trap '' HUP PIPE
  say "going back to $(basename "$previous") (this drops live sessions on this node)"
  pause_agent || say "note: the last agent round before the restart failed"
  go_back "$previous" "$hy2" || { say "FAILED to go back cleanly; fix this node by hand now" >&2; exit 2; }
  say "back on $("$previous/xray" version | head -1)"
}

apply() {
  # Not local: the EXIT traps below read them.
  artifact="" clients_ready=no move_hy2=no old="" new=""
  while (($#)); do
    case "$1" in
      --artifact) artifact=${2:-}; shift 2 || fail "--artifact needs a path" ;;
      --clients-ready) clients_ready=yes; shift ;;
      --move-hy2) move_hy2=yes; shift ;;
      *) fail "unknown option: $1" ;;
    esac
  done
  [[ $clients_ready == yes ]] ||
    fail "refused: customers below sing-box 1.15.0-beta.5 cannot connect to $VERSION; pass --clients-ready once none are left"
  [[ -f $artifact && ! -L $artifact ]] || fail "--artifact must be the official release zip"
  [[ -f $HERE/exit_metering_config.py ]] || fail "exit_metering_config.py must sit beside this script"

  local expected
  case "$(uname -m)" in
    x86_64) expected=$SHA256_X86_64 ;;
    aarch64) expected=$SHA256_AARCH64 ;;
    *) fail "unsupported architecture" ;;
  esac
  [[ $(sha256sum "$artifact" | awk '{print $1}') == "$expected" ]] || fail "the artifact is not the pinned $VERSION release"

  [[ -L $ROOT/current ]] || fail "$ROOT/current is not a release link"
  old=$(current_release)
  [[ -x $old/xray && -f $old/config.json && ! -L $old/config.json ]] || fail "the deployed release has no config.json beside xray"
  systemctl is-active --quiet "$SERVICE" || fail "$SERVICE is not running; repair it before upgrading"
  [[ "v$("$old/xray" version | awk 'NR == 1 {print $2}')" != "$VERSION" ]] || fail "already on $VERSION"
  if agent_installed; then
    # An older agent writes a residential outbound this Xray rejects, and knows
    # nothing about an hy2 inbound.
    grep -q '^HY2_INBOUND_TAG = ' "$AGENT" 2>/dev/null || fail "update $AGENT first"
  elif [[ $move_hy2 == yes ]]; then
    fail "--move-hy2 needs tono-exit-agent, which installs the hy2 accounts"
  fi

  new="$ROOT/releases/$(date -u +%Y%m%dT%H%M%SZ)-$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')"
  # Until the switch, a failure removes the new directory and nothing else.
  trap 'rm -rf "$new"' EXIT
  install -d -m 0755 -o root -g root "$ROOT/releases"
  install -d -m 0750 -o root -g "$SERVICE_USER" "$new"
  python3 -c '
import sys, zipfile
with zipfile.ZipFile(sys.argv[1]) as archive, open(sys.argv[2], "wb") as output:
    output.write(archive.read("xray"))' "$artifact" "$new/xray"
  chown root:root "$new/xray"
  chmod 0755 "$new/xray"
  [[ "v$("$new/xray" version | awk 'NR == 1 {print $2}')" == "$VERSION" ]] || fail "the artifact does not run as $VERSION"

  local options=() hy2_config=""
  if [[ -n $(config_fact "$old/config.json" node-home) ]]; then options+=(--node-home); fi
  if [[ $move_hy2 == yes ]]; then
    systemctl is-active --quiet "$HY2_SERVICE" || fail "$HY2_SERVICE is not running; there is nothing to move"
    for hy2_config in "$HY2_ROOT/current/config.yaml" "$HY2_ROOT/config.yaml"; do [[ ! -f $hy2_config ]] || break; done
    read_hy2_settings "$hy2_config" "$new/hy2.json" || fail "the hy2 settings could not be read"
    # Same certificate: clients pin it. A copy, because the old key is only
    # readable by the old service's user.
    install -d -m 0750 -o root -g "$SERVICE_USER" "$ROOT/hy2"
    local kind source
    for kind in certificate key; do
      source=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))[sys.argv[2]])' "$new/hy2.json" "$kind")
      install -m 0640 -o root -g "$SERVICE_USER" "$source" "$ROOT/hy2/$kind.pem"
    done
    python3 - "$new/hy2.json" "$ROOT/hy2" <<'PY'
import json, sys
settings = json.load(open(sys.argv[1]))
settings.update(certificate=f"{sys.argv[2]}/certificate.pem", key=f"{sys.argv[2]}/key.pem")
json.dump(settings, open(sys.argv[1], "w"))
PY
    options+=(--hysteria "$new/hy2.json")
  fi
  python3 "$HERE/exit_metering_config.py" "${options[@]}" <"$old/config.json" >"$new/config.json" ||
    fail "the configuration could not be prepared"
  chown root:"$SERVICE_USER" "$new/config.json"
  chmod 0640 "$new/config.json"
  "$new/xray" run -test -config "$new/config.json" >/dev/null 2>&1 || fail "$VERSION rejects this node's configuration; nothing was changed"
  python3 -c 'import json,sys; json.dump({"previous": sys.argv[1], "movedHy2": sys.argv[2] == "yes"}, open(sys.argv[3], "w"))' \
    "$old" "$move_hy2" "$new/upgrade.json"

  local tag before after hy2_after
  tag=$(config_fact "$old/config.json" tag)
  [[ -n $tag ]] || fail "the vless inbound has no tag, so the exit agent cannot manage this node; repair it first"

  trap '' HUP PIPE
  # The agent has to put every account back afterwards, so prove it works first.
  if ! pause_agent; then
    systemctl start "$AGENT_TIMER" || true
    fail "$AGENT_SERVICE already fails on this node; repair it first. Nothing was changed"
  fi
  before=$(accounts "$tag")
  say "switching to $VERSION (this drops live sessions on this node)"
  trap 'trap - EXIT; say "upgrade did not finish; going back" >&2
        if go_back "$old" "$move_hy2"; then rm -rf "$new"; say "back on the previous release" >&2; exit 1; fi
        say "FAILED to go back cleanly; fix this node by hand now" >&2; exit 2' EXIT
  if [[ $move_hy2 == yes ]]; then systemctl disable --now "$HY2_SERVICE" >/dev/null 2>&1; fi
  switch_to "$new"
  systemctl restart "$SERVICE"
  healthy || exit 1
  resume_agent || { say "the exit agent could not finish a round on $VERSION"; exit 1; }
  after=$(accounts "$tag")
  # A few accounts may really have been removed meanwhile; none at all is a fault.
  if [[ ${before:-0} -gt 0 && ${after:-0} -eq 0 ]]; then say "the accounts did not come back"; exit 1; fi
  if [[ $move_hy2 == yes ]]; then
    hy2_after=$(accounts tono-hy2)
    if [[ ${after:-0} -gt 1 && ${hy2_after:-0} -eq 0 ]]; then say "hy2 has no accounts"; exit 1; fi
  fi
  trap - EXIT
  say "on $VERSION with ${after:-unknown} accounts (before: ${before:-unknown})${hy2_after:+, hy2 $hy2_after}"
  say "now connect with a real client; to undo: $0 rollback"
}

[[ $(id -u) == 0 ]] || fail "must run as root"
for name in awk grep install python3 readlink sha256sum ss systemctl flock; do
  command -v "$name" >/dev/null 2>&1 || fail "$name is required"
done
exec 9>"$LOCK"
flock -n 9 || fail "another upgrade is running on this node"
mode=${1:-}
shift || true
case "$mode" in
  apply) apply "$@" ;;
  rollback) rollback ;;
  status) status ;;
  *) fail "expected apply, rollback or status" ;;
esac
