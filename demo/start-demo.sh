#!/usr/bin/env bash
# Starts a fresh I-mode demo: a local blueprint-server, test accounts in one
# session (the first person leads, the rest join and are approved), and an IDE
# window for each.
#
#   DEMO_PEOPLE="alice bob carol dave" DEMO_PROJECT=project-bookshelf ./start-demo.sh
#
# Defaults: two people (alice, bob) and the tiny project-template.
#
# DEMO_FOLDERS="carol=my-shop" puts that person's copy of the project in a
# differently named folder, as on a real teammate's computer.
#
# DEMO_APP=~/i-ide/target/tester/dmg/I.app opens every person in that real I
# app, one window each: named "I", with its icon. Each person's copy differs
# only in a hidden app ID (dev.iide.I.<name>), so automation can tell the
# windows apart; the program itself is the same file, hard-linked.
set -euo pipefail

DEMO="$(cd "$(dirname "$0")" && pwd)"
STATE="$DEMO/.state"
IDE="$HOME/i-ide/target/debug/i-ide"
SERVER_DIR="$HOME/blueprint-server"
SERVER="$SERVER_DIR/target/debug/blueprint-server"
CREDENTIALS="$HOME/.config/i-ide/development_credentials"
PORT=3917
PEOPLE=(${DEMO_PEOPLE:-alice bob})
PROJECT="${DEMO_PROJECT:-project-template}"
[ -d "$DEMO/$PROJECT" ] || { echo "No project folder: $DEMO/$PROJECT"; exit 1; }
BASE="http://127.0.0.1:$PORT"

[ -x "$IDE" ] || [ -n "${DEMO_APP:-}" ] || { echo "IDE not built: $IDE"; exit 1; }
[ -z "${DEMO_APP:-}" ] || [ -d "$DEMO_APP" ] || { echo "No app at $DEMO_APP"; exit 1; }
[ -x "$SERVER" ] || { echo "Server not built: $SERVER"; exit 1; }

"$DEMO/stop-demo.sh" >/dev/null 2>&1 || true
rm -rf "$STATE"
mkdir -p "$STATE"

