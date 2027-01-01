#!/usr/bin/env python3
"""Offline harness testing the real packaging/hw-lan-verify.sh with a fake CLI and mocked TCP probe.

Covers:
  1. Unreachable Wi-Fi before update (0 updates, 0 reboots, exit 3)
  2. Different Wi-Fi network / down link before update (0 updates, 0 reboots, exit 3)
  3. Wrong build after reboot -> successful rollback (2 reboots, exit 1, backup preserved)
  4. Interrupted transfer mid-LAN push -> SD cleanup + successful rollback (2 reboots, exit 3, backup preserved)
  5. Failed post-update Wi-Fi discovery -> successful rollback (2 reboots, exit 3, backup preserved)
  6. Corrupted update SD readback -> pre-reboot rollback with 0 reboots (exit 1, backup preserved)
  7. Failed rollback (update error & reboot error) -> Hekate UMS instructions + backup preserved
  8. Clean full success (1 reboot, exit 0, backup preserved, SD cleaned, token never leaked)
"""

import hashlib
import json
import os
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT = REPO_ROOT / "packaging" / "hw-lan-verify.sh"
TEST_TOKEN = "offline-hw-lan-test-token-0123456789abcdef"

FAKE_CLI_SOURCE = r'''#!/usr/bin/env python3
import hashlib
import json
import os
import shutil
import sys
from pathlib import Path

STATE_PATH = Path(os.environ["NX_FAKE_STATE"])
SD_ROOT = Path(os.environ["NX_FAKE_SD"])
IS_OLD = os.environ.get("NX_FAKE_OLD", "0") == "1"


def load_state():
    return json.loads(STATE_PATH.read_text())


def save_state(st):
    STATE_PATH.write_text(json.dumps(st, indent=2))


def sha256_file(p: Path) -> str:
    return hashlib.sha256(p.read_bytes()).hexdigest()


def sd_path(remote: str) -> Path:
    assert remote.startswith("/"), f"bad sd path: {remote}"
    return SD_ROOT / remote.lstrip("/")


def fail(msg: str, code: int = 1):
    print(f"Error: {msg}", file=sys.stderr)
    sys.exit(code)


def main():
    args = sys.argv[1:]
    transport = os.environ.get("NX_TRANSPORT", "usb")
    st = load_state()
    st["calls"].append({
        "transport": transport,
        "old": IS_OLD,
        "args": args,
        "nx_limit_rate": os.environ.get("NX_LIMIT_RATE"),
        "nx_allow_dir": os.environ.get("NX_ALLOW_DIR"),
    })
    save_state(st)

    if args == ["--version"]:
        print("nx-connect 0.5.0-fake" if not IS_OLD else "nx-connect 0.5.0-old")
        return

    cmd = args[0] if args else ""

    if IS_OLD:
        if cmd == "status":
            print(json.dumps({"connected": True, "transport": transport, "running_title_id": "none"}))
            return
        fail(f"unsupported old-bin cmd: {args}", 2)

    if cmd == "status":
        if transport == "lan" and st.get("fail_post_update_lan_status") and st["reboots"] >= 1:
            fail("no verified Switch on a trusted subnet", 3)
        if transport == "lan" and st.get("lan_dead"):
            fail("LAN connection closed unexpectedly", 3)
        if st.get("v050_baseline_status") and transport == "usb" and st["reboots"] == 0:
            # Exact v0.5.0 USB status JSON shape from v0.5.0 src/main.rs + src/files.rs on V2 FW 23.6.0.
            print(json.dumps({
                "connected": True, "transport": "usb", "address": "usb:001:004",
                "os": "Atmosphère", "product_model_id": 3, "firmware": "23.6.0",
                "battery_percent": 92, "file_transfer": True, "transfer_version": 2,
                "file_management": True, "development": True, "controller": True,
                "install": True, "boot_select": True, "lan_support": True,
                "unlock_request": True, "boot_unlock": True, "lan_discovery": True,
                "file_replace": True, "title_pages": True, "file_hash": True,
                "sys_info": True, "replace_set": True, "app_control": True,
                "extended_status": True, "home_ready": True,
                "foreground": "home_or_system_dialog",
                "sd_free_bytes": 25834356736, "sd_total_bytes": 96519323648,
                "running_title_id": "none", "charging": True, "charger_type": "usb",
                "cpu_mhz": 1020.0, "gpu_mhz": 307.2, "mem_mhz": 1331.2,
                "soc_temp_c": 35.1, "pcb_temp_c": 33.4,
            }))
            return
        obj = {
            "connected": True,
            "transport": transport,
            "address": f"{st['switch_ip']}:{st['switch_port']}" if transport == "lan" else "usb:fake",
            "battery_percent": st.get("battery_percent", 90),
            "running_title_id": st.get("running_title_id", "none"),
            "home_ready": st.get("home_ready", True),
            "foreground": st.get("foreground", "home_or_system_dialog"),
        }
        for k in st.get("omit_status_keys", []):
            obj.pop(k, None)
        print(json.dumps(obj))
        return

    if cmd == "build-id":
        print(json.dumps({"build": st["running_build"]}))
        return

    if cmd == "wait":
        print(json.dumps({"connected": True, "home_ready": True}))
        return

    if cmd == "lan-status":
        if st.get("legacy_v1_lan_status"):
            print(json.dumps({
                "transport": transport,
                "enabled": st.get("lan_enabled", True),
                "listening": st.get("lan_listening", True),
                "port": st["switch_port"],
                "switch_ip": st["switch_ip"],
                "host_configured": f"{st['switch_ip']}:{st['switch_port']}",
                "trusted_subnets": ["192.168.1.0/24"],
            }))
            return
        print(json.dumps({
            "transport": transport,
            "enabled": st.get("lan_enabled", True),
            "listening": st.get("lan_listening", True),
            "port": st["switch_port"],
            "switch_ip": st["switch_ip"],
            "link_state": st.get("link_state", "connected"),
            "connection_type": "wifi",
            "wifi_bars": 3,
            "network_match": st.get("network_match", "same"),
        }))
        return

    if cmd == "update":
        src = Path(args[1])
        is_rollback = st["updates"] >= 1
        if is_rollback and st.get("fail_rollback_update"):
            fail("injected rollback update failure", 1)
        st["updates"] += 1
        sd_nsp = sd_path("/atmosphere/contents/420000004e584301/exefs.nsp")
        old_bytes = sd_nsp.read_bytes()
        old_sha = hashlib.sha256(old_bytes).hexdigest()
        bdir = Path(os.environ["HOME"]) / ".local/state/nx-connect/backups"
        bdir.mkdir(parents=True, exist_ok=True)
        bpath = bdir / f"{old_sha}.nsp"
        if not bpath.exists():
            bpath.write_bytes(old_bytes)
        new_bytes = src.read_bytes()
        if not is_rollback and st.get("corrupt_update_readback"):
            sd_nsp.write_bytes(new_bytes + b"CORRUPT")
        else:
            sd_nsp.write_bytes(new_bytes)
        installed_build = st["old_build"] if is_rollback else st["new_build"]
        st["staged_build"] = installed_build
        save_state(st)
        print(json.dumps({
            "ok": True,
            "installed": installed_build,
            "backup": str(bpath),
            "sha256": hashlib.sha256(new_bytes).hexdigest(),
        }))
        return

    if cmd == "reboot":
        is_rollback = st["reboots"] >= 1
        st["reboots"] += 1
        save_state(st)
        if is_rollback and st.get("fail_rollback_reboot"):
            fail("injected rollback reboot failure", 3)
        if not is_rollback and st.get("wrong_build_after_reboot"):
            st["running_build"] = "deadbeef" * 5
        elif is_rollback and st.get("wrong_build_after_rollback"):
            st["running_build"] = "bad00000" * 5
        else:
            st["running_build"] = st["staged_build"]
        save_state(st)
        print(json.dumps({
            "reconnected": True,
            "running": st["running_build"],
        }))
        return

    # LAN ACL for /config/nx-connect
    if transport == "lan":
        for a in args[1:]:
            if a.lower().startswith("/config/nx-connect"):
                fail("protected path over LAN", 5)

    if cmd == "mkdir":
        p = sd_path(args[1])
        if st.get("collide_mkdir"):
            p.mkdir(parents=True, exist_ok=True)
            (p / "preexisting-keep.txt").write_bytes(b"KEEP-DIR-FILE")
            fail("directory already exists", 5)
        p.mkdir(parents=True, exist_ok=False)
        if st.get("precreate_in_sd_dir"):
            for fname, content in st["precreate_in_sd_dir"].items():
                (p / fname).write_bytes(content.encode())
        print(json.dumps({"ok": True}))
        return

    if cmd == "ls":
        p = sd_path(args[1])
        if not p.exists():
            fail("not found", 4)
        entries = [{"name": e.name, "dir": e.is_dir(), "bytes": 0 if e.is_dir() else e.stat().st_size} for e in sorted(p.iterdir())]
        print(json.dumps({"path": args[1], "entries": entries}))
        return

    if cmd == "hash":
        p = sd_path(args[1])
        if not p.exists():
            fail("not found", 4)
        print(json.dumps({"path": args[1], "bytes": p.stat().st_size, "sha256": sha256_file(p)}))
        return

    if cmd == "push":
        pos = [a for a in args[1:] if not a.startswith("--")]
        # Skip values of --limit-rate / --allow-dir
        clean = []
        i = 1
        while i < len(args):
            if args[i] in ("--limit-rate", "--allow-dir"):
                i += 2
                continue
            clean.append(args[i])
            i += 1
        local_f, remote_p = Path(clean[0]), clean[1]
        if transport == "lan" and st.get("interrupt_on_push_bytes") is not None:
            if local_f.stat().st_size == st["interrupt_on_push_bytes"]:
                st["lan_dead"] = True
                save_state(st)
                fail("LAN connection closed during write", 3)
        dst = sd_path(remote_p)
        if dst.exists():
            fail("destination already exists", 5)
        dst.parent.mkdir(parents=True, exist_ok=True)
        data = local_f.read_bytes()
        dst.write_bytes(data)
        print(json.dumps({"ok": True, "bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}))
        return

    if cmd == "pull":
        remote_p, local_f = args[1], Path(args[2])
        src = sd_path(remote_p)
        if not src.exists():
            fail("not found", 4)
        data = src.read_bytes()
        local_f.write_bytes(data)
        print(json.dumps({"ok": True, "bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}))
        return

    if cmd == "rm":
        if transport == "lan" and st.get("lan_dead"):
            fail("LAN connection closed", 3)
        remote_p = args[-1]
        p = sd_path(remote_p)
        if not p.exists():
            fail("not found", 4)
        if p.is_dir():
            if any(p.iterdir()):
                fail("directory not empty", 1)
            p.rmdir()
        else:
            p.unlink()
        print(json.dumps({"ok": True}))
        return

    if cmd == "replace-set":
        # Parse pairs: --file LOCAL REMOTE --expect-sha256 HEX --sd-backup BAK
        entries = []
        i = 1
        while i < len(args):
            if args[i] == "--yes":
                i += 1
            elif args[i] == "--file":
                entries.append({"local": Path(args[i + 1]), "remote": args[i + 2]})
                i += 3
            elif args[i] == "--expect-sha256":
                entries[-1]["expect"] = args[i + 1]
                i += 2
            elif args[i] == "--sd-backup":
                entries[-1]["backup"] = args[i + 1]
                i += 2
            else:
                fail(f"unknown replace-set arg: {args[i]}", 2)
        for e in entries:
            cur = sd_path(e["remote"])
            if sha256_file(cur) != e["expect"]:
                fail("expected sha256 mismatch", 5)
            bak = sd_path(e["backup"])
            if bak.exists():
                fail("backup exists", 5)
        for e in entries:
            cur = sd_path(e["remote"])
            bak = sd_path(e["backup"])
            shutil.copy2(cur, bak)
            cur.write_bytes(e["local"].read_bytes())
        print(json.dumps({"ok": True, "replaced": len(entries)}))
        return

    fail(f"unexpected command: {args}", 2)


if __name__ == "__main__":
    main()
'''


