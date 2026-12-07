#!/usr/bin/env bash
# reopen-demo.sh <person>
# Opens one demo person's app again after it was quit, with the same data
# folder and project, outside any session. For trying what an app does at
# launch with what it kept from before (a cloud run that went on while it
# was closed, say). The demo started by start-demo.sh must still be there.
set -euo pipefail
DEMO="$(cd "$(dirname "$0")" && pwd)"
STATE="$DEMO/.state"
SERVER_DIR="$(cd "$DEMO/.." && pwd)"
name=${1:?reopen-demo.sh <person>}
home="$STATE/$name"
[ -d "$home/data" ] || { echo "No demo person called $name: start the demo first."; exit 1; }
app="$HOME/i-ide/target/demo/I.$name.app"
[ -d "$app" ] || { echo "No app copy for $name at $app (this needs a demo started with DEMO_APP)."; exit 1; }
project_dir=$(find "$home" -mindepth 1 -maxdepth 1 -type d ! -name data | head -1)

# The AI keys, as start-demo.sh hands them over: process env only, never printed.
key_of() {
  python3 -I -c '
import sys
for line in open(sys.argv[1]):
    name, sep, value = line.strip().partition("=")
    if sep and name.strip().removeprefix("export ").strip() == sys.argv[2]:
        print(value.strip().strip("\"'"'"'"))
' "$SERVER_DIR/.env" "$1" | tail -1
}
KEY_ENV=()
if [ -f "$SERVER_DIR/.env" ]; then
  anthropic=$(key_of ANTHROPIC_API_KEY); xai=$(key_of XAI_API_KEY)
  [ -z "$anthropic" ] || KEY_ENV+=(--env ANTHROPIC_API_KEY="$anthropic")
  [ -z "$xai" ] || KEY_ENV+=(--env XAI_API_KEY="$xai")
  unset anthropic xai
fi
open -n "$app" \
  --env ZED_STATELESS=1 \
  ${KEY_ENV[@]+"${KEY_ENV[@]}"} \
  --stdout "$home/ide.log" --stderr "$home/ide.log" \
  --args --user-data-dir "$home/data" "$project_dir"
# So that stop-demo.sh ends this one too.
for _ in $(seq 1 40); do
  pid=$(pgrep -n -f -- "--user-data-dir $home/data" || true)
  [ -n "$pid" ] && break
  sleep 0.25
done
echo "${pid:-}" >"$STATE/$name.pid"
echo "Reopened $name on $(basename "$project_dir")."
