#!/usr/bin/env bash
# Unattended Wi-Fi LAN hardware verification for NX Connect while USB stays plugged in.
#
# Never prints or modifies /config/nx-connect/lan.ini or ~/.config/nx-connect/lan.json.
# Requires existing Wi-Fi LAN setup (run `nx-connect lan-setup ...` over USB beforehand).
# Operator/agent preflight: `foreground=home_or_system_dialog` and `home_ready=true` cannot
# distinguish `qlaunch`-internal error modals or the lock screen from clean HOME; verify a
# fresh USB `screenshot` visually before running with `--update`.
# Sleep/wake recovery requires pressing POWER manually and is intentionally NOT run here.
#
# Usage:
#   ./packaging/hw-lan-verify.sh [--bin PATH] [--old-bin PATH] [--update EXEFS.NSP] [--rollback-on-fail]
#
# Budget: ~4-5 minutes; 1 emuMMC restart with --update (+1 restart only if --rollback-on-fail triggers).
set -euo pipefail
set +x

BIN="./target/release/nx-connect"
OLD_BIN=""
UPDATE_NSP=""
ROLLBACK_ON_FAIL=0

while [ $# -gt 0 ]; do
  case "$1" in
    --bin) BIN="$2"; shift 2 ;;
    --old-bin) OLD_BIN="$2"; shift 2 ;;
    --update) UPDATE_NSP="$2"; shift 2 ;;
    --rollback-on-fail) ROLLBACK_ON_FAIL=1; shift ;;
    -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

[ -x "$BIN" ] || { echo "FAIL: host binary not executable: $BIN" >&2; exit 2; }
if [ -n "$OLD_BIN" ] && [ ! -x "$OLD_BIN" ]; then
  echo "FAIL: --old-bin not executable: $OLD_BIN" >&2; exit 2
fi
if [ -n "$UPDATE_NSP" ] && [ ! -f "$UPDATE_NSP" ]; then
  echo "FAIL: --update file not found: $UPDATE_NSP" >&2; exit 2
fi

LAN_JSON="${HOME}/.config/nx-connect/lan.json"
[ -f "$LAN_JSON" ] || { echo "FAIL: $LAN_JSON not found; run lan-setup over USB first (this script will not modify credentials)" >&2; exit 5; }

TMP=$(mktemp -d -t nx-hw-lan-XXXXXX)
SD_DIR="/switch/nx-lancheck-$(date -u +%Y%m%d%H%M%S)-$$"
CREATED_DIR=0
CREATED_FILES=()
BACKUP_NSP=""
UPDATED=0
REBOOTED_TO_NEW=0
REBOOTS=0
START_TS=$(date +%s)

# Preserve caller NX_ALLOW_DIR and NX_LIMIT_RATE; fail closed if NX_ALLOW_DIR conflicts with this run.
if [ -n "${NX_ALLOW_DIR:-}" ]; then
  allow_norm=$(printf '%s' "$NX_ALLOW_DIR" | sed 's:/*$::')
  [ -n "$allow_norm" ] || allow_norm="/"
  if [ -n "$UPDATE_NSP" ]; then
    echo "FAIL: NX_ALLOW_DIR ($NX_ALLOW_DIR) is set; refusing --update rather than overriding caller write restrictions." >&2
    exit 5
  fi
  allow_lc=$(printf '%s' "$allow_norm" | tr 'A-Z' 'a-z')
  if [ "$allow_lc" != "/" ] && [ "$allow_lc" != "/switch" ]; then
    echo "FAIL: NX_ALLOW_DIR ($NX_ALLOW_DIR) does not permit disposable folder $SD_DIR; refusing without overriding caller write restrictions." >&2
    exit 5
  fi
fi

run_usb() { NX_TRANSPORT=usb "$BIN" "$@"; }
run_lan() { NX_TRANSPORT=lan "$BIN" "$@"; }
sha256_local() { sha256sum "$1" | awk '{print $1}'; }
json_get() {
  python3 -c '
import json, sys
d = json.load(sys.stdin)
v = d
for k in sys.argv[1].split("."):
    if isinstance(v, dict):
        v = v.get(k)
    elif isinstance(v, list):
        v = v[int(k)]
    else:
        v = None
print(json.dumps(v) if isinstance(v, (dict, list)) else ("true" if v is True else "false" if v is False else "" if v is None else v))
' "$1"
}

