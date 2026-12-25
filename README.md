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
| `reboot --yes` | `device_reboot` |
| `screenshot NEW.jpg` | `screenshot` returns a JPEG |
| `unlock --yes` | `device_unlock` |

For MCP set `NX_BUILD` to the trusted package path at server launch. Update, reboot and unlock require `confirm: true`. Close games first. Update and reboot require the exact reviewed Hekate configuration with **Atmosphere PKG3 emuMMC** in slot 1 and emuMMC forced. Even formatting changes block these commands. The reboot request uses Mariko RTC alarms and leaves the default unchanged.

1. Update with a trusted NX Connect package (up to 256 KiB). The host checks the running build, saves and verifies the old file under `~/.local/state/nx-connect/backups/`, then stages a snapshot. The module checks both hashes and keeps the previous file as `backup-*` beside the live file. The host reads back the replacement. If unchanged, no update is needed.
2. After successful verification, request reboot. Allow over 120 seconds for the MCP call. The host checks USB disappearance, reconnection and the expected executable ID. This alone cannot establish the active NAND or HOME state.
3. Inspect a fresh screenshot. Only send the four A presses if the initial lock screen is clearly visible. Skip input on HOME. If the image is unclear or another prompt appears, stop. Verify HOME with another screenshot before testing.

If an operation times out, inspect the console and installed file before retrying. Power loss between renames or a bad build can leave NX Connect unavailable. Restore the previous `exefs.nsp` via Hekate UMS or an SD reader. There is no automatic crash recovery.

## Build on Linux

Use Rust with edition 2024 support, a C compiler and Podman. The host builds its own libusb. The Switch build uses devkitA64 and libnx.

```sh
cargo test --locked
cargo build --release --locked
podman pull docker.io/devkitpro/devkita64@sha256:82575ea78651b530b2e232bb3799cfd1fe331514e053d5f724bb4b28191fb79d
podman run --rm --network=none -v "$PWD/switch:/src:Z" -w /src \
  docker.io/devkitpro/devkita64@sha256:82575ea78651b530b2e232bb3799cfd1fe331514e053d5f724bb4b28191fb79d make -B
```

With a local devkitPro installation use `make -C switch -B` instead. Include `switch/libnx-LICENSE.md` with the sysmodule.

## First hardware check

Phase 1 status verified on 2026-12-25 with a Switch V2 (Iowa), firmware 23.6.0, in flight mode at the HOME menu. The CLI watch process and a persistent MCP session both detected disconnect and reconnection without restarting.

Phase 2 passed USB round trips on the same V2. A 4,194,344-byte CLI transfer matched SHA-256 and byte comparison (4.13 MiB/s upload, 10.98 MiB/s download in one debug run). MCP uploaded and downloaded 33 bytes and refused to replace the SD file.

File management passed a physical CLI and MCP test on the V2. The test listed 22 root entries, moved a Unicode filename, renamed a folder, verified contents, and removed the test tree. Attempts to overwrite a destination, remove a non-empty folder, or delete without MCP confirmation failed as expected.

The streaming build (NXFILE03, transfer version 2) passed byte comparisons and SHA-256 checks on the V2. The release CLI uploaded the same 4,194,344 bytes at 6.99 MiB/s. Three downloads of the original file had a median of 29.80 MiB/s, up from 14.3 MiB/s in the previous release build. One 16 MiB MCP run reached 15.46 MiB/s up and 37.15 MiB/s down. Empty, 512-byte and 256 KiB files also passed, as did overwrite protection. These are short runs, not sustained rates.

Phase 2.5 passed end-to-end hardware verification on the V2 in flight mode: `update` backed up the previous module locally and on SD, atomically replaced `exefs.nsp`, and verified readback; `reboot --yes` booted **Atmosphere PKG3 emuMMC** and reconnected in 21 seconds running the new build ID; `screenshot` (using `ViLayerStack_Default`, since `ViLayerStack_Screenshot` returned solid-black frames on HOME) captured the boot logo, lock screen, and HOME menu; `unlock --yes` unlocked the lock screen to HOME; and MCP `device_build`, `screenshot`, `confirm=true` guards, and unchanged `device_update` all passed. Note that the Switch lock screen auto-sleeps after ~12–13 seconds, so capture and unlock must run promptly once the lock screen appears.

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
