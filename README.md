<img src="assets/icon.svg" width="56" alt="">

# NX Connect

Control a modded Nintendo Switch from a Linux computer or an AI assistant. Copy files, take screenshots, send controller input, and reboot into a Hekate entry without opening an app on the Switch.

**[Download the latest release](https://github.com/LevNt3/nx-connect/releases/latest)** · [Commands](docs/usage.md) · [AI setup](docs/usage.md#connect-an-ai-assistant) · [Contributing](CONTRIBUTING.md) · [License](LICENSE)

NX Connect runs in the background on Atmosphère. USB works offline. [Home Wi-Fi](docs/usage.md#optional-home-wi-fi) is optional and disabled by default.

## Before you start

- **Switch** — tested on a V2 (Mariko / Iowa) running Atmosphère on emuMMC with Hekate. You need an existing modded setup and a way to access the microSD card for the first install or recovery.
- **Computer** — the download includes a Linux x86-64 command-line app. Check with `uname -m` and `getconf GNU_LIBC_VERSION`. The binary needs glibc 2.38 or newer. [Build from source](CONTRIBUTING.md#build-on-linux) if needed.
- **Cable** — use a USB-C cable that supports data. Connect directly to the computer.

> [!WARNING]
> This is an experimental system module. Any computer connected over USB can read and change files, send input, and reboot your Switch. Only plug it into computers you trust. Back up your SD card before installing.

## Install in three steps

### 1. Download and unzip

Open [Releases](https://github.com/LevNt3/nx-connect/releases/latest). Under **Assets**, download `NX-Connect-v0.1.0.zip`. The automatic “Source code” downloads don’t contain the ready-to-use apps.

Extract the ZIP. Keep the `Linux` folder on your computer. Only the contents of `SD` go on the Switch.

### 2. Copy one folder to the Switch

Power off the Switch and open the microSD card on your computer using a card reader or Hekate’s USB mass storage mode.

Copy `SD/atmosphere/contents/420000004e584301` into `atmosphere/contents/` on the card. If that numbered folder already exists, [check the upgrade instructions](#update-or-remove) first. Leave your other Atmosphère folders alone.

Your card should now look like this:

```text
atmosphere/
└── contents/
    └── 420000004e584301/
        ├── exefs.nsp
        └── flags/
            └── boot2.flag
```

Leave `exefs.nsp` in that folder. **Do not install it as a game.** The empty `boot2.flag` tells Atmosphère to start NX Connect automatically.

### 3. Connect and check

Safely eject the card, boot Atmosphère on emuMMC, and leave the Switch awake on HOME. Plug in the cable. Open a terminal in the extracted `Linux` folder and run:

```sh
chmod +x nx-connect
./nx-connect status
```

Look for `"connected":true` and `"transport":"usb"`. You’re ready. Try taking a screenshot:

```sh
./nx-connect screenshot home.jpg
```

Open `home.jpg` in the same folder to see your Switch screen.

## What can I do next?

| Goal | Command or guide |
|---|---|
| See what’s on the SD card | `./nx-connect ls /` |
| Copy a file to the card | `./nx-connect push notes.txt /notes.txt` |
| Copy it back to the computer | `./nx-connect pull /notes.txt copy.txt` |
| See installed titles | `./nx-connect titles` |
| List boot options | `./nx-connect boot-entries` |
| Connect an AI assistant | [MCP setup](docs/usage.md#connect-an-ai-assistant) |
| Use Wi-Fi without the cable | [Home network setup](docs/usage.md#optional-home-wi-fi) |
| Control buttons, install packages, or reboot | [Full command guide](docs/usage.md) |

Use new filenames for transfers. NX Connect checks both copies with SHA-256 and refuses to overwrite an existing destination.

## Troubleshooting

**Disconnected?** Wake the Switch, check that you booted Atmosphère, and try a different data cable. Close DBI and other programs using the USB connection. Check the SD folder layout above if `lsusb -d 057e:3000` shows nothing.

**Access denied on Linux?** On a desktop using systemd-logind, run these commands from the `Linux` folder, then unplug and reconnect the cable. The included rule grants the active local user access to USB devices matching the Switch’s vendor and product IDs. Other homebrew can use the same IDs.

```sh
sudo install -m 644 70-nx-connect.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules
```

**Wi-Fi stopped responding?** Wake the console with POWER. NX Connect can unlock the initial screen after a requested emuMMC reboot, but cannot wake a sleeping Switch. Use USB for recovery. Wi-Fi uses an unencrypted token, so keep it on a trusted home network.

## Update or remove

**Update offline** — save your current NX Connect folder, then replace only its `exefs.nsp` with the one from the new ZIP while Atmosphère is off. Use the matching Linux app. Recent versions also support [remote updates](docs/usage.md#updates-and-rebooting).

**Remove or recover** — power off and use Hekate or a card reader to move `atmosphere/contents/420000004e584301` off the SD card. Boot Atmosphère again. If you enabled Wi-Fi, remove `config/nx-connect/lan.ini` from the card and `~/.config/nx-connect/lan.json` from your computer.

## License and credits

NX Connect is licensed under the [GNU General Public License, version 3 only](LICENSE) (GPL-3.0-only). The [source for this release](https://github.com/LevNt3/nx-connect/tree/v0.1.0) includes build instructions in [CONTRIBUTING.md](CONTRIBUTING.md).

Built with [libnx](switch/libnx-LICENSE.md) and [libjpeg-turbo](switch/libjpeg-turbo-LICENSE.md). This software is based in part on the work of the Independent JPEG Group. The Linux app includes libusb. Third-party components keep their own licenses.
