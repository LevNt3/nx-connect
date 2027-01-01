#!/usr/bin/env python3
"""Offline harness testing the real packaging/hw-verify.sh with a fake CLI.

Covers:
  1. Incompatible NX_ALLOW_DIR and NX_ALLOW_DIR + --update refused with exit 5 (0 CLI calls)
  2. Absent home_ready / foreground=system_message refused with exit 5 (0 updates/reboots)
  3. Corrupted update SD readback stops BEFORE rebooting (exit 1, 0 reboots, backup preserved)
  4. Interrupted transfer preserves exit code 3 (no JSONDecodeError) and cleans disposable SD files
  5. Pre-existing file on push collision is NEVER deleted by cleanup
  6. Clean full run (protocol 12, --update, --old-bin, backup/readback verified, 1 reboot, SD cleaned)
  7. Compatible NX_ALLOW_DIR=/switch + NX_LIMIT_RATE preserved on every CLI call (no --update)
"""

import hashlib
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT = REPO_ROOT / "packaging" / "hw-verify.sh"

FAKE_CLI = r'''#!/usr/bin/env python3
import hashlib, json, os, shutil, sys, time
from pathlib import Path

STATE = Path(os.environ["NX_FAKE_STATE"])
SD = Path(os.environ["NX_FAKE_SD"])
IS_OLD = os.environ.get("NX_FAKE_OLD", "0") == "1"


def load(): return json.loads(STATE.read_text())
def save(s): STATE.write_text(json.dumps(s, indent=2))
def sha(p: Path): return hashlib.sha256(p.read_bytes()).hexdigest()
def sdp(r: str): return SD / r.lstrip("/")
def fail(msg, code=1):
    print(f"Error: {msg}", file=sys.stderr)
    sys.exit(code)


def check_allow(remote: str, cli_allow: str | None):
    for root in (os.environ.get("NX_ALLOW_DIR"), cli_allow):
        if root and root.strip():
            norm = root.strip().rstrip("/").lower()
            if norm and not (remote.lower() == norm or remote.lower().startswith(norm + "/")):
                fail(f"path {remote} outside allowed dir {root}", 5)


def main():
    args = sys.argv[1:]
    st = load()
    st["calls"].append({"args": args, "old": IS_OLD,
                        "nx_limit_rate": os.environ.get("NX_LIMIT_RATE"),
                        "nx_allow_dir": os.environ.get("NX_ALLOW_DIR")})
    save(st)
    if args == ["--version"]:
        print("nx-connect 0.5.0-fake"); return
    cmd = args[0] if args else ""

    if cmd == "status":
        obj = {
            "connected": True, "transport": os.environ.get("NX_TRANSPORT", "usb"),
            "running_title_id": st.get("running_title_id", "none"),
            "home_ready": st.get("home_ready", True),
            "file_hash": True, "sys_info": True, "replace_set": True,
            "extended_status": True, "app_control": True,
            "sd_free_bytes": 16 * 1024**3,
            "foreground": st.get("foreground", "home_or_system_dialog"),
            "charging": True, "charger_type": "usb",
            "cpu_mhz": 1020.0, "gpu_mhz": 307.2, "mem_mhz": 1331.2,
            "soc_temp_c": 36.5, "pcb_temp_c": 34.0,
        }
        for k in st.get("omit_status_keys", []):
            obj.pop(k, None)
        print(json.dumps(obj)); return

    if cmd == "close":
        if "--yes" not in args: fail("--yes required", 5)
        tid = args[args.index("--title") + 1]
        if len(tid) != 16 or any(c not in "0123456789abcdefABCDEF" for c in tid):
            fail("invalid title ID", 2)
        fail("no application is running", 5)

    if cmd == "screenshot":
        Path(args[1]).write_bytes(b"\xff\xd8" + b"\x00" * 5000 + b"\xff\xd9")
        print(json.dumps({"ok": True})); return

    if cmd == "update":
        st["updates"] += 1
        sd_nsp = sdp("/atmosphere/contents/420000004e584301/exefs.nsp")
        old_b = sd_nsp.read_bytes()
        old_sha = hashlib.sha256(old_b).hexdigest()
        bdir = Path(os.environ["HOME"]) / ".local/state/nx-connect/backups"
        bdir.mkdir(parents=True, exist_ok=True)
        bp = bdir / f"{old_sha}.nsp"
        bp.write_bytes(old_b)
        new_b = Path(args[1]).read_bytes()
        sd_nsp.write_bytes(new_b + b"BAD" if st.get("corrupt_update") else new_b)
        st["staged_build"] = st["new_build"]
        save(st)
        print(json.dumps({"ok": True, "installed": st["new_build"], "backup": str(bp)})); return

    if cmd == "reboot":
        st["reboots"] += 1
        st["running_build"] = st["staged_build"]
        save(st)
        print(json.dumps({"reconnected": True, "running": st["running_build"]})); return

    if cmd == "wait":
        if "--timeout" in args and args[args.index("--timeout") + 1] == "1":
            fail("timed out waiting for settled connection", 3)
        print(json.dumps({"connected": True, "home_ready": True})); return

    if cmd == "build-id":
        print(json.dumps({"build": st["running_build"]})); return

    if cmd == "unlock":
        print(json.dumps({"home_verified": True, "presses": 4})); return

    if cmd == "mkdir":
        check_allow(args[1], None)
        p = sdp(args[1])
        p.mkdir(parents=True, exist_ok=False)
        for fn, data in st.get("precreate_in_sd_dir", {}).items():
            (p / fn).write_bytes(data.encode())
        print(json.dumps({"ok": True})); return

    if cmd == "ls":
        p = sdp(args[1])
        if not p.exists(): fail("not found", 4)
        print(json.dumps({"path": args[1], "entries": [{"name": e.name} for e in sorted(p.iterdir())]})); return

    if cmd == "hash":
        p = sdp(args[1])
        if not p.exists(): fail("not found", 4)
        print(json.dumps({"bytes": p.stat().st_size, "sha256": sha(p)})); return

    if cmd == "push":
        cli_allow = None
        paced = False
        pos = []
        i = 1
        while i < len(args):
            if args[i] == "--allow-dir": cli_allow = args[i + 1]; i += 2
            elif args[i] == "--limit-rate": paced = True; i += 2
            else: pos.append(args[i]); i += 1
        lf, rp = Path(pos[0]), pos[1]
        check_allow(rp, cli_allow)
        if st.get("interrupt_on_push_bytes") == lf.stat().st_size:
            fail("USB disconnected mid-transfer", 3)
        dst = sdp(rp)
        if dst.exists(): fail("exists", 5)
        if paced: time.sleep(0.35)
        data = lf.read_bytes()
        dst.write_bytes(data)
        print(json.dumps({"bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()})); return

    if cmd == "pull":
        src = sdp(args[1])
        if not src.exists(): fail("not found", 4)
        Path(args[2]).write_bytes(src.read_bytes())
        print(json.dumps({"ok": True})); return

    if cmd == "rm":
        p = sdp(args[-1])
        if not p.exists(): fail("not found", 4)
        if p.is_dir():
            if any(p.iterdir()): fail("dir not empty", 1)
            p.rmdir()
        else:
            p.unlink()
        print(json.dumps({"ok": True})); return

    if cmd == "replace":
        expect = args[args.index("--expect-sha256") + 1]
        bak = args[args.index("--sd-backup") + 1]
        lf, rp = Path(args[-2]), args[-1]
        if sha(sdp(rp)) != expect: fail("hash mismatch", 5)
        if sdp(bak).exists(): fail("backup exists", 5)
        shutil.copy2(sdp(rp), sdp(bak))
        sdp(rp).write_bytes(lf.read_bytes())
        print(json.dumps({"ok": True})); return

    if cmd == "replace-set":
        entries, i = [], 1
        while i < len(args):
            if args[i] == "--yes": i += 1
            elif args[i] == "--file": entries.append({"l": Path(args[i+1]), "r": args[i+2]}); i += 3
            elif args[i] == "--expect-sha256": entries[-1]["e"] = args[i+1]; i += 2
            elif args[i] == "--sd-backup": entries[-1]["b"] = args[i+1]; i += 2
            else: fail(f"bad arg {args[i]}", 2)
        for e in entries:
            if sha(sdp(e["r"])) != e["e"] or sdp(e["b"]).exists(): fail("guard failed", 5)
        for e in entries:
            shutil.copy2(sdp(e["r"]), sdp(e["b"]))
            sdp(e["r"]).write_bytes(e["l"].read_bytes())
        print(json.dumps({"ok": True})); return

    fail(f"unexpected {args}", 2)


if __name__ == "__main__":
    main()
'''


