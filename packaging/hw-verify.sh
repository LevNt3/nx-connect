#!/usr/bin/env bash
# Unattended hardware verification for NX Connect release candidates (protocol 11+).
#
# Touches ONLY a unique disposable SD folder (/switch/nx-hwcheck-<ts>-<pid>) and a
# temporary host directory, and cleans up both on exit. Never touches games or saves.
#
# Runtime & Switch restarts:
#   Default (no flags):         ~20-30 s, 0 restarts (checks running USB module).
#   With --reboot:              ~70-90 s, 1 Atmosphere PKG3 emuMMC restart.
#   With --update <exefs.nsp>:  ~75-95 s, 1 Atmosphere PKG3 emuMMC restart (backs up old module first).
#
# Usage:
#   packaging/hw-verify.sh [--bin PATH] [--old-bin PATH] [--reboot] [--update EXEFS.NSP] [--allow-lan]
set -euo pipefail

BIN="${NX_CONNECT_BIN:-nx-connect}"
OLD_BIN=""
DO_REBOOT=0
UPDATE_NSP=""
ALLOW_LAN=0

usage() {
  sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'
  exit 0
}

while [ $# -gt 0 ]; do
  case "$1" in
    --bin)       BIN="$2"; shift 2 ;;
    --old-bin)   OLD_BIN="$2"; shift 2 ;;
    --reboot)    DO_REBOOT=1; shift ;;
    --update)    UPDATE_NSP="$2"; DO_REBOOT=1; shift 2 ;;
    --allow-lan) ALLOW_LAN=1; shift ;;
    -h|--help)   usage ;;
    *)           echo "Unknown option: $1" >&2; exit 2 ;;
  esac
done

if [ "$ALLOW_LAN" -eq 0 ]; then
  export NX_TRANSPORT=usb
fi

START_TS=$(date +%s)
TMP=$(mktemp -d "${TMPDIR:-/tmp}/nx-hwcheck.XXXXXX")
SD_DIR="/switch/nx-hwcheck-$(date -u +%Y%m%d%H%M%S)-$$"
CREATED_FILES=()
CREATED_DIR=0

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

run_nx() { "$BIN" "$@"; }

expect_exit() {
  local want="$1"; shift
  local rc=0
  "$@" >/dev/null 2>&1 || rc=$?
  if [ "$rc" -ne "$want" ]; then
    echo "FAIL: expected exit $want, got $rc for: $*" >&2
    exit 1
  fi
}

json_get() {
  python3 -c 'import json,sys; d=json.load(sys.stdin); cur=d
for k in sys.argv[1].split("."):
    cur = cur[int(k)] if isinstance(cur, list) else cur.get(k)
print("" if cur is None else ("true" if cur is True else ("false" if cur is False else cur)))' "$1"
}

