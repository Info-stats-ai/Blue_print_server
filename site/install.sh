#!/bin/sh
# Installs I, the code editor for teams and their AIs: https://i-ide.dev
#
# Sign in at https://i-ide.dev/download and the page gives you your own line,
# with your key in it:
#
#   curl -fsSL https://i-ide.dev/install.sh | I_KEY=yourkey sh
#
# Invited to a session? Its link gives you a line with the session's code,
# which also takes you into that session:
#
#   curl -fsSL https://i-ide.dev/install.sh | sh -s -- K7QF3M
#
# On a Mac it puts I in Applications and opens it; on Linux it runs I's own
# installer for your user. Nothing needs an administrator password.
set -eu

site="${I_SITE:-https://i-ide.dev}"
code="${1:-}"
os="$(uname -s)"
chip="$(uname -m)"

# A code is letters, digits, dots and dashes; anything else is ignored.
case "$code" in
  *[!A-Za-z0-9.-]*) code="" ;;
esac
invite=""
[ -n "$code" ] && invite="i-ide://i-mode/join/$code"

# Who the download is for: your own key, or the session you were invited to.
key="${I_KEY:-}"
case "$key" in
  *[!A-Za-z0-9]*) key="" ;;
esac
ask=""
[ -n "$code" ] && ask="?join=$code"
[ -n "$key" ] && ask="?key=$key"

# Fetches the installer for system $1 into file $2.
fetch() {
  if ! curl -fL --progress-bar "$site/download/$1$ask" -o "$2"; then
    echo "The download didn't start. Sign in at $site/download and copy your own install line from there."
    exit 1
  fi
}

work="$(mktemp -d)"

case "$os" in
Darwin)
  if [ "$chip" != "arm64" ]; then
    echo "I runs on Macs with Apple silicon (M1 or later). This Mac has an Intel chip."
    exit 1
  fi
  trap 'hdiutil detach "$work/disk" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
  where="${I_INSTALL_DIR:-/Applications}"
  if [ ! -d "$where" ] || [ ! -w "$where" ]; then
    where="$HOME/Applications"
    mkdir -p "$where"
  fi
  if pgrep -f "$where/I.app/Contents/MacOS" >/dev/null 2>&1; then
    echo "I is open. Quit it (Cmd+Q), then run this again."
    exit 1
  fi
  echo "Downloading I..."
  fetch mac "$work/I.dmg"
  mkdir "$work/disk"
  if ! hdiutil attach -nobrowse -readonly -mountpoint "$work/disk" "$work/I.dmg" >/dev/null 2>&1; then
    echo "The download couldn't be opened. Try again, or get I from $site/download"
    exit 1
  fi
  rm -rf "$where/I.app"
  ditto "$work/disk/I.app" "$where/I.app"
  # A copy made this way opens without macOS asking; this clears the mark
  # in case an earlier download left one.
  xattr -dr com.apple.quarantine "$where/I.app" 2>/dev/null || true
  if [ -n "${I_NO_OPEN:-}" ]; then
    echo "I is in $where."
  elif [ -n "$invite" ]; then
    echo "I is in $where. Opening it: sign in once and you're in the session."
    open -a "$where/I.app" "$invite"
  else
    echo "I is in $where. Opening it: sign in once and you're set."
    open "$where/I.app"
  fi
  ;;
Linux)
  if [ "$chip" != "x86_64" ]; then
    echo "I for Linux runs on 64-bit Intel and AMD computers. This one is $chip."
    exit 1
  fi
  trap 'rm -rf "$work"' EXIT
  echo "Downloading I..."
  fetch linux "$work/I.tar.gz"
  # Until the Linux package is out, the link leads back to the download page.
  if ! tar -tzf "$work/I.tar.gz" >/dev/null 2>&1; then
    echo "I for Linux isn't out yet. Leave your email at $site/download and we'll write when it is."
    exit 1
  fi
  tar -xzf "$work/I.tar.gz" -C "$work"
  installer="$(find "$work" -maxdepth 2 -name install.sh | head -1)"
  if [ -z "$installer" ]; then
    echo "The download didn't hold what was expected. Tell us at $site/feedback"
    exit 1
  fi
  bash "$installer"
  app="${XDG_DATA_HOME:-$HOME/.local/share}/i-ide/i-ide"
  if [ -z "${I_NO_OPEN:-}" ] && [ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ] && [ -x "$app" ]; then
    if [ -n "$invite" ]; then
      echo "Opening I: sign in once and you're in the session."
      nohup "$app" "$invite" >/dev/null 2>&1 &
    else
      echo "Opening I: sign in once and you're set."
      nohup "$app" >/dev/null 2>&1 &
    fi
  elif [ -n "$code" ]; then
    echo "To join the session: open I, choose Join, and type $code"
  fi
  ;;
*)
  echo "This command is for macOS and Linux. On Windows, see $site/download"
  exit 1
  ;;
esac
