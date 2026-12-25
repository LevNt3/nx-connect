<img src="assets/icon.svg" width="64" height="64" alt="">

# NX Connect

NX Connect provides USB status, file management and single-file transfers on Atmosphère. The CLI and stdio MCP server use the same Rust implementation. There is no network listener. Any computer connected over USB can read, create, move and delete SD files while this experimental sysmodule runs. Use a trusted host.

## Transfer files

For an upgrade from an earlier build, keep the old ZIP for rollback. Use Hekate SD UMS or an SD reader to replace only `atmosphere/contents/420000004e584301/exefs.nsp` with the Phase 2.5 build. Safely eject and boot Atmosphère again. Check for `"transfer_version":2` in the new CLI.

```sh
target/release/nx-connect status
target/release/nx-connect push README.md /nx-test.md
target/release/nx-connect pull /nx-test.md ./received.md
cmp README.md ./received.md
```

Use existing parent directories and new filenames. The SD path starts with `/` and omits `sdmc:`. Uploads are limited to 4 GiB minus one byte. Both ends hash the stream with SHA-256 and compare before publishing the temporary file. This checks transport integrity, not a second read of the storage medium. The CLI outputs byte count and hash.

MCP exposes `file_upload` and `file_download` with the same arguments in either direction, e.g. `{"local":"example.bin","remote":"/switch/example.bin"}`. Set `NX_FILES` to an existing host directory when launching the MCP server (default `./nx-files`). Local filenames are relative to that directory. The CLI uses ordinary host paths.

After an interruption, check whether the destination exists before retrying. An unfinished upload can leave `/nx-connect-<id>.part` on the SD card. The next transfer cleans up a pending transaction in memory. After a reboot, remove only known abandoned temporary files manually. Transfers do not resume.

## Manage SD files

Use the file management build and verify that `status` reports `"file_management":true`. Earlier streaming modules can still upload and download. Upgrade by replacing NX Connect's own `exefs.nsp` offline as described above.

| CLI (from the release directory) | MCP tool | Arguments |
|---|---|---|
| `./nx-connect ls /` | `file_list` | `path` (CLI defaults to root) |
| `./nx-connect mkdir /demo` | `file_mkdir` | `path` |
| `./nx-connect mv /demo /renamed` | `file_move` | `path`, `destination` |
| `./nx-connect rm --yes /renamed` | `file_delete` | `path`, `confirm: true` |

Listings include names, types and file sizes. Use an absolute SD path without a trailing slash. Moves and renames require a new destination in an existing parent directory. Deletion is permanent and limited to one file or one empty directory. Confirm the exact path before removal. If the USB connection drops, list the parent directories before retrying.

The management commands reject changes to the root and to these paths and their descendants: `/atmosphere`, `/bootloader`, `/emuMMC`, `/Nintendo`, `/switchroot`, `/EFI`, `/payload.bin`, and `/hbmenu.nro`. These name checks help avoid accidents. They do not authenticate the computer. Existing single-file uploads still allow new files in these folders.

## Phase 2.5 development loop (experimental)

The earlier module cannot replace itself. Upgrade once using the offline steps above. Confirm `"development":true` on the Iowa V2. Any attached USB host can now capture the screen, send input, replace executable code and request a reboot. Only connect trusted computers.

| CLI | MCP |
|---|---|
| `build-id` | `device_build` |
| `update switch/build/sd/atmosphere/contents/420000004e584301/exefs.nsp` | `device_update` |
| `boot-entries` | `boot_entries` |
| `reboot --yes [--no-unlock] [TARGET]` | `device_reboot` (`target`, `unlock` optional) |
| `screenshot NEW.jpg` | `screenshot` returns a JPEG |
| `unlock --yes [--wait]` | `device_unlock` (`wait` optional) |
| `input STEP...` | `controller_input` |
| `detach` | `controller_detach` |
| `install [--sd\|--nand] FILE` | `game_install` (`confirm: true`) |
| `titles` | `title_list` |
| `lan-status` | `lan_status` |
| `lan-setup CIDR [PORT] [IP]` | — (USB only) |
| `lan-host IP[:PORT]` | — |

