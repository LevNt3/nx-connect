<img src="assets/banner.gif" width="100%" alt="NX Connect commands typed in a terminal move the buttons and stick on a Nintendo Switch, and its System Settings screen changes to match. A reboot command then restarts it to the lock screen">

# NX Connect

Control a modded Nintendo Switch from Linux, Windows, macOS, or an AI assistant (MCP) over USB or home Wi-Fi — no DBI, no Hekate UMS, no app to open on the Switch.

> [!IMPORTANT]
> **Use a USB-C data cable for now.** Wi-Fi support is experimental and can be unreliable even when both devices are on the same network.

**[Download latest release](https://github.com/LevNt3/nx-connect/releases/latest)** · [Command guide](docs/usage.md) · [Changelog](CHANGELOG.md) · [MCP setup](docs/usage.md#connect-an-ai-assistant) · [Contributing](CONTRIBUTING.md) · [License](LICENSE)

**v0.5.0** includes the Switch module (protocol 12) and Linux, Windows and macOS builds. Windows and macOS are experimental and untested on hardware.

## Requirements

**Switch**

- **A hackable Switch V2 (Mariko / Iowa).** Tested on firmware 23.6.0. Other models only support file transfers and are untested. New to modding? Follow the [NH Switch Guide](https://switch.hacks.guide/user_guide/getting_started).
- **[Atmosphère](https://github.com/Atmosphere-NX/Atmosphere/releases/latest)** custom firmware on an [emuMMC](https://switch.hacks.guide/user_guide/all/partitioning_sd).
- **[Hekate](https://github.com/CTCaer/hekate/releases/latest)** as the bootloader, with an Atmosphère emuMMC entry in `bootloader/hekate_ipl.ini`. Reboots, game installs and remote updates need it.

**Computer**

- **A USB-C data cable.** Charge-only cables won't work.
- **Linux** x86-64 with glibc 2.35 or newer (Ubuntu 22.04+).
- **Windows** x86-64 (experimental). You may need [Zadig](https://zadig.akeo.ie/) to install the USB driver. See [Troubleshooting](#troubleshooting) first.
- **macOS** 11 or newer, Apple Silicon or Intel (experimental). No extra software needed.
- **For AI control (optional),** any app that supports local [MCP](https://modelcontextprotocol.io/) servers. See [MCP setup](docs/usage.md#connect-an-ai-assistant).

You don't need Rust or devkitPro unless you [build from source](CONTRIBUTING.md#build-from-source).

## Features

- **File transfers & SD management** — SHA-256 verified uploads/downloads (`push`, `pull`, `ls`, `mkdir`, `mv`, `rm`), on-Switch hashing (`hash`), guarded `replace`, atomic multi-file `replace-set` with rollback, optional `--limit-rate`, and `--allow-dir` write restrictions.
- **Scripting & automation** — `wait` for settled post-boot connections, extended `status` (SD free/total space, running title ID, `home_ready`), reconnect-safe `unlock --yes --wait`, and stable exit codes (`0`–`5`).
- **Game installation** — Stream-install NSP, NSZ, XCI, and XCZ packages over USB (host-side NSZ decompression, no `prod.keys` needed) and list installed titles.
- **Screenshots & virtual controller** — Capture 720p JPEG screenshots and send Pro Controller button/stick sequences.
- **Hekate boot control** — Discover `hekate_ipl.ini` / `bootloader/ini/*.ini` entries, trigger one-time reboots, and auto-unlock Atmosphère emuMMC on boot.
- **USB-first + optional Wi-Fi** — Works offline over USB; [automatic discovery on trusted home and hotspot subnets](docs/usage.md#optional-home-wi-fi) is optional and disabled by default.
- **CLI & MCP** — One Rust binary exposes the same tools to your terminal and local MCP clients.

## Install

1. Install the app on your computer by pasting one line into a terminal.

   Linux and macOS:
   ```sh
   curl -fsSL https://raw.githubusercontent.com/LevNt3/nx-connect/main/install.sh | sh
   ```
   Windows (PowerShell):
   ```powershell
   irm https://raw.githubusercontent.com/LevNt3/nx-connect/main/install.ps1 | iex
   ```
   Both installers download `SHA256SUMS` and verify the archive's SHA-256 before extracting (refusing to install if `SHA256SUMS` is missing or mismatched). On Linux/macOS, `NX_INSTALL_DIR` changes the target directory and `NX_UNINSTALL=1` removes the installed binary and udev rule while keeping your backups and Wi-Fi config. Or download the ZIP for your system from [Releases](https://github.com/LevNt3/nx-connect/releases/latest) and run the app inside it.
2. Download [`nx-connect-switch.zip`](https://github.com/LevNt3/nx-connect/releases/latest/download/nx-connect-switch.zip) and extract it to the root of your Switch's SD card. If asked, choose **Merge**, not Replace.
3. Restart the Switch into Atmosphère and connect it to your computer with a USB-C data cable.
4. Open a new terminal in any folder and run:
   ```sh
   nx-connect status
   ```

`"connected":true` means it works. If not, see [Troubleshooting](#troubleshooting).

## Usage

```sh
nx-connect wait --timeout 90                     # wait until connected and settled
nx-connect ls /                                  # list SD card root
nx-connect push notes.txt /notes.txt             # upload file (SHA-256 verified)
nx-connect hash /notes.txt                       # SHA-256 directly on the Switch
nx-connect pull /notes.txt copy.txt              # download file
nx-connect replace --yes new.bin /switch/app.bin # guarded overwrite with backup
nx-connect install ./game.nsz                    # stream-install NSP/NSZ/XCI/XCZ
nx-connect input right right a                   # virtual Pro Controller input
nx-connect boot-entries                          # list Hekate boot entries
nx-connect reboot --yes "Atmosphere PKG3 emuMMC" # one-time reboot + auto-unlock
```

See [docs/usage.md](docs/usage.md) for the full command list, [MCP setup](docs/usage.md#connect-an-ai-assistant), [home Wi-Fi setup](docs/usage.md#optional-home-wi-fi), and remote self-updates.

## Caveats

- **Security:** Experimental sysmodule. Any USB host has full file, input, and reboot control; optional Wi-Fi uses plain HTTP + Bearer token. Only use on trusted machines and a private home LAN.
- **Auto-unlock:** Only recognizes the lock screen with the dark theme.
- **Sleep:** Cannot wake a sleeping Switch — press POWER to wake it.

## Troubleshooting

- **Permission denied on USB (Linux):** the installer sets up USB access, so replug the cable first. If you didn't use the installer, copy `70-nx-connect.rules` (in the Linux ZIP, or `packaging/` in the source) to `/etc/udev/rules.d/`, run `sudo udevadm control --reload-rules`, then replug.
- **Not detected on Windows:** use [Zadig](https://zadig.akeo.ie/) to install WinUSB for the NX Connect interface only. Check that it disappears when you unplug the console, since other software can share ID `057e:3000` and replacing the wrong driver can disable another device.
- **Blocked on macOS:** the build isn't notarized. Allow it in System Settings → Privacy & Security.
- **Shows disconnected:** wake the Switch, close DBI or other USB homebrew, and check that `atmosphere/contents/420000004e584301/` on the SD card contains `exefs.nsp` and `flags/boot2.flag`. On Linux, `lsusb -d 057e:3000` shows whether the console is detected.
- **Update, roll back, or remove:** to update the app, run its [install line](#install) again (save a copy of `/usr/local/bin/nx-connect` first if you want a one-command rollback). To update the Switch module over USB while Atmosphère is idle on HOME, run `nx-connect update exefs.nsp` (automatically backs up the running `exefs.nsp` to `~/.local/state/nx-connect/backups/` and beside the live file as `backup-*`), verify the output, and run `nx-connect reboot --yes` (see [Updates and rebooting](docs/usage.md#updates-and-rebooting)). To roll back the Switch module, either run `nx-connect update ~/.local/state/nx-connect/backups/<previous-sha256>.nsp && nx-connect reboot --yes`, or replace `/atmosphere/contents/420000004e584301/exefs.nsp` offline via Hekate UMS or an SD reader. To remove NX Connect completely, run `curl -fsSL https://raw.githubusercontent.com/LevNt3/nx-connect/main/install.sh | NX_UNINSTALL=1 sh` on Linux/macOS (or delete `%LOCALAPPDATA%\Microsoft\WindowsApps\nx-connect.exe` on Windows) and remove `atmosphere/contents/420000004e584301` on SD (plus `config/nx-connect/lan.ini` and `~/.config/nx-connect/lan.json` if Wi-Fi was enabled).

## License

[GPL-3.0-only](LICENSE). Built with [libnx](switch/libnx-LICENSE.md), [libjpeg-turbo](switch/libjpeg-turbo-LICENSE.md) (based in part on the work of the Independent JPEG Group), and libusb; third-party components retain their own licenses.
