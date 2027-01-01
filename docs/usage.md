# NX Connect command guide

[Installation and recovery](../README.md) · [Contributing](../CONTRIBUTING.md)

[Install the command](../README.md#install) first, then run it from any folder. `nx-connect --help` lists every command. Examples use Linux and macOS shell syntax. Keep the console awake.

## Connect an AI assistant

Use an MCP client that supports local commands over standard input and output (stdio). Replace the example paths with absolute paths on your computer. The client starts NX Connect for you.

```json
{
  "mcpServers": {
    "nx-connect": {
      "command": "/usr/local/bin/nx-connect",
      "args": ["mcp"],
      "env": { "NX_FILES": "/home/you/NX-files" }
    }
  }
}
```

On Windows, use `C:\\Users\\you\\AppData\\Local\\Microsoft\\WindowsApps\\nx-connect.exe` as the command.

Create the `NX_FILES` folder first. It limits where the file tools read and write on your computer. Start with “Check my Switch status and list the SD card root. Do not change anything.” Keep tool approval enabled for operations that change the console. Stop other USB clients before connecting.

## Transfer files

```sh
nx-connect status
nx-connect wait --timeout 90
nx-connect push notes.txt /nx-test.txt
nx-connect hash /nx-test.txt
nx-connect pull /nx-test.txt received.txt
cmp notes.txt received.txt
```

Use existing parent directories and new filenames. The SD path starts with `/` and omits `sdmc:`. Uploads are limited to 4 GiB minus one byte. Both ends hash the transfer stream with SHA-256 and compare before publishing the temporary file. That `sha256` printed by `push` verifies transport integrity, not a second read of the SD card; run `nx-connect hash /SD` (MCP `file_hash`) on a module with `"file_hash":true` to hash an existing file as read back directly on the Switch (in 16 MiB slices, supporting large files; `--timeout SEC`, default 120 s).

MCP exposes `file_upload`, `file_download` (`{"local":"example.bin","remote":"/switch/example.bin","limit_rate":"500K"}`), and `file_hash` (`{"path":"/switch/example.bin"}`). Set `NX_FILES` to an existing host directory when launching the MCP server (default `./nx-files`). Local filenames are relative to that directory. The CLI uses ordinary host paths.

### Speed limits and write folder restrictions

- **Speed limit:** pass `--limit-rate RATE` (e.g. `300K`, `2M`, or bytes/sec) to `push`, `pull`, `replace`, or `replace-set`, or set `NX_LIMIT_RATE` (applies to both CLI and MCP). If both are set, the lower limit wins.
- **Allowed SD write folder:** set `NX_ALLOW_DIR=/switch/peak` (applies to both CLI and MCP) or pass `--allow-dir /switch/peak` on write commands (`push`, `replace`, `replace-set`, `mkdir`, `mv`, `rm`). Writes, renames (source or destination), deletes, `..` traversal, and FAT short names (`~N` anywhere in a component, including multi-tilde forms) outside that folder are refused with exit code `5`. Read-only commands (`ls`, `pull`, `hash`, `status`) remain allowed. If both `NX_ALLOW_DIR` and `--allow-dir` are set, both must allow the path; built-in protected paths are never weakened.
- **International filenames and Horizon FAT32/exFAT limits (verified on V2 FW 23.6.0 FAT32):**
  - **Prefer ASCII SD paths** for unattended automation, backups, and recovery.
  - **Horizon `ls` can hide non-ASCII files, and `0x202` can mean an unsupported name:** on Switch V2 FW 23.6.0 FAT32, Horizon's `fsp-srv` allowed creating, hashing, pulling, and deleting `café.bin` by exact path while **`ls` (`fsDirRead`) omitted `café.bin` completely**, and rejected `árvíztűrő.bin`, `日本語.bin`, and uppercase `CAFÉ.bin` with `0x202` (`SD path not found`). When an SD command hits `0x202` on a non-ASCII path, the CLI prints a reminder about this Horizon quirk.
  - **Never assume a non-ASCII file is absent because `ls` does not list it:** verify existence and contents by exact path with `nx-connect hash /SD/exact-path` (returns `bytes` + `sha256` if present, exit `4` if absent or rejected by Horizon). If a hidden non-ASCII file prevents removing an apparently empty folder, remove it by exact path with `nx-connect rm --yes /SD/exact-path` first, then remove the folder.
  - Every path component must be valid UTF-8, free of control characters (`0x00–0x1f`, `0x7f`, `U+0080–U+009f`) and trailing `.`/space, and at most 255 UTF-16 code units.
  - **`NX_ALLOW_DIR` / `--allow-dir` prefix matching is fail-closed:** ASCII prefix components match case-insensitively, while non-ASCII characters in the allowlist prefix must match exact case and normalization (for example, `NX_ALLOW_DIR=/switch/café` allows `/switch/café/file.bin` and `/SWITCH/café/a.bin`, and refuses `/switch/CAFÉ/file.bin` or NFD `/switch/café/file.bin`). Hardware testing confirmed Horizon FW 23.6.0 FAT32 does *not* treat `café.bin` and `CAFÉ.bin` as equivalent.
  - **`replace-set` conflict detection is conservative:** the host refuses overlapping destinations, backups, and ancestor/descendant paths under full Unicode case folding (plus FAT `~N` short names), probes non-ASCII backup paths directly via `hash` when `ls` omits them, and the Switch enforces BMP folding (ASCII, Latin-1/Extended-A, Greek, Cyrillic), strict UTF-8, `fsFsGetEntryType` on-disk existence checks, and full rollback (verified on hardware when Horizon returned `0x202` on `CAFÉ.bak`). Known limits: FAT32/exFAT do not perform NFC/NFD normalization; conservative Unicode folding on the host can refuse pairing two distinct exFAT names like `straße.bin` and `STRASSE.bin` in the same `replace-set`; and direct raw-protocol callers bypassing the host rely on Horizon's on-disk check and rollback for scripts outside Latin/Greek/Cyrillic.

### Interrupted `push` and `replace` guarantees

- **Interrupted `push`:** data streams to `/nx-connect-<id>.part` at the SD root and is renamed to the target only after both ends confirm the SHA-256. If USB or power drops before that rename, the target file does not exist (never a partial target) and `/nx-connect-<id>.part` may remain until the next transfer or manual cleanup after a reboot. Transfers do not resume.
- **Interrupted `replace`:** the live file is untouched while streaming to `/nx-connect-<id>.part`. On a USB disconnect during upload, the Switch deletes `.part` and leaves the complete original file intact. Once the Switch receives `FINISH` and begins the local two-step rename (`live -> /nx-connect-<id>.old`, `.part -> live`), it rolls back to the original if the second rename fails; on power loss *between* those two renames, the original survives at `/nx-connect-<id>.old` (and a verified copy is also saved under `~/.local/state/nx-connect/backups/`).
- **Interrupted `replace-set`:** all files are staged and read-back hashed before any live file is touched; if any upload or check fails, staged files are removed and all originals remain in place. The final rename swap runs inside one Switch request so a USB drop cannot pause mid-swap, and any rename error rolls back every file in the set.

## Manage SD files

Use the file management build and verify that `status` reports `"file_management":true`. Earlier streaming modules can still upload and download. See [offline upgrades](../README.md#troubleshooting).

| CLI | MCP tool | Arguments |
|---|---|---|
| `nx-connect ls /` | `file_list` | `path` (CLI defaults to root) |
| `nx-connect hash [--timeout SEC] /SD` | `file_hash` | `path`, `timeout_secs` (optional) |
| `nx-connect mkdir [--allow-dir /DIR] /demo` | `file_mkdir` | `path` |
| `nx-connect mv [--allow-dir /DIR] /demo /renamed` | `file_move` | `path`, `destination` |
| `nx-connect rm --yes [--allow-dir /DIR] /renamed` | `file_delete` | `path`, `confirm: true` |

To overwrite an existing file, run `nx-connect replace --yes LOCAL /SD` (MCP `file_replace` with `confirm: true`) on a module that reports `"file_replace":true` (Switch V2 only). By default the old file is backed up under `~/.local/state/nx-connect/backups/` first, and the new one is verified afterward (using on-Switch `hash` when `"file_hash":true`, or full read-back on older modules). Optional guards:

- `--expect-sha256 HEX` (`expected_sha256` in MCP): refuse with no SD changes if the existing file's SHA-256 differs.
- `--sd-backup /SD/BAK` (`sd_backup` in MCP): keep the old file at that SD path instead of deleting it; refuses with no changes if that backup path already exists.

To swap 1–8 related files together (for example `libil2cpp.so` and `code.apk`) in one Switch commit on a module with `"replace_set":true`, use `replace-set` (MCP `file_replace_set`):

```sh
nx-connect replace-set --yes \
  --file ./libil2cpp.so /switch/peak/libil2cpp.so \
    --expect-sha256 "$OLD_LIB_SHA" --sd-backup /switch/peak/libil2cpp.so.bak \
  --file ./code.apk /switch/peak/code.apk \
    --expect-sha256 "$OLD_APK_SHA" --sd-backup /switch/peak/code.apk.bak
```

Among the protected paths below, only `/switchroot`, `/EFI` and `/bootloader/ini` accept replacements and new folders. If power is lost mid-swap, the old file remains at `/nx-connect-<id>.old` (or the specified `--sd-backup` path).

Listings include names, types and file sizes. Use an absolute SD path without a trailing slash. Moves and renames require a new destination in an existing parent directory. Deletion is permanent and limited to one file or one empty directory. Confirm the exact path before removal. If the USB connection drops, list the parent directories before retrying.

The management commands reject changes to the root and to these paths and their descendants: `/atmosphere`, `/bootloader`, `/emuMMC`, `/Nintendo`, `/switchroot`, `/EFI`, `/payload.bin`, and `/hbmenu.nro`. FAT short names such as `/ATMOSP~1` are rejected too. These name checks help avoid accidents. They do not authenticate the computer. Existing single-file uploads still allow new files in these folders.

### Swapping an executable and its data

Two file changes are not atomic. Close the app and stop other writers. For ordinary files under `/switch`, use a unique run ID in every staging and backup name.

1. Pull both originals into a fresh local directory and record their SHA-256 hashes. Push both new files under staging names, then pull them back and compare with the intended build. If either check fails, leave both originals in place.
2. Use `mv` to move the old executable to its backup name, then the old data to its backup name. Move the staged data into place first and the executable last. Pull and verify both live files before launching.
3. If interrupted, stop and inspect every known live, staged, and backup path. On protocol `11`, prefer `nx-connect hash /SD/exact-path` over `ls` alone — a missing reply can mean a rename succeeded, and on Horizon FAT32 `ls` can omit non-ASCII filenames that still exist on disk. Identify files by comparing their hashes with the saved originals and build. Never overwrite an existing backup or assume a path is free just because `ls` omitted it.
4. To roll back, move any confirmed new executable aside first, then any new data, using fresh names. Restore and verify the original data before restoring and verifying the original executable. Skip moves already completed. If a file is unknown or a destination is occupied, stop and reconcile the copies before continuing. Keep the app closed until both originals match.

## Updates and rebooting

For older versions, follow the [offline upgrade steps](../README.md#troubleshooting). Confirm `"development":true` on the Iowa V2. Any attached USB host can now capture the screen, send input, replace executable code and request a reboot. Only connect trusted computers.

| CLI | MCP |
|---|---|
| `build-id` | `device_build` |
| `wait [--timeout SEC] [--settle SEC]` | — |
| `update ../SD/atmosphere/contents/420000004e584301/exefs.nsp` | `device_update` |
| `boot-entries` | `boot_entries` |
| `close --yes --title ID` | — (CLI only; explicit recovery) |
| `reboot --yes [--no-unlock] [--force] [TARGET]` | `device_reboot` (`target`, `unlock` optional; never `--force`) |
| `screenshot NEW.jpg` | `screenshot` returns a JPEG |
| `unlock --yes [--wait [--timeout SEC]]` | `device_unlock` (`wait`, `timeout_secs` optional) |
| `input STEP...` | `controller_input` |
| `detach` | `controller_detach` |
| `install [--sd\|--nand] FILE` | `game_install` (`confirm: true`) |
| `titles` | `title_list` |
| `lan-status` | `lan_status` |
| `lan-setup CIDR[,CIDR...] [PORT] [IP]` | — (USB only) |
| `lan-host IP[:PORT]` | — |

For MCP set `NX_BUILD` to the trusted package path at server launch. Update, reboot and unlock require `confirm: true`. Close games first. `boot-entries` dynamically parses `/bootloader/hekate_ipl.ini` and `/bootloader/ini/*.ini` (ASCII order, matching Hekate) without modifying defaults. `update` verifies an Atmosphère emuMMC entry exists before staging; `reboot --yes` defaults to that Atmosphère emuMMC entry, or accepts any entry name/ID/`list:idx` (`0:1`, `1:1`, up to index 15 via Mariko RTC), `hekate` (Hekate menu), or `ums` (SD UMS). Non-Atmosphère targets confirm USB disconnect and report `external_os_unverified` until that OS provides evidence.

1. Update with a trusted NX Connect package (up to 508 KiB with the new updater, 256 KiB on older builds). The host checks the running build, saves and verifies the old file under `~/.local/state/nx-connect/backups/`, then stages a snapshot. The module checks both hashes and keeps the previous file as `backup-*` beside the live file. The host reads back the replacement. If unchanged, no update is needed.
2. After successful verification, request reboot. Allow over 120 seconds for the MCP call. For an emuMMC reboot, the CLI and MCP request one local unlock unless you pass `--no-unlock` or `unlock: false`. On builds with `boot_unlock: true`, the Switch consumes a single-use SD request (expires after 120 seconds) once the HOME menu is running. It looks for two consecutive dark-theme lock screens for up to 30 seconds, checks for an active game and sends four A presses once if idle. The host checks the running build, reads the button count and checks HOME without sending more input. Older modules use host-side detection. A normal power-on without a pending request does not send input. While the unlock runs, screenshots and input are refused. If it ever hangs, USB keeps working, and after 45 seconds you can update or reboot as usual.
3. For manual wakes or post-boot scripts, run `nx-connect wait --timeout 90` (waits until connected, `home_ready` is true when supported, and the link stays up for `--settle` seconds, default 2 s; exits `3` on timeout) and/or `unlock --yes --wait` (`--timeout SEC`, default 60 s). With `--wait`, `unlock` reconnects across transient USB drops before or after the button press, while never re-sending the button press itself if `UNLOCK` fails. Inspect a fresh screenshot before testing if `home_verified` is false. A console left on the lock screen soon falls asleep and shows a black screenshot. Run `input HOME`, then unlock right away.

Starting with module protocol `11` (`"sys_info":true`), `status` also reports `sd_free_bytes`, `sd_total_bytes`, `running_title_id` (16-hex title ID or `"none"`), and `home_ready`. Note: `home_ready: true` only means `qlaunch` (`0100000000001000`) is running — it stays `true` while a `qlaunch`-internal error message, lock screen, or dialog applet is on screen (kept unchanged for existing scripts; take a `screenshot` to confirm clean HOME). Starting with protocol `12` (`"extended_status":true`), `status` additionally reports read-only hardware and foreground fields whenever readable (any unreadable sensor is omitted without failing `status`):

- `cpu_mhz`, `gpu_mhz`, `mem_mhz` — active clocks from `clkrst`
- `soc_temp_c`, `pcb_temp_c` — SoC and PCB temperatures from `ts`
- `charging` (`true`/`false`) and `charger_type` (`"none"`, `"usb"`, `"official"`, `"unsupported"`) from `psm`
- `running_hbl` (`true`/`false`, present when an application is running and Atmosphère override info is readable)
- `foreground` (`"home_or_system_dialog"`, `"game"`, `"system_message"`, or `"unknown"`) — process-based via `pm:dmnt`:
  - `"system_message"`: a separate transient Horizon dialog applet (`error` `0100000000001005`, `playerSelect` `0100000000001007`, `swkbd` `0100000000001008`, or `controller` `0100000000001003`) is running.
  - `"game"`: an application process is running (no separate dialog applet).
  - `"home_or_system_dialog"`: `qlaunch` is running with no application and no separate dialog applet — HOME itself may still be showing a `qlaunch`-internal message (such as `"The software was closed because an error occurred."` after `close`, or the lock screen). Only a `screenshot` settles whether clean HOME is on screen.
  - `"unknown"`: `pm:dmnt` could not be read or neither an application nor `qlaunch` is running.
  - Note: `pm:dmnt` also cannot distinguish a game suspended behind HOME from one in front without a `screenshot`.

### Recovering a hung test app (`close` and `reboot --force`)

> [!WARNING]
> **Unsaved progress is lost immediately, and a save being written at that moment can be damaged.** Never run `close` or `reboot --force` automatically, as a retry, or as a fallback of another command.
>
> **Agent rule:** Only use `close --yes --title ID` or `reboot --yes --force` on the specific app you are testing — **never** on the user's own games.

- `nx-connect close --yes --title <16-HEX-ID>` (requires `"app_control":true`): terminates the running application via `pm:shell` **only** if its running title ID exactly matches `--title ID`. If no game is running or a different title is running, it refuses with exit code `5` and reports which title is active. Waits up to 5 s for exit and reports `"exited": true|false`. Horizon normally shows `"The software was closed because an error occurred."` when an app is ended from outside; `nx-connect` does not dismiss that dialog automatically (dismiss manually with `nx-connect input a` + `nx-connect detach` after checking `status` / `screenshot`). Note: if a severe GPU/driver hang wedges `nvdrv`/`vi`, terminating the app process may not restore HOME.
- `nx-connect reboot --yes --force [TARGET]` (requires `"app_control":true`): last-resort recovery when `close` fails. Without `--force`, `reboot --yes` keeps refusing while any application is running. Neither command is exposed in MCP.

### Scripting errors and exit codes

CLI errors name the failing command and path (for example `Error: pull /switch/a.bin -> a.bin: ...`) and exit with stable codes:

| Exit code | Meaning |
|---:|---|
| `0` | Success |
| `1` | General, I/O, or verification error |
| `2` | Invalid arguments or usage error |
| `3` | Switch disconnected, USB/LAN connection lost, or `wait` timed out |
| `4` | SD or local file not found |
| `5` | Refused (protected path, outside `NX_ALLOW_DIR`/`--allow-dir`, destination/backup exists, expected SHA-256 mismatch, missing `--yes`, or Switch busy) |

Starting with module 0.3.3, a stalled screenshot times out after about 5 seconds. You can then check status and copy logs if the system is still responsive. Further screenshots fail immediately until the first capture finishes. A system-wide freeze may still require a restart.

If an operation times out, inspect the console and installed file before retrying.

### Upgrading and rolling back

- **Recommended upgrade order (for example v0.3.3 to v0.4.0):**
  1. Keep a copy of your current host `nx-connect` binary, then install the new host binary. The new host remains compatible with the older Switch module (`hash`, `replace-set`, and `replace --sd-backup` refuse cleanly with exit `5` until the module is updated).
  2. Confirm the Switch is idle on HOME (`nx-connect status` shows `"connected":true`, no game open).
  3. Run `nx-connect update /path/to/exefs.nsp`. The host verifies the running build, saves a verified backup under `~/.local/state/nx-connect/backups/<old-sha256>.nsp`, stages and swaps the module on SD (leaving `backup-*` beside it), and reads back the installed file.
  4. Run `nx-connect reboot --yes`, then confirm `nx-connect build-id` and `nx-connect status` (`"file_hash":true`, `"sys_info":true`, `"replace_set":true`).
- **Online rollback (while USB still answers):** run `nx-connect update ~/.local/state/nx-connect/backups/<old-sha256>.nsp`, verify the output, and run `nx-connect reboot --yes`. Restore your saved host binary if needed.
- **Offline recovery (if a bad build or power loss between renames prevents NX Connect from starting):** boot into Hekate UMS or insert the SD card into your computer and copy your backed-up `exefs.nsp` back to `/atmosphere/contents/420000004e584301/exefs.nsp` (or delete that folder to disable the sysmodule). There is no automatic crash recovery.

## Virtual controller

Check `"controller":true` in `status`. Commands attach a virtual Pro Controller on first use (`hiddbg` HDLS) and keep it attached across subsequent calls until `detach` (or reboot), automatically releasing to neutral at the end of every sequence so buttons cannot stick. Up to 32 steps and 25 seconds total per call.

```sh
nx-connect input right right
nx-connect input lstick:32767,0@120
nx-connect input home@1100
nx-connect input b@100,400 left left left
nx-connect detach
```

CLI step syntax: button names (`a`, `b`, `x`, `y`, `l`, `r`, `zl`, `zr`, `ls`/`lstick`, `rs`/`rstick`, `plus`, `minus`, `up`, `down`, `left`, `right`, `home`, `capture`) or sticks (`lstick:X,Y`, `rstick:X,Y` in `-32767..32767`), joined with `+` for combos, optional `@HOLD[,WAIT]` in ms (default `100,150`), or `wait@MS`. MCP `controller_input` takes `{"steps":[{"buttons":[...],"left_stick":[x,y],"right_stick":[x,y],"hold_ms":100,"wait_ms":150}]}` and `controller_detach` detaches the virtual controller.

## Background game installation

Check `"install":true` in `status`. Stream-installs NSP, NSZ, XCI, and XCZ packages over USB directly into Switch content storage (default SD card, or `--nand` for user NAND) using double-buffered 256 KiB DMA streaming and SHA-256 verification on every NCA. A damaged or modified NCA is refused, because its content no longer matches its name. No `prod.keys` are required on the host or Switch: the host parses PFS0/HFS0 containers and decompresses/re-encrypts solid and `NCZBLOCK` NSZ/XCZ streams on the fly, while the Switch installs NCAs via `ncm`, imports `.tik`/`.cert` via `es`, mounts `.cnmt.nca` via Horizon OS `fsOpenFileSystemWithId`, and registers titles via `ncm` + `ns:am2`. Already-installed NCAs with matching sizes are skipped, and interrupted streams clean up placeholders automatically.

```sh
nx-connect titles
nx-connect install ./game.nsz
nx-connect install --nand ./update.nsp
```

`titles` lists every installed game. Update both the app and module to 0.3.3 or later for lists longer than 128. With an older module, the new app reports `"truncated": true` when it reaches 128.

MCP exposes `title_list` and `game_install` (`{"local":"game.nsz","storage":"sd","confirm":true}` relative to `NX_FILES`).

## Optional home Wi-Fi

USB has priority. For Wi-Fi, install matching host and Switch builds and check for `"lan_discovery":true` in `status`. An existing single-subnet setup works with the new module. Older modules need an update over USB.

Connect over USB to enroll up to eight private IPv4 subnets. Use the actual network ranges for your home and hotspot. On Linux, run `ip -4 route` on each network and look for the subnet next to your Wi-Fi interface. The example below replaces the entire list and generates a new token. Include all the networks you want to keep. Setup replaces the SD configuration before saving the computer’s copy. If interrupted, reconnect over USB and run setup again before rebooting.

```sh
nx-connect lan-setup 192.168.1.0/24,10.42.0.0/24
nx-connect reboot --yes
nx-connect lan-status
```

Connect both devices to the same enrolled Wi-Fi network. Unplug USB and run `nx-connect status`. Look for `"transport":"lan"`. The CLI and MCP rediscover the console on each connection. Finish transfers before switching networks. Interrupted transfers do not resume.

- **Link status (`lan-status`):** reports `enabled`, `listening`, `port`, `switch_ip`, and (on updated modules) real `nifm` `link_state` (`"down"`, `"connecting"`, `"connected"`), `connection_type` (`"wifi"`, `"ethernet"`, `"none"`), `wifi_bars` (`0`–`3` when on Wi-Fi), and `network_match` (`"same"`, `"different"`, `"unknown"`). `network_match` uses a per-request 8-byte nonce and `HMAC-SHA256` keyed by the shared LAN token, never transmitting the raw SSID or an unsalted hash (and omitting the tag when LAN is disabled). Against `v0.3.3`–`v0.5.0` modules, `lan-status` degrades cleanly to the v1 fields.
- **Offline diagnosis (`lan-diagnose`):** read-only local analysis of captured `lan-status` (and optional `status`) JSON plus observed probe results — never contacts USB or the network, and never echoes tokens, SSIDs, IP addresses, or raw logs in its output. All `nx-connect` commands already emit JSON directly (no `--json` flag).
  Troubleshooting an older (`v0.3.3`–`v0.5.0`) module where `lan-status` reports `listening: true` but Wi-Fi fails:
  ```sh
  NX_TRANSPORT=usb nx-connect status > status.json
  NX_TRANSPORT=usb nx-connect lan-status > lan-status.json
  nx-connect lan-diagnose --lan-status lan-status.json --status status.json --tcp no-route --discovery timeout
  ```
  Combined fixture form:
  ```sh
  nx-connect lan-diagnose --bundle capture.json --tcp ok --discovery timeout
  ```
  `--tcp` accepts `ok|unreachable|no-route|timeout|refused|unknown`; `--discovery` accepts `ok|timeout|auth-failed|forbidden|unknown`. Classifications distinguish `lan_unsupported`, `lan_disabled`, `inconsistent_evidence`, `disconnected`, `listener_not_running`, `different_network`, `legacy_unknown_link`, `unreachable_despite_listener`, `discovery_failed_after_tcp_ok`, `discovery_failed_tcp_untested`, `ready_for_probe`, and `healthy`.
- **Discovery** uses UDP on the same port as TCP control (default 7331). The host checks a fresh HMAC-SHA256 response tied to the Switch IP before sending the bearer token. If broadcasts are blocked, use `nx-connect lan-host 192.168.1.42` with the current Switch IP as a direct discovery hint. Both devices must be able to communicate.
- **Trust** is based on subnet, not Wi-Fi name. Unrelated networks can use the same subnet. Discovery does not encrypt the HTTP session. Use private networks you trust and never forward the port.
- **Overrides** include `NX_TRANSPORT=usb` and `NX_TRANSPORT=lan`. Setting both `NX_LAN_HOST` and `NX_LAN_TOKEN` bypasses discovery and sends the token directly to that address. Use this only with a verified address.

To turn Wi-Fi control off, remove `/config/nx-connect/lan.ini` from the SD card over USB (Wi-Fi sessions refuse access to `/config/nx-connect`) and restart the console. Remove `~/.config/nx-connect/lan.json` on your computer if you no longer need the credentials. Never include these files in a bug report.
