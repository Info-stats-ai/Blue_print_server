#!/bin/sh
# Installs I, the code editor for teams and their AIs: https://i-ide.dev
#
#   curl -fsSL https://i-ide.dev/install.sh | sh
#
# On a Mac it puts I in Applications and opens it; on Linux it runs I's own
# installer for your user. Nothing needs an administrator password.
set -eu

site="${I_SITE:-https://i-ide.dev}"
os="$(uname -s)"
chip="$(uname -m)"
work="$(mktemp -d)"

case "$os" in
Darwin)
  if [ "$chip" != "arm64" ]; then
    echo "I runs on Macs with Apple silicon (M1 or later). This Mac has an Intel chip."
    exit 1
  fi
  trap 'hdiutil detach "$work/disk" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
  echo "Downloading I..."
  curl -fL --progress-bar "$site/download/mac" -o "$work/I.dmg"
  mkdir "$work/disk"
  hdiutil attach -nobrowse -readonly -mountpoint "$work/disk" "$work/I.dmg" >/dev/null
  where="/Applications"
  if [ ! -w "$where" ]; then
    where="$HOME/Applications"
    mkdir -p "$where"
  fi
  if pgrep -f "$where/I.app/Contents/MacOS" >/dev/null 2>&1; then
    echo "I is open. Quit it (Cmd+Q), then run this again."
    exit 1
  fi
  rm -rf "$where/I.app"
  ditto "$work/disk/I.app" "$where/I.app"
  # A copy made this way opens without macOS asking; this clears the mark
  # in case an earlier download left one.
  xattr -dr com.apple.quarantine "$where/I.app" 2>/dev/null || true
  echo "I is in $where. Opening it: sign in once and you're set."
  open "$where/I.app"
  ;;
Linux)
  if [ "$chip" != "x86_64" ]; then
    echo "I for Linux runs on 64-bit Intel and AMD computers. This one is $chip."
    exit 1
  fi
  trap 'rm -rf "$work"' EXIT
  echo "Downloading I..."
  curl -fL --progress-bar "$site/download/linux" -o "$work/I.tar.gz"
  tar -xzf "$work/I.tar.gz" -C "$work"
  installer="$(find "$work" -maxdepth 2 -name install.sh | head -1)"
  if [ -z "$installer" ]; then
    echo "The download didn't hold what was expected. Tell us at $site/feedback"
    exit 1
  fi
  (cd "$(dirname "$installer")" && sh ./install.sh)
  echo "I is installed. Open it from your apps menu, or run: i-ide"
  ;;
*)
  echo "This command is for macOS and Linux. On Windows, see $site/download"
  exit 1
  ;;
esac
