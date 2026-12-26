#!/bin/sh
# Installs or updates the nx-connect command on Linux and macOS.
set -eu

fail() { echo "Error: $*" >&2; exit 1; }

# Runs from the last line, so a download cut off halfway installs nothing.
main() {
  case "$(uname -s) $(uname -m)" in
    "Linux x86_64") zip=nx-connect-linux.zip ;;
    Darwin*) zip=nx-connect-macos.zip ;;
    *) fail "there is no build for $(uname -s) $(uname -m)." ;;
  esac
  sudo=sudo
  [ "$(id -u)" != 0 ] || sudo=
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT

  echo "Downloading $zip..."
  curl -fsSL -o "$tmp/$zip" "https://github.com/slevyy-dev/nx-connect/releases/latest/download/$zip"
  if command -v unzip >/dev/null; then unzip -q "$tmp/$zip" -d "$tmp"
  elif command -v python3 >/dev/null; then python3 -m zipfile -e "$tmp/$zip" "$tmp"
  else fail "install unzip, then try again."; fi
  chmod +x "$tmp/nx-connect"
  "$tmp/nx-connect" 2>&1 | grep usage: >/dev/null || fail "the app can't run on this computer. See the requirements in the README."

  [ -z "$sudo" ] || echo "Installing to /usr/local/bin. You may be asked for your computer password."
  $sudo mkdir -p /usr/local/bin
  $sudo install -m 755 "$tmp/nx-connect" /usr/local/bin/
  if [ -d /etc/udev/rules.d ] && [ -f "$tmp/70-nx-connect.rules" ]; then
    $sudo install -m 644 "$tmp/70-nx-connect.rules" /etc/udev/rules.d/
    $sudo udevadm control --reload-rules 2>/dev/null || true
  fi
  echo "Installed. If the Switch is already connected, replug it, then run: nx-connect status"
}

main
