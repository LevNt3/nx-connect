# Changelog

All notable changes to NX Connect are documented in this file.

## Unreleased (Wi-Fi reliability, security, & v1.0 prep — pending Run 1 hardware check)

Fully backward-compatible with v0.3.3–v0.5.0 hosts and Switch modules (`LAN_INFO` v1 8-byte reply preserved; new v2 20-byte reply is opt-in).

### Added
- **Real Wi-Fi link state & keyed SSID match in `lan-status` (`LAN_INFO` v2):** queries `nifmGetInternetConnectionStatus()` so `listening` and `switch_ip` reflect real link state (`link_state`, `connection_type`, `wifi_bars`), and compares networks via a per-request 8-byte nonce + `HMAC-SHA256` keyed by the shared LAN token (`network_match`: `"same"`, `"different"`, or `"unknown"` — never transmits the raw SSID or an unsalted hash, and omits the tag when LAN is disabled).
- **Automated Wi-Fi hardware check (`packaging/hw-lan-verify.sh`):** pre-update TCP reachability gate (stops with zero updates/restarts if the Switch isn't reachable over Wi-Fi), disposable 0 B–8 MiB transfers + `replace-set`, `lan.ini` refusal checks, unauthenticated flood & preemption test, USB-first check, and `--rollback-on-fail`.
- **Installer checksum verification & uninstall (`install.sh`, `install.ps1`):** downloads and verifies `SHA256SUMS` before extracting or replacing binaries (failing closed if `SHA256SUMS` is missing or mismatched), atomic staging in `install.sh`, `NX_INSTALL_DIR` and `NX_UNINSTALL=1`, plus offline lifecycle verification (`packaging/test-install-lifecycle.sh`).
- **v1.0 readiness checklist (`docs/V1.md`):** stability contract, grounded status table, and minimum grouped hardware run plan.
- **Bad-network & security fault harness (`switch/tests/lan_fault_test.py`):** 12 automated tests covering fragmentation, mid-transfer drops, trickle deadlines, 401/403 handling, unauth floods, and active-transfer isolation.

### Fixed
- **Switch LAN reliability & preemption (`switch/lan.c`, `switch/lan_proto.h`):** releases `lan_lock()` between idle commands so USB and discovery aren't blocked; enforces a 2 s pre-auth deadline, NUL/duplicate-header/HTTP-1.x validation, strict digit-only CIDR parsing, and `POLLNVAL` handling; preempts idle sessions only *after* a new client passes `trusted_pair()` + Bearer auth (non-blocking candidate handling, never interrupting active transfers or blocking on candidate `GET /status`); fast-polls DHCP (1 s check / 0.5 s rebind) after sleep/wake or IP changes.
- **Switch LAN ACL (`switch/files.c`):** blocks LAN sessions from reading, hashing, listing, renaming, replacing, or deleting `/config/nx-connect` (including FAT `~N` short-name aliases and `MOVE`/`REMOVE` of `/config`), while keeping USB `lan-setup` working.
- **Host LAN resilience (`src/lan.rs`, `src/files.rs`, `src/main.rs`):** 4-round UDP discovery with unicast fallback and IP-change recovery; bounded 8 s connect/handshake deadlines (never retrying 401/403); maps Linux `WouldBlock` timeouts to exit code `3` (`Disconnected`); skips `ABORT` on dead LAN sockets; clamps low `--limit-rate` sub-chunks; checks `lan-host` against `allow_cidr`; sets `0o700` on `~/.config/nx-connect`.

## v0.5.0 — 2026-12-31

Protocol capability version bumped to `12` (`"app_control":true`, `"extended_status":true`). Fully backward-compatible with v0.3.3 and v0.4.0 hosts and modules (`SYS_INFO` stays 25 bytes; `close` and `reboot --force` refuse cleanly with exit code `5` against older modules).

### Added
- **Guarded force-close (`close --yes --title ID`, CLI-only):** terminates the running application via `pm:shell` only if its 16-hex title ID matches `--title ID`; refuses with exit code `5` if idle or a different title is running. Never exposed in MCP and never run automatically.
- **Forced reboot (`reboot --yes --force`, CLI-only):** last-resort recovery when `close` fails; plain `reboot --yes` continues to refuse while any application is running.
- **Read-only hardware & foreground telemetry in `status`:** reports active `cpu_mhz`, `gpu_mhz`, `mem_mhz` (`clkrst`), `soc_temp_c` and `pcb_temp_c` (`ts`), `charging` and `charger_type` (`psm`), `running_hbl` (Atmosphère `pm:dmnt` cmd `65000`), and `foreground` (`"home_or_system_dialog"`, `"game"`, `"system_message"`, or `"unknown"`). Unreadable sensors are omitted without failing `status`.
- **Foreground & `home_ready` documentation:** documents `home_or_system_dialog` and `home_ready` limits (`qlaunch`-internal modals such as `"The software was closed because an error occurred."` and lock screens require a `screenshot` to distinguish from clean HOME).

### Not Tested on Hardware
- Closing a genuinely frozen/hung game or a real GPU/driver (`nvdrv`/`vi`) freeze (live `close` and `reboot --yes --force` tests ran on `hbmenu`).
- Windows and macOS host builds.
- LAN over Wi-Fi with v0.5.0.
- More than 128 titles on hardware.
- Switch models other than Switch V2 (Mariko / Iowa).

## v0.4.0 — 2026-12-30

Protocol capability version bumped to `11` (`"file_hash":true`, `"sys_info":true`, `"replace_set":true`). Fully backward-compatible with v0.3.2/v0.3.3 hosts and modules (new operations refuse cleanly with exit code `5` and zero writes when paired with an older module).

### Added
- **On-Switch SHA-256 hashing (`hash`, MCP `file_hash`):** computes size and SHA-256 directly on the Switch in 16 MiB slices (`--timeout SEC`, default 120 s) so scripts can verify existing SD files without pulling them back.
- **Extended `status`:** reports `sd_free_bytes`, `sd_total_bytes`, `running_title_id` (16-hex title ID or `"none"`), and `home_ready` on protocol `11` modules.
- **Atomic multi-file set replacement (`replace-set`, MCP `file_replace_set`):** stages and read-back verifies 1–8 existing SD files, then swaps them in a single Switch request with full rollback on any rename failure.
- **Guarded single-file `replace`:** optional `--expect-sha256 HEX` (`expected_sha256` in MCP) and `--sd-backup /SD` (`sd_backup` in MCP) guards; skips unnecessary downloads and refuses with zero writes on mismatch or occupied backups.
- **Connection settling (`wait`) & reconnect-safe `unlock --yes --wait`:** waits for a settled Switch connection (`--timeout`, `--settle`, `home_ready`), survives transient post-boot USB drops without retrying `UNLOCK` input itself, and exits `3` on timeout.
- **Scriptable exit codes & error context:** CLI errors name the failing command and path and exit with stable codes (`0` ok, `1` general/I/O, `2` usage, `3` disconnected/timeout, `4` not found, `5` refused).
- **Transfer speed limits & write allowlist:** optional `--limit-rate RATE` / `NX_LIMIT_RATE` (16 KiB USB-aligned pacing below 512 KiB/s) and `--allow-dir /DIR` / `NX_ALLOW_DIR` write restrictions across CLI and MCP.
- **Unattended hardware verification script (`packaging/hw-verify.sh`):** single-run disposable USB/protocol-11 check covering real cable framing, reconnects, hashing, set replacement, and rollback.

### Fixed
- **USB bulk framing & stale-pipe recovery:** reassembles split `NXSTAT01` / `NXFILE03` replies safely across 64 B / 512 B boundaries, classifies zero-length reads/writes (`Ok(0)`) as `Disconnected` (`3`), prevents `Usb::status()` from spinning on ZLPs, and avoids zero-byte tail reads on malformed control lengths.
- **Boot-unlock USB self-contention:** drops the old claimed USB handle before reconnecting on disconnect and avoids needless reconnects when the Switch returns `BUSY` (`startup unlock`).
- **Horizon FAT32 non-ASCII safety:** probes non-ASCII backup paths directly via `HASH` when Horizon's `ls` (`fsDirRead`) omits them, rejects overlapping/case-aliased paths and multi-tilde FAT short names (`~N`) before mutating, and adds a Horizon FAT32 `0x202` diagnostic hint on non-ASCII paths.
- **Backup & preflight integrity:** rejects symlinks/non-regular files when verifying host backups, validates `replace-set` control packet size before staging any files, rejects duplicate `--expect-sha256` / `--sd-backup` flags on one entry, and keeps `wait` waiting if protocol `11` `SYS_INFO` is `BUSY`.
- **Switch `BUSY` handling:** prevents a `BUSY` reply from aborting an active multi-slice `HASH` session.

### Upgrade & Rollback (from v0.3.3)
- **Upgrade:** update the host binary first (it stays compatible with the v0.3.3 Switch module), then run `nx-connect update exefs.nsp` (which backs up the running `exefs.nsp` under `~/.local/state/nx-connect/backups/` and on SD as `backup-*`), verify the output, and run `nx-connect reboot --yes`.
- **Rollback:** while Atmosphère is running and USB responds, run `nx-connect update ~/.local/state/nx-connect/backups/<old-sha256>.nsp` and `nx-connect reboot --yes`, then restore the previous host binary. If the module does not start, replace `/atmosphere/contents/420000004e584301/exefs.nsp` offline via Hekate UMS or an SD reader.

## v0.3.3 — 2026-12-27
- Run screenshot capture on a dedicated Switch thread with a 5-second timeout so a stalled capture never blocks status or file transfers.
- Paginate `titles` past 128 installed titles (with `"truncated": true` when talking to older modules).

## v0.3.2 — 2026-12-27
- Self-update reliability, packaging improvements, and installer verification.

## v0.3.1 / v0.3.0 — 2026-12-26
- File replacement (`replace`), startup auto-unlock (`boot_unlock`), faster uploads, and LAN discovery hardening.

## v0.2.0 / v0.1.0 — 2026-12-25..26
- Initial public release: USB + optional LAN control, verified SD transfers, virtual Pro Controller, Hekate RTC boot selection, and streamed NSP/NSZ/XCI/XCZ installation.