expect_exit() {
  local want="$1"; shift
  set +e
  "$@" >/dev/null 2>&1
  local got=$?
  set -e
  if [ "$got" -ne "$want" ]; then
    echo "FAIL: expected exit $want, got $got for: $*" >&2
    exit 1
  fi
}

cleanup_sd() {
  if [ "$CREATED_DIR" -eq 1 ]; then
    echo "==> Cleaning up disposable SD files: $SD_DIR"
    local i
    for ((i=${#CREATED_FILES[@]}-1; i>=0; i--)); do
      run_lan rm --yes "${CREATED_FILES[$i]}" >/dev/null 2>&1 || run_usb rm --yes "${CREATED_FILES[$i]}" >/dev/null 2>&1 || true
    done
    run_lan rm --yes "$SD_DIR" >/dev/null 2>&1 || run_usb rm --yes "$SD_DIR" >/dev/null 2>&1 || true
    CREATED_DIR=0
  fi
}

cleanup() {
  local rc=$?
  set +e
  cleanup_sd
  if [ "$rc" -ne 0 ] && [ "$UPDATED" -eq 1 ] && [ -n "$BACKUP_NSP" ] && [ -f "$BACKUP_NSP" ]; then
    if [ "$ROLLBACK_ON_FAIL" -eq 1 ]; then
      echo "==> FAIL triggered --rollback-on-fail: restoring backed-up module over USB" >&2
      local rb_ok=0 rb_sha="" rb_out="" rb_build=""
      if run_usb update "$BACKUP_NSP" >/dev/null 2>&1; then
        rb_out=$(run_usb hash /atmosphere/contents/420000004e584301/exefs.nsp 2>/dev/null || true)
        [ -n "$rb_out" ] && rb_sha=$(printf '%s' "$rb_out" | json_get sha256 2>/dev/null || true)
        if [ "$rb_sha" = "$OLD_SD_SHA" ]; then
          if [ "$REBOOTED_TO_NEW" -eq 0 ]; then
            rb_ok=1
            echo "    pre-reboot rollback completed (0 reboots); SD exefs.nsp restored to $OLD_SD_SHA" >&2
          else
            REBOOTS=$((REBOOTS + 1))
            if run_usb reboot --yes >/dev/null 2>&1; then
              rb_out=$(run_usb build-id 2>/dev/null || true)
              [ -n "$rb_out" ] && rb_build=$(printf '%s' "$rb_out" | json_get build 2>/dev/null || true)
              if [ "$rb_build" = "$OLD_BUILD" ]; then
                rb_ok=1
                echo "    rollback completed; running build verified: $rb_build" >&2
              fi
            fi
          fi
        fi
      fi
      if [ "$rb_ok" -ne 1 ]; then
        echo "    automatic rollback failed! Restore manually via Hekate UMS: $BACKUP_NSP -> /atmosphere/contents/420000004e584301/exefs.nsp" >&2
      fi
    else
      echo "Rollback command (online): NX_TRANSPORT=usb $BIN update $BACKUP_NSP && NX_TRANSPORT=usb $BIN reboot --yes" >&2
      echo "Rollback (Hekate UMS):     copy $BACKUP_NSP to /atmosphere/contents/420000004e584301/exefs.nsp" >&2
    fi
  fi
  rm -rf "$TMP"
  if [ "$rc" -eq 0 ]; then
    local dt=$(( $(date +%s) - START_TS ))
    echo "PASS: all Wi-Fi LAN hardware checks succeeded in ${dt}s (reboots: $REBOOTS)"
  else
    echo "FAIL: Wi-Fi LAN hardware verification failed (exit $rc, reboots: $REBOOTS)" >&2
  fi
  exit "$rc"
}
trap cleanup EXIT

echo "==> Checking host binary: $BIN"
"$BIN" --version

echo "==> Preflight over USB (idle HOME, no game, existing Wi-Fi LAN config)"
ST_USB=$(run_usb status)
[ "$(printf '%s' "$ST_USB" | json_get connected)" = "true" ] || { echo "FAIL: Switch not connected over USB" >&2; exit 3; }
RUNNING_TID=$(printf '%s' "$ST_USB" | json_get running_title_id)
[ "$RUNNING_TID" = "none" ] || { echo "FAIL: refusing to run without idle HOME confirmation (running_title_id=${RUNNING_TID:-absent})" >&2; exit 5; }
HOME_READY=$(printf '%s' "$ST_USB" | json_get home_ready)
[ "$HOME_READY" = "true" ] || { echo "FAIL: refusing to run without positive home_ready=true (got ${HOME_READY:-absent})" >&2; exit 5; }
FG_USB=$(printf '%s' "$ST_USB" | json_get foreground)
if [ -n "$FG_USB" ] && [ "$FG_USB" != "home_or_system_dialog" ]; then
  echo "FAIL: refusing to run while foreground=$FG_USB (expected home_or_system_dialog)" >&2
  exit 5
fi
echo "    idle HOME gate OK (home_ready=true, foreground=${FG_USB:-protocol-11}; confirm no qlaunch modal/lock screen via screenshot)"
BAT=$(printf '%s' "$ST_USB" | json_get battery_percent)
[ -n "$BAT" ] && [ "$BAT" -ge 20 ] || { echo "FAIL: battery too low ($BAT%)" >&2; exit 5; }
OLD_BUILD_JSON=$(run_usb build-id)
OLD_BUILD=$(printf '%s' "$OLD_BUILD_JSON" | json_get build)
OLD_SD_HASH_JSON=$(run_usb hash /atmosphere/contents/420000004e584301/exefs.nsp)
OLD_SD_SHA=$(printf '%s' "$OLD_SD_HASH_JSON" | json_get sha256)
echo "    USB OK: build=$OLD_BUILD exefs_sha256=$OLD_SD_SHA battery=${BAT}%"

LAN_INFO=$(run_usb lan-status)
[ "$(printf '%s' "$LAN_INFO" | json_get enabled)" = "true" ] || { echo "FAIL: Switch LAN is not enabled in /config/nx-connect/lan.ini" >&2; exit 5; }
[ "$(printf '%s' "$LAN_INFO" | json_get listening)" = "true" ] || { echo "FAIL: Switch LAN is not listening (connect Switch to trusted Wi-Fi first)" >&2; exit 5; }
SWITCH_IP=$(printf '%s' "$LAN_INFO" | json_get switch_ip)
SWITCH_PORT=$(printf '%s' "$LAN_INFO" | json_get port)
[ -n "$SWITCH_IP" ] || { echo "FAIL: Switch has no Wi-Fi IP" >&2; exit 5; }
LINK_STATE=$(printf '%s' "$LAN_INFO" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("link_state",""))')
NET_MATCH=$(printf '%s' "$LAN_INFO" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("network_match",""))')
[ "$LINK_STATE" != "down" ] || { echo "FAIL: Switch Wi-Fi link_state is down (check Switch Wi-Fi)" >&2; exit 3; }
[ "$NET_MATCH" != "different" ] || { echo "FAIL: Switch and laptop are on DIFFERENT Wi-Fi networks (network_match=different); put both on the same non-isolated LAN before updating" >&2; exit 3; }
echo "    Switch LAN OK: ${SWITCH_IP}:${SWITCH_PORT} (link=${LINK_STATE:-legacy} network_match=${NET_MATCH:-legacy}, lan.ini untouched)"

echo "==> Checking network reachability to ${SWITCH_IP}:${SWITCH_PORT} BEFORE any update or restart"
python3 - "$SWITCH_IP" "$SWITCH_PORT" <<'PY'
import socket, sys
ip, port = sys.argv[1], int(sys.argv[2])
try:
    s = socket.create_connection((ip, port), timeout=2.5)
    s.close()
    print(f"    TCP reachability OK: {ip}:{port}")
except OSError as e:
    print(f"FAIL: cannot reach Switch at {ip}:{port} over the network before update ({e}).", file=sys.stderr)
    print("      Check that laptop and Switch are on the same non-isolated Wi-Fi network (not a guest network / AP client isolation). Stopping with 0 updates and 0 restarts.", file=sys.stderr)
    sys.exit(3)
PY

if [ -n "$UPDATE_NSP" ]; then
  WANT_NSP_SHA=$(sha256_local "$UPDATE_NSP")
  echo "==> Updating Switch module over USB (SHA-256 $WANT_NSP_SHA)"
  UPD=$(run_usb update "$UPDATE_NSP")
  BACKUP_NSP=$(printf '%s' "$UPD" | json_get backup)
  NEW_BUILD=$(printf '%s' "$UPD" | json_get installed)
  [ -n "$BACKUP_NSP" ] && [ -f "$BACKUP_NSP" ] || { echo "FAIL: missing backup after update" >&2; exit 1; }
  [ "$(sha256_local "$BACKUP_NSP")" = "$OLD_SD_SHA" ] || { echo "FAIL: backup SHA-256 mismatch!" >&2; exit 1; }
  # Mark updated before verifying SD readback so a mismatched write is rolled back without rebooting.
  UPDATED=1
  WRITTEN_JSON=$(run_usb hash /atmosphere/contents/420000004e584301/exefs.nsp)
  [ "$(printf '%s' "$WRITTEN_JSON" | json_get sha256)" = "$WANT_NSP_SHA" ] || { echo "FAIL: written exefs.nsp SHA-256 mismatch!" >&2; exit 1; }
  echo "    backup verified: $BACKUP_NSP"

  echo "==> Rebooting Switch once into Atmosphere PKG3 emuMMC"
  REBOOTS=$((REBOOTS + 1))
  REBOOTED_TO_NEW=1
  REB=$(run_usb reboot --yes)
  [ "$(printf '%s' "$REB" | json_get reconnected)" = "true" ] || { echo "FAIL: reboot did not reconnect" >&2; exit 1; }
  [ "$(printf '%s' "$REB" | json_get running)" = "$NEW_BUILD" ] || { echo "FAIL: running build mismatch after reboot" >&2; exit 1; }
  run_usb wait --timeout 60 --settle 2 >/dev/null
  CUR_BUILD_JSON=$(run_usb build-id)
  [ "$(printf '%s' "$CUR_BUILD_JSON" | json_get build)" = "$NEW_BUILD" ] || { echo "FAIL: post-wait build-id mismatch" >&2; exit 1; }
  echo "    running build verified: $NEW_BUILD"

  echo "==> Waiting for Switch LAN listener after reboot"
  for _ in $(seq 1 30); do
    LAN_INFO=$(run_usb lan-status)
    if [ "$(printf '%s' "$LAN_INFO" | json_get listening)" = "true" ]; then
      SWITCH_IP=$(printf '%s' "$LAN_INFO" | json_get switch_ip)
      SWITCH_PORT=$(printf '%s' "$LAN_INFO" | json_get port)
      break
    fi
    sleep 1
  done
  [ "$(printf '%s' "$LAN_INFO" | json_get listening)" = "true" ] || { echo "FAIL: LAN listener did not come up after reboot" >&2; exit 1; }
  echo "    LAN listening at ${SWITCH_IP}:${SWITCH_PORT}"
fi

echo "==> Checking UDP discovery + status over Wi-Fi (NX_TRANSPORT=lan, USB stays plugged in)"
ST_LAN=$(run_lan status)
[ "$(printf '%s' "$ST_LAN" | json_get connected)" = "true" ] || { echo "FAIL: LAN status not connected" >&2; exit 1; }
[ "$(printf '%s' "$ST_LAN" | json_get transport)" = "lan" ] || { echo "FAIL: expected transport=lan" >&2; exit 1; }
[ "$(printf '%s' "$ST_LAN" | json_get running_title_id)" = "none" ] || { echo "FAIL: unexpected running title" >&2; exit 1; }
echo "    LAN status OK: address=$(printf '%s' "$ST_LAN" | json_get address) fg=$(printf '%s' "$ST_LAN" | json_get foreground)"

echo "==> Verifying USB-first selection when NX_TRANSPORT is unset"
ST_AUTO=$("$BIN" status)
[ "$(printf '%s' "$ST_AUTO" | json_get transport)" = "usb" ] || { echo "FAIL: expected USB-first transport=usb" >&2; exit 1; }

echo "==> Checking LAN security: /config/nx-connect/lan.ini must be refused (exit 5)"
expect_exit 5 run_lan pull /config/nx-connect/lan.ini "$TMP/should-not-exist.ini"
[ ! -e "$TMP/should-not-exist.ini" ] || { echo "FAIL: lan.ini was pulled over LAN!" >&2; exit 1; }
expect_exit 5 run_lan hash /config/nx-connect/lan.ini
expect_exit 5 run_lan rm --yes /config/nx-connect/lan.ini
expect_exit 5 run_lan ls /config/nx-connect

echo "==> Checking authenticated-only preemption & unauth flood resistance over Wi-Fi (token never printed)"
python3 - "$SWITCH_IP" "$SWITCH_PORT" "$LAN_JSON" "$BIN" <<'PY'
import json, os, socket, subprocess, sys, threading, time
ip, port, cfg_path, bin_path = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4]
token = json.loads(open(cfg_path).read())["token"]  # Never logged or printed.

# 1. Wrong-token connect gets 401.
c0 = socket.create_connection((ip, port), timeout=5.0)
c0.settimeout(5.0)
c0.sendall(f"POST /session HTTP/1.1\r\nHost: {ip}:{port}\r\nAuthorization: Bearer wrong-token-0123456789\r\nConnection: close\r\n\r\n".encode())
resp = c0.recv(256)
c0.close()
assert b" 401 " in resp, "expected 401 for wrong token"

# 2. Keep an authenticated idle session open while flooding 12 unauthenticated/slowloris connects.
s1 = socket.create_connection((ip, port), timeout=5.0)
s1.settimeout(5.0)
s1.sendall(f"POST /session HTTP/1.1\r\nHost: {ip}:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n".encode())
hdr = b""
while not hdr.endswith(b"\r\n\r\n"):
    b = s1.recv(1)
    assert b, "s1 handshake closed"
    hdr += b
assert b"200 OK" in hdr, "s1 handshake rejected"

stop = threading.Event()
def flood():
    slow = []
    try:
        for i in range(12):
            if stop.is_set():
                break
            try:
                c = socket.create_connection((ip, port), timeout=1.5)
                c.settimeout(0.5)
                if i % 4 == 0:
                    c.sendall(b"POST /session ")
                    slow.append(c)
                else:
                    c.sendall(f"POST /session HTTP/1.1\r\nHost: {ip}:{port}\r\nAuthorization: Bearer invalid-flood-{i:04d}\r\nConnection: close\r\n\r\n".encode())
                    try:
                        c.recv(128)
                    except OSError:
                        pass
                    c.close()
            except OSError:
                pass
            time.sleep(0.05)
    finally:
        for sc in slow:
            try:
                sc.close()
            except OSError:
                pass

ft = threading.Thread(target=flood, daemon=True)
ft.start()
for seq in range(4):
    time.sleep(0.2)
    probe = b"NXSTAT01" + seq.to_bytes(8, "little")
    s1.sendall((16).to_bytes(4, "little") + probe)
    rlen_b = b""
    while len(rlen_b) < 4:
        ch = s1.recv(4 - len(rlen_b))
        assert ch, f"s1 dropped during unauth flood at seq={seq}"
        rlen_b += ch
    assert int.from_bytes(rlen_b, "little") == 24
    rep = b""
    while len(rep) < 24:
        ch = s1.recv(24 - len(rep))
        assert ch, f"s1 truncated at seq={seq}"
        rep += ch
    assert rep[:16] == probe
stop.set()
ft.join(timeout=3)

# 3. Authenticated CLI client preempts idle s1 cleanly.
env = os.environ.copy()
env["NX_TRANSPORT"] = "lan"
r = subprocess.run([bin_path, "status"], env=env, capture_output=True, text=True, timeout=10)
s1.close()
assert r.returncode == 0 and json.loads(r.stdout)["transport"] == "lan", f"auth preemption failed: {r.stderr}"
print("    unauth flood resistance & authenticated preemption OK")
PY

echo "==> Creating disposable SD directory over LAN: $SD_DIR"
run_lan mkdir "$SD_DIR" >/dev/null
CREATED_DIR=1

echo "==> Testing LAN push/hash/pull integrity (0B, 64B, 512B, 64KiB, 8MiB)"
for sz in 0 64 512 65536 $((8 * 1024 * 1024)); do
  f="$TMP/lan_${sz}.bin"
  sd="$SD_DIR/lan_${sz}.bin"
  if [ "$sz" -eq 0 ]; then : > "$f"; else head -c "$sz" /dev/urandom > "$f"; fi
  want=$(sha256_local "$f")
  push_rc=0
  push_out=$(run_lan push "$f" "$sd") || push_rc=$?
  # Register only on success or ambiguous disconnect (3); never delete a pre-existing file on collision/refusal (5).
  if [ "$push_rc" -eq 0 ] || [ "$push_rc" -eq 3 ]; then
    CREATED_FILES+=("$sd")
  fi
  [ "$push_rc" -eq 0 ] || exit "$push_rc"
  [ "$(printf '%s' "$push_out" | json_get sha256)" = "$want" ] || { echo "FAIL: LAN push sha mismatch ($sz)" >&2; exit 1; }
  hash_out=$(run_lan hash "$sd")
  [ "$(printf '%s' "$hash_out" | json_get sha256)" = "$want" ] || { echo "FAIL: LAN hash mismatch ($sz)" >&2; exit 1; }
  run_lan pull "$sd" "$TMP/pull_${sz}.bin" >/dev/null
  cmp -s "$f" "$TMP/pull_${sz}.bin" || { echo "FAIL: LAN pull mismatch ($sz)" >&2; exit 1; }
  run_lan rm --yes "$sd" >/dev/null
  unset 'CREATED_FILES[${#CREATED_FILES[@]}-1]'
done

echo "==> Testing paced LAN transfer (--limit-rate 256K, 128 KiB)"
head -c $((128 * 1024)) /dev/urandom > "$TMP/paced.bin"
want_p=$(sha256_local "$TMP/paced.bin")
paced_rc=0
run_lan push --limit-rate 256K "$TMP/paced.bin" "$SD_DIR/paced.bin" >/dev/null || paced_rc=$?
if [ "$paced_rc" -eq 0 ] || [ "$paced_rc" -eq 3 ]; then
  CREATED_FILES+=("$SD_DIR/paced.bin")
fi
[ "$paced_rc" -eq 0 ] || exit "$paced_rc"
paced_hash=$(run_lan hash "$SD_DIR/paced.bin")
[ "$(printf '%s' "$paced_hash" | json_get sha256)" = "$want_p" ] || { echo "FAIL: paced LAN hash mismatch" >&2; exit 1; }
run_lan rm --yes "$SD_DIR/paced.bin" >/dev/null
unset 'CREATED_FILES[${#CREATED_FILES[@]}-1]'

echo "==> Testing guarded replace & 2-file replace-set over LAN"
printf 'lan-a1-%s\n' "$$" > "$TMP/a1.bin"
printf 'lan-a2-%s\n' "$$" > "$TMP/a2.bin"
printf 'lan-b1-%s\n' "$$" > "$TMP/b1.bin"
printf 'lan-b2-%s\n' "$$" > "$TMP/b2.bin"
a_rc=0
run_lan push "$TMP/a1.bin" "$SD_DIR/a.bin" >/dev/null || a_rc=$?
if [ "$a_rc" -eq 0 ] || [ "$a_rc" -eq 3 ]; then CREATED_FILES+=("$SD_DIR/a.bin"); fi
[ "$a_rc" -eq 0 ] || exit "$a_rc"
b_rc=0
run_lan push "$TMP/b1.bin" "$SD_DIR/b.bin" >/dev/null || b_rc=$?
if [ "$b_rc" -eq 0 ] || [ "$b_rc" -eq 3 ]; then CREATED_FILES+=("$SD_DIR/b.bin"); fi
[ "$b_rc" -eq 0 ] || exit "$b_rc"
rs_rc=0
run_lan replace-set --yes \
  --file "$TMP/a2.bin" "$SD_DIR/a.bin" --expect-sha256 "$(sha256_local "$TMP/a1.bin")" --sd-backup "$SD_DIR/a.bak" \
  --file "$TMP/b2.bin" "$SD_DIR/b.bin" --expect-sha256 "$(sha256_local "$TMP/b1.bin")" --sd-backup "$SD_DIR/b.bak" >/dev/null || rs_rc=$?
if [ "$rs_rc" -eq 0 ] || [ "$rs_rc" -eq 3 ]; then
  CREATED_FILES+=("$SD_DIR/a.bak" "$SD_DIR/b.bak")
fi
[ "$rs_rc" -eq 0 ] || exit "$rs_rc"
ha_out=$(run_lan hash "$SD_DIR/a.bin")
hb_out=$(run_lan hash "$SD_DIR/b.bin")
[ "$(printf '%s' "$ha_out" | json_get sha256)" = "$(sha256_local "$TMP/a2.bin")" ] || { echo "FAIL: replace-set a.bin mismatch" >&2; exit 1; }
[ "$(printf '%s' "$hb_out" | json_get sha256)" = "$(sha256_local "$TMP/b2.bin")" ] || { echo "FAIL: replace-set b.bin mismatch" >&2; exit 1; }

if [ -n "$OLD_BIN" ]; then
  echo "==> Checking older host compatibility over LAN & USB: $OLD_BIN"
  old_lan=$(NX_TRANSPORT=lan "$OLD_BIN" status)
  old_usb=$(NX_TRANSPORT=usb "$OLD_BIN" status)
  [ "$(printf '%s' "$old_lan" | json_get transport)" = "lan" ] || { echo "FAIL: old host LAN status failed" >&2; exit 1; }
  [ "$(printf '%s' "$old_usb" | json_get transport)" = "usb" ] || { echo "FAIL: old host USB status failed" >&2; exit 1; }
fi

cleanup_sd
expect_exit 4 run_lan ls "$SD_DIR"
