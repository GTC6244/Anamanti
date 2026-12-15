#!/usr/bin/env bash
# Run the local production Anamanti Core and its LAN speech services (Piper TTS +
# faster-whisper STT) as per-user launchd agents, so they come back after a reboot
# and are respawned if they exit (KeepAlive). The Mac auto-logs-in, so user agents
# (~/Library/LaunchAgents, no sudo) start at boot.
#
# Usage:  install-mac.sh [PROD_DIR]            # install/refresh all agents and (re)start them
#         install-mac.sh uninstall [PROD_DIR]  # stop and remove them
# PROD_DIR defaults to "/Volumes/External/Anamanti Core" (speech services in its services/).
#
# Agents (one job per process, so KeepAlive restarts just the one that died):
#   com.anamanti.core          ./anamanti-core            :10700 (config :8730)
#   com.anamanti.piper-en      wyoming_piper en_US        :10200
#   com.anamanti.piper-ptbr    wyoming_piper pt_BR        :10201
#   com.anamanti.piper-frca    wyoming_piper fr_FR        :10202
#   com.anamanti.piper-studio  wyoming_piper libritts_r   :10210 (wake-word training)
#   com.anamanti.whisper       wyoming_faster_whisper     :10300
#
# Each job runs a small bash wrapper that waits for the external volume to mount, keeps
# the previous run's log as <name>.log.prev, then execs the server with its output in
# the usual place (PROD_DIR/anamanti-core.log, services/tmp/<name>.log). Log paths on
# the external volume are deliberately NOT launchd StandardOutPath: launchd would create
# them before the volume mounts, leaving a stray /Volumes/External directory that pushes
# the real mount to "External 1". launchd's own stdout/stderr (wrapper errors only) go
# to ~/Library/Logs/Anamanti/.
#
# Privacy (TCC): macOS denies launchd-started processes access to the external volume.
# Every job therefore runs through anamanti-launch (built from anamanti-launch.c into
# ~/Library/Application Support/Anamanti/), which needs Full Disk Access granted ONCE
# in System Settings → Privacy & Security → Full Disk Access. The installer probes that
# access through launchd before touching the running processes and stops with
# instructions if it is missing, so a missing grant never takes the Core down.
set -euo pipefail

ACTION=install
if [ "${1:-}" = "uninstall" ]; then ACTION=uninstall; shift; fi
PROD="${1:-/Volumes/External/Anamanti Core}"
SVC="$PROD/services"
AGENTS="$HOME/Library/LaunchAgents"
LOGS="$HOME/Library/Logs/Anamanti"
DOMAIN="gui/$(id -u)"
HERE="$(cd "$(dirname "$0")" && pwd)"
LAUNCH_DIR="$HOME/Library/Application Support/Anamanti"
LAUNCHER="$LAUNCH_DIR/anamanti-launch"
PROBE_LABEL=com.anamanti.access-probe

CORE_LABEL=com.anamanti.core
# name port voice-or-model
SPEECH=(
  "piper-en 10200 en_US-lessac-medium"
  "piper-ptbr 10201 pt_BR-faber-medium"
  "piper-frca 10202 fr_FR-siwis-medium"
  "piper-studio 10210 en_US-libritts_r-medium"
  "whisper 10300 base-int8"
)

# $1 = PROD. Relative argv (./anamanti-core) matches the documented manual launch.
CORE_WRAPPER='until [ -x "$1/anamanti-core" ]; do sleep 5; done
cd "$1" || exit 1
[ -f anamanti-core.log ] && mv -f anamanti-core.log anamanti-core.log.prev
exec ./anamanti-core >anamanti-core.log 2>&1'

# $1 = SVC, $2 = log name, rest = python args.
SPEECH_WRAPPER='svc="$1"; name="$2"; shift 2
until [ -x "$svc/venv/bin/python" ]; do sleep 5; done
mkdir -p "$svc/tmp"
[ -f "$svc/tmp/$name.log" ] && mv -f "$svc/tmp/$name.log" "$svc/tmp/$name.log.prev"
exec "$svc/venv/bin/python" "$@" >"$svc/tmp/$name.log" 2>&1'

free_port() { # kill whatever is LISTENing on $1 and wait for the socket to free up
  local pids; pids="$(lsof -nP -iTCP:"$1" -sTCP:LISTEN -t 2>/dev/null || true)"
  [ -z "$pids" ] && return 0
  echo "  freeing :$1 (pid $pids)"
  kill $pids 2>/dev/null || true
  for _ in $(seq 1 20); do
    lsof -nP -iTCP:"$1" -sTCP:LISTEN -t >/dev/null 2>&1 || return 0
    sleep 0.3
  done
  kill -9 $pids 2>/dev/null || true
}

# Build the launcher only if it is missing or its source changed: a rebuild gets a new
# code identity, which silently drops the Full Disk Access grant.
build_launcher() {
  mkdir -p "$LAUNCH_DIR"
  if [ -x "$LAUNCHER" ] && cmp -s "$HERE/anamanti-launch.c" "$LAUNCH_DIR/anamanti-launch.c"; then
    return 0
  fi
  echo "building $LAUNCHER (needs a new Full Disk Access grant)"
  clang -O2 -Wall -o "$LAUNCHER" "$HERE/anamanti-launch.c"
  codesign --force -s - -i com.anamanti.launch "$LAUNCHER"
  cp "$HERE/anamanti-launch.c" "$LAUNCH_DIR/anamanti-launch.c"
}