For MCP set `NX_BUILD` to the trusted package path at server launch. Update, reboot and unlock require `confirm: true`. Close games first. `boot-entries` dynamically parses `/bootloader/hekate_ipl.ini` and `/bootloader/ini/*.ini` (ASCII order, matching Hekate) without modifying defaults. `update` verifies an Atmosphère emuMMC entry exists before staging; `reboot --yes` defaults to that Atmosphère emuMMC entry, or accepts any entry name/ID/`list:idx` (`0:1`, `1:1`, up to index 15 via Mariko RTC), `hekate` (Hekate menu), or `ums` (SD UMS). Non-Atmosphère targets confirm USB disconnect and report `external_os_unverified` until that OS provides evidence.

1. Update with a trusted NX Connect package (up to 512 KiB with the new updater, 256 KiB on older builds). The host checks the running build, saves and verifies the old file under `~/.local/state/nx-connect/backups/`, then stages a snapshot. The module checks both hashes and keeps the previous file as `backup-*` beside the live file. The host reads back the replacement. If unchanged, no update is needed.
2. After successful verification, request reboot. Allow over 120 seconds for the MCP call. For an emuMMC reboot, the CLI and MCP request one local unlock unless you pass `--no-unlock` or `unlock: false`. On builds with `boot_unlock: true`, the Switch consumes a single-use SD request (expires after 120 seconds) before starting USB and LAN. It looks for two consecutive dark-theme lock screens for up to 30 seconds, checks for an active game and sends four A presses once if idle. The host checks the running build, reads the button count and checks HOME without sending more input. Older modules use host-side detection. A normal power-on without a pending request does not send input.
3. For manual wakes, run `unlock --yes` (or `unlock --yes --wait` / MCP `wait: true` to wait up to 25 s for USB + lock screen). Inspect a fresh screenshot before testing if `home_verified` is false.

If an operation times out, inspect the console and installed file before retrying. Power loss between renames or a bad build can leave NX Connect unavailable. Restore the previous `exefs.nsp` via Hekate UMS or an SD reader. There is no automatic crash recovery.

## Virtual controller

Check `"controller":true` in `status`. Commands attach a virtual Pro Controller on first use (`hiddbg` HDLS) and keep it attached across subsequent calls until `detach` (or reboot), automatically releasing to neutral at the end of every sequence so buttons cannot stick. Up to 32 steps and 25 seconds total per call.

```sh
target/release/nx-connect input right right
target/release/nx-connect input lstick:32767,0@120
target/release/nx-connect input home@1100
target/release/nx-connect input b@100,400 left left left
target/release/nx-connect detach
```

CLI step syntax: button names (`a`, `b`, `x`, `y`, `l`, `r`, `zl`, `zr`, `ls`/`lstick`, `rs`/`rstick`, `plus`, `minus`, `up`, `down`, `left`, `right`, `home`, `capture`) or sticks (`lstick:X,Y`, `rstick:X,Y` in `-32767..32767`), joined with `+` for combos, optional `@HOLD[,WAIT]` in ms (default `100,150`), or `wait@MS`. MCP `controller_input` takes `{"steps":[{"buttons":[...],"left_stick":[x,y],"right_stick":[x,y],"hold_ms":100,"wait_ms":150}]}` and `controller_detach` detaches the virtual controller.

## Background game installation

Check `"install":true` in `status`. Stream-installs NSP, NSZ, XCI, and XCZ packages over USB directly into Switch content storage (default SD card, or `--nand` for user NAND) using double-buffered 256 KiB DMA streaming and SHA-256 verification on every NCA. No `prod.keys` are required on the host or Switch: the host parses PFS0/HFS0 containers and decompresses/re-encrypts solid and `NCZBLOCK` NSZ/XCZ streams on the fly, while the Switch installs NCAs via `ncm`, imports `.tik`/`.cert` via `es`, mounts `.cnmt.nca` via Horizon OS `fsOpenFileSystemWithId`, and registers titles via `ncm` + `ns:am2`. Already-installed NCAs with matching sizes are skipped, and interrupted streams clean up placeholders automatically.

```sh
target/release/nx-connect titles
target/release/nx-connect install ./game.nsz
target/release/nx-connect install --nand ./update.nsp
```

MCP exposes `title_list` and `game_install` (`{"local":"game.nsz","storage":"sd","confirm":true}` relative to `NX_FILES`).

## Optional home LAN transport

LAN support is disabled by default until `/config/nx-connect/lan.ini` is configured. When enabled, the sysmodule listens on the configured port only when Wi-Fi has an IP, drops peers outside the configured RFC1918 `allow_cidr`, and requires `Authorization: Bearer <token>` on every request (`GET /status` for quick JSON checks and `POST /session` for framed NX Connect operations). The host always prefers USB when both are available (override with `NX_TRANSPORT=lan` or `NX_TRANSPORT=usb`) and refuses to send the token to non-private IPv4 addresses. Plain HTTP leaves the token visible on the local network; TLS is deferred.

