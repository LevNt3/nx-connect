#!/usr/bin/env bash
# Offline clean-state install -> tampered-ZIP refusal -> upgrade -> uninstall test for install.sh.
# Runs completely rootless in a temporary directory with zero internet downloads.
set -euo pipefail

BIN="${1:-/tmp/nx-lan-target/release/nx-connect}"
[ -x "$BIN" ] || { echo "usage: $0 <path-to-nx-connect-binary>" >&2; exit 2; }
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP=$(mktemp -d -t nx-install-life-XXXXXX)
SERVER_PID=""
cleanup() {
  [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

case "$(uname -s) $(uname -m)" in
  "Linux x86_64") ZIP="nx-connect-linux.zip" ;;
  Darwin*) ZIP="nx-connect-macos.zip" ;;
  *) echo "unsupported host for install.sh test" >&2; exit 0 ;;
esac

mkdir -p "$TMP/dist1" "$TMP/dist2" "$TMP/bad" "$TMP/nosums" "$TMP/prefix"

# Build v1 and v2 mock bundles using a tiny wrapper script around the real binary so we can verify upgrades cleanly.
make_bundle() {
  local dir="$1" tag="$2"
  local stage="$TMP/stage-$tag"
  mkdir -p "$stage"
  cat > "$stage/nx-connect" <<EOF
#!/bin/sh
if [ "\${1:-}" = "--version" ]; then echo "nx-connect $tag"; exit 0; fi
exec "$BIN" "\$@"
EOF
  chmod +x "$stage/nx-connect"
  cp "$REPO_ROOT/packaging/70-nx-connect.rules" "$stage/"
  python3 - "$stage" "$dir/$ZIP" <<'PY'
import sys, zipfile
from pathlib import Path
src, out = Path(sys.argv[1]), Path(sys.argv[2])
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
    for name in ("nx-connect", "70-nx-connect.rules"):
        p = src / name
        zi = zipfile.ZipInfo(name)
        zi.external_attr = (p.stat().st_mode & 0xffff) << 16
        z.writestr(zi, p.read_bytes())
PY
  (cd "$dir" && sha256sum "$ZIP" > SHA256SUMS)
}

make_bundle "$TMP/dist1" "0.5.0-test1"
make_bundle "$TMP/dist2" "0.5.1-test2"
# Exercise binary-mode '*' prefix and CRLF line endings in SHA256SUMS on dist2.
python3 - "$TMP/dist2/SHA256SUMS" <<'PY'
import sys
p = sys.argv[1]
h, name = open(p).read().strip().split()
open(p, "wb").write(f"{h.upper()} *{name}\r\n".encode())
PY
cp "$TMP/dist2/$ZIP" "$TMP/bad/$ZIP"
printf '0000000000000000000000000000000000000000000000000000000000000000  %s\n' "$ZIP" > "$TMP/bad/SHA256SUMS"
cp "$TMP/dist2/$ZIP" "$TMP/nosums/$ZIP"

PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')
python3 -m http.server "$PORT" --bind 127.0.0.1 -d "$TMP" >/dev/null 2>&1 &
SERVER_PID=$!
python3 - "$PORT" <<'PY'
import socket, sys, time
port = int(sys.argv[1])
for _ in range(100):
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.1):
            sys.exit(0)
    except OSError:
        time.sleep(0.05)
sys.exit("local http.server did not start in time")
PY

echo "==> 1. Clean-state install (verifies SHA256SUMS)"
NX_INSTALL_DIR="$TMP/prefix" NX_RELEASE_URL="http://127.0.0.1:$PORT/dist1" sh "$REPO_ROOT/install.sh"
[ "$("$TMP/prefix/nx-connect" --version)" = "nx-connect 0.5.0-test1" ]
("$TMP/prefix/nx-connect" 2>&1 || true) | grep -q "usage:"

echo "==> 2. Tampered ZIP refused before modifying installed binary"
if NX_INSTALL_DIR="$TMP/prefix" NX_RELEASE_URL="http://127.0.0.1:$PORT/bad" sh "$REPO_ROOT/install.sh" 2>"$TMP/bad.err"; then
  echo "FAIL: tampered ZIP was not rejected!" >&2
  exit 1
fi
grep -q "checksum mismatch" "$TMP/bad.err"
[ "$("$TMP/prefix/nx-connect" --version)" = "nx-connect 0.5.0-test1" ]

echo "==> 2b. Missing SHA256SUMS fails closed before modifying installed binary"
if NX_INSTALL_DIR="$TMP/prefix" NX_RELEASE_URL="http://127.0.0.1:$PORT/nosums" sh "$REPO_ROOT/install.sh" 2>"$TMP/nosums.err"; then
  echo "FAIL: missing SHA256SUMS was not rejected!" >&2
  exit 1
fi
grep -q "SHA256SUMS is missing" "$TMP/nosums.err"
[ "$("$TMP/prefix/nx-connect" --version)" = "nx-connect 0.5.0-test1" ]

echo "==> 3. In-place upgrade to new version (also verifies uppercase + '*'/CRLF SHA256SUMS)"
NX_INSTALL_DIR="$TMP/prefix" NX_RELEASE_URL="http://127.0.0.1:$PORT/dist2" sh "$REPO_ROOT/install.sh"
[ "$("$TMP/prefix/nx-connect" --version)" = "nx-connect 0.5.1-test2" ]

echo "==> 4. Clean uninstall (leaves zero stray files in install dir)"
NX_INSTALL_DIR="$TMP/prefix" NX_UNINSTALL=1 sh "$REPO_ROOT/install.sh"
[ ! -e "$TMP/prefix/nx-connect" ]
[ -z "$(ls -A "$TMP/prefix")" ]

echo "PASS: clean-state install, checksum rejection, upgrade, and uninstall succeeded"
