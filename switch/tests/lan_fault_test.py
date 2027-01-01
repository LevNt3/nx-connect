#!/usr/bin/env python3
"""Bad-network LAN fault-injection & security harness.

Runs the REAL Rust `nx-connect` binary over TCP against the REAL Switch C
`files.c` server (`e2e_server`) through a configurable fault-injecting TCP
proxy (delay, tiny-segment fragmentation, mid-transfer drops, transient
handshake drops, trickle-stall, zombie idle sessions, and LAN security checks).
"""
import hashlib
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

TOKEN = "lan-fault-test-token-0123456789abcdef"


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


class E2EServer:
    def __init__(self, server_bin: Path, sd_root: Path, extra_args=None):
        cmd = [str(server_bin), "--sd-root", str(sd_root), "--token", TOKEN] + list(extra_args or [])
        self.proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        line = self.proc.stdout.readline().strip()
        assert line.startswith("PORT="), f"server failed: {line!r} {self.proc.stderr.read()}"
        self.port = int(line.split("=", 1)[1])

    def close(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()


class FaultProxy:
    """TCP fault-injecting proxy in front of E2EServer."""

    def __init__(
        self,
        backend_port: int,
        *,
        frag_size: int = 0,
        delay_ms: float = 0.0,
        drop_c2s_after: int = 0,
        drop_s2c_after: int = 0,
        fail_first_n_conns: int = 0,
        trickle_handshake: bool = False,
    ):
        self.backend_port = backend_port
        self.frag_size = frag_size
        self.delay_s = delay_ms / 1000.0
        self.drop_c2s_after = drop_c2s_after
        self.drop_s2c_after = drop_s2c_after
        self.fail_first_n_conns = fail_first_n_conns
        self.trickle_handshake = trickle_handshake
        self.conn_count = 0
        self.stop_evt = threading.Event()
        self.srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.srv.bind(("127.0.0.1", 0))
        self.srv.listen(8)
        self.srv.settimeout(0.2)
        self.port = self.srv.getsockname()[1]
        self.thread = threading.Thread(target=self._serve, daemon=True)
        self.thread.start()

    def _serve(self):
        while not self.stop_evt.is_set():
            try:
                cli, _ = self.srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            self.conn_count += 1
            idx = self.conn_count
            threading.Thread(target=self._handle, args=(cli, idx), daemon=True).start()

    def _handle(self, cli: socket.socket, idx: int):
        try:
            if self.trickle_handshake:
                cli.settimeout(1.0)
                try:
                    cli.recv(4096)
                except OSError:
                    pass
                # Trickle 1 byte every 250ms (well below a per-read 5s timeout, but >5s total).
                payload = b"HTTP/1.1 200 OK\r\nX-Slow: " + b"A" * 200 + b"\r\n\r\n"
                for b in payload:
                    if self.stop_evt.is_set():
                        return
                    try:
                        cli.sendall(bytes([b]))
                    except OSError:
                        return
                    time.sleep(0.25)
                return

            if idx <= self.fail_first_n_conns:
                # Simulate Switch mid-wake / socket reset right after TCP accept.
                cli.settimeout(1.0)
                try:
                    cli.recv(1024)
                except OSError:
                    pass
                cli.close()
                return

            up = socket.create_connection(("127.0.0.1", self.backend_port), timeout=5.0)
        except OSError:
            cli.close()
            return

        done = threading.Event()
        t1 = threading.Thread(
            target=self._pump,
            args=(cli, up, self.drop_c2s_after, done),
            daemon=True,
        )
        t2 = threading.Thread(
            target=self._pump,
            args=(up, cli, self.drop_s2c_after, done),
            daemon=True,
        )
        t1.start()
        t2.start()
        t1.join()
        t2.join()
        for s in (cli, up):
            try:
                s.close()
            except OSError:
                pass

    def _pump(self, src: socket.socket, dst: socket.socket, drop_after: int, done: threading.Event):
        total = 0
        try:
            while not done.is_set() and not self.stop_evt.is_set():
                chunk = src.recv(4096)
                if not chunk:
                    break
                if drop_after > 0 and total + len(chunk) >= drop_after:
                    keep = max(0, drop_after - total)
                    if keep:
                        dst.sendall(chunk[:keep])
                    done.set()
                    for s in (src, dst):
                        try:
                            s.shutdown(socket.SHUT_RDWR)
                        except OSError:
                            pass
                    return
                if self.frag_size > 0:
                    for off in range(0, len(chunk), self.frag_size):
                        dst.sendall(chunk[off : off + self.frag_size])
                        if self.delay_s > 0:
                            time.sleep(self.delay_s)
                else:
                    if self.delay_s > 0:
                        time.sleep(self.delay_s)
                    dst.sendall(chunk)
                total += len(chunk)
        except OSError:
            pass
        finally:
            done.set()
            try:
                dst.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    def close(self):
        self.stop_evt.set()
        try:
            self.srv.close()
        except OSError:
            pass
        self.thread.join(timeout=2)


def run_nx(nx_bin: Path, port: int, args, *, token=TOKEN, timeout=25):
    env = os.environ.copy()
    env["NX_TRANSPORT"] = "lan"
    env["NX_LAN_HOST"] = f"127.0.0.1:{port}"
    env["NX_LAN_TOKEN"] = token
    return subprocess.run(
        [str(nx_bin)] + list(args),
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def run_suite(nx_bin: Path, server_bin: Path, allow_failures: bool = False):
    results = []

    def record(name: str, fn):
        t0 = time.monotonic()
        try:
            detail = fn() or ""
            dt = time.monotonic() - t0
            print(f"  [PASS] {name} ({dt:.2f}s){' — ' + detail if detail else ''}")
            results.append((name, True, detail))
        except Exception as e:
            dt = time.monotonic() - t0
            print(f"  [FAIL] {name} ({dt:.2f}s) — {e}")
            results.append((name, False, str(e)))
            if not allow_failures:
                raise

    with tempfile.TemporaryDirectory(prefix="nx-lan-fault-") as td:
        tmp = Path(td)

        # 1. Heavy fragmentation + latency across status, push, hash, pull, ls, replace
        def test_frag_and_delay():
            sd = tmp / "sd1"
            (sd / "switch").mkdir(parents=True)
            srv = E2EServer(server_bin, sd)
            proxy = FaultProxy(srv.port, frag_size=13, delay_ms=0.2)
            try:
                src = tmp / "frag.bin"
                data = os.urandom(96 * 1024 + 17)
                src.write_bytes(data)
                want = sha256_bytes(data)

                r = run_nx(nx_bin, proxy.port, ["push", str(src), "/switch/frag.bin"])
                assert r.returncode == 0, f"push failed ({r.returncode}): {r.stderr}"
                assert json.loads(r.stdout)["sha256"] == want

                r = run_nx(nx_bin, proxy.port, ["hash", "/switch/frag.bin"])
                assert r.returncode == 0 and json.loads(r.stdout)["sha256"] == want

                out = tmp / "frag-pulled.bin"
                r = run_nx(nx_bin, proxy.port, ["pull", "/switch/frag.bin", str(out)])
                assert r.returncode == 0 and out.read_bytes() == data

                r = run_nx(nx_bin, proxy.port, ["ls", "/switch"])
                assert r.returncode == 0 and any(e["name"] == "frag.bin" for e in json.loads(r.stdout)["entries"])
                return f"{len(data)} B fragmented to 13 B segments"
            finally:
                proxy.close()
                srv.close()

        record("1. fragmented + delayed push/hash/pull/ls", test_frag_and_delay)

        # 2. Mid-upload TCP drop leaves ZERO damaged destination and ZERO .part leftovers
        def test_mid_upload_drop():
            sd = tmp / "sd2"
            (sd / "switch").mkdir(parents=True)
            srv = E2EServer(server_bin, sd)
            proxy = FaultProxy(srv.port, drop_c2s_after=200 * 1024)
            try:
                src = tmp / "big512.bin"
                data = os.urandom(512 * 1024)
                src.write_bytes(data)
                r = run_nx(nx_bin, proxy.port, ["push", str(src), "/switch/big512.bin"])
                assert r.returncode == 3, f"expected exit 3 on mid-upload drop, got {r.returncode}: {r.stderr}"
                assert not (sd / "switch" / "big512.bin").exists(), "partial destination left on SD!"
                parts = list(sd.glob("nx-connect-*.part"))
                assert not parts, f"leftover .part files on SD: {parts}"

                # Retry over healthy direct connection succeeds cleanly
                r2 = run_nx(nx_bin, srv.port, ["push", str(src), "/switch/big512.bin"])
                assert r2.returncode == 0 and (sd / "switch" / "big512.bin").read_bytes() == data
                return "exit=3, no dest, no .part, clean retry"
            finally:
                proxy.close()
                srv.close()

        record("2. mid-upload TCP drop (integrity + .part cleanup)", test_mid_upload_drop)

        # 3. Mid-download TCP drop leaves ZERO partial local file
        def test_mid_download_drop():
            sd = tmp / "sd3"
            (sd / "switch").mkdir(parents=True)
            data = os.urandom(512 * 1024)
            (sd / "switch" / "dl.bin").write_bytes(data)
            srv = E2EServer(server_bin, sd)
            proxy = FaultProxy(srv.port, drop_s2c_after=200 * 1024)
            try:
                dst = tmp / "dl-out.bin"
                r = run_nx(nx_bin, proxy.port, ["pull", "/switch/dl.bin", str(dst)])
                assert r.returncode == 3, f"expected exit 3 on mid-download drop, got {r.returncode}: {r.stderr}"
                assert not dst.exists(), "partial local file left behind after drop!"

                r2 = run_nx(nx_bin, srv.port, ["pull", "/switch/dl.bin", str(dst)])
                assert r2.returncode == 0 and dst.read_bytes() == data
                return "exit=3, no partial local file, clean retry"
            finally:
                proxy.close()
                srv.close()

        record("3. mid-download TCP drop (no partial local file)", test_mid_download_drop)

        # 4. Mid-replace drop before FINISH keeps original intact; drop after FINISH reports exit 3 with exact new bytes
        def test_mid_replace_drops():
            sd = tmp / "sd4"
            (sd / "switch").mkdir(parents=True)
            orig = b"ORIGINAL-DATA-" + os.urandom(300 * 1024)
            new1 = b"NEW-DATA-V1---" + os.urandom(300 * 1024)
            (sd / "switch" / "app.bin").write_bytes(orig)
            f_new = tmp / "app-new.bin"
            f_new.write_bytes(new1)

            srv = E2EServer(server_bin, sd)
            proxy = FaultProxy(srv.port, drop_c2s_after=150 * 1024)
            try:
                r = run_nx(
                    nx_bin,
                    proxy.port,
                    ["replace", "--yes", "--expect-sha256", sha256_bytes(orig), str(f_new), "/switch/app.bin"],
                )
                assert r.returncode == 3, f"expected exit 3, got {r.returncode}: {r.stderr}"
                assert (sd / "switch" / "app.bin").read_bytes() == orig, "original SD file corrupted!"
                assert not list(sd.glob("nx-connect-*")), f"leftover staging files: {list(sd.glob('nx-connect-*'))}"
            finally:
                proxy.close()
                srv.close()

            # Drop reply right after REPLACE_SET commit (op 29)
            srv2 = E2EServer(server_bin, sd, ["--drop-after-op", "29"])
            try:
                r2 = run_nx(
                    nx_bin,
                    srv2.port,
                    [
                        "replace",
                        "--yes",
                        "--expect-sha256",
                        sha256_bytes(orig),
                        "--sd-backup",
                        "/switch/app.bak",
                        str(f_new),
                        "/switch/app.bin",
                    ],
                )
                assert r2.returncode == 3, f"expected exit 3 when FINISH reply lost, got {r2.returncode}"
                assert (sd / "switch" / "app.bin").read_bytes() == new1, "committed replace bytes mismatch"
                assert (sd / "switch" / "app.bak").read_bytes() == orig, "sd-backup bytes mismatch"
                assert not list(sd.glob("nx-connect-*")), "leftover .old/.part after FINISH"
                return "pre-FINISH preserved original; post-FINISH exit=3 with exact new bytes + intact backup"
            finally:
                srv2.close()

        record("4. mid-replace drops before/after FINISH", test_mid_replace_drops)

        # 5. Transient handshake drops (sleep-wake / rebind recovery) — REPRODUCES BUG BEFORE FIX
        def test_transient_handshake_drop():
            sd = tmp / "sd5"
            sd.mkdir()
            srv = E2EServer(server_bin, sd)
            proxy = FaultProxy(srv.port, fail_first_n_conns=2)
            try:
                r = run_nx(nx_bin, proxy.port, ["status"], timeout=15)
                assert r.returncode == 0, f"status failed on transient handshake reset ({r.returncode}): {r.stderr.strip()}"
                st = json.loads(r.stdout)
                assert st["connected"] is True and st["transport"] == "lan"
                assert proxy.conn_count == 3, f"expected 3 attempts, saw {proxy.conn_count}"
                return f"recovered on attempt {proxy.conn_count}"
            finally:
                proxy.close()
                srv.close()

        record("5. transient TCP handshake reset recovery (2 drops -> connect)", test_transient_handshake_drop)

        # 6. 401 Unauthorized must NOT retry (immediate exit 5, 1 attempt only)
        def test_auth_failure_no_retry():
            sd = tmp / "sd6"
            sd.mkdir()
            srv = E2EServer(server_bin, sd)
            proxy = FaultProxy(srv.port)
            try:
                r = run_nx(nx_bin, proxy.port, ["status"], token="wrong-token-0123456789")
                assert r.returncode == 5, f"expected exit 5 on 401, got {r.returncode}: {r.stderr}"
                assert proxy.conn_count == 1, f"401 retried! conn_count={proxy.conn_count}"
                return "exit=5 on attempt 1 (no retry)"
            finally:
                proxy.close()
                srv.close()

        record("6. 401 auth failure exits 5 without retrying", test_auth_failure_no_retry)

        # 7. Trickle-stall HTTP handshake bounded by total wall-clock deadline — REPRODUCES BUG BEFORE FIX
        def test_handshake_trickle_deadline():
            sd = tmp / "sd7"
            sd.mkdir()
            srv = E2EServer(server_bin, sd)
            proxy = FaultProxy(srv.port, trickle_handshake=True)
            try:
                t0 = time.monotonic()
                try:
                    r = run_nx(nx_bin, proxy.port, ["status"], timeout=12)
                except subprocess.TimeoutExpired:
                    raise AssertionError("host hung >12s on 250ms/byte handshake trickle (no total deadline!)")
                dt = time.monotonic() - t0
                assert r.returncode == 3, f"expected exit 3, got {r.returncode}: {r.stderr}"
                assert dt < 11.0, f"handshake trickle took too long: {dt:.2f}s"
                return f"bounded in {dt:.2f}s (exit=3)"
            finally:
                proxy.close()
                srv.close()

        record("7. handshake trickle-stall bounded by total deadline", test_handshake_trickle_deadline)

        # 8. Zombie idle TCP session must NOT block next client — REPRODUCES BUG BEFORE FIX
        def test_zombie_idle_session():
            sd = tmp / "sd8"
            sd.mkdir()
            srv = E2EServer(server_bin, sd)
            zombie = socket.create_connection(("127.0.0.1", srv.port), timeout=3.0)
            try:
                req = (
                    f"POST /session HTTP/1.1\r\nHost: 127.0.0.1:{srv.port}\r\n"
                    f"Authorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
                ).encode()
                zombie.sendall(req)
                buf = b""
                zombie.settimeout(3.0)
                while not buf.endswith(b"\r\n\r\n"):
                    b = zombie.recv(1)
                    assert b, "zombie handshake closed early"
                    buf += b
                assert b"200 OK" in buf
                # Zombie now sits completely silent (simulating dead Wi-Fi laptop without FIN).
                t0 = time.monotonic()
                try:
                    r = run_nx(nx_bin, srv.port, ["status"], timeout=4)
                except subprocess.TimeoutExpired:
                    raise AssertionError("new client blocked >4s behind idle zombie TCP session!")
                dt = time.monotonic() - t0
                assert r.returncode == 0, f"status behind zombie failed ({r.returncode}): {r.stderr}"
                assert json.loads(r.stdout)["connected"] is True
                return f"preempted idle zombie in {dt:.2f}s"
            finally:
                zombie.close()
                srv.close()

        record("8. idle zombie TCP session preempted by new client", test_zombie_idle_session)

        # 9. Security: LAN session must NOT read/hash/delete/replace /config/nx-connect/lan.ini — REPRODUCES BUG BEFORE FIX
        def test_lan_config_protected():
            sd = tmp / "sd9"
            (sd / "config" / "nx-connect").mkdir(parents=True)
            ini_bytes = b"enabled=1\nport=7331\ntoken=super-secret-token-123456\nallow_cidr=192.168.1.0/24\n"
            (sd / "config" / "nx-connect" / "lan.ini").write_bytes(ini_bytes)
            srv = E2EServer(server_bin, sd)
            try:
                out = tmp / "stolen.ini"
                r_pull = run_nx(nx_bin, srv.port, ["pull", "/config/nx-connect/lan.ini", str(out)])
                assert r_pull.returncode == 5, f"LAN pull of lan.ini was NOT refused (exit={r_pull.returncode}, exists={out.exists()})"
                assert not out.exists()

                r_hash = run_nx(nx_bin, srv.port, ["hash", "/config/nx-connect/lan.ini"])
                assert r_hash.returncode == 5, f"LAN hash of lan.ini was NOT refused (exit={r_hash.returncode})"

                r_rm = run_nx(nx_bin, srv.port, ["rm", "--yes", "/config/nx-connect/lan.ini"])
                assert r_rm.returncode == 5, f"LAN rm of lan.ini was NOT refused (exit={r_rm.returncode})"
                assert (sd / "config" / "nx-connect" / "lan.ini").read_bytes() == ini_bytes

                evil = tmp / "evil.ini"
                evil.write_bytes(b"enabled=1\nport=7331\ntoken=evil-token-00000000\nallow_cidr=10.0.0.0/8\n")
                r_rep = run_nx(nx_bin, srv.port, ["replace", "--yes", str(evil), "/config/nx-connect/lan.ini"])
                assert r_rep.returncode == 5, f"LAN replace of lan.ini was NOT refused (exit={r_rep.returncode})"
                assert (sd / "config" / "nx-connect" / "lan.ini").read_bytes() == ini_bytes
                return "pull/hash/rm/replace of /config/nx-connect/lan.ini all refused (exit 5)"
            finally:
                srv.close()

        record("9. LAN cannot read/hash/delete/replace /config/nx-connect/lan.ini", test_lan_config_protected)

        # 10. Low rate limit (--limit-rate 8K) works cleanly without tripping Switch idle/recv timeouts
        def test_low_rate_pacing():
            sd = tmp / "sd10"
            (sd / "switch").mkdir(parents=True)
            srv = E2EServer(server_bin, sd)
            try:
                src = tmp / "slow12k.bin"
                data = os.urandom(12 * 1024)
                src.write_bytes(data)
                t0 = time.monotonic()
                r = run_nx(nx_bin, srv.port, ["push", "--limit-rate", "8K", str(src), "/switch/slow12k.bin"])
                dt = time.monotonic() - t0
                assert r.returncode == 0, f"paced push failed ({r.returncode}): {r.stderr}"
                assert (sd / "switch" / "slow12k.bin").read_bytes() == data
                assert dt >= 1.0, f"paced push finished too fast ({dt:.2f}s)"
                return f"12 KiB at 8K took {dt:.2f}s, SHA-256 matched"
            finally:
                srv.close()

        record("10. low --limit-rate 8K paced upload over LAN", test_low_rate_pacing)

        # 11. Unauthenticated connect flood must NOT drop or stall an authenticated idle session
        def test_unauth_flood_during_idle_session():
            sd = tmp / "sd11"
            sd.mkdir()
            srv = E2EServer(server_bin, sd)
            s1 = socket.create_connection(("127.0.0.1", srv.port), timeout=3.0)
            stop_flood = threading.Event()
            flood_stats = {"wrong_tok": 0, "slowloris": 0}

            def flooder():
                slow_socks = []
                try:
                    i = 0
                    while not stop_flood.is_set() and i < 24:
                        i += 1
                        try:
                            c = socket.create_connection(("127.0.0.1", srv.port), timeout=1.0)
                            c.settimeout(0.5)
                            if i % 4 == 0:
                                # Unauthenticated silent slowloris candidate
                                c.sendall(b"POST /session ")
                                slow_socks.append(c)
                                flood_stats["slowloris"] += 1
                                time.sleep(0.05)
                            else:
                                # Wrong Bearer token attempt
                                bad = (
                                    f"POST /session HTTP/1.1\r\nHost: 127.0.0.1:{srv.port}\r\n"
                                    f"Authorization: Bearer wrong-token-attempt-{i:04d}\r\nConnection: close\r\n\r\n"
                                ).encode()
                                c.sendall(bad)
                                try:
                                    c.recv(256)
                                except OSError:
                                    pass
                                c.close()
                                flood_stats["wrong_tok"] += 1
                        except OSError:
                            pass
                        time.sleep(0.04)
                finally:
                    for sc in slow_socks:
                        try:
                            sc.close()
                        except OSError:
                            pass

            try:
                req = (
                    f"POST /session HTTP/1.1\r\nHost: 127.0.0.1:{srv.port}\r\n"
                    f"Authorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
                ).encode()
                s1.sendall(req)
                s1.settimeout(3.0)
                hdr = b""
                while not hdr.endswith(b"\r\n\r\n"):
                    b = s1.recv(1)
                    assert b, "s1 handshake closed"
                    hdr += b
                assert b"200 OK" in hdr

                ft = threading.Thread(target=flooder, daemon=True)
                ft.start()
                # Send 5 status frames on s1 while unauthenticated flood runs; none may drop or stall.
                max_rtt = 0.0
                for seq in range(5):
                    time.sleep(0.18)
                    probe = b"NXSTAT01" + seq.to_bytes(8, "little")
                    t0 = time.monotonic()
                    s1.sendall((16).to_bytes(4, "little") + probe)
                    rlen_b = b""
                    while len(rlen_b) < 4:
                        chunk = s1.recv(4 - len(rlen_b))
                        assert chunk, f"s1 dropped during unauth flood at seq={seq}"
                        rlen_b += chunk
                    rlen = int.from_bytes(rlen_b, "little")
                    assert rlen == 24, f"unexpected rlen={rlen}"
                    rep = b""
                    while len(rep) < 24:
                        chunk = s1.recv(24 - len(rep))
                        assert chunk, f"s1 truncated during unauth flood at seq={seq}"
                        rep += chunk
                    assert rep[:16] == probe, "mismatched NXSTAT01 reply"
                    max_rtt = max(max_rtt, time.monotonic() - t0)
                stop_flood.set()
                ft.join(timeout=3)
                assert max_rtt < 0.5, f"s1 stalled by unauth flood (max_rtt={max_rtt:.2f}s)"

                # Now a genuinely authenticated client preempts idle s1 cleanly.
                r = run_nx(nx_bin, srv.port, ["status"], timeout=6)
                assert r.returncode == 0 and json.loads(r.stdout)["connected"] is True
                return (
                    f"s1 survived {flood_stats['wrong_tok']} wrong-token + "
                    f"{flood_stats['slowloris']} slowloris (max_rtt={max_rtt*1000:.1f}ms), "
                    f"then authenticated client preempted"
                )
            finally:
                stop_flood.set()
                s1.close()
                srv.close()

        record("11. unauth flood during idle session never drops or stalls s1", test_unauth_flood_during_idle_session)

        # 12. Incoming unauth + auth connects during an active upload must NEVER interrupt it
        def test_flood_during_active_upload():
            sd = tmp / "sd12"
            (sd / "switch").mkdir(parents=True)
            srv = E2EServer(server_bin, sd)
            stop_flood = threading.Event()
            attempts = {"unauth": 0, "auth": 0}

            def flood_upload():
                i = 0
                while not stop_flood.is_set() and i < 20:
                    i += 1
                    try:
                        c = socket.create_connection(("127.0.0.1", srv.port), timeout=0.3)
                        c.settimeout(0.2)
                        tok = TOKEN if (i % 3 == 0) else f"bad-token-upload-{i:04d}"
                        req = (
                            f"POST /session HTTP/1.1\r\nHost: 127.0.0.1:{srv.port}\r\n"
                            f"Authorization: Bearer {tok}\r\nConnection: close\r\n\r\n"
                        ).encode()
                        c.sendall(req)
                        if i % 3 == 0:
                            attempts["auth"] += 1
                        else:
                            attempts["unauth"] += 1
                        try:
                            c.recv(128)
                        except OSError:
                            pass
                        c.close()
                    except OSError:
                        pass
                    time.sleep(0.08)

            try:
                src = tmp / "upload160k.bin"
                data = os.urandom(160 * 1024)
                src.write_bytes(data)
                want = sha256_bytes(data)

                ft = threading.Thread(target=flood_upload, daemon=True)
                ft.start()
                r = run_nx(nx_bin, srv.port, ["push", "--limit-rate", "64K", str(src), "/switch/upload160k.bin"], timeout=20)
                stop_flood.set()
                ft.join(timeout=3)
                assert r.returncode == 0, f"active upload interrupted ({r.returncode}): {r.stderr}"
                assert json.loads(r.stdout)["sha256"] == want
                assert (sd / "switch" / "upload160k.bin").read_bytes() == data
                assert not list(sd.glob("nx-connect-*.part")), "leftover .part after upload"

                # Follow-up hash confirms server stayed clean after upload + flood.
                r2 = run_nx(nx_bin, srv.port, ["hash", "/switch/upload160k.bin"], timeout=10)
                assert r2.returncode == 0 and json.loads(r2.stdout)["sha256"] == want
                return f"160 KiB upload intact across {attempts['unauth']} unauth + {attempts['auth']} auth connects"
            finally:
                stop_flood.set()
                srv.close()

        record("12. unauth + auth connects during active upload never interrupt transfer", test_flood_during_active_upload)

    passed = sum(1 for _, ok, _ in results if ok)
    failed = len(results) - passed
    print(f"\nLAN fault suite: {passed}/{len(results)} passed, {failed} failed")
    return failed


if __name__ == "__main__":
    allow_fail = "--repro" in sys.argv
    args = [a for a in sys.argv[1:] if a != "--repro"]
    if len(args) != 2:
        print("usage: lan_fault_test.py [--repro] <nx-connect-bin> <e2e-server-bin>", file=sys.stderr)
        sys.exit(2)
    sys.exit(1 if run_suite(Path(args[0]), Path(args[1]), allow_failures=allow_fail) else 0)
