#!/bin/sh
# Installs, updates, or uninstalls (NX_UNINSTALL=1) the nx-connect command on Linux and macOS.
set -eu

fail() { echo "Error: $*" >&2; exit 1; }

sha256_file() {
  if command -v sha256sum >/dev/null; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null; then
    shasum -a 256 "$1" | awk '{print $1}'
  elif command -v python3 >/dev/null; then
    python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$1"
  else
    fail "need sha256sum, shasum, or python3 to verify downloads."
  fi
}

# Runs from the last line, so a download cut off halfway installs nothing.
main() {
  install_dir="${NX_INSTALL_DIR:-/usr/local/bin}"
  sudo=sudo
  if [ "$(id -u)" = 0 ] || { [ -d "$install_dir" ] && [ -w "$install_dir" ]; }; then
    sudo=
  fi
  udev_sudo=sudo
  if [ "$(id -u)" = 0 ] || [ -w /etc/udev/rules.d ]; then
    udev_sudo=
  fi

  if [ "${NX_UNINSTALL:-0}" = 1 ]; then
    if [ -e "$install_dir/nx-connect" ]; then
      $sudo rm -f "$install_dir/nx-connect"
      echo "Removed $install_dir/nx-connect."
    else
      echo "Nothing to remove at $install_dir/nx-connect."
    fi
    if [ "$install_dir" = "/usr/local/bin" ] && [ -f /etc/udev/rules.d/70-nx-connect.rules ]; then
      $udev_sudo rm -f /etc/udev/rules.d/70-nx-connect.rules
      $udev_sudo udevadm control --reload-rules 2>/dev/null || true
      echo "Removed /etc/udev/rules.d/70-nx-connect.rules."
    fi
    echo "User backups (~/.local/state/nx-connect) and Wi-Fi config (~/.config/nx-connect) were left untouched."
    return 0
  fi

  case "$(uname -s) $(uname -m)" in
    "Linux x86_64") zip=nx-connect-linux.zip ;;
    Darwin*) zip=nx-connect-macos.zip ;;
    *) fail "there is no build for $(uname -s) $(uname -m)." ;;
  esac
  base="${NX_RELEASE_URL:-https://github.com/LevNt3/nx-connect/releases/latest/download}"
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT

  echo "Downloading $zip and SHA256SUMS..."
  curl -fsSL -o "$tmp/$zip" "$base/$zip"
  curl -fsSL -o "$tmp/SHA256SUMS" "$base/SHA256SUMS" || fail "SHA256SUMS is missing or unreachable at $base/SHA256SUMS; refusing unverified install."
  expected=$(awk -v f="$zip" '{sub(/\r$/, ""); sub(/^\*/, "", $2); if ($2 == f && $1 ~ /^[0-9a-fA-F]{64}$/) {print tolower($1); exit}}' "$tmp/SHA256SUMS")
  [ -n "$expected" ] || fail "SHA256SUMS does not list a valid SHA-256 for $zip."
  actual=$(sha256_file "$tmp/$zip" | tr 'A-F' 'a-f')
  [ "$actual" = "$expected" ] || fail "checksum mismatch for $zip (expected $expected, got $actual)."

  if command -v unzip >/dev/null; then unzip -q "$tmp/$zip" -d "$tmp"
  elif command -v python3 >/dev/null; then python3 -m zipfile -e "$tmp/$zip" "$tmp"
  else fail "install unzip, then try again."; fi
  chmod +x "$tmp/nx-connect"
  "$tmp/nx-connect" 2>&1 | grep usage: >/dev/null || fail "the app can't run on this computer. See the requirements in the README."

  [ -z "$sudo" ] || echo "Installing to $install_dir. You may be asked for your computer password."
  $sudo mkdir -p "$install_dir"
  staged="$install_dir/.nx-connect.tmp.$$"
  $sudo install -m 755 "$tmp/nx-connect" "$staged"
  $sudo mv -f "$staged" "$install_dir/nx-connect"
  if [ "$install_dir" = "/usr/local/bin" ] && [ -d /etc/udev/rules.d ] && [ -f "$tmp/70-nx-connect.rules" ]; then
    $udev_sudo install -m 644 "$tmp/70-nx-connect.rules" /etc/udev/rules.d/
    $udev_sudo udevadm control --reload-rules 2>/dev/null || true
  fi
  echo "Installed. If the Switch is already connected, replug it, then run: nx-connect status"
}

main
