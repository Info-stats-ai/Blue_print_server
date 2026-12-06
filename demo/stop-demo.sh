#!/usr/bin/env bash
# Stops the demo's IDE windows and local server. Leaves your own IDE alone.
STATE="$(cd "$(dirname "$0")" && pwd)/.state"
for pid_file in "$STATE"/*.pid; do
  [ -f "$pid_file" ] && kill "$(cat "$pid_file")" 2>/dev/null
  rm -f "$pid_file"
done
# The app copies made for the demo go too. Left behind, each shows up on the
# Mac as one more "I" beside the real one (five at once on 2026-12-05).
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
for app in "$HOME"/i-ide/target/demo/*.app; do
  [ -d "$app" ] || continue
  pgrep -f "$app/Contents/MacOS/" >/dev/null 2>&1 && continue
  rm -rf "$app"
  "$LSREGISTER" -u "$app" >/dev/null 2>&1 || true
done
echo "Demo stopped."