class MockLanSwitch:
    """Minimal loopback TCP server handling hw-lan-verify.sh's pre-update probe and flood/preemption check."""

    def __init__(self, token: str):
        self.token = token
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(16)
        self.sock.settimeout(0.2)
        self.port = self.sock.getsockname()[1]
        self.stop_evt = threading.Event()
        self.thread = threading.Thread(target=self._serve, daemon=True)
        self.thread.start()

    def _handle(self, conn: socket.socket):
        try:
            conn.settimeout(2.0)
            hdr = b""
            while b"\r\n\r\n" not in hdr and len(hdr) < 1024:
                ch = conn.recv(1)
                if not ch:
                    return
                hdr += ch
            text = hdr.decode("utf-8", errors="replace")
            if f"Authorization: Bearer {self.token}\r\n" not in text:
                conn.sendall(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                return
            conn.sendall(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
            conn.settimeout(5.0)
            while not self.stop_evt.is_set():
                lbuf = b""
                while len(lbuf) < 4:
                    ch = conn.recv(4 - len(lbuf))
                    if not ch:
                        return
                    lbuf += ch
                flen = int.from_bytes(lbuf, "little")
                req = b""
                while len(req) < flen:
                    ch = conn.recv(flen - len(req))
                    if not ch:
                        return
                    req += ch
                if flen == 16 and req.startswith(b"NXSTAT01"):
                    rep = req + bytes([3, 23, 6, 0, 90, 2, 1, 12])
                    conn.sendall((24).to_bytes(4, "little") + rep)
                else:
                    return
        except OSError:
            pass
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def _serve(self):
        while not self.stop_evt.is_set():
            try:
                conn, _ = self.sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            threading.Thread(target=self._handle, args=(conn,), daemon=True).start()

    def close(self):
        self.stop_evt.set()
        try:
            self.sock.close()
        except OSError:
            pass
        self.thread.join(timeout=2)


def get_closed_port() -> int:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def run_scenario(
    name: str,
    overrides: dict,
    start_server: bool = True,
    rollback_on_fail: bool = True,
    with_old_bin: bool = False,
    with_update: bool = True,
    extra_env: dict | None = None,
):
    work = Path(tempfile.mkdtemp(prefix=f"nx-hwlan-test-{name}-"))
    srv = MockLanSwitch(TEST_TOKEN) if start_server else None
    try:
        fake_home = work / "home"
        (fake_home / ".config/nx-connect").mkdir(parents=True)
        (fake_home / ".config/nx-connect/lan.json").write_text(json.dumps({
            "host": "127.0.0.1",
            "port": srv.port if srv else get_closed_port(),
            "token": TEST_TOKEN,
            "allow_cidr": "192.168.1.0/24",
        }))

        sd = work / "sd"
        nsp_dir = sd / "atmosphere/contents/420000004e584301"
        nsp_dir.mkdir(parents=True)
        (sd / "switch").mkdir(parents=True)
        old_nsp_bytes = b"PFS0" + b"OLD-V050-MODULE-" * 64
        new_nsp_bytes = b"PFS0" + b"NEW-LAN-MODULE--" * 64
        old_sha = hashlib.sha256(old_nsp_bytes).hexdigest()
        new_sha = hashlib.sha256(new_nsp_bytes).hexdigest()
        (nsp_dir / "exefs.nsp").write_bytes(old_nsp_bytes)
        update_nsp = work / "new-exefs.nsp"
        update_nsp.write_bytes(new_nsp_bytes)

        old_build = "9b3f580a894beec92a731f385a093afed98a30c7"
        new_build = "f84f218decef2b6e329bd929927c0e980823cbf9"

        state = {
            "switch_ip": "127.0.0.1",
            "switch_port": srv.port if srv else get_closed_port(),
            "old_build": old_build,
            "new_build": new_build,
            "running_build": old_build,
            "staged_build": old_build,
            "updates": 0,
            "reboots": 0,
            "calls": [],
        }
        state.update(overrides)
        state_path = work / "state.json"
        state_path.write_text(json.dumps(state, indent=2))

        fake_bin = work / "fake-nx-connect"
        fake_bin.write_text(FAKE_CLI_SOURCE)
        fake_bin.chmod(fake_bin.stat().st_mode | stat.S_IXUSR)

        old_bin = work / "fake-nx-old"
        old_bin.write_text(f"#!/bin/sh\nexport NX_FAKE_OLD=1\nexec '{fake_bin}' \"$@\"\n")
        old_bin.chmod(old_bin.stat().st_mode | stat.S_IXUSR)

        cmd = [str(SCRIPT), "--bin", str(fake_bin)]
        if with_update:
            cmd.extend(["--update", str(update_nsp)])
        if rollback_on_fail:
            cmd.append("--rollback-on-fail")
        if with_old_bin:
            cmd.extend(["--old-bin", str(old_bin)])

        env = os.environ.copy()
        env.pop("NX_ALLOW_DIR", None)
        env.pop("NX_LIMIT_RATE", None)
        env["HOME"] = str(fake_home)
        env["NX_FAKE_STATE"] = str(state_path)
        env["NX_FAKE_SD"] = str(sd)
        if extra_env:
            env.update(extra_env)

        res = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=60)
        final_state = json.loads(state_path.read_text())
        backup_file = fake_home / ".local/state/nx-connect/backups" / f"{old_sha}.nsp"
        sd_nsp_sha = hashlib.sha256((nsp_dir / "exefs.nsp").read_bytes()).hexdigest()
        leftover_dirs = list((sd / "switch").iterdir())
        preserved_files = {}
        for d in leftover_dirs:
            if d.is_dir():
                for f in d.iterdir():
                    preserved_files[f.name] = f.read_bytes()
        return {
            "rc": res.returncode,
            "stdout": res.stdout,
            "stderr": res.stderr,
            "state": final_state,
            "old_build": old_build,
            "new_build": new_build,
            "old_sha": old_sha,
            "new_sha": new_sha,
            "backup_exists": backup_file.exists(),
            "backup_sha": hashlib.sha256(backup_file.read_bytes()).hexdigest() if backup_file.exists() else None,
            "backup_path": str(backup_file),
            "sd_nsp_sha": sd_nsp_sha,
            "leftover_dirs": [p.name for p in leftover_dirs],
            "preserved_files": preserved_files,
        }
    finally:
        if srv:
            srv.close()
        shutil.rmtree(work, ignore_errors=True)


def main():
    failures = []

    def check(label, cond, detail=""):
        if not cond:
            failures.append(f"{label}: {detail}")
            print(f"  [FAIL] {label} — {detail}")
        else:
            print(f"  [PASS] {label}")

    # 1. Unreachable Wi-Fi before update (closed TCP port)
    r = run_scenario("unreachable", {}, start_server=False)
    check("1. unreachable Wi-Fi before update",
          r["rc"] == 3 and r["state"]["updates"] == 0 and r["state"]["reboots"] == 0 and r["sd_nsp_sha"] == r["old_sha"] and not r["leftover_dirs"],
          f"rc={r['rc']} updates={r['state']['updates']} reboots={r['state']['reboots']} stderr={r['stderr']!r}")

    # 2. Different Wi-Fi network before update
    r = run_scenario("diff-net", {"network_match": "different"}, start_server=True)
    check("2. different Wi-Fi network before update",
          r["rc"] == 3 and r["state"]["updates"] == 0 and r["state"]["reboots"] == 0 and "different" in r["stderr"].lower(),
          f"rc={r['rc']} updates={r['state']['updates']} reboots={r['state']['reboots']} stderr={r['stderr']!r}")

    # 3. Wrong build after reboot -> successful rollback
    r = run_scenario("wrong-build", {"wrong_build_after_reboot": True}, start_server=True)
    check("3. wrong build after reboot -> rollback",
          r["rc"] == 1 and r["state"]["reboots"] == 2 and r["state"]["running_build"] == r["old_build"]
          and r["sd_nsp_sha"] == r["old_sha"] and r["backup_exists"] and r["backup_sha"] == r["old_sha"]
          and "reboots: 2" in r["stderr"],
          f"rc={r['rc']} reboots={r['state']['reboots']} build={r['state']['running_build']} sd_sha_ok={r['sd_nsp_sha']==r['old_sha']} stderr={r['stderr']!r}")

    # 4. Interrupted transfer mid-LAN push -> SD cleanup + rollback
    r = run_scenario("interrupt-tx", {"interrupt_on_push_bytes": 65536}, start_server=True)
    check("4. interrupted transfer -> cleanup + rollback",
          r["rc"] == 3 and r["state"]["reboots"] == 2 and r["state"]["running_build"] == r["old_build"]
          and r["sd_nsp_sha"] == r["old_sha"] and r["backup_exists"] and r["backup_sha"] == r["old_sha"]
          and not r["leftover_dirs"] and "reboots: 2" in r["stderr"],
          f"rc={r['rc']} reboots={r['state']['reboots']} leftovers={r['leftover_dirs']} stderr={r['stderr']!r}")

    # 5. Failed post-update Wi-Fi discovery -> rollback
    r = run_scenario("post-disc-fail", {"fail_post_update_lan_status": True}, start_server=True)
    check("5. failed post-update discovery -> rollback",
          r["rc"] == 3 and r["state"]["reboots"] == 2 and r["state"]["running_build"] == r["old_build"]
          and r["sd_nsp_sha"] == r["old_sha"] and r["backup_exists"] and r["backup_sha"] == r["old_sha"]
          and "reboots: 2" in r["stderr"],
          f"rc={r['rc']} reboots={r['state']['reboots']} build={r['state']['running_build']} stderr={r['stderr']!r}")

    # 6. Corrupted update SD readback -> pre-reboot rollback with 0 reboots
    r = run_scenario("corrupt-readback", {"corrupt_update_readback": True}, start_server=True)
    check("6. corrupted update SD readback -> pre-reboot rollback (0 reboots)",
          r["rc"] == 1 and r["state"]["reboots"] == 0 and r["sd_nsp_sha"] == r["old_sha"]
          and r["backup_exists"] and r["backup_sha"] == r["old_sha"] and "reboots: 0" in r["stderr"],
          f"rc={r['rc']} reboots={r['state']['reboots']} sd_sha_ok={r['sd_nsp_sha']==r['old_sha']} stderr={r['stderr']!r}")

    # 7a. Failed rollback (rollback update fails) -> manual Hekate instructions + backup preserved
    r = run_scenario("rb-fail-upd", {"fail_post_update_lan_status": True, "fail_rollback_update": True}, start_server=True)
    check("7a. failed rollback (update fails) -> Hekate UMS instructions + backup intact",
          r["rc"] == 3 and r["state"]["reboots"] == 1 and r["backup_exists"] and r["backup_sha"] == r["old_sha"]
          and "automatic rollback failed" in r["stderr"] and r["backup_path"] in r["stderr"] and "Hekate UMS" in r["stderr"],
          f"rc={r['rc']} reboots={r['state']['reboots']} stderr={r['stderr']!r}")

    # 7b. Failed rollback (rollback reboot fails) -> manual Hekate instructions + backup preserved
    r = run_scenario("rb-fail-reb", {"fail_post_update_lan_status": True, "fail_rollback_reboot": True}, start_server=True)
    check("7b. failed rollback (reboot fails) -> Hekate UMS instructions + backup intact",
          r["rc"] == 3 and r["state"]["reboots"] == 2 and r["backup_exists"] and r["backup_sha"] == r["old_sha"]
          and "automatic rollback failed" in r["stderr"] and r["backup_path"] in r["stderr"],
          f"rc={r['rc']} reboots={r['state']['reboots']} stderr={r['stderr']!r}")

    # 7c. Failed rollback (wrong build after rollback reboot) -> flagged as failed rollback
    r = run_scenario("rb-wrong-build", {"fail_post_update_lan_status": True, "wrong_build_after_rollback": True}, start_server=True)
    check("7c. failed rollback (wrong build after rollback) -> flagged as failed",
          r["rc"] == 3 and r["state"]["reboots"] == 2 and r["backup_exists"] and r["backup_sha"] == r["old_sha"]
          and "automatic rollback failed" in r["stderr"],
          f"rc={r['rc']} reboots={r['state']['reboots']} stderr={r['stderr']!r}")

    # 8. Clean full success (with --old-bin, real unauth flood, token never printed)
    r = run_scenario("clean-pass", {}, start_server=True, with_old_bin=True)
    check("8. clean full success (1 reboot, SD cleaned, backup preserved, no token leak)",
          r["rc"] == 0 and r["state"]["reboots"] == 1 and r["state"]["running_build"] == r["new_build"]
          and r["sd_nsp_sha"] == r["new_sha"] and r["backup_exists"] and r["backup_sha"] == r["old_sha"]
          and not r["leftover_dirs"] and "PASS:" in r["stdout"] and "reboots: 1" in r["stdout"]
          and TEST_TOKEN not in r["stdout"] and TEST_TOKEN not in r["stderr"],
          f"rc={r['rc']} reboots={r['state']['reboots']} leftovers={r['leftover_dirs']} stdout={r['stdout'][-300:]!r} stderr={r['stderr']!r}")

    # 9. Without --rollback-on-fail: does not auto-reboot, prints manual rollback commands, keeps backup
    r = run_scenario("no-rb-flag", {"fail_post_update_lan_status": True}, start_server=True, rollback_on_fail=False)
    check("9. without --rollback-on-fail -> prints manual rollback, 1 reboot only, backup intact",
          r["rc"] == 3 and r["state"]["reboots"] == 1 and r["backup_exists"] and r["backup_sha"] == r["old_sha"]
          and "Rollback command (online):" in r["stderr"] and r["backup_path"] in r["stderr"] and "reboots: 1" in r["stderr"],
          f"rc={r['rc']} reboots={r['state']['reboots']} stderr={r['stderr']!r}")

    # 10. Legacy v1 lan-status (v0.3.3..v0.5.0 without link_state/network_match) works cleanly
    r = run_scenario("legacy-v1-lan", {"legacy_v1_lan_status": True}, start_server=True)
    check("10. legacy v1 lan-status (no v2 fields) passes preflight and full run",
          r["rc"] == 0 and r["state"]["reboots"] == 1 and "link=legacy network_match=legacy" in r["stdout"],
          f"rc={r['rc']} stdout={r['stdout'][-300:]!r} stderr={r['stderr']!r}")

    # 11. Caller NX_LIMIT_RATE & compatible NX_ALLOW_DIR=/switch (without --update) are preserved on every CLI call
    r = run_scenario("env-preserve", {}, start_server=True, with_update=False,
                     extra_env={"NX_ALLOW_DIR": "/switch", "NX_LIMIT_RATE": "512K"})
    check("11. compatible NX_ALLOW_DIR=/switch and NX_LIMIT_RATE preserved on every CLI call",
          r["rc"] == 0 and r["state"]["reboots"] == 0
          and all(c["nx_allow_dir"] == "/switch" and c["nx_limit_rate"] == "512K" for c in r["state"]["calls"]),
          f"rc={r['rc']} calls={r['state']['calls'][:3]} stderr={r['stderr']!r}")

    # 12a. Incompatible NX_ALLOW_DIR=/switch/peak-nx stops cleanly with exit 5 before touching Switch
    r = run_scenario("allow-dir-conflict", {}, start_server=True, with_update=False,
                     extra_env={"NX_ALLOW_DIR": "/switch/peak-nx"})
    check("12a. incompatible NX_ALLOW_DIR refuses with exit 5 and 0 CLI calls",
          r["rc"] == 5 and len(r["state"]["calls"]) == 0 and "NX_ALLOW_DIR" in r["stderr"],
          f"rc={r['rc']} calls={len(r['state']['calls'])} stderr={r['stderr']!r}")

    # 12b. NX_ALLOW_DIR=/switch with --update refuses with exit 5 (will not override caller restriction)
    r = run_scenario("allow-dir-update", {}, start_server=True, with_update=True,
                     extra_env={"NX_ALLOW_DIR": "/switch"})
    check("12b. NX_ALLOW_DIR with --update refuses with exit 5 and 0 updates/reboots",
          r["rc"] == 5 and len(r["state"]["calls"]) == 0 and r["state"]["updates"] == 0 and r["state"]["reboots"] == 0,
          f"rc={r['rc']} calls={len(r['state']['calls'])} stderr={r['stderr']!r}")

    # 13a. Cleanup never deletes pre-existing directory/files on mkdir collision (exit 5)
    r = run_scenario("collide-mkdir", {"collide_mkdir": True}, start_server=True, with_update=False)
    check("13a. mkdir collision (exit 5) preserves pre-existing directory and file",
          r["rc"] == 5 and r["preserved_files"].get("preexisting-keep.txt") == b"KEEP-DIR-FILE",
          f"rc={r['rc']} preserved={r['preserved_files']} stderr={r['stderr']!r}")

    # 13b. Cleanup never deletes pre-existing file on push name collision (exit 5)
    r = run_scenario("collide-push", {"precreate_in_sd_dir": {"lan_64.bin": "KEEP-PUSH-COLLISION"}},
                     start_server=True, with_update=False)
    check("13b. push collision (exit 5) preserves pre-existing file untouched",
          r["rc"] == 5 and r["preserved_files"].get("lan_64.bin") == b"KEEP-PUSH-COLLISION",
          f"rc={r['rc']} preserved={r['preserved_files']} stderr={r['stderr']!r}")

    # 13c. Cleanup never deletes pre-existing backup on replace-set backup collision (exit 5)
    r = run_scenario("collide-rs", {"precreate_in_sd_dir": {"a.bak": "KEEP-BAK-COLLISION"}},
                     start_server=True, with_update=False)
    check("13c. replace-set backup collision (exit 5) preserves pre-existing backup untouched",
          r["rc"] == 5 and r["preserved_files"].get("a.bak") == b"KEEP-BAK-COLLISION",
          f"rc={r['rc']} preserved={r['preserved_files']} stderr={r['stderr']!r}")

    # 14a. Legacy status missing home_ready refuses before any mutation (exit 5)
    r = run_scenario("missing-home-ready", {"omit_status_keys": ["home_ready"]}, start_server=True)
    check("14a. absent home_ready refuses with exit 5 and 0 updates/reboots",
          r["rc"] == 5 and r["state"]["updates"] == 0 and r["state"]["reboots"] == 0 and "home_ready" in r["stderr"],
          f"rc={r['rc']} updates={r['state']['updates']} stderr={r['stderr']!r}")

    # 14b. Legacy status missing running_title_id refuses before any mutation (exit 5)
    r = run_scenario("missing-tid", {"omit_status_keys": ["running_title_id"]}, start_server=True)
    check("14b. absent running_title_id refuses with exit 5 and 0 updates/reboots",
          r["rc"] == 5 and r["state"]["updates"] == 0 and r["state"]["reboots"] == 0,
          f"rc={r['rc']} updates={r['state']['updates']} stderr={r['stderr']!r}")

    # 14c. Protocol 12 foreground=system_message (even with home_ready=true) refuses with exit 5
    r = run_scenario("fg-sysmsg", {"foreground": "system_message"}, start_server=True)
    check("14c. foreground=system_message refuses with exit 5 and 0 updates/reboots",
          r["rc"] == 5 and r["state"]["updates"] == 0 and r["state"]["reboots"] == 0 and "system_message" in r["stderr"],
          f"rc={r['rc']} updates={r['state']['updates']} stderr={r['stderr']!r}")

    # 14d. Protocol 11 (home_ready=true, running_title_id=none, foreground absent) passes preflight
    r = run_scenario("proto11-idle", {"omit_status_keys": ["foreground"]}, start_server=True, with_update=False)
    check("14d. protocol 11 positive idle HOME (no foreground field) passes",
          r["rc"] == 0 and r["state"]["reboots"] == 0,
          f"rc={r['rc']} stderr={r['stderr']!r}")

    # 14e. Protocol 12 foreground=unknown refuses with exit 5 before mutation
    r = run_scenario("fg-unknown", {"foreground": "unknown"}, start_server=True)
    check("14e. foreground=unknown refuses with exit 5 and 0 updates/reboots",
          r["rc"] == 5 and r["state"]["updates"] == 0 and r["state"]["reboots"] == 0 and "unknown" in r["stderr"],
          f"rc={r['rc']} updates={r['state']['updates']} stderr={r['stderr']!r}")

    # 15. Exact installed v0.5.0 baseline (v0.5.0 USB status + v1 lan-status) permits Run 1 update cleanly
    r = run_scenario("v050-baseline", {"v050_baseline_status": True, "legacy_v1_lan_status": True},
                     start_server=True, with_update=True, with_old_bin=True)
    check("15. exact installed v0.5.0 baseline status + v1 lan-status permits Run 1 cleanly",
          r["rc"] == 0 and r["state"]["reboots"] == 1 and r["backup_exists"] and r["backup_sha"] == r["old_sha"]
          and "confirm no qlaunch modal/lock screen via screenshot" in r["stdout"],
          f"rc={r['rc']} stdout={r['stdout'][-300:]!r} stderr={r['stderr']!r}")

    if failures:
        print(f"\nFAILED: {len(failures)} scenario(s) failed")
        sys.exit(1)
    print("\nALL 22 HW-LAN-VERIFY OFFLINE SCENARIOS PASSED")


if __name__ == "__main__":
    main()
