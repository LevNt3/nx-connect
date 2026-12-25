# NX Connect command guide

[Installation and recovery](../README.md) · [Contributing](../CONTRIBUTING.md)

Open a terminal in the extracted `Linux` folder. Commands below assume the console is awake. For source builds, substitute `target/release/nx-connect` for `./nx-connect`.

## Connect an AI assistant

Use an MCP client that supports local commands over standard input and output (stdio). Replace the example paths with absolute paths on your computer. The client starts NX Connect for you.

```json
{
  "mcpServers": {
    "nx-connect": {
      "command": "/home/you/NX-Connect/Linux/nx-connect",
      "args": ["mcp"],
      "env": { "NX_FILES": "/home/you/NX-files" }
    }
  }
}
```

Create the `NX_FILES` folder first. It limits where the file tools read and write on your computer. Start with “Check my Switch status and list the SD card root. Do not change anything.” Keep tool approval enabled for operations that change the console. Stop other USB clients before connecting.

## Transfer files

```sh
./nx-connect status
./nx-connect push ../README.md /nx-test.md
./nx-connect pull /nx-test.md ./received.md
cmp ../README.md ./received.md
```

Use existing parent directories and new filenames. The SD path starts with `/` and omits `sdmc:`. Uploads are limited to 4 GiB minus one byte. Both ends hash the stream with SHA-256 and compare before publishing the temporary file. This checks transport integrity, not a second read of the storage medium. The CLI outputs byte count and hash.

MCP exposes `file_upload` and `file_download` with the same arguments in either direction, e.g. `{"local":"example.bin","remote":"/switch/example.bin"}`. Set `NX_FILES` to an existing host directory when launching the MCP server (default `./nx-files`). Local filenames are relative to that directory. The CLI uses ordinary host paths.

After an interruption, check whether the destination exists before retrying. An unfinished upload can leave `/nx-connect-<id>.part` on the SD card. The next transfer cleans up a pending transaction in memory. After a reboot, remove only known abandoned temporary files manually. Transfers do not resume.

## Manage SD files

Use the file management build and verify that `status` reports `"file_management":true`. Earlier streaming modules can still upload and download. See [offline upgrades](../README.md#update-or-remove).

| CLI (from the release directory) | MCP tool | Arguments |
|---|---|---|
| `./nx-connect ls /` | `file_list` | `path` (CLI defaults to root) |
| `./nx-connect mkdir /demo` | `file_mkdir` | `path` |
| `./nx-connect mv /demo /renamed` | `file_move` | `path`, `destination` |
| `./nx-connect rm --yes /renamed` | `file_delete` | `path`, `confirm: true` |

Listings include names, types and file sizes. Use an absolute SD path without a trailing slash. Moves and renames require a new destination in an existing parent directory. Deletion is permanent and limited to one file or one empty directory. Confirm the exact path before removal. If the USB connection drops, list the parent directories before retrying.

The management commands reject changes to the root and to these paths and their descendants: `/atmosphere`, `/bootloader`, `/emuMMC`, `/Nintendo`, `/switchroot`, `/EFI`, `/payload.bin`, and `/hbmenu.nro`. These name checks help avoid accidents. They do not authenticate the computer. Existing single-file uploads still allow new files in these folders.

## Updates and rebooting

For older versions, follow the [offline upgrade steps](../README.md#update-or-remove). Confirm `"development":true` on the Iowa V2. Any attached USB host can now capture the screen, send input, replace executable code and request a reboot. Only connect trusted computers.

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
./nx-connect input right right
./nx-connect input lstick:32767,0@120
./nx-connect input home@1100
./nx-connect input b@100,400 left left left
./nx-connect detach
```

CLI step syntax: button names (`a`, `b`, `x`, `y`, `l`, `r`, `zl`, `zr`, `ls`/`lstick`, `rs`/`rstick`, `plus`, `minus`, `up`, `down`, `left`, `right`, `home`, `capture`) or sticks (`lstick:X,Y`, `rstick:X,Y` in `-32767..32767`), joined with `+` for combos, optional `@HOLD[,WAIT]` in ms (default `100,150`), or `wait@MS`. MCP `controller_input` takes `{"steps":[{"buttons":[...],"left_stick":[x,y],"right_stick":[x,y],"hold_ms":100,"wait_ms":150}]}` and `controller_detach` detaches the virtual controller.

## Background game installation

Check `"install":true` in `status`. Stream-installs NSP, NSZ, XCI, and XCZ packages over USB directly into Switch content storage (default SD card, or `--nand` for user NAND) using double-buffered 256 KiB DMA streaming and SHA-256 verification on every NCA. No `prod.keys` are required on the host or Switch: the host parses PFS0/HFS0 containers and decompresses/re-encrypts solid and `NCZBLOCK` NSZ/XCZ streams on the fly, while the Switch installs NCAs via `ncm`, imports `.tik`/`.cert` via `es`, mounts `.cnmt.nca` via Horizon OS `fsOpenFileSystemWithId`, and registers titles via `ncm` + `ns:am2`. Already-installed NCAs with matching sizes are skipped, and interrupted streams clean up placeholders automatically.

```sh
./nx-connect titles
./nx-connect install ./game.nsz
./nx-connect install --nand ./update.nsp
```

MCP exposes `title_list` and `game_install` (`{"local":"game.nsz","storage":"sd","confirm":true}` relative to `NX_FILES`).

## Optional home Wi-Fi

Use USB to set this up once. Connect both devices to your trusted home network. On Linux, run `ip -4 route` and look for the local subnet next to your Wi-Fi interface (for example, `192.168.1.0/24`). Replace the example subnet and Switch address below with your own. Repeating setup replaces the existing token. Do not forward the port or use this on shared Wi-Fi.

LAN support is disabled by default until `/config/nx-connect/lan.ini` is configured. When enabled, the sysmodule listens on the configured port only when Wi-Fi has an IP, drops peers outside the configured RFC1918 `allow_cidr`, and requires `Authorization: Bearer <token>` on every request (`GET /status` for quick JSON checks and `POST /session` for framed NX Connect operations). The host always prefers USB when both are available (override with `NX_TRANSPORT=lan` or `NX_TRANSPORT=usb`) and refuses to send the token to non-private IPv4 addresses. Plain HTTP leaves the token visible on the local network; TLS is deferred.

```sh
# While connected over USB (generates a 32-byte random token, writes /config/nx-connect/lan.ini & ~/.config/nx-connect/lan.json):
./nx-connect lan-setup 192.168.1.0/24
./nx-connect reboot --yes
./nx-connect lan-status            # check listening=true and switch_ip
./nx-connect lan-host 192.168.1.42 # save Switch IP locally (or set NX_LAN_HOST / NX_LAN_TOKEN)
NX_TRANSPORT=lan ./nx-connect status
```


To turn Wi-Fi control off, remove `/config/nx-connect/lan.ini` from the SD card and restart the console. Remove `~/.config/nx-connect/lan.json` on your computer if you no longer need the credentials. Never include these files in a bug report.