```sh
# While connected over USB (generates a 32-byte random token, writes /config/nx-connect/lan.ini & ~/.config/nx-connect/lan.json):
target/release/nx-connect lan-setup 192.168.1.0/24
target/release/nx-connect reboot --yes
target/release/nx-connect lan-status            # check listening=true and switch_ip
target/release/nx-connect lan-host 192.168.1.42 # save Switch IP locally (or set NX_LAN_HOST / NX_LAN_TOKEN)
NX_TRANSPORT=lan target/release/nx-connect status
```

## Build on Linux

Use Rust with edition 2024 support, a C compiler and Podman. The host builds its own libusb. The Switch build uses devkitA64, libnx and the devkitPro switch-libjpeg-turbo port. This software is based in part on the work of the Independent JPEG Group.

```sh
cargo test --locked
cargo build --release --locked
podman pull docker.io/devkitpro/devkita64@sha256:82575ea78651b530b2e232bb3799cfd1fe331514e053d5f724bb4b28191fb79d
podman run --rm --network=none -v "$PWD/switch:/src:Z" -w /src \
  docker.io/devkitpro/devkita64@sha256:82575ea78651b530b2e232bb3799cfd1fe331514e053d5f724bb4b28191fb79d make -B
```

With a local devkitPro installation use `make -C switch -B` instead. Include both license files from `switch/build/` with the sysmodule. If the running updater only supports 256 KiB, install the new package offline using the upgrade steps above.

## First hardware check

Phase 1 status verified on 2026-12-25 with a Switch V2 (Iowa), firmware 23.6.0, in flight mode at the HOME menu. The CLI watch process and a persistent MCP session both detected disconnect and reconnection without restarting.

Phase 2 passed USB round trips on the same V2. A 4,194,344-byte CLI transfer matched SHA-256 and byte comparison (4.13 MiB/s upload, 10.98 MiB/s download in one debug run). MCP uploaded and downloaded 33 bytes and refused to replace the SD file.

File management passed a physical CLI and MCP test on the V2. The test listed 22 root entries, moved a Unicode filename, renamed a folder, verified contents, and removed the test tree. Attempts to overwrite a destination, remove a non-empty folder, or delete without MCP confirmation failed as expected.

The streaming build (NXFILE03, transfer version 2) passed byte comparisons and SHA-256 checks on the V2. The release CLI uploaded the same 4,194,344 bytes at 6.99 MiB/s. Three downloads of the original file had a median of 29.80 MiB/s, up from 14.3 MiB/s in the previous release build. One 16 MiB MCP run reached 15.46 MiB/s up and 37.15 MiB/s down. Empty, 512-byte and 256 KiB files also passed, as did overwrite protection. These are short runs, not sustained rates.

Phase 2.5 passed end-to-end hardware verification on the V2 in flight mode: `update` backed up the previous module locally and on SD, atomically replaced `exefs.nsp`, and verified readback; `reboot --yes` booted **Atmosphere PKG3 emuMMC** and reconnected in 21 seconds running the new build ID; `screenshot` (using `ViLayerStack_Default`, since `ViLayerStack_Screenshot` returned solid-black frames on HOME) captured the boot logo, lock screen, and HOME menu; `unlock --yes` unlocked the lock screen to HOME; and MCP `device_build`, `screenshot`, `confirm=true` guards, and unchanged `device_update` all passed. Note that the Switch lock screen auto-sleeps after ~12–13 seconds, so capture and unlock must run promptly once the lock screen appears.

General controller emulation (`"controller":true`, build `cf0b48f6…`) was deployed via USB self-update and verified on the V2 in flight mode: CLI multi-step D-pad (`right right`), left analog stick (`lstick:32767,0@120`), timed `home@1100` hold (opening Quick Settings), and MCP `controller_input` (`B` + `LEFT` ×3) + `controller_detach` all matched visual screenshot verification and cleanly restored the handheld icon.

Background game installation (`"install":true`, build `efabc203…`) passed end-to-end hardware verification on the V2 in flight mode: streamed both a 53 MiB Base NSZ (`0100cd801ce5e000` v0, 83.0 MiB uncompressed, 4 NCAs + 1 ticket in 4.65 s = 17.9 MiB/s) and a 37 MiB 173-section Update NSZ (`0100cd801ce5e800` v851968, 84.6 MiB uncompressed, 4 NCAs + 1 ticket in 4.58 s = 18.5 MiB/s) directly to SD; verified via CLI `titles` / MCP `title_list`, HOME menu screenshot, and Software Information (`Ver. 1.1.3`).

