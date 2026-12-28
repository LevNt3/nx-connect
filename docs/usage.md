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
nx-connect push notes.txt /nx-test.txt
nx-connect pull /nx-test.txt received.txt
cmp notes.txt received.txt
```

Use existing parent directories and new filenames. The SD path starts with `/` and omits `sdmc:`. Uploads are limited to 4 GiB minus one byte. Both ends hash the stream with SHA-256 and compare before publishing the temporary file. This checks transport integrity, not a second read of the storage medium. The CLI outputs byte count and hash.

MCP exposes `file_upload` and `file_download` with the same arguments in either direction, e.g. `{"local":"example.bin","remote":"/switch/example.bin"}`. Set `NX_FILES` to an existing host directory when launching the MCP server (default `./nx-files`). Local filenames are relative to that directory. The CLI uses ordinary host paths.

After an interruption, check whether the destination exists before retrying. An unfinished upload can leave `/nx-connect-<id>.part` on the SD card. The next transfer cleans up a pending transaction in memory. After a reboot, remove only known abandoned temporary files manually. Transfers do not resume.

## Manage SD files

Use the file management build and verify that `status` reports `"file_management":true`. Earlier streaming modules can still upload and download. See [offline upgrades](../README.md#troubleshooting).

| CLI | MCP tool | Arguments |
|---|---|---|
| `nx-connect ls /` | `file_list` | `path` (CLI defaults to root) |
| `nx-connect mkdir /demo` | `file_mkdir` | `path` |
| `nx-connect mv /demo /renamed` | `file_move` | `path`, `destination` |
| `nx-connect rm --yes /renamed` | `file_delete` | `path`, `confirm: true` |

To overwrite an existing file, run `nx-connect replace --yes LOCAL /SD` (MCP `file_replace` with `confirm: true`) on a module that reports `"file_replace":true` (Switch V2 only). The old file is saved and verified under `~/.local/state/nx-connect/backups/` first, and the new one is read back afterward. Among the protected paths below, only `/switchroot`, `/EFI` and `/bootloader/ini` accept replacements and new folders. If power is lost mid-swap, the old file remains at the SD root as `/nx-connect-<id>.old`.

Listings include names, types and file sizes. Use an absolute SD path without a trailing slash. Moves and renames require a new destination in an existing parent directory. Deletion is permanent and limited to one file or one empty directory. Confirm the exact path before removal. If the USB connection drops, list the parent directories before retrying.

The management commands reject changes to the root and to these paths and their descendants: `/atmosphere`, `/bootloader`, `/emuMMC`, `/Nintendo`, `/switchroot`, `/EFI`, `/payload.bin`, and `/hbmenu.nro`. FAT short names such as `/ATMOSP~1` are rejected too. These name checks help avoid accidents. They do not authenticate the computer. Existing single-file uploads still allow new files in these folders.

### Swapping an executable and its data

Two file changes are not atomic. Close the app and stop other writers. For ordinary files under `/switch`, use a unique run ID in every staging and backup name.

1. Pull both originals into a fresh local directory and record their SHA-256 hashes. Push both new files under staging names, then pull them back and compare with the intended build. If either check fails, leave both originals in place.
2. Use `mv` to move the old executable to its backup name, then the old data to its backup name. Move the staged data into place first and the executable last. Pull and verify both live files before launching.
3. If interrupted, stop and list the directory. A missing reply can mean a rename succeeded. Identify files by comparing their hashes with the saved originals and build. Never overwrite an existing backup or assume it belongs to this run.
4. To roll back, move any confirmed new executable aside first, then any new data, using fresh names. Restore and verify the original data before restoring and verifying the original executable. Skip moves already completed. If a file is unknown or a destination is occupied, stop and reconcile the copies before continuing. Keep the app closed until both originals match.

## Updates and rebooting

For older versions, follow the [offline upgrade steps](../README.md#troubleshooting). Confirm `"development":true` on the Iowa V2. Any attached USB host can now capture the screen, send input, replace executable code and request a reboot. Only connect trusted computers.

| CLI | MCP |
|---|---|
| `build-id` | `device_build` |
| `update ../SD/atmosphere/contents/420000004e584301/exefs.nsp` | `device_update` |
| `boot-entries` | `boot_entries` |
| `reboot --yes [--no-unlock] [TARGET]` | `device_reboot` (`target`, `unlock` optional) |
| `screenshot NEW.jpg` | `screenshot` returns a JPEG |
| `unlock --yes [--wait]` | `device_unlock` (`wait` optional) |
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
3. For manual wakes, run `unlock --yes` (or `unlock --yes --wait` / MCP `wait: true` to wait up to 25 s for USB + lock screen). Inspect a fresh screenshot before testing if `home_verified` is false. A console left on the lock screen soon falls asleep and shows a black screenshot. Run `input HOME`, then unlock right away.

Starting with module 0.3.3, a stalled screenshot times out after about 5 seconds. You can then check status and copy logs if the system is still responsive. Further screenshots fail immediately until the first capture finishes. A system-wide freeze may still require a restart.

If an operation times out, inspect the console and installed file before retrying. Power loss between renames or a bad build can leave NX Connect unavailable. Restore the previous `exefs.nsp` via Hekate UMS or an SD reader. There is no automatic crash recovery.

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

- **Discovery** uses UDP on the same port as TCP control (default 7331). The host checks a fresh HMAC-SHA256 response tied to the Switch IP before sending the bearer token. If broadcasts are blocked, use `nx-connect lan-host 192.168.1.42` with the current Switch IP as a direct discovery hint. Both devices must be able to communicate.
- **Trust** is based on subnet, not Wi-Fi name. Unrelated networks can use the same subnet. Discovery does not encrypt the HTTP session. Use private networks you trust and never forward the port.
- **Overrides** include `NX_TRANSPORT=usb` and `NX_TRANSPORT=lan`. Setting both `NX_LAN_HOST` and `NX_LAN_TOKEN` bypasses discovery and sends the token directly to that address. Use this only with a verified address.

To turn Wi-Fi control off, remove `/config/nx-connect/lan.ini` from the SD card and restart the console. Remove `~/.config/nx-connect/lan.json` on your computer if you no longer need the credentials. Never include these files in a bug report.
