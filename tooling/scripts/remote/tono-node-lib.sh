# shellcheck shell=bash
# Shared by the scripts that change a deployed exit: patch-tono-node-security.sh
# and upgrade-tono-xray.sh. Sourced, never run.

PATH="$PATH:/usr/sbin:/sbin"
SERVICE="tono-xray.service"
SERVICE_USER="tono-xray"
ROOT="/opt/tono-xray"
AGENT="/opt/tono-exit-agent/reconcile_and_report.py"
AGENT_SERVICE="tono-exit-agent.service"
AGENT_TIMER="tono-exit-agent.timer"
API="127.0.0.1:10085"
LOCK="/run/lock/tono-xray-upgrade.lock"
SETTLE=${TONO_UPGRADE_SETTLE_SEC:-3}
NAME=$(basename "$0" .sh)

# A dropped SSH session must not stop the script half way through a switch.
say() { printf '%s: %s\n' "$NAME" "$1" || true; }
fail() { printf '%s: %s\n' "$NAME" "$1" >&2; exit 1; }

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

agent_installed() { systemctl cat "$AGENT_TIMER" >/dev/null 2>&1; }

pause_agent() {
  agent_installed || return 0
  systemctl stop "$AGENT_TIMER"
  # One last round, so usage since the previous one is not lost to the restart.
  systemctl start "$AGENT_SERVICE" >/dev/null 2>&1
}

# "elapsed" is a timer that is active and will never fire again.
agent_timer_runs() {
  systemctl is-active --quiet "$AGENT_TIMER" &&
    [[ $(systemctl show "$AGENT_TIMER" -p SubState --value) != elapsed ]]
}

# Xray forgets every account when it restarts; the agent puts them back.
# The timer first: started after the round, it had no next run on four exits in
# September 2026 (FLEET_EXIT_AGENT_ROLLOUT_2026-09-24.md).
resume_agent() {
  agent_installed || return 0
  local status=0
  systemctl start "$AGENT_TIMER" || status=1
  systemctl start "$AGENT_SERVICE" >/dev/null 2>&1 || status=1
  agent_timer_runs || { say "$AGENT_TIMER has no next run"; status=1; }
  return $status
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

# Root, the named tools, and nobody else changing this node.
require_node() {
  [[ $(id -u) == 0 ]] || fail "must run as root"
  local name
  for name in "$@"; do
    command -v "$name" >/dev/null 2>&1 || fail "$name is required"
  done
  exec 9>"$LOCK"
  flock -n 9 || fail "another change is running on this node"
}
