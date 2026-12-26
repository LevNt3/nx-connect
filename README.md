<img src="assets/banner.gif" width="100%" alt="NX Connect commands typed in a terminal move the buttons and stick on a Nintendo Switch, and its System Settings screen changes to match. A reboot command then restarts it to the lock screen">

# NX Connect

Control a modded Nintendo Switch from Linux, Windows, macOS, or an AI assistant (MCP) over USB or home Wi-Fi — no DBI, no Hekate UMS, no app to open on the Switch.

> [!IMPORTANT]
> **Use a USB-C data cable for now.** Wi-Fi support is experimental and can be unreliable even when both devices are on the same network.

**[Download latest release](https://github.com/LevNt3/nx-connect/releases/latest)** · [Command guide](docs/usage.md) · [MCP setup](docs/usage.md#connect-an-ai-assistant) · [Contributing](CONTRIBUTING.md) · [License](LICENSE)

**v0.3.0** includes the Switch module and Linux, Windows and macOS builds. Windows and macOS are experimental and untested on hardware.

## Requirements

**Switch**

- **A hackable Switch V2 (Mariko / Iowa).** Tested on firmware 23.6.0. Other models only support file transfers and are untested. New to modding? Follow the [NH Switch Guide](https://switch.hacks.guide/user_guide/getting_started).
- **[Atmosphère](https://github.com/Atmosphere-NX/Atmosphere/releases/latest)** custom firmware on an [emuMMC](https://switch.hacks.guide/user_guide/all/partitioning_sd).
- **[Hekate](https://github.com/CTCaer/hekate/releases/latest)** as the bootloader, with an Atmosphère emuMMC entry in `bootloader/hekate_ipl.ini`. Reboots, game installs and remote updates need it.

**Computer**

- **A USB-C data cable.** Charge-only cables won't work.
- **Linux** x86-64 with glibc 2.35 or newer (Ubuntu 22.04+). Some systems need the included [USB permission rule](#troubleshooting).
- **Windows** x86-64 (experimental). You may need [Zadig](https://zadig.akeo.ie/) to install the USB driver. See [Troubleshooting](#troubleshooting) first.
- **macOS** 11 or newer, Apple Silicon or Intel (experimental). No extra software needed.
- **For AI control (optional),** any app that supports local [MCP](https://modelcontextprotocol.io/) servers. See [MCP setup](docs/usage.md#connect-an-ai-assistant).

You don't need Rust or devkitPro unless you [build from source](CONTRIBUTING.md#build-from-source).

## Features

- **File transfers & SD management** — SHA-256 verified uploads/downloads (`push`, `pull`, `ls`, `mkdir`, `mv`, `rm`) without overwriting existing files, unless you use `replace`, which keeps a backup.
- **Game installation** — Stream-install NSP, NSZ, XCI, and XCZ packages over USB (host-side NSZ decompression, no `prod.keys` needed) and list installed titles.
- **Screenshots & virtual controller** — Capture 720p JPEG screenshots and send Pro Controller button/stick sequences.
- **Hekate boot control** — Discover `hekate_ipl.ini` / `bootloader/ini/*.ini` entries, trigger one-time reboots, and auto-unlock Atmosphère emuMMC on boot.
- **USB-first + optional Wi-Fi** — Works offline over USB; [automatic discovery on trusted home and hotspot subnets](docs/usage.md#optional-home-wi-fi) is optional and disabled by default.
- **CLI & MCP** — One Rust binary exposes the same tools to your terminal and local MCP clients.

## Install

1. Download and extract **`NX-Connect-*.zip`** from [Releases](https://github.com/LevNt3/nx-connect/releases/latest).
2. Copy the `atmosphere` folder from `SD/` to the root of your Switch's SD card. If asked, choose **Merge**, not Replace.
3. Restart the Switch into Atmosphère and connect it to your computer with a USB-C data cable.
4. Open a terminal in the `Linux`, `macOS` or `Windows` folder and run:
   ```sh
   ./nx-connect status       # Linux, macOS
   .\nx-connect.exe status   # Windows
   ```

`"connected":true` means it works. If not, see [Troubleshooting](#troubleshooting).

## Usage

```sh
./nx-connect ls /                                  # list SD card root
./nx-connect push notes.txt /notes.txt             # upload file (SHA-256 verified)
./nx-connect pull /notes.txt copy.txt              # download file
./nx-connect install ./game.nsz                    # stream-install NSP/NSZ/XCI/XCZ
./nx-connect input right right a                   # virtual Pro Controller input
./nx-connect boot-entries                          # list Hekate boot entries
./nx-connect reboot --yes "Atmosphere PKG3 emuMMC" # one-time reboot + auto-unlock
```

See [docs/usage.md](docs/usage.md) for the full command list, [MCP setup](docs/usage.md#connect-an-ai-assistant), [home Wi-Fi setup](docs/usage.md#optional-home-wi-fi), and remote self-updates.

## Caveats

- **Security:** Experimental sysmodule. Any USB host has full file, input, and reboot control; optional Wi-Fi uses plain HTTP + Bearer token. Only use on trusted machines and a private home LAN.
- **Auto-unlock:** Only recognizes the lock screen with the dark theme.
- **Sleep:** Cannot wake a sleeping Switch — press POWER to wake it.

## Troubleshooting

- **Permission denied on USB (Linux):** install the included udev rule from `Linux/`, then replug:
  ```sh
  sudo install -m 644 70-nx-connect.rules /etc/udev/rules.d/
  sudo udevadm control --reload-rules
  ```
- **Not detected on Windows:** use [Zadig](https://zadig.akeo.ie/) to install WinUSB for the NX Connect interface only. Check that it disappears when you unplug the console, since other software can share ID `057e:3000` and replacing the wrong driver can disable another device.
- **Blocked on macOS:** the build isn't notarized. Allow it in System Settings → Privacy & Security.
- **Shows disconnected:** wake the Switch, close DBI or other USB homebrew, and check that `atmosphere/contents/420000004e584301/` on the SD card contains `exefs.nsp` and `flags/boot2.flag`. On Linux, `lsusb -d 057e:3000` shows whether the console is detected.
- **Update or remove:** to update offline, replace only `exefs.nsp` while Atmosphère is off (or use [remote update](docs/usage.md#updates-and-rebooting)). To uninstall/recover, delete `atmosphere/contents/420000004e584301` from SD (and `config/nx-connect/lan.ini` + `~/.config/nx-connect/lan.json` if Wi-Fi was enabled).

## License

[GPL-3.0-only](LICENSE). Built with [libnx](switch/libnx-LICENSE.md), [libjpeg-turbo](switch/libjpeg-turbo-LICENSE.md) (based in part on the work of the Independent JPEG Group), and libusb; third-party components retain their own licenses.
