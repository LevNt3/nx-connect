#!/usr/bin/env python3
"""Device-free end-to-end test suite driving the real Rust nx-connect binary
against the real Switch C files.c protocol handler over loopback TCP."""

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

TOKEN = "e2e-test-token-1234"


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    return sha256_bytes(path.read_bytes())


class E2EServer:
    def __init__(self, server_bin: Path, sd_root: Path, extra_args=None):
        cmd = [str(server_bin), "--sd-root", str(sd_root), "--token", TOKEN]
        if extra_args:
            cmd.extend(extra_args)
        self.proc = subprocess.Popen(
            cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
        )
        line = self.proc.stdout.readline().strip()
        assert line.startswith("PORT="), f"server failed to start: {line!r} {self.proc.stderr.read()}"
        self.port = int(line.split("=", 1)[1])

    def close(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()


@contextmanager
def run_server(server_bin: Path, sd_root: Path, extra_args=None):
    srv = E2EServer(server_bin, sd_root, extra_args)
    try:
        yield srv
    finally:
        srv.close()


def cli(bin_path: Path, port: int, args, env_extra=None, token=TOKEN, timeout=15):
    env = os.environ.copy()
    env["NX_TRANSPORT"] = "lan"
    env["NX_LAN_HOST"] = f"127.0.0.1:{port}"
    env["NX_LAN_TOKEN"] = token
    # Isolate HOME so host backups from tests never pollute the real user's ~/.local/state.
    if env_extra:
        env.update(env_extra)
    return subprocess.run(
        [str(bin_path), *args],
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def run_all(nx_bin: Path, server_bin: Path):
    work = Path(tempfile.mkdtemp(prefix="nx-e2e-"))
    fake_home = work / "home"
    fake_home.mkdir()
    base_env = {"HOME": str(fake_home)}
    passed = 0

    def ok(name):
        nonlocal passed
        passed += 1
        print(f"  [OK] {name}")

    try:
        # ------------------------------------------------------------------
        # 1. Full protocol 11 round-trip against real switch/files.c
        # ------------------------------------------------------------------
        sd1 = work / "sd1"
        (sd1 / "switch").mkdir(parents=True)
        local1 = work / "local1"
        local1.mkdir()

        empty = local1 / "empty.bin"
        empty.write_bytes(b"")
        small = local1 / "small.bin"
        small.write_bytes(os.urandom(70_000))
        big = local1 / "big.bin"
        big.write_bytes(os.urandom(1_600_000))  # > 512 KiB test HASH_SLICE -> 4 slices!
        small_v2 = local1 / "small_v2.bin"
        small_v2.write_bytes(os.urandom(70_000))

        with run_server(server_bin, sd1, ["--title-id", "0100cd801ce5e000"]) as srv:
            # status + SYS_INFO
            r = cli(nx_bin, srv.port, ["status"], base_env)
            assert r.returncode == 0, r.stderr
            st = json.loads(r.stdout)
            assert st["connected"] and st["file_hash"] and st["sys_info"] and st["replace_set"]
            assert st["running_title_id"] == "0100cd801ce5e000"
            assert st["sd_free_bytes"] == 25834356736 and st["sd_total_bytes"] == 96519323648
            assert st["home_ready"] is True
            ok("protocol 11 status + SYS_INFO (running_title_id, SD space, home_ready)")

            # Auth refusal exit code (5)
            r = cli(nx_bin, srv.port, ["status"], base_env, token="wrong-token-123456")
            assert r.returncode == 5, (r.returncode, r.stderr)
            ok("LAN 401 auth failure exits with Refused (5)")

            # mkdir + push + multi-slice hash + pull + multi-page ls (> 5 entries)
            assert cli(nx_bin, srv.port, ["mkdir", "/switch/demo"], base_env).returncode == 0
            for idx in range(7):
                p = local1 / f"f{idx}.txt"
                p.write_text(f"item-{idx}")
                assert cli(nx_bin, srv.port, ["push", str(p), f"/switch/demo/f{idx}.txt"], base_env).returncode == 0
            r = cli(nx_bin, srv.port, ["ls", "/switch/demo"], base_env)
            assert r.returncode == 0, r.stderr
            names = sorted(e["name"] for e in json.loads(r.stdout)["entries"])
            assert names == [f"f{i}.txt" for i in range(7)], names
            ok("mkdir + push + multi-page ls (>5 entries)")

            for loc, rem in [(empty, "/switch/empty.bin"), (small, "/switch/small.bin"), (big, "/switch/big.bin")]:
                assert cli(nx_bin, srv.port, ["push", str(loc), rem], base_env).returncode == 0
                h = cli(nx_bin, srv.port, ["hash", rem], base_env)
                assert h.returncode == 0, h.stderr
                hj = json.loads(h.stdout)
                assert hj["sha256"] == sha256_file(loc) and hj["bytes"] == loc.stat().st_size
            pulled = local1 / "big_pulled.bin"
            assert cli(nx_bin, srv.port, ["pull", "/switch/big.bin", str(pulled)], base_env).returncode == 0
            assert sha256_file(pulled) == sha256_file(big)
            r = cli(nx_bin, srv.port, ["hash", "/switch/missing.bin"], base_env)
            assert r.returncode == 4 and "hash /switch/missing.bin:" in r.stderr
            ok("on-Switch hash (0B, small, multi-slice >HASH_SLICE, missing=exit 4) + pull verify")

            # Guarded replace with host backup + sd_hash verify
            r = cli(nx_bin, srv.port, [
                "replace", "--yes", "--expect-sha256", sha256_file(small),
                str(small_v2), "/switch/small.bin"
            ], base_env)
            assert r.returncode == 0, r.stderr
            rj = json.loads(r.stdout)
            assert rj["verified_by"] == "sd_hash" and Path(rj["backup"]).is_file()
            assert sha256_file(sd1 / "switch/small.bin") == sha256_file(small_v2)
            ok("guarded single replace with host backup and sd_hash read-back")

        # ------------------------------------------------------------------
        # 2. Wire compatibility: new host against v0.3.3 (cap=10) & cap=8
        # ------------------------------------------------------------------
        sd2 = work / "sd2"
        (sd2 / "switchroot/w").mkdir(parents=True)
        bl33 = sd2 / "switchroot/w/bl33.bin"
        bl33.write_bytes(b"v033-orig-bl33")
        bl33_new = local1 / "bl33_new.bin"
        bl33_new.write_bytes(b"v033-next-bl33")

        with run_server(server_bin, sd2, ["--cap", "10"]) as srv:
            st = json.loads(cli(nx_bin, srv.port, ["status"], base_env).stdout)
            assert st["connected"] and st["file_replace"] and not st["file_hash"] and not st["replace_set"]
            assert "sd_free_bytes" not in st
            r = cli(nx_bin, srv.port, ["hash", "/switchroot/w/bl33.bin"], base_env)
            assert r.returncode == 5, (r.returncode, r.stderr)
            r = cli(nx_bin, srv.port, [
                "replace", "--yes", "--sd-backup", "/switchroot/w/bl33.bak",
                str(bl33_new), "/switchroot/w/bl33.bin"
            ], base_env)
            assert r.returncode == 5 and bl33.read_bytes() == b"v033-orig-bl33"
            r = cli(nx_bin, srv.port, [
                "replace", "--yes", "--expect-sha256", "0" * 64,
                str(bl33_new), "/switchroot/w/bl33.bin"
            ], base_env)
            assert r.returncode == 5 and bl33.read_bytes() == b"v033-orig-bl33"
            r = cli(nx_bin, srv.port, [
                "replace", "--yes", "--expect-sha256", sha256_bytes(b"v033-orig-bl33"),
                str(bl33_new), "/switchroot/w/bl33.bin"
            ], base_env)
            assert r.returncode == 0, r.stderr
            assert json.loads(r.stdout)["verified_by"] == "read_back"
            assert bl33.read_bytes() == b"v033-next-bl33"
            ok("wire compatibility: new host <-> v0.3.3 (cap=10) Switch C server")

        # ------------------------------------------------------------------
        # 3. Malformed & truncated replies (no crash, no partial local file!)
        # ------------------------------------------------------------------
        sd3 = work / "sd3"
        (sd3 / "switch").mkdir(parents=True)
        (sd3 / "switch/data.bin").write_bytes(os.urandom(4096))

        for mode, cmd_args in [
            ("unterminated_http", ["status"]),
            ("trunc_status", ["status"]),
            ("bad_id", ["ls", "/switch"]),
            ("zero_frame", ["ls", "/switch"]),
            ("oversize_frame", ["ls", "/switch"]),
            ("trunc_reply", ["ls", "/switch"]),
            ("bad_hash_body", ["hash", "/switch/data.bin"]),
        ]:
            with run_server(server_bin, sd3, ["--corrupt", mode]) as srv:
                r = cli(nx_bin, srv.port, cmd_args, base_env)
                assert r.returncode != 0, f"expected failure for {mode}, got stdout={r.stdout}"
        # Truncated download stream must NOT leave a partial local file behind!
        part_target = local1 / "never_partial.bin"
        with run_server(server_bin, sd3, ["--corrupt", "trunc_stream"]) as srv:
            r = cli(nx_bin, srv.port, ["pull", "/switch/data.bin", str(part_target)], base_env)
            assert r.returncode == 3, (r.returncode, r.stderr)
            assert not part_target.exists(), "truncated pull left a partial local file!"
        ok("malformed/truncated replies rejected cleanly with no partial local file")

        # ------------------------------------------------------------------
        # 4. Multi-file replace-set: disconnect during upload, pre-commit,
        #    post-commit (lost reply!), rename rollback, and deterministic hash recovery
        # ------------------------------------------------------------------
        lib_v1, lib_v2 = b"OLD-LIB-" * 4000, b"NEW-LIB-" * 4000
        apk_v1, apk_v2 = b"OLD-APK-" * 5000, b"NEW-APK-" * 5000
        f_lib2 = local1 / "lib_v2.so"
        f_apk2 = local1 / "code_v2.apk"
        f_lib2.write_bytes(lib_v2)
        f_apk2.write_bytes(apk_v2)

        def setup_pair_sd(name):
            d = work / name
            (d / "switch/peak").mkdir(parents=True)
            (d / "switch/peak/lib.so").write_bytes(lib_v1)
            (d / "switch/peak/code.apk").write_bytes(apk_v1)
            return d

        def pair_cmd():
            return [
                "replace-set", "--yes", "--allow-dir", "/switch/peak",
                "--file", str(f_lib2), "/switch/peak/lib.so",
                "--expect-sha256", sha256_bytes(lib_v1), "--sd-backup", "/switch/peak/lib.bak",
                "--file", str(f_apk2), "/switch/peak/code.apk",
                "--expect-sha256", sha256_bytes(apk_v1), "--sd-backup", "/switch/peak/code.bak",
            ]

        # 4A. Disconnect mid-upload of file 2 -> exit 3, Switch resets file 2's .part,
        #     host names file 1's leftover staged path, and hash proves BOTH originals intact.
        sd4a = setup_pair_sd("sd4a")
        with run_server(server_bin, sd4a, ["--drop-upload-bytes", "40000"]) as srv:
            r = cli(nx_bin, srv.port, pair_cmd(), base_env)
            assert r.returncode == 3 and "original files remain in place" in r.stderr, (r.returncode, r.stderr)
            assert "leftover staged file(s) on SD: /nx-connect-stage-" in r.stderr, r.stderr
            leftover = r.stderr.split("leftover staged file(s) on SD: ", 1)[1].strip()
            h_lib = json.loads(cli(nx_bin, srv.port, ["hash", "/switch/peak/lib.so"], base_env).stdout)
            h_apk = json.loads(cli(nx_bin, srv.port, ["hash", "/switch/peak/code.apk"], base_env).stdout)
            assert h_lib["sha256"] == sha256_bytes(lib_v1) and h_apk["sha256"] == sha256_bytes(apk_v1)
            # Clean up the named leftover staged file via exact-path rm.
            assert cli(nx_bin, srv.port, ["rm", "--yes", leftover], base_env).returncode == 0
            assert not list(sd4a.glob("nx-connect-*.part"))
        ok("replace-set disconnect mid-upload -> exit 3, names leftover stage, originals verified by hash")

        # 4B. Disconnect RIGHT BEFORE REPLACE_SET (op 29) -> exit 3 + unverified, hash proves OLD intact!
        sd4b = setup_pair_sd("sd4b")
        with run_server(server_bin, sd4b, ["--drop-before-op", "29"]) as srv:
            r = cli(nx_bin, srv.port, pair_cmd(), base_env)
            assert r.returncode == 3 and "unverified" in r.stderr, (r.returncode, r.stderr)
            # Deterministic recovery by hash (no blind write retry!) identifies OLD state.
            h_lib = json.loads(cli(nx_bin, srv.port, ["hash", "/switch/peak/lib.so"], base_env).stdout)
            h_apk = json.loads(cli(nx_bin, srv.port, ["hash", "/switch/peak/code.apk"], base_env).stdout)
            assert h_lib["sha256"] == sha256_bytes(lib_v1) and h_apk["sha256"] == sha256_bytes(apk_v1)
            assert not (sd4b / "switch/peak/lib.bak").exists()
        ok("replace-set disconnect right before commit -> exit 3, hash proves OLD state")

        # 4C. Disconnect RIGHT AFTER REPLACE_SET (lost reply!) -> exit 3 + unverified, hash proves NEW!
        sd4c = setup_pair_sd("sd4c")
        with run_server(server_bin, sd4c, ["--drop-after-op", "29"]) as srv:
            r = cli(nx_bin, srv.port, pair_cmd(), base_env)
            assert r.returncode == 3 and "unverified" in r.stderr, (r.returncode, r.stderr)
            # Deterministic recovery by hash detects commit succeeded — caller must NOT retry!
            h_lib = json.loads(cli(nx_bin, srv.port, ["hash", "/switch/peak/lib.so"], base_env).stdout)
            h_apk = json.loads(cli(nx_bin, srv.port, ["hash", "/switch/peak/code.apk"], base_env).stdout)
            hb_lib = json.loads(cli(nx_bin, srv.port, ["hash", "/switch/peak/lib.bak"], base_env).stdout)
            hb_apk = json.loads(cli(nx_bin, srv.port, ["hash", "/switch/peak/code.bak"], base_env).stdout)
            assert h_lib["sha256"] == sha256_bytes(lib_v2) and h_apk["sha256"] == sha256_bytes(apk_v2)
            assert hb_lib["sha256"] == sha256_bytes(lib_v1) and hb_apk["sha256"] == sha256_bytes(apk_v1)
        ok("replace-set lost reply after commit -> exit 3, hash proves NEW state + OLD backups")

        # 4D. Inject rename failure at every step 0..3 -> Switch C rolls back, host removes staged .part!
        for bit in range(4):
            sd4d = setup_pair_sd(f"sd4d_{bit}")
            with run_server(server_bin, sd4d, ["--fail-rename-mask", str(1 << bit)]) as srv:
                r = cli(nx_bin, srv.port, pair_cmd(), base_env)
                assert r.returncode != 0 and "Swap rolled back" in r.stderr, (bit, r.returncode, r.stderr)
                assert (sd4d / "switch/peak/lib.so").read_bytes() == lib_v1
                assert (sd4d / "switch/peak/code.apk").read_bytes() == apk_v1
                assert not (sd4d / "switch/peak/lib.bak").exists()
                assert not (sd4d / "switch/peak/code.bak").exists()
                assert not list(sd4d.glob("nx-connect-stage-*.part")), f"leftover stage on bit={bit}"
        ok("replace-set rename failure at steps 0..3 -> Switch C rollback + host stage cleanup")

        # 4E. Double failure during rollback -> RESTORE_FAILED names backup paths cleanly.
        sd4e = setup_pair_sd("sd4e")
        with run_server(server_bin, sd4e, ["--fail-rename-mask", str((1 << 2) | (1 << 3))]) as srv:
            r = cli(nx_bin, srv.port, pair_cmd(), base_env)
            assert r.returncode != 0 and "restore failed" in r.stderr, (r.returncode, r.stderr)
            assert "/switch/peak/lib.bak" in r.stderr and "/switch/peak/code.bak" in r.stderr, r.stderr
            assert (sd4e / "switch/peak/lib.bak").read_bytes() == lib_v1
            assert (sd4e / "switch/peak/code.bak").read_bytes() == apk_v1
        ok("replace-set RESTORE_FAILED names surviving SD backups without retrying")

        # 4F. 2-file replace-set WITHOUT --sd-backup saves verified host backups and deletes temp .old.
        sd4f = setup_pair_sd("sd4f")
        with run_server(server_bin, sd4f) as srv:
            r = cli(nx_bin, srv.port, [
                "replace-set", "--yes", "--allow-dir", "/switch/peak",
                "--file", str(f_lib2), "/switch/peak/lib.so", "--expect-sha256", sha256_bytes(lib_v1),
                "--file", str(f_apk2), "/switch/peak/code.apk", "--expect-sha256", sha256_bytes(apk_v1),
            ], base_env)
            assert r.returncode == 0, (r.returncode, r.stderr)
            rj = json.loads(r.stdout)
            assert rj["state"] == "replaced" and rj["count"] == 2
            for entry, orig in zip(rj["files"], [lib_v1, apk_v1]):
                assert Path(entry["backup"]).read_bytes() == orig
            assert (sd4f / "switch/peak/lib.so").read_bytes() == lib_v2
            assert (sd4f / "switch/peak/code.apk").read_bytes() == apk_v2
            assert not list(sd4f.glob("nx-connect-old-*.old"))
            assert not list(sd4f.glob("nx-connect-stage-*.part"))
        ok("replace-set without --sd-backup creates verified host backups and cleans temp .old")

        # ------------------------------------------------------------------
        # 5. wait across home_ready=false -> true + mid-settle drop, and offline timeout (exit 3)
        # ------------------------------------------------------------------
        sd5 = work / "sd5"
        sd5.mkdir()
        with run_server(server_bin, sd5, ["--home-ready-after", "2", "--drop-status-at", "3"]) as srv:
            r = cli(nx_bin, srv.port, ["wait", "--timeout", "10", "--settle", "1"], base_env)
            assert r.returncode == 0, (r.returncode, r.stderr)
            wj = json.loads(r.stdout)
            assert wj["connected"] and wj["home_ready"] is True and wj["settled_ms"] >= 900
        # Closed port -> wait times out with exit code 3 (Disconnected).
        r = cli(nx_bin, srv.port, ["wait", "--timeout", "1", "--settle", "0"], base_env)
        assert r.returncode == 3, (r.returncode, r.stderr)
        ok("wait survives home_ready=false + mid-settle drop, exits 3 on offline timeout")

        # ------------------------------------------------------------------
        # 6. Horizon FAT32 hidden non-ASCII file + 0x202 diagnostic end-to-end
        # ------------------------------------------------------------------
        sd6 = work / "sd6"
        (sd6 / "switch/h").mkdir(parents=True)
        (sd6 / "switch/h/live.bin").write_bytes(b"live-v1")
        (sd6 / "switch/h/café.bak").write_bytes(b"hidden-backup")
        new_h = local1 / "live_v2.bin"
        new_h.write_bytes(b"live-v2")

        with run_server(server_bin, sd6, ["--hide-non-ascii", "--reject-horizon-non-ascii"]) as srv:
            # ls hides café.bak, yet hash finds it directly!
            lsj = json.loads(cli(nx_bin, srv.port, ["ls", "/switch/h"], base_env).stdout)
            assert [e["name"] for e in lsj["entries"]] == ["live.bin"]
            hj = json.loads(cli(nx_bin, srv.port, ["hash", "/switch/h/café.bak"], base_env).stdout)
            assert hj["sha256"] == sha256_bytes(b"hidden-backup")

            # replace-set refuses hidden non-ASCII backup BEFORE staging any upload!
            r = cli(nx_bin, srv.port, [
                "replace-set", "--yes",
                "--file", str(new_h), "/switch/h/live.bin",
                "--expect-sha256", sha256_bytes(b"live-v1"),
                "--sd-backup", "/switch/h/café.bak",
            ], base_env)
            assert r.returncode == 5 and "already exists" in r.stderr, (r.returncode, r.stderr)
            assert (sd6 / "switch/h/live.bin").read_bytes() == b"live-v1"
            assert not list(sd6.glob("nx-connect-stage-*.part"))

            # Unsupported non-ASCII (CAFÉ.bak) returns 0x202 at REPLACE_SET -> rollback + Horizon hint + exit 4!
            r = cli(nx_bin, srv.port, [
                "replace-set", "--yes",
                "--file", str(new_h), "/switch/h/live.bin",
                "--expect-sha256", sha256_bytes(b"live-v1"),
                "--sd-backup", "/switch/h/CAFÉ.bak",
            ], base_env)
            assert r.returncode == 4, (r.returncode, r.stderr)
            assert "Swap rolled back" in r.stderr and "Horizon FAT32 also returns 0x202" in r.stderr, r.stderr
            assert (sd6 / "switch/h/live.bin").read_bytes() == b"live-v1"
            assert not list(sd6.glob("nx-connect-stage-*.part"))

            # Exact-path rm removes the hidden non-ASCII file even though ls hid it!
            assert cli(nx_bin, srv.port, ["rm", "--yes", "/switch/h/café.bak"], base_env).returncode == 0
            assert not (sd6 / "switch/h/café.bak").exists()
        ok("Horizon FAT32 hidden non-ASCII backup probe, 0x202 rollback+hint, and exact-path rm")

        # ------------------------------------------------------------------
        # 7. Real MCP stdio JSON-RPC server against real switch/files.c
        # ------------------------------------------------------------------
        sd7 = setup_pair_sd("sd7")
        mcp_files = work / "mcp_files"
        mcp_files.mkdir()
        (mcp_files / "lib_v2.so").write_bytes(lib_v2)
        (mcp_files / "code_v2.apk").write_bytes(apk_v2)

        with run_server(server_bin, sd7) as srv:
            env = os.environ.copy()
            env.update(base_env)
            env["NX_TRANSPORT"] = "lan"
            env["NX_LAN_HOST"] = f"127.0.0.1:{srv.port}"
            env["NX_LAN_TOKEN"] = TOKEN
            env["NX_FILES"] = str(mcp_files)
            env["NX_ALLOW_DIR"] = "/switch/peak"
            mcp = subprocess.Popen(
                [str(nx_bin), "mcp"],
                env=env,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                def rpc(msg):
                    mcp.stdin.write(json.dumps(msg) + "\n")
                    mcp.stdin.flush()
                    return json.loads(mcp.stdout.readline())

                init = rpc({
                    "jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "clientInfo": {"name": "e2e", "version": "1"},
                    },
                })
                assert "result" in init, init
                mcp.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
                mcp.stdin.flush()

                # v1.0 MCP stability contract: verify exact tools/list surface and confirm
                # destructive close / reboot --force are NEVER exposed in MCP.
                r_list = rpc({"jsonrpc": "2.0", "id": 10, "method": "tools/list", "params": {}})
                tools = {t["name"]: t for t in r_list["result"]["tools"]}
                expected_tools = {
                    "boot_entries", "controller_detach", "controller_input", "device_build",
                    "device_reboot", "device_status", "device_unlock", "device_update",
                    "file_delete", "file_download", "file_hash", "file_list", "file_mkdir",
                    "file_move", "file_replace", "file_replace_set", "file_upload",
                    "game_install", "lan_status", "screenshot", "title_list",
                }
                assert set(tools.keys()) == expected_tools, f"MCP tool drift: {sorted(tools.keys())}"
                for name in tools:
                    assert "close" not in name, f"destructive close must stay CLI-only: {name}"
                reboot_props = tools["device_reboot"].get("inputSchema", {}).get("properties", {})
                assert "force" not in reboot_props, f"reboot --force must stay CLI-only: {reboot_props}"

                # device_status returns protocol 11 fields
                r_st = rpc({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                            "params": {"name": "device_status", "arguments": {}}})
                st_obj = json.loads(r_st["result"]["content"][0]["text"])
                assert st_obj["file_hash"] and st_obj["replace_set"] and st_obj["sd_free_bytes"] > 0

                # file_hash matches live file
                r_h = rpc({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                           "params": {"name": "file_hash", "arguments": {"path": "/switch/peak/lib.so"}}})
                assert json.loads(r_h["result"]["content"][0]["text"])["sha256"] == sha256_bytes(lib_v1)

                # file_upload outside NX_ALLOW_DIR is refused!
                r_bad = rpc({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
                             "params": {"name": "file_upload",
                                        "arguments": {"local": "lib_v2.so", "remote": "/switch/outside.bin"}}})
                assert r_bad["result"].get("isError") is True, r_bad
                assert not (sd7 / "switch/outside.bin").exists()

                # file_replace_set swaps both files cleanly inside NX_ALLOW_DIR
                r_set = rpc({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
                             "params": {"name": "file_replace_set", "arguments": {
                                 "confirm": True,
                                 "items": [
                                     {"local": "lib_v2.so", "remote": "/switch/peak/lib.so",
                                      "expected_sha256": sha256_bytes(lib_v1), "sd_backup": "/switch/peak/lib.bak"},
                                     {"local": "code_v2.apk", "remote": "/switch/peak/code.apk",
                                      "expected_sha256": sha256_bytes(apk_v1), "sd_backup": "/switch/peak/code.bak"},
                                 ],
                             }}})
                assert not r_set["result"].get("isError"), r_set
                assert (sd7 / "switch/peak/lib.so").read_bytes() == lib_v2
                assert (sd7 / "switch/peak/code.apk").read_bytes() == apk_v2
            finally:
                mcp.stdin.close()
                mcp.wait(timeout=5)
        ok("real MCP stdio server (device_status, file_hash, NX_ALLOW_DIR refusal, file_replace_set)")

        # 17. Protocol 12 extended status: clocks, temps, charging, foreground, running_hbl, unreadable sensors, and cap=11 compat
        sd8 = work / "sd8"
        sd8.mkdir()
        with run_server(server_bin, sd8, ["--title-id", "0100CD801CE5E000", "--hbl"]) as srv:
            r = cli(nx_bin, srv.port, ["status"], base_env)
            assert r.returncode == 0, r.stderr
            st = json.loads(r.stdout)
            assert st["extended_status"] is True and st["app_control"] is True
            assert st["running_title_id"] == "0100cd801ce5e000" and st["running_hbl"] is True
            assert st["foreground"] == "game" and st["charging"] is True and st["charger_type"] == "usb"
            assert st["cpu_mhz"] == 1785.0 and st["gpu_mhz"] == 614.4 and st["mem_mhz"] == 1600.0
            assert st["soc_temp_c"] == 43.2 and st["pcb_temp_c"] == 36.5
        with run_server(server_bin, sd8, ["--foreground", "3", "--unreadable-sensors"]) as srv:
            r = cli(nx_bin, srv.port, ["status"], base_env)
            assert r.returncode == 0, r.stderr
            st = json.loads(r.stdout)
            assert st["foreground"] == "system_message" and st["home_ready"] is True
            for k in ("cpu_mhz", "gpu_mhz", "mem_mhz", "soc_temp_c", "pcb_temp_c", "charging", "charger_type"):
                assert k not in st, f"expected {k} omitted when unreadable: {st}"
        with run_server(server_bin, sd8, ["--cap", "11"]) as srv:
            r = cli(nx_bin, srv.port, ["status"], base_env)
            assert r.returncode == 0, r.stderr
            st = json.loads(r.stdout)
            assert st["sys_info"] is True and st["extended_status"] is False and st["app_control"] is False
            assert "cpu_mhz" not in st and "foreground" not in st
        ok("protocol 12 extended status (clocks, temps, charging, foreground, running_hbl, unreadable sensors, cap=11 compat)")

        # 18. close --yes --title refusals (missing --yes, no game, wrong title, cap=11) and matching close
        with run_server(server_bin, sd8) as srv:
            r_no_yes = cli(nx_bin, srv.port, ["close", "--title", "0100CD801CE5E000"], base_env)
            assert r_no_yes.returncode == 5 and "--yes" in r_no_yes.stderr
            r_no_app = cli(nx_bin, srv.port, ["close", "--yes", "--title", "0100CD801CE5E000"], base_env)
            assert r_no_app.returncode == 5 and "no application is running" in r_no_app.stderr
        with run_server(server_bin, sd8, ["--title-id", "0100AAAA11110000"]) as srv:
            r_wrong = cli(nx_bin, srv.port, ["close", "--yes", "--title", "0100CD801CE5E000"], base_env)
            assert r_wrong.returncode == 5 and "0100aaaa11110000" in r_wrong.stderr
            # Matching title closes cleanly and transitions status back to running_title_id=none, foreground=home_or_system_dialog
            r_ok = cli(nx_bin, srv.port, ["close", "--yes", "--title", "0100AAAA11110000"], base_env)
            assert r_ok.returncode == 0, r_ok.stderr
            closed = json.loads(r_ok.stdout)
            assert closed["closed"] is True and closed["exited"] is True and closed["title_id"] == "0100aaaa11110000"
            st_after = json.loads(cli(nx_bin, srv.port, ["status"], base_env).stdout)
            assert st_after["running_title_id"] == "none" and st_after["foreground"] == "home_or_system_dialog"
        with run_server(server_bin, sd8, ["--cap", "11", "--title-id", "0100CD801CE5E000"]) as srv:
            r_old_close = cli(nx_bin, srv.port, ["close", "--yes", "--title", "0100CD801CE5E000"], base_env)
            assert r_old_close.returncode == 5
            r_old_force = cli(nx_bin, srv.port, ["reboot", "--yes", "--force"], base_env)
            assert r_old_force.returncode == 5
        ok("close --yes --title refusals, match termination, and cap=11 close/force-reboot refusal")

        # 19. Old/new lan-status compatibility: cap=4 refusal, v1 fallback (cap=10/12), v2 Wi-Fi/Ethernet/down
        with run_server(server_bin, sd8, ["--cap", "4"]) as srv:
            r_no_lan = cli(nx_bin, srv.port, ["lan-status"], base_env)
            assert r_no_lan.returncode == 5, (r_no_lan.returncode, r_no_lan.stderr)
        with run_server(server_bin, sd8, ["--cap", "10", "--lan-v1-only"]) as srv:
            r_v1 = cli(nx_bin, srv.port, ["lan-status"], base_env)
            assert r_v1.returncode == 0, r_v1.stderr
            st = json.loads(r_v1.stdout)
            assert st["enabled"] is True and st["listening"] is True and st["switch_ip"] == "127.0.0.1"
            assert "link_state" not in st and "network_match" not in st
        with run_server(server_bin, sd8, ["--cap", "12", "--lan-v1-only"]) as srv:
            r_v1_12 = cli(nx_bin, srv.port, ["lan-status"], base_env)
            assert r_v1_12.returncode == 0, r_v1_12.stderr
            st = json.loads(r_v1_12.stdout)
            assert st["listening"] is True and "link_state" not in st
        with run_server(server_bin, sd8, ["--cap", "12"]) as srv:
            r_v2 = cli(nx_bin, srv.port, ["lan-status"], base_env)
            assert r_v2.returncode == 0, r_v2.stderr
            st = json.loads(r_v2.stdout)
            assert st["link_state"] == "connected" and st["connection_type"] == "wifi"
            assert st["wifi_bars"] == 3 and st["network_match"] == "unknown"
        with run_server(server_bin, sd8, ["--cap", "12", "--lan-ethernet"]) as srv:
            r_eth = cli(nx_bin, srv.port, ["lan-status"], base_env)
            assert r_eth.returncode == 0, r_eth.stderr
            st = json.loads(r_eth.stdout)
            assert st["connection_type"] == "ethernet" and "wifi_bars" not in st
        with run_server(server_bin, sd8, ["--cap", "12", "--lan-down"]) as srv:
            r_dn = cli(nx_bin, srv.port, ["lan-status"], base_env)
            assert r_dn.returncode == 0, r_dn.stderr
            st = json.loads(r_dn.stdout)
            assert st["listening"] is False and st["switch_ip"] is None and st["link_state"] == "down"
        ok("lan-status compatibility (cap=4 exit 5, v0.3.3..v0.5.0 v1 fallback, v2 wifi/ethernet/down)")

        # 20. Offline lan-diagnose CLI (Jan 1 reconstruction from real CLI captures, successful legacy Wi-Fi,
        # mixed/partial evidence, v2 fixtures, malformed inputs, zero secret leakage, no live probes)
        diag_dir = work / "diag"
        diag_dir.mkdir()
        offline_env = {"HOME": str(fake_home), "PATH": os.environ.get("PATH", "")}

        # Capture real CLI output shapes directly from e2e_server emulating v0.5.0 (cap=12, v1 lan-status).
        with run_server(server_bin, sd8, ["--cap", "12", "--lan-v1-only"]) as srv:
            real_st = cli(nx_bin, srv.port, ["status"], base_env)
            real_lan = cli(nx_bin, srv.port, ["lan-status"], base_env)
            assert real_st.returncode == 0 and real_lan.returncode == 0
        v050_st_f = diag_dir / "v050-status.json"
        v050_lan_f = diag_dir / "v050-lan.json"
        v050_st_f.write_text(real_st.stdout)
        # Inject synthetic sensitive fields into a copy to prove non-leakage alongside real CLI output shape.
        lan_with_secrets = json.loads(real_lan.stdout)
        lan_with_secrets["switch_ip"] = "192.168.99.42"
        lan_with_secrets["token"] = "DO-NOT-LEAK-TOK"
        lan_with_secrets["ssid"] = "DO-NOT-LEAK-SSID"
        v050_lan_f.write_text(json.dumps(lan_with_secrets))

        # 20a. Sanitized Jan 1 failure reconstruction (documented older-module example verbatim!)
        r_jan1 = subprocess.run(
            [str(nx_bin), "lan-diagnose", "--lan-status", str(v050_lan_f), "--status", str(v050_st_f),
             "--tcp", "no-route", "--discovery", "timeout"],
            env=offline_env, capture_output=True, text=True, timeout=10,
        )
        assert r_jan1.returncode == 0, r_jan1.stderr
        d_jan1 = json.loads(r_jan1.stdout)
        assert d_jan1["classification"] == "legacy_unknown_link"
        assert d_jan1["observed"]["lan_info_version"] == "v1_legacy"
        assert d_jan1["observed"]["tcp_probe"] == "unreachable"
        assert d_jan1["observed"]["udp_discovery"] == "timeout"
        assert "does not" in " ".join(d_jan1["caveats"]).lower() or "do not assume" in " ".join(d_jan1["caveats"]).lower()
        for leak in ("DO-NOT-LEAK-TOK", "DO-NOT-LEAK-SSID", "192.168.99.42"):
            assert leak not in r_jan1.stdout and leak not in r_jan1.stderr

        # 20b. Successful legacy v0.5.0 Wi-Fi case -> healthy + legacy v1 caveat
        r_leg_ok = subprocess.run(
            [str(nx_bin), "lan-diagnose", "--lan-status", str(v050_lan_f), "--status", str(v050_st_f),
             "--tcp", "ok", "--discovery", "ok"],
            env=offline_env, capture_output=True, text=True, timeout=10,
        )
        assert r_leg_ok.returncode == 0, r_leg_ok.stderr
        d_leg_ok = json.loads(r_leg_ok.stdout)
        assert d_leg_ok["classification"] == "healthy"
        assert any("legacy v1" in c for c in d_leg_ok["caveats"])

        # 20c. Combined v2 bundle + mixed/partial evidence checks
        bundle_f = diag_dir / "bundle-v2.json"
        bundle_f.write_text(json.dumps({
            "lan_status": {
                "enabled": True, "listening": True, "port": 7331, "switch_ip": "192.168.1.117",
                "link_state": "connected", "connection_type": "wifi", "wifi_bars": 3, "network_match": "same",
            },
            "status": {"connected": True, "lan_support": True, "home_ready": True, "running_title_id": "none"},
            "tcp_probe": "ok",
            "udp_discovery": "timeout",
        }))
        r_d2 = subprocess.run(
            [str(nx_bin), "lan-diagnose", "--bundle", str(bundle_f)],
            env=offline_env, capture_output=True, text=True, timeout=10,
        )
        assert r_d2.returncode == 0 and json.loads(r_d2.stdout)["classification"] == "discovery_failed_after_tcp_ok"

        r_d3 = subprocess.run(
            [str(nx_bin), "lan-diagnose", "--bundle", str(bundle_f), "--tcp", "unreachable", "--discovery", "unknown"],
            env=offline_env, capture_output=True, text=True, timeout=10,
        )
        assert r_d3.returncode == 0 and json.loads(r_d3.stdout)["classification"] == "unreachable_despite_listener"

        # Contradictory probes (TCP unreachable + discovery ok) -> inconsistent_evidence
        r_inc = subprocess.run(
            [str(nx_bin), "lan-diagnose", "--bundle", str(bundle_f), "--tcp", "unreachable", "--discovery", "ok"],
            env=offline_env, capture_output=True, text=True, timeout=10,
        )
        assert r_inc.returncode == 0 and json.loads(r_inc.stdout)["classification"] == "inconsistent_evidence"

        # Discovery timeout without TCP probe on v2 -> discovery_failed_tcp_untested
        r_untested = subprocess.run(
            [str(nx_bin), "lan-diagnose", "--bundle", str(bundle_f), "--tcp", "unknown", "--discovery", "timeout"],
            env=offline_env, capture_output=True, text=True, timeout=10,
        )
        assert r_untested.returncode == 0 and json.loads(r_untested.stdout)["classification"] == "discovery_failed_tcp_untested"

        # Malformed JSON -> exit 2 (Usage), no raw content leaked
        bad_f = diag_dir / "bad.json"
        bad_f.write_text("{RAW_SECRET_SNIPPET")
        r_bad = subprocess.run(
            [str(nx_bin), "lan-diagnose", "--lan-status", str(bad_f)],
            env=offline_env, capture_output=True, text=True, timeout=10,
        )
        assert r_bad.returncode == 2 and "RAW_SECRET_SNIPPET" not in r_bad.stderr
        ok("offline lan-diagnose CLI (Jan 1 reconstruction, legacy success, mixed evidence, malformed exit 2, zero leaks)")

        print(f"\nALL {passed} END-TO-END SUITES PASSED")
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        print(f"usage: {sys.argv[0]} NX_CONNECT_BIN E2E_SERVER_BIN", file=sys.stderr)
        sys.exit(2)
    run_all(Path(sys.argv[1]), Path(sys.argv[2]))