# Run from the server repo so it picks up ANTHROPIC_API_KEY from its .env
# (for @agent); everything else is local to this demo.
# The server's own .env key comes first: it is the one its owner keeps current.
# Only when .env has none, fall back to the Anthropic key your IDE already uses
# (process env only, never written to disk).
IDE_ANTHROPIC_KEY=""
if [ -f "$SERVER_DIR/.env" ]; then
  IDE_ANTHROPIC_KEY=$(python3 -I -c '
import sys
for line in open(sys.argv[1]):
    name, sep, value = line.strip().partition("=")
    if sep and name.strip().removeprefix("export ").strip() == "ANTHROPIC_API_KEY":
        print(value.strip().strip("\"'"'"'"))
' "$SERVER_DIR/.env" | tail -1)
fi
if [ -z "$IDE_ANTHROPIC_KEY" ] && [ -f "$CREDENTIALS" ]; then
  IDE_ANTHROPIC_KEY=$(python3 -I -c '
import json, sys
creds = json.load(open(sys.argv[1]))
entry = creds.get("https://api.anthropic.com")
print(bytes(entry[1]).decode() if entry else "")
' "$CREDENTIALS")
fi

# An xAI key in the server's .env (a line XAI_API_KEY=...) goes to the demo
# apps as well, and their AI then runs on Grok. DEMO_MODEL picks another
# ("provider/model"). Like the key above: process env only, never printed.
IDE_XAI_KEY=""
if [ -f "$SERVER_DIR/.env" ]; then
  IDE_XAI_KEY=$(python3 -I -c '
import sys
for line in open(sys.argv[1]):
    name, sep, value = line.strip().partition("=")
    if sep and name.strip().removeprefix("export ").strip() == "XAI_API_KEY":
        print(value.strip().strip("\"'"'"'"))
' "$SERVER_DIR/.env" | tail -1)
fi
if [ -z "${DEMO_MODEL:-}" ]; then
  if [ -n "$IDE_XAI_KEY" ]; then DEMO_MODEL="x_ai/grok-4.7"; else DEMO_MODEL="anthropic/claude-sonnet-5-5"; fi
fi

cd "$SERVER_DIR"
if [ -n "$IDE_ANTHROPIC_KEY" ]; then export ANTHROPIC_API_KEY="$IDE_ANTHROPIC_KEY"; fi
# A throwaway publish token for this local demo only, so built extension
# packages (extensions/publish.py build) can be loaded into its store.
EXTENSIONS_PUBLISH_TOKEN="demo-local-$(uuidgen)"
export EXTENSIONS_PUBLISH_TOKEN
DATABASE_URL="sqlite:$STATE/demo.db" JWT_SECRET=demo-local-only PORT=$PORT \
  nohup "$SERVER" >"$STATE/server.log" 2>&1 </dev/null &
unset ANTHROPIC_API_KEY
# The release app reads AI keys from the Keychain, which the demo's separate
# profiles can't see; give each demo app the same key the server got.
KEY_ENV=()
if [ -n "$IDE_ANTHROPIC_KEY" ]; then KEY_ENV=(--env ANTHROPIC_API_KEY="$IDE_ANTHROPIC_KEY"); fi
if [ -n "$IDE_XAI_KEY" ]; then KEY_ENV+=(--env XAI_API_KEY="$IDE_XAI_KEY"); fi
unset IDE_ANTHROPIC_KEY IDE_XAI_KEY
echo $! >"$STATE/server.pid"
cd "$DEMO"
for _ in $(seq 1 60); do
  curl -s -o /dev/null "$BASE/sessions" && break
  sleep 0.5
done
curl -s -o /dev/null "$BASE/sessions" || { echo "Server didn't start; see $STATE/server.log"; exit 1; }
# The store loads the packages bundled in extensions/packages at startup.
echo "Extension store: $(grep -o 'loaded [0-9]* bundled' "$STATE/server.log" || echo 'not loaded')"
unset EXTENSIONS_PUBLISH_TOKEN

json() { python3 -I -c "import json,sys; d=json.load(sys.stdin); print($1)"; }
register() {
  curl -s -X POST "$BASE/auth/register" -H 'content-type: application/json' \
    -d "{\"email\":\"$1\",\"password\":\"demo-only-password\"}"
}

declare -a TOKENS IDS
for index in "${!PEOPLE[@]}"; do
  reply=$(register "${PEOPLE[$index]}@example.test")
  TOKENS[$index]=$(echo "$reply" | json 'd["token"]')
  IDS[$index]=$(echo "$reply" | json 'd["user_id"]')
done
LEAD_TOKEN=${TOKENS[0]}

CREATED=$(curl -s -X POST "$BASE/sessions" -H "authorization: Bearer $LEAD_TOKEN" \
  -H 'content-type: application/json' \
  -d "{\"name\":\"$(basename "$PROJECT" | sed "s/^project-//")\",\"goal\":\"Build it together\",\"has_leader\":true}")
SESSION=$(echo "$CREATED" | json 'd["session"]["id"]')
INVITE=$(echo "$CREATED" | json 'd["invite_token"]')
for index in "${!PEOPLE[@]}"; do
  [ "$index" = 0 ] && continue
  curl -s -o /dev/null -X POST "$BASE/sessions/$SESSION/join" -H "authorization: Bearer ${TOKENS[$index]}" \
    -H 'content-type: application/json' -d "{\"invite\":\"$INVITE\"}"
  curl -s -o /dev/null -X PUT "$BASE/sessions/$SESSION/join-requests/${IDS[$index]}" -H "authorization: Bearer $LEAD_TOKEN" \
    -H 'content-type: application/json' -d '{"approve":true}'
done
echo "$SESSION" >"$STATE/session_id"

# Each person's window is its own .app wrapping the dev binary (a hard link, no
# copy), so macOS treats them as separate apps: their own Dock icon ("I – Bob"),
# screen-recording picker entry, and automation can tell them apart. The
# wrappers must live inside the i-ide checkout: dev builds find their assets via
# its .git.
make_app() {
  local name=$1 label=$2
  local app="$HOME/i-ide/target/demo/I-$label.app"
  rm -rf "$app"
  mkdir -p "$app/Contents/MacOS"
  ln "$IDE" "$app/Contents/MacOS/i-ide" 2>/dev/null || cp "$IDE" "$app/Contents/MacOS/i-ide"
  cat >"$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.iide.demo.$name</string>
  <key>CFBundleName</key><string>I – $label</string>
  <key>CFBundleExecutable</key><string>i-ide</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
  echo "$app"
}
rm -rf "$HOME/i-ide/target/demo/IIdeDev.app"

# The real I app for one person: same program and icon, named after them.
copy_real_app() {
  local name=$1
  local app="$HOME/i-ide/target/demo/I.$name.app"
  rm -rf "$app"
  mkdir -p "$app/Contents/MacOS"
  cp -R "$DEMO_APP/Contents/Resources" "$app/Contents/"
  cp "$DEMO_APP/Contents/Info.plist" "$app/Contents/Info.plist"
  ln "$DEMO_APP/Contents/MacOS/i-ide" "$app/Contents/MacOS/i-ide" 2>/dev/null || cp "$DEMO_APP/Contents/MacOS/i-ide" "$app/Contents/MacOS/i-ide"
  # DEMO_AS_I=alice leaves that person's copy with the real app's own name
  # and id ("I"), for when the demo is driven with access granted to I
  # itself. Not while the real I is open: the two would look the same.
  if [ "${DEMO_AS_I:-}" = "$name" ]; then
    echo "$app"
    return
  fi
  /usr/libexec/PlistBuddy -c "Set :CFBundleIdentifier dev.iide.I.$name" "$app/Contents/Info.plist"
  # Each copy under its person's name ("I Alice"), so they can be told apart.
  shown="I $(printf '%s' "$name" | awk '{print toupper(substr($0,1,1)) substr($0,2)}')"
  /usr/libexec/PlistBuddy -c "Set :CFBundleName $shown" "$app/Contents/Info.plist" 2>/dev/null \
    || /usr/libexec/PlistBuddy -c "Add :CFBundleName string $shown" "$app/Contents/Info.plist"
  /usr/libexec/PlistBuddy -c "Set :CFBundleDisplayName $shown" "$app/Contents/Info.plist" 2>/dev/null \
    || /usr/libexec/PlistBuddy -c "Add :CFBundleDisplayName string $shown" "$app/Contents/Info.plist"
  codesign --force --sign - "$app" >/dev/null 2>&1 || true
  echo "$app"
}

# Demo windows open on the laptop's own screen, never on an external monitor
# (the person works there). DEMO_WINDOW_POSITION="x,y" and
# DEMO_WINDOW_SIZE="w,h" override it. Needs a build that reads signed
# ZED_WINDOW_POSITION; older builds ignore a negative one.
if [ -z "${DEMO_WINDOW_POSITION:-}" ]; then
  LAPTOP=$(osascript -l JavaScript -e 'ObjC.import("AppKit");
var s=$.NSScreen.screens, main=s.objectAtIndex(0).frame, out="";
for (var i=0;i<s.count;i++){var sc=s.objectAtIndex(i); if (sc.localizedName.js.indexOf("Built-in")>=0){var f=sc.frame;
var top=main.size.height-(f.origin.y+f.size.height);
out=Math.round(f.origin.x)+","+Math.round(top+28)+" "+Math.round(f.size.width)+","+Math.round(f.size.height-40);}}
out' 2>/dev/null || true)
  if [ -n "$LAPTOP" ]; then
    DEMO_WINDOW_POSITION=${LAPTOP%% *}
    DEMO_WINDOW_SIZE=${LAPTOP##* }
  fi
fi
# DEMO_SOLO=1 opens each person in Solo instead of in the session (to try
# Solo's own screens, like its Cloud box).
# DEMO_APP_ENV="NAME=value OTHER=value" hands extra settings to each demo app:
# a proxy to cut its connection through in a test, say.
for setting in ${DEMO_APP_ENV:-}; do KEY_ENV+=(--env "$setting"); done
WINDOW_ENV=()
if [ -n "${DEMO_WINDOW_POSITION:-}" ] && [ -n "${DEMO_WINDOW_SIZE:-}" ]; then
  WINDOW_ENV=(--env ZED_WINDOW_POSITION="$DEMO_WINDOW_POSITION" --env ZED_WINDOW_SIZE="$DEMO_WINDOW_SIZE")
fi

launch() {
  local name=$1 token=$2 user_id=$3
  local home="$STATE/$name"
  local label
  label="$(printf '%s' "${name:0:1}" | tr '[:lower:]' '[:upper:]')${name:1}"
  local APP
  if [ -n "${DEMO_APP:-}" ]; then APP=$(copy_real_app "$name"); else APP=$(make_app "$name" "$label"); fi
  mkdir -p "$home/data/config"
  local folder
  folder=$(printf '%s\n' ${DEMO_FOLDERS:-} | sed -n "s/^$name=//p" | head -1)
  local project_dir="$home/${folder:-$(basename "$PROJECT" | sed 's/^project-//')}"
  cp -R "$DEMO/$PROJECT" "$project_dir"
  # A git repo, like a real project, so the IDE shows changes.
  (cd "$project_dir" && git init -q && git add -A && git -c user.name=demo -c user.email=demo@example.test commit -qm "Start" ) >/dev/null 2>&1 || true
  cat >"$home/data/config/settings.json" <<JSON
{
  "collab_mode": "$([ -n "${DEMO_SOLO:-}" ] && echo single || echo multi)",
  "session": { "trust_all_worktrees": true },
  "extend_comment_on_newline": false,
  "agent": { "default_model": { "provider": "${DEMO_MODEL%%/*}", "model": "${DEMO_MODEL#*/}" } }
}
JSON
  # Linked, not copied, so the demo windows see your saved AI keys.
  [ -f "$CREDENTIALS" ] && ln -s "$CREDENTIALS" "$home/data/config/development_credentials"
  open -n "$APP" \
    --env BLUEPRINT_HTTP_URL="$BASE" --env BLUEPRINT_SERVER_URL="ws://127.0.0.1:$PORT/ws" \
    --env BLUEPRINT_DEV_TOKEN="$token" --env BLUEPRINT_DEV_USER_ID="$user_id" \
    --env I_IDE_API_URL="$BASE/api" \
    --env ZED_STATELESS=1 \
    ${KEY_ENV[@]+"${KEY_ENV[@]}"} \
    ${WINDOW_ENV[@]+"${WINDOW_ENV[@]}"} \
    ${I_MACHINE_SSH_ARGS:+--env I_MACHINE_SSH_ARGS="$I_MACHINE_SSH_ARGS"} \
    --stdout "$home/ide.log" --stderr "$home/ide.log" \
    --args --user-data-dir "$home/data" "$project_dir" $([ -n "${DEMO_SOLO:-}" ] || printf '%s' "i-ide://i-mode/join/$SESSION.$INVITE")
  # `open` returns before the app's pid is known; find it by its data dir.
  for _ in $(seq 1 40); do
    pid=$(pgrep -f -- "--user-data-dir $home/data" | head -1 || true)
    [ -n "$pid" ] && break
    sleep 0.25
  done
  echo "${pid:-}" >"$STATE/$name.pid"
}

for index in "${!PEOPLE[@]}"; do
  launch "${PEOPLE[$index]}" "${TOKENS[$index]}" "${IDS[$index]}"
  sleep 4
done

echo "Demo running: ${PEOPLE[*]} in one session (${PEOPLE[0]} leads), project $PROJECT."
echo "${#PEOPLE[@]} IDE windows are opening."
echo "Stop everything with: $DEMO/stop-demo.sh"