Phase 3 dynamic Hekate discovery and targeted Mariko RTC reboot (`"boot_select":true`, build `fb965d40…`) passed hardware verification on the V2 in flight mode: CLI `boot-entries` and MCP `boot_entries` discovered all 3 `hekate_ipl.ini` entries dynamically; `reboot --yes "Atmosphere PKG3 emuMMC"` exercised the 3-byte `[reason, idx, list]` RTC path, reconnected in ~25 s running `fb965d40…`, unlocked to HOME, and MCP `device_reboot` rejected both `confirm=false` and unknown targets.

Phase 4 optional home LAN transport (`"lan_support":true`, build `4b65e089…`) passed full live Wi-Fi verification on the V2 with a private `/24` subnet: `lan-setup` provisioned `/config/nx-connect/lan.ini` and `~/.config/nx-connect/lan.json` (`0600`) over USB; default commands continued to prefer USB while both transports were live; `NX_TRANSPORT=lan` verified HTTP `401` on invalid Bearer token, `200` on `GET /status`, live HOME screenshot (173 KiB), back-to-back 1 MiB upload + download + SHA-256 + byte-exact `cmp` + `rm`, `boot-entries`, `titles`, and MCP `device_status`/`lan_status`/`file_list` over LAN.

With USB unplugged, automatic LAN fallback, verified self-update from `4b65e089` to `a22693ba`, and a one-time Atmosphere PKG3 emuMMC reboot passed on the V2. The host matched the running build over Wi-Fi, but the lock-screen detector timed out without sending input. After a manual wake, LAN unlock sent four A presses in a 2.84-second test and a fresh screenshot confirmed HOME. Build `9e3f1216` then passed the cable-free test with on-device unlock. The module reported four A presses, consumed the request and reached HOME before the host verified the build and screenshot over Wi-Fi. The reboot command took 72 seconds including reconnection.

The module starts at boot and may contend with other USB services. Have a way to access the SD card independently before testing.

1. With the console off, check that `atmosphere/contents/420000004e584301` is unused. Copy that folder from `switch/build/sd/` into the matching location on the SD card. The folder contains `exefs.nsp` and an empty `flags/boot2.flag`. Do not install the NSP as a title.
2. Disable other USB sysmodules for the first test. Boot Atmosphère with Wi-Fi off. Use a direct USB-C data cable, outside the dock.
3. Run `target/release/nx-connect status` and compare the reported model, firmware and battery with the console. A null battery means the power service did not supply a valid reading.
4. Run `target/release/nx-connect watch`. Unplug and reconnect. Expect connected, disconnected, then connected again without restarting. Stop with Ctrl+C.
5. Start the MCP client with the absolute path to `target/release/nx-connect` as its command and `["mcp"]` as arguments. Repeat step 4 by calling `device_status` in the same session at each stage. The tool scans on demand. Only one process can claim the interface at a time.

**Rollback** Power off and remove only the newly added `420000004e584301` folder from the SD card. Use an independent SD reader or Hekate UMS if Atmosphère cannot start.

## Troubleshooting

- If disconnected, check `lsusb -d 057e:3000`. Other libnx apps use the same IDs. NX Connect also checks for interface FF/4E/58 and a matching probe reply.
- If access is denied, grant your login access to the matching USB device via local udev policy. Avoid running the MCP client as root.
- A timeout or busy interface is an error. Close other USB clients and retry. Only one NX Connect console is supported.

## Implementation notes

The module uses [libnx](https://github.com/switchbrew/libnx) directly with one vendor interface and two bulk endpoints. The 16-byte status request is ASCII `NXSTAT01` followed by eight opaque request ID bytes. The 24-byte reply echoes it, then adds a model ID, three Horizon version bytes, battery percentage (255 if unavailable), a transfer version byte, a file management capability byte, and a development capability byte. The response identifies the model, not an individual console.

[sys-autopilot](https://github.com/TooTallNate/sys-autopilot/blob/1.6.0/package.json) declares MIT in its package metadata. No top-level license file was found in that checkout or [ftpsrv](https://github.com/ITotalJustice/ftpsrv). Neither project's source is incorporated here. Revisit licensing before importing code.