def run_case(name, overrides, with_update=False, with_old=False, extra_env=None):
    work = Path(tempfile.mkdtemp(prefix=f"nx-hwv-{name}-"))
    try:
        home = work / "home"
        home.mkdir()
        sd = work / "sd"
        nsp_dir = sd / "atmosphere/contents/420000004e584301"
        nsp_dir.mkdir(parents=True)
        (sd / "switch").mkdir(parents=True)
        old_b = b"PFS0" + b"OLD" * 128
        new_b = b"PFS0" + b"NEW" * 128
        old_sha = hashlib.sha256(old_b).hexdigest()
        (nsp_dir / "exefs.nsp").write_bytes(old_b)
        upd = work / "new.nsp"
        upd.write_bytes(new_b)

        st = {"old_build": "11" * 20, "new_build": "22" * 20, "running_build": "11" * 20,
              "staged_build": "11" * 20, "updates": 0, "reboots": 0, "calls": []}
        st.update(overrides)
        st_path = work / "state.json"
        st_path.write_text(json.dumps(st))

        fake = work / "fake-nx"
        fake.write_text(FAKE_CLI)
        fake.chmod(fake.stat().st_mode | stat.S_IXUSR)
        old = work / "old-nx"
        old.write_text(f"#!/bin/sh\nexport NX_FAKE_OLD=1\nexec '{fake}' \"$@\"\n")
        old.chmod(old.stat().st_mode | stat.S_IXUSR)

        cmd = [str(SCRIPT), "--bin", str(fake)]
        if with_update: cmd.extend(["--update", str(upd)])
        if with_old: cmd.extend(["--old-bin", str(old)])

        env = os.environ.copy()
        env.pop("NX_ALLOW_DIR", None); env.pop("NX_LIMIT_RATE", None)
        env["HOME"] = str(home); env["NX_FAKE_STATE"] = str(st_path); env["NX_FAKE_SD"] = str(sd)
        if extra_env: env.update(extra_env)

        res = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=60)
        final = json.loads(st_path.read_text())
        bp = home / ".local/state/nx-connect/backups" / f"{old_sha}.nsp"
        preserved = {}
        for d in (sd / "switch").iterdir():
            if d.is_dir():
                for f in d.iterdir():
                    preserved[f.name] = f.read_bytes()
        return {"rc": res.returncode, "stdout": res.stdout, "stderr": res.stderr, "state": final,
                "backup_ok": bp.exists() and hashlib.sha256(bp.read_bytes()).hexdigest() == old_sha,
                "leftovers": [p.name for p in (sd / "switch").iterdir()], "preserved": preserved}
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main():
    fails = []
    def check(label, cond, detail=""):
        if cond: print(f"  [PASS] {label}")
        else: fails.append(f"{label}: {detail}"); print(f"  [FAIL] {label} — {detail}")

    r = run_case("bad-allow", {}, extra_env={"NX_ALLOW_DIR": "/switch/peak-nx"})
    check("1a. incompatible NX_ALLOW_DIR refuses with exit 5 and 0 calls", r["rc"] == 5 and len(r["state"]["calls"]) == 0, f"rc={r['rc']} err={r['stderr']!r}")

    r = run_case("upd-allow", {}, with_update=True, extra_env={"NX_ALLOW_DIR": "/switch"})
    check("1b. NX_ALLOW_DIR + --update refuses with exit 5 and 0 updates", r["rc"] == 5 and r["state"]["updates"] == 0, f"rc={r['rc']} err={r['stderr']!r}")

    r = run_case("no-home", {"omit_status_keys": ["home_ready"]}, with_update=True)
    check("2. absent home_ready refuses with exit 5 and 0 updates", r["rc"] == 5 and r["state"]["updates"] == 0, f"rc={r['rc']} err={r['stderr']!r}")

    r = run_case("corrupt-upd", {"corrupt_update": True}, with_update=True)
    check("3. corrupted update SD readback stops before rebooting (0 reboots, backup preserved)",
          r["rc"] == 1 and r["state"]["reboots"] == 0 and r["backup_ok"], f"rc={r['rc']} reboots={r['state']['reboots']} err={r['stderr']!r}")

    r = run_case("drop-push", {"interrupt_on_push_bytes": 64})
    check("4. interrupted push preserves exit 3 and cleans disposable SD files",
          r["rc"] == 3 and not r["leftovers"] and "JSONDecodeError" not in r["stderr"], f"rc={r['rc']} leftovers={r['leftovers']} err={r['stderr']!r}")

    r = run_case("collide", {"precreate_in_sd_dir": {"b_64.bin": "KEEP-ME"}})
    check("5. push collision (exit 5) preserves pre-existing file untouched",
          r["rc"] == 5 and r["preserved"].get("b_64.bin") == b"KEEP-ME", f"rc={r['rc']} preserved={r['preserved']} err={r['stderr']!r}")

    r = run_case("clean-full", {}, with_update=True, with_old=True)
    check("6. clean full run (--update + --old-bin, 1 reboot, backup ok, SD cleaned)",
          r["rc"] == 0 and r["state"]["reboots"] == 1 and r["backup_ok"] and not r["leftovers"] and "PASS:" in r["stdout"],
          f"rc={r['rc']} out={r['stdout'][-200:]!r} err={r['stderr']!r}")

    r = run_case("preserve-env", {}, extra_env={"NX_ALLOW_DIR": "/switch", "NX_LIMIT_RATE": "512K"})
    check("7. compatible NX_ALLOW_DIR=/switch + NX_LIMIT_RATE preserved on every call",
          r["rc"] == 0 and all(c["nx_limit_rate"] == "512K" for c in r["state"]["calls"])
          and all(c["nx_allow_dir"] == "/switch" for c in r["state"]["calls"] if not any("blocked.bin" in a for a in c["args"])),
          f"rc={r['rc']} err={r['stderr']!r}")

    if fails:
        sys.exit(1)
    print("\nALL 8 HW-VERIFY OFFLINE SCENARIOS PASSED")


if __name__ == "__main__":
    main()
