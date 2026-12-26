<img src="assets/icon.svg" width="56" alt="">

# NX Connect

Control a modded Nintendo Switch from Linux, Windows, macOS, or an AI assistant (MCP) over USB or home Wi-Fi — no DBI, no Hekate UMS, no app to open on the Switch.

> [!IMPORTANT]
> **Use a USB-C data cable for now.** Wi-Fi support is experimental and can be unreliable even when both devices are on the same network.

**[Download latest release](https://github.com/LevNt3/nx-connect/releases/latest)** · [Command guide](docs/usage.md) · [MCP setup](docs/usage.md#connect-an-ai-assistant) · [Contributing](CONTRIBUTING.md) · [License](LICENSE)

**v0.1.0** includes Linux x86-64 (glibc 2.38+) and the Switch module. Windows, macOS and automatic Wi-Fi discovery are in development. For v0.1.0, use the [matching guide](https://github.com/LevNt3/nx-connect/blob/v0.1.0/docs/usage.md).

## Features

- **File transfers & SD management** — SHA-256 verified uploads/downloads (`push`, `pull`, `ls`, `mkdir`, `mv`, `rm`) without overwriting existing files.
- **Game installation** — Stream-install NSP, NSZ, XCI, and XCZ packages over USB (host-side NSZ decompression, no `prod.keys` needed) and list installed titles.
- **Screenshots & virtual controller** — Capture 720p JPEG screenshots and send Pro Controller button/stick sequences.
- **Hekate boot control** — Discover `hekate_ipl.ini` / `bootloader/ini/*.ini` entries, trigger one-time reboots, and auto-unlock Atmosphère emuMMC on boot.
- **USB-first + optional Wi-Fi** — Works offline over USB; [automatic discovery on trusted home and hotspot subnets](docs/usage.md#optional-home-wi-fi) is optional and disabled by default.
- **CLI & MCP** — One Rust binary exposes the same tools to your terminal and local MCP clients.

## Install

1. Download **`NX-Connect-*.zip`** from [Releases](https://github.com/LevNt3/nx-connect/releases/latest) (not the source archive) and extract it.
2. Back up your microSD card. Power off the console and use a card reader to merge the contents of `SD/` into the card root. Keep existing folders. Check the resulting path:
   ```text
   atmosphere/contents/420000004e584301/
   ├── exefs.nsp        # leave here — do not install as a game
   └── flags/boot2.flag # tells Atmosphère to start it at boot
   ```
3. Boot Atmosphère on emuMMC, connect a USB-C data cable, and run from your OS folder:
   - **Linux** (`Linux/`):
     ```sh
     chmod +x nx-connect
     ./nx-connect status
     ```
   - **Windows** (experimental, `Windows/`): run `.\nx-connect.exe status`. If USB needs WinUSB, use [Zadig](https://zadig.akeo.ie/) only for the NX Connect interface. Verify it disappears when you unplug the console. Other software can share ID `057e:3000`. Replacing the wrong driver can disable another device.
   - **macOS** (experimental, `macOS/`): run `chmod +x nx-connect`, then `./nx-connect status`. The build is unsigned by a Developer ID and has no Apple notarization. Verify the download before allowing it in System Settings → Privacy & Security.

   Expect `"connected":true`. For a screenshot, run `./nx-connect screenshot home.jpg` (Windows PowerShell uses `.\nx-connect.exe screenshot home.jpg`).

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

## Requirements & caveats

- **Tested on:** Switch V2 (Mariko / Iowa) running Atmosphère emuMMC + Hekate, firmware 23.6.0.
- **Host binaries:** Linux x86-64 (glibc 2.35+), Windows x86-64 (WinUSB via Zadig for USB), macOS universal (Apple Silicon + Intel, *untested on hardware*), or [build from source](CONTRIBUTING.md#build-on-linux).
- **Security:** Experimental sysmodule. Any USB host has full file, input, and reboot control; optional Wi-Fi uses plain HTTP + Bearer token. Only use on trusted machines and a private home LAN. Back up your SD card first.
- **Sleep:** Cannot wake a sleeping Switch — press POWER to wake it.

## Troubleshooting

- **Permission denied on USB (Linux):** install the included udev rule from `Linux/`, then replug:
  ```sh
  sudo install -m 644 70-nx-connect.rules /etc/udev/rules.d/
  sudo udevadm control --reload-rules
  ```
- **Shows disconnected:** wake the Switch, close DBI or other USB homebrew, check `lsusb -d 057e:3000`, and verify the SD folder layout above.
- **Update or remove:** to update offline, replace only `exefs.nsp` while Atmosphère is off (or use [remote update](docs/usage.md#updates-and-rebooting)). To uninstall/recover, delete `atmosphere/contents/420000004e584301` from SD (and `config/nx-connect/lan.ini` + `~/.config/nx-connect/lan.json` if Wi-Fi was enabled).

## License

[GPL-3.0-only](LICENSE). Built with [libnx](switch/libnx-LICENSE.md), [libjpeg-turbo](switch/libjpeg-turbo-LICENSE.md) (based in part on the work of the Independent JPEG Group), and libusb; third-party components retain their own licenses.