# Run `ls PROD` as a one-shot launchd job through the launcher: exit 0 means launchd
# jobs can reach the volume (TCC grant present).
probe_access() {
  local plist="$AGENTS/$PROBE_LABEL.plist" status=""
  launchctl bootout "$DOMAIN/$PROBE_LABEL" 2>/dev/null || true
  rm -f "$plist"
  plutil -create xml1 "$plist"
  plutil -insert Label -string "$PROBE_LABEL" "$plist"
  plutil -insert ProgramArguments -array "$plist"
  local arg
  for arg in "$LAUNCHER" /bin/ls "$PROD"; do plutil -insert ProgramArguments -string "$arg" -append "$plist"; done
  plutil -insert RunAtLoad -bool true "$plist"
  plutil -insert StandardErrorPath -string "$LOGS/$PROBE_LABEL.log" "$plist"
  launchctl bootstrap "$DOMAIN" "$plist"
  local out
  for _ in $(seq 1 20); do # until the job has run and exited
    out="$(launchctl list "$PROBE_LABEL" 2>/dev/null || true)"
    if ! grep -q '"PID"' <<<"$out"; then
      status="$(sed -n 's/.*"LastExitStatus" = \([0-9]*\);/\1/p' <<<"$out")"
      [ -n "$status" ] && break
    fi
    sleep 0.3
  done
  launchctl bootout "$DOMAIN/$PROBE_LABEL" 2>/dev/null || true
  rm -f "$plist"
  [ "$status" = 0 ]
}

# write_plist LABEL ABANDON_PROCESS_GROUP ARG... — ProgramArguments = launcher /bin/bash -c ARG...
write_plist() {
  local label="$1" abandon="$2"; shift 2
  local plist="$AGENTS/$label.plist"
  rm -f "$plist"
  plutil -create xml1 "$plist"
  plutil -insert Label -string "$label" "$plist"
  plutil -insert ProgramArguments -array "$plist"
  local arg
  for arg in "$LAUNCHER" /bin/bash -c "$@"; do plutil -insert ProgramArguments -string "$arg" -append "$plist"; done
  plutil -insert RunAtLoad -bool true "$plist"
  plutil -insert KeepAlive -bool true "$plist"
  plutil -insert ThrottleInterval -integer 10 "$plist"
  plutil -insert ProcessType -string Interactive "$plist"
  plutil -insert AbandonProcessGroup -bool "$abandon" "$plist"
  plutil -insert EnvironmentVariables -dictionary "$plist"
  plutil -insert EnvironmentVariables.PATH -string "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin" "$plist"
  plutil -insert StandardOutPath -string "$LOGS/$label.log" "$plist"
  plutil -insert StandardErrorPath -string "$LOGS/$label.log" "$plist"
  plutil -lint -s "$plist"
}

# load LABEL PORT — replace any loaded copy, free the port, then bootstrap (starts it).
load() {
  local label="$1" port="$2"
  launchctl bootout "$DOMAIN/$label" 2>/dev/null || true
  free_port "$port"
  launchctl bootstrap "$DOMAIN" "$AGENTS/$label.plist"
  echo "  $label loaded (:$port)"
}

unload() {
  local label="$1"
  launchctl bootout "$DOMAIN/$label" 2>/dev/null && echo "  $label stopped" || true
  rm -f "$AGENTS/$label.plist"
}

if [ "$ACTION" = "uninstall" ]; then
  unload "$CORE_LABEL"
  for spec in "${SPEECH[@]}"; do set -- $spec; unload "com.anamanti.$1"; done
  echo "done (processes are stopped; start manually per agents.md if still needed)"
  exit 0
fi

[ -x "$PROD/anamanti-core" ] || { echo "no $PROD/anamanti-core — is the volume mounted?" >&2; exit 1; }
[ -x "$SVC/venv/bin/python" ] || { echo "no $SVC/venv — build the speech venv first (agents.md)" >&2; exit 1; }
mkdir -p "$AGENTS" "$LOGS"

build_launcher
if ! probe_access; then
  cat >&2 <<EOF
launchd jobs cannot read "$PROD" yet (macOS privacy). Grant Full Disk Access once:
  System Settings → Privacy & Security → Full Disk Access → + → press ⌘⇧G and paste:
  $LAUNCHER
(or click Allow if macOS asks whether "anamanti-launch" may access a removable volume),
then re-run this script. Nothing was changed; the running Core is untouched.
EOF
  open -R "$LAUNCHER" 2>/dev/null || true
  open "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles" 2>/dev/null || true
  exit 2
fi

# Speech first so the Core's first turn finds them up.
echo "speech services:"
for spec in "${SPEECH[@]}"; do
  set -- $spec
  name="$1" port="$2" voice="$3" label="com.anamanti.$1"
  if [ "$name" = whisper ]; then
    write_plist "$label" false "$SPEECH_WRAPPER" speech "$SVC" "$name" \
      -m wyoming_faster_whisper --uri "tcp://127.0.0.1:$port" --model "$voice" --language en \
      --data-dir "$SVC/models/whisper" --download-dir "$SVC/models/whisper"
  else
    write_plist "$label" false "$SPEECH_WRAPPER" speech "$SVC" "$name" \
      -m wyoming_piper --uri "tcp://127.0.0.1:$port" --voice "$voice" \
      --data-dir "$SVC/models/piper" --download-dir "$SVC/models/piper"
  fi
  load "$label" "$port"
done

# The Core spawns snapserver/librespot/mpv itself. AbandonProcessGroup keeps launchd
# from killing them when the Core restarts, so music keeps playing across a Core
# restart/deploy and the new Core reuses the running snapserver (as before launchd).
echo "core:"
write_plist "$CORE_LABEL" true "$CORE_WRAPPER" anamanti-core "$PROD"
load "$CORE_LABEL" 10700

echo "done. Status: launchctl list | grep com.anamanti"
echo "Restart one: launchctl kickstart -k $DOMAIN/<label>"