cleanup() {
  set +e
  if [ "$CREATED_DIR" -eq 1 ]; then
    for ((i=${#CREATED_FILES[@]}-1; i>=0; i--)); do
      run_nx rm --yes "${CREATED_FILES[$i]}" >/dev/null 2>&1 || true
    done
    run_nx rm --yes "$SD_DIR" >/dev/null 2>&1 || true
  fi
  rm -rf "$TMP"
}
trap cleanup EXIT

sha256_local() { sha256sum "$1" | awk '{print $1}'; }

echo "==> Checking host binary: $BIN"
VER=$(run_nx --version)
echo "    $VER"

echo "==> Preflight status check (idle HOME, no game running)"
ST=$(run_nx status)
echo "    $ST"
[ "$(printf '%s' "$ST" | json_get connected)" = "true" ] || { echo "FAIL: Switch not connected" >&2; exit 3; }
if [ "$ALLOW_LAN" -eq 0 ]; then
  [ "$(printf '%s' "$ST" | json_get transport)" = "usb" ] || { echo "FAIL: expected USB transport" >&2; exit 1; }
fi
TITLE=$(printf '%s' "$ST" | json_get running_title_id)
if [ "$TITLE" != "none" ]; then
  echo "FAIL: refusing to run without idle HOME confirmation (running_title_id=${TITLE:-absent})" >&2
  exit 5
fi
HOME_READY=$(printf '%s' "$ST" | json_get home_ready)
if [ "$HOME_READY" != "true" ]; then
  echo "FAIL: refusing to run without positive home_ready=true (got ${HOME_READY:-absent})" >&2
  exit 5
fi
FG=$(printf '%s' "$ST" | json_get foreground)
if [ -n "$FG" ] && [ "$FG" != "home_or_system_dialog" ]; then
  echo "FAIL: refusing to run while foreground=$FG (expected home_or_system_dialog)" >&2
  exit 5
fi

# Verify optional update + single emuMMC reboot before protocol-11 checks.
EXPECTED_BUILD=""
if [ -n "$UPDATE_NSP" ]; then
  [ -f "$UPDATE_NSP" ] || { echo "FAIL: update package not found: $UPDATE_NSP" >&2; exit 4; }
  OLD_SD_HASH_JSON=$(run_nx hash /atmosphere/contents/420000004e584301/exefs.nsp)
  OLD_SD_SHA=$(printf '%s' "$OLD_SD_HASH_JSON" | json_get sha256)
  WANT_NSP_SHA=$(sha256_local "$UPDATE_NSP")
  echo "==> Updating Switch module (backs up current exefs.nsp first)"
  UPD=$(run_nx update "$UPDATE_NSP")
  echo "    $UPD"
  BACKUP_NSP=$(printf '%s' "$UPD" | json_get backup)
  [ -n "$BACKUP_NSP" ] && [ -f "$BACKUP_NSP" ] || { echo "FAIL: missing backup after update" >&2; exit 1; }
  [ "$(sha256_local "$BACKUP_NSP")" = "$OLD_SD_SHA" ] || { echo "FAIL: backup SHA-256 mismatch!" >&2; exit 1; }
  WRITTEN_JSON=$(run_nx hash /atmosphere/contents/420000004e584301/exefs.nsp)
  [ "$(printf '%s' "$WRITTEN_JSON" | json_get sha256)" = "$WANT_NSP_SHA" ] || { echo "FAIL: written exefs.nsp SHA-256 mismatch (refusing to reboot)" >&2; exit 1; }
  EXPECTED_BUILD=$(printf '%s' "$UPD" | json_get installed)
  if [ -z "$EXPECTED_BUILD" ]; then
    EXPECTED_BUILD=$(printf '%s' "$UPD" | json_get build)
  fi
fi

if [ "$DO_REBOOT" -eq 1 ]; then
  echo "==> Rebooting Switch once into Atmosphere PKG3 emuMMC (expect ~45-60 s)"
  REB=$(run_nx reboot --yes)
  echo "    $REB"
  [ "$(printf '%s' "$REB" | json_get reconnected)" = "true" ] || { echo "FAIL: reboot did not reconnect" >&2; exit 1; }
  echo "==> Waiting for settled post-boot connection"
  WAIT_ST=$(run_nx wait --timeout 90 --settle 2)
  echo "    $WAIT_ST"
  [ "$(printf '%s' "$WAIT_ST" | json_get connected)" = "true" ] || { echo "FAIL: wait did not report connected" >&2; exit 3; }
  if [ -n "$EXPECTED_BUILD" ]; then
    CUR_BUILD_JSON=$(run_nx build-id)
    CUR_BUILD=$(printf '%s' "$CUR_BUILD_JSON" | json_get build)
    [ "$CUR_BUILD" = "$EXPECTED_BUILD" ] || { echo "FAIL: build-id $CUR_BUILD != expected $EXPECTED_BUILD" >&2; exit 1; }
    echo "    build-id verified: $CUR_BUILD"
  fi
  echo "==> Verifying reconnect-safe unlock --yes --wait"
  UNL=$(run_nx unlock --yes --wait --timeout 30)
  echo "    $UNL"
  [ "$(printf '%s' "$UNL" | json_get home_verified)" = "true" ] || { echo "FAIL: HOME not verified after unlock" >&2; exit 1; }
  ST=$(run_nx status)
fi

echo "==> Verifying protocol 11 capabilities and free space"
for cap in file_hash sys_info replace_set; do
  [ "$(printf '%s' "$ST" | json_get "$cap")" = "true" ] || { echo "FAIL: module missing $cap (update module first)" >&2; exit 5; }
done
FREE_BYTES=$(printf '%s' "$ST" | json_get sd_free_bytes)
[ -n "$FREE_BYTES" ] && [ "$FREE_BYTES" -gt $((64 * 1024 * 1024)) ] || { echo "FAIL: <64 MiB free on SD ($FREE_BYTES)" >&2; exit 1; }

if [ "$(printf '%s' "$ST" | json_get extended_status)" = "true" ]; then
  echo "==> Verifying protocol 12 extended status (clocks, temps, charging, foreground) & close refusals"
  python3 - "$ST" <<'PY'
import json, sys
st = json.loads(sys.argv[1])
assert st.get("foreground") == "home_or_system_dialog", f"expected foreground=home_or_system_dialog on idle HOME, got {st.get('foreground')!r}"
assert isinstance(st.get("charging"), bool) and st.get("charger_type") in ("none", "usb", "official", "unsupported"), st
for k in ("cpu_mhz", "gpu_mhz", "mem_mhz"):
    assert isinstance(st.get(k), (int, float)) and st[k] > 0, f"missing/invalid {k}: {st.get(k)!r}"
for k in ("soc_temp_c", "pcb_temp_c"):
    if k in st:
        assert 5.0 <= st[k] <= 95.0, f"out-of-range {k}: {st[k]!r}"
print(f"    clocks: CPU={st['cpu_mhz']} GPU={st['gpu_mhz']} MEM={st['mem_mhz']} MHz; temps: SoC={st.get('soc_temp_c')} PCB={st.get('pcb_temp_c')} C; charging={st['charging']} ({st['charger_type']}); fg={st['foreground']}")
PY
  expect_exit 5 run_nx close --title 0100CD801CE5E000
  expect_exit 2 run_nx close --yes --title not-hex
  expect_exit 5 run_nx close --yes --title 0100CD801CE5E000
fi

if [ "$ALLOW_LAN" -eq 0 ]; then
  echo "==> Taking HOME screenshot"
  run_nx screenshot "$TMP/home.jpg"
  python3 -c 'import sys; b=open(sys.argv[1],"rb").read(); assert b[:2]==b"\xff\xd8" and b[-2:]==b"\xff\xd9" and len(b)>4096' "$TMP/home.jpg"
fi

echo "==> Creating disposable SD directory: $SD_DIR"
run_nx mkdir "$SD_DIR" >/dev/null
CREATED_DIR=1

echo "==> Testing USB bulk & control packet boundaries (0, 63, 64, 65, 511, 512, 513, 16K, 256K, 256K+1)"
for sz in 0 63 64 65 511 512 513 16384 262144 262145; do
  f="$TMP/b_${sz}.bin"
  sd="$SD_DIR/b_${sz}.bin"
  if [ "$sz" -eq 0 ]; then : > "$f"; else head -c "$sz" /dev/urandom > "$f"; fi
  want=$(sha256_local "$f")
  push_rc=0
  push_out=$(run_nx push "$f" "$sd") || push_rc=$?
  if [ "$push_rc" -eq 0 ] || [ "$push_rc" -eq 3 ]; then CREATED_FILES+=("$sd"); fi
  [ "$push_rc" -eq 0 ] || exit "$push_rc"
  [ "$(printf '%s' "$push_out" | json_get sha256)" = "$want" ] || { echo "FAIL: push sha mismatch for size $sz" >&2; exit 1; }
  hash_out=$(run_nx hash "$sd")
  [ "$(printf '%s' "$hash_out" | json_get sha256)" = "$want" ] || { echo "FAIL: sd hash mismatch for size $sz" >&2; exit 1; }
  [ "$(printf '%s' "$hash_out" | json_get bytes)" = "$sz" ] || { echo "FAIL: sd size mismatch for size $sz" >&2; exit 1; }
  run_nx pull "$sd" "$TMP/pull_${sz}.bin" >/dev/null
  cmp -s "$f" "$TMP/pull_${sz}.bin" || { echo "FAIL: pull mismatch for size $sz" >&2; exit 1; }
  run_nx rm --yes "$sd" >/dev/null
  unset 'CREATED_FILES[${#CREATED_FILES[@]}-1]'
done

echo "==> Testing 64->65 byte padded control reply (ls) and wait timeout exit code (3)"
PAD_NAME="nx_pad_reply_boundary_test.bin" # 30 chars: 1+8+31=40 body -> 24+40=64 -> 65-byte padded reply
printf 'pad' > "$TMP/$PAD_NAME"
pad_rc=0
run_nx push "$TMP/$PAD_NAME" "$SD_DIR/$PAD_NAME" >/dev/null || pad_rc=$?
if [ "$pad_rc" -eq 0 ] || [ "$pad_rc" -eq 3 ]; then CREATED_FILES+=("$SD_DIR/$PAD_NAME"); fi
[ "$pad_rc" -eq 0 ] || exit "$pad_rc"
LS_PAD=$(run_nx ls "$SD_DIR")
python3 -c 'import json,sys; d=json.loads(sys.argv[1]); assert [e["name"] for e in d["entries"]]==[sys.argv[2]]' "$LS_PAD" "$PAD_NAME"
run_nx rm --yes "$SD_DIR/$PAD_NAME" >/dev/null
unset 'CREATED_FILES[${#CREATED_FILES[@]}-1]'
expect_exit 3 run_nx wait --timeout 1 --settle 5

echo "==> Testing paced transfer (--limit-rate 256K, 16 KiB USB sub-chunks)"
head -c $((128 * 1024)) /dev/urandom > "$TMP/paced.bin"
want_paced=$(sha256_local "$TMP/paced.bin")
t0=$(python3 -c 'import time; print(time.monotonic())')
paced_rc=0
run_nx push --limit-rate 256K "$TMP/paced.bin" "$SD_DIR/paced.bin" >/dev/null || paced_rc=$?
if [ "$paced_rc" -eq 0 ] || [ "$paced_rc" -eq 3 ]; then CREATED_FILES+=("$SD_DIR/paced.bin"); fi
[ "$paced_rc" -eq 0 ] || exit "$paced_rc"
dt=$(python3 -c "import time; print(f'{time.monotonic() - $t0:.3f}')")
paced_hash=$(run_nx hash "$SD_DIR/paced.bin")
[ "$(printf '%s' "$paced_hash" | json_get sha256)" = "$want_paced" ] || { echo "FAIL: paced hash mismatch" >&2; exit 1; }
python3 -c "assert float('$dt') >= 0.30, f'paced transfer too fast: $dt s'"
echo "    128 KiB at 256K took ${dt}s (SHA-256 matched)"

echo "==> Testing multi-slice on-Switch hash (18 MiB > 16 MiB slice)"
head -c $((18 * 1024 * 1024)) /dev/urandom > "$TMP/big18m.bin"
want_big=$(sha256_local "$TMP/big18m.bin")
big_rc=0
run_nx push "$TMP/big18m.bin" "$SD_DIR/big18m.bin" >/dev/null || big_rc=$?
if [ "$big_rc" -eq 0 ] || [ "$big_rc" -eq 3 ]; then CREATED_FILES+=("$SD_DIR/big18m.bin"); fi
[ "$big_rc" -eq 0 ] || exit "$big_rc"
big_out=$(run_nx hash "$SD_DIR/big18m.bin")
[ "$(printf '%s' "$big_out" | json_get sha256)" = "$want_big" ] || { echo "FAIL: 18 MiB hash mismatch" >&2; exit 1; }
[ "$(printf '%s' "$big_out" | json_get bytes)" = "$((18 * 1024 * 1024))" ] || { echo "FAIL: 18 MiB size mismatch" >&2; exit 1; }
run_nx rm --yes "$SD_DIR/big18m.bin" >/dev/null
unset 'CREATED_FILES[${#CREATED_FILES[@]}-1]'

echo "==> Testing guarded replace, 2-file replace-set, rollback, allowlist, and exit codes"
printf 'alpha-v1-%s\n' "$$" > "$TMP/a1.bin"
printf 'alpha-v2-%s\n' "$$" > "$TMP/a2.bin"
printf 'beta-v1-%s\n'  "$$" > "$TMP/b1.bin"
printf 'beta-v2-%s\n'  "$$" > "$TMP/b2.bin"
sha_a1=$(sha256_local "$TMP/a1.bin")
sha_a2=$(sha256_local "$TMP/a2.bin")
sha_b1=$(sha256_local "$TMP/b1.bin")
sha_b2=$(sha256_local "$TMP/b2.bin")

a_rc=0; run_nx push "$TMP/a1.bin" "$SD_DIR/a.bin" >/dev/null || a_rc=$?
if [ "$a_rc" -eq 0 ] || [ "$a_rc" -eq 3 ]; then CREATED_FILES+=("$SD_DIR/a.bin"); fi
[ "$a_rc" -eq 0 ] || exit "$a_rc"
b_rc=0; run_nx push "$TMP/b1.bin" "$SD_DIR/b.bin" >/dev/null || b_rc=$?
if [ "$b_rc" -eq 0 ] || [ "$b_rc" -eq 3 ]; then CREATED_FILES+=("$SD_DIR/b.bin"); fi
[ "$b_rc" -eq 0 ] || exit "$b_rc"

# Exit 4: missing file on hash
expect_exit 4 run_nx hash "$SD_DIR/does-not-exist.bin"

# Exit 5: wrong expected SHA-256 refuses without changing live file
expect_exit 5 run_nx replace --yes --expect-sha256 "$sha_a2" --sd-backup "$SD_DIR/a.bak" "$TMP/a2.bin" "$SD_DIR/a.bin"
h_out=$(run_nx hash "$SD_DIR/a.bin"); [ "$(printf '%s' "$h_out" | json_get sha256)" = "$sha_a1" ]

# Guarded single replace with on-SD backup
rep_rc=0
run_nx replace --yes --expect-sha256 "$sha_a1" --sd-backup "$SD_DIR/a.bak" "$TMP/a2.bin" "$SD_DIR/a.bin" >/dev/null || rep_rc=$?
if [ "$rep_rc" -eq 0 ] || [ "$rep_rc" -eq 3 ]; then CREATED_FILES+=("$SD_DIR/a.bak"); fi
[ "$rep_rc" -eq 0 ] || exit "$rep_rc"
h_out=$(run_nx hash "$SD_DIR/a.bin"); [ "$(printf '%s' "$h_out" | json_get sha256)" = "$sha_a2" ]
h_out=$(run_nx hash "$SD_DIR/a.bak"); [ "$(printf '%s' "$h_out" | json_get sha256)" = "$sha_a1" ]

# Exit 5: occupied sd-backup refuses without changing live file
expect_exit 5 run_nx replace --yes --expect-sha256 "$sha_a2" --sd-backup "$SD_DIR/a.bak" "$TMP/a1.bin" "$SD_DIR/a.bin"
h_out=$(run_nx hash "$SD_DIR/a.bin"); [ "$(printf '%s' "$h_out" | json_get sha256)" = "$sha_a2" ]

# 2-file replace-set swap & swap-back
rs_rc=0
run_nx replace-set --yes \
  --file "$TMP/a1.bin" "$SD_DIR/a.bin" --expect-sha256 "$sha_a2" --sd-backup "$SD_DIR/a2.bak" \
  --file "$TMP/b2.bin" "$SD_DIR/b.bin" --expect-sha256 "$sha_b1" --sd-backup "$SD_DIR/b1.bak" >/dev/null || rs_rc=$?
if [ "$rs_rc" -eq 0 ] || [ "$rs_rc" -eq 3 ]; then CREATED_FILES+=("$SD_DIR/a2.bak" "$SD_DIR/b1.bak"); fi
[ "$rs_rc" -eq 0 ] || exit "$rs_rc"
h_out=$(run_nx hash "$SD_DIR/a.bin"); [ "$(printf '%s' "$h_out" | json_get sha256)" = "$sha_a1" ]
h_out=$(run_nx hash "$SD_DIR/b.bin"); [ "$(printf '%s' "$h_out" | json_get sha256)" = "$sha_b2" ]
h_out=$(run_nx hash "$SD_DIR/a2.bak"); [ "$(printf '%s' "$h_out" | json_get sha256)" = "$sha_a2" ]
h_out=$(run_nx hash "$SD_DIR/b1.bak"); [ "$(printf '%s' "$h_out" | json_get sha256)" = "$sha_b1" ]

# Exit 5: NX_ALLOW_DIR blocks writes outside allowed folder
expect_exit 5 env NX_ALLOW_DIR="/switch/nx-hwcheck-other" "$BIN" push "$TMP/a1.bin" "$SD_DIR/blocked.bin"
al_rc=0
run_nx push --allow-dir "$SD_DIR" "$TMP/a1.bin" "$SD_DIR/allowed.bin" >/dev/null || al_rc=$?
if [ "$al_rc" -eq 0 ] || [ "$al_rc" -eq 3 ]; then CREATED_FILES+=("$SD_DIR/allowed.bin"); fi
[ "$al_rc" -eq 0 ] || exit "$al_rc"

if [ -n "$OLD_BIN" ]; then
  echo "==> Checking older host compatibility: $OLD_BIN"
  "$OLD_BIN" status >/dev/null
  "$OLD_BIN" ls "$SD_DIR" >/dev/null
  "$OLD_BIN" pull "$SD_DIR/a.bin" "$TMP/old_pull.bin" >/dev/null
  cmp -s "$TMP/a1.bin" "$TMP/old_pull.bin"
fi

echo "==> Cleaning up disposable SD files and confirming removal"
cleanup
CREATED_DIR=0
trap 'rm -rf "$TMP"' EXIT
expect_exit 4 run_nx ls "$SD_DIR"
FINAL_ST=$(run_nx status)
[ "$(printf '%s' "$FINAL_ST" | json_get connected)" = "true" ]

ELAPSED=$(( $(date +%s) - START_TS ))
echo "PASS: all hardware checks succeeded in ${ELAPSED}s (reboots: $DO_REBOOT)"
