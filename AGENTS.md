# NX Connect

Phase 1 passed USB status and reconnection on Atmosphère. Phase 2 passed full hardware verification: verified USB transfers, SD file management, general virtual Pro Controller emulation, and background streamed NSP/NSZ/XCI/XCZ installation (Base + 173-section Update NSZ verified on V2 FW 23.6.0). Phase 2.5 passed hardware verification on Atmosphere PKG3 emuMMC (self-update, one-time reboot, build-ID match, `ViLayerStack_Default` screenshots, and 4× A unlock to HOME). Phase 3 passed hardware verification: dynamic Hekate entry discovery (`hekate_ipl.ini` + `/bootloader/ini/*.ini`) and targeted one-time Mariko RTC reboots (`"boot_select":true`). Phase 4 passed full live Wi-Fi LAN hardware verification (`"lan_support":true`, RFC1918 CIDR + Bearer token, USB-first selection, CLI + MCP transfers/screenshots over Wi-Fi).

## Phase 2.5 hardware tests

Use only Atmosphere PKG3 emuMMC. Follow the README development loop. Verify the update before rebooting, match the running build after reconnect, then inspect a fresh screenshot. Send four A presses only on the initial lock screen. Verify HOME visually before testing. Stop on unknown state or failed verification. Never retry input or reboot blindly. With `boot_unlock: true`, the sysmodule owns input during NX Connect emuMMC reboots. Check the returned press count and a fresh HOME screenshot. Do not send a second unlock sequence.

NX Connect will let an agent deploy a build to a Nintendo Switch V2 (Mariko / Iowa), boot it, collect evidence from the hardware, and restore a working build. The same tools should handle everyday use without opening DBI, enabling Hekate UMS, or buying hardware.

## First milestone

With Wi-Fi off and Atmosphère running, connect the Switch directly to the host with a USB-C data cable. An MCP client and the CLI should both identify the console, query its status, and reconnect after unplugging and reconnecting the cable. Verify this on the V2 before relying on USB for unattended tests.

## Roadmap

Start with a multi-OS bridge. Bring native USB support forward, then replace existing integrations only where they limit testing or recovery.

1. Share one host implementation between MCP and the CLI. Rust is preferred. Evaluate extending [sys-autopilot](https://github.com/TooTallNate/sys-autopilot) with libnx USB support in a background Atmosphère sysmodule. Check licensing and USB conflicts first.
2. Add verified SD transfers, streamed NSP/XCI installs, host-side NSZ decompression, controller input, and screenshots. Add monitoring and audiovisual streaming as resources permit.
3. Discover Hekate entries and select a one-time destination. Study [ftpsrv](https://github.com/ITotalJustice/ftpsrv)'s Mariko RTC path. Preserve the known-good Atmosphère default.
4. Add optional home LAN support. Prefer USB when both are available. Expose only capabilities the active OS and transport actually support.
5. Integrate Android through ADB and Linux through SSH/SFTP. Validate Linux USB gadget mode on the target kernel.
6. Automate deployments and tests for the two local ports. Keep native changes in their respective repos. On 2026-12-26 `replace`, first-time port folders, recovery from a deliberately hung startup unlock, and faster uploads (128 MiB in 4.7 s instead of 8.2 s) passed on the V2. The Windows port's firmware returned to Atmosphère by itself twice, using a Hekate entry with `nx_return=1` and an SD-read-only `bl33.bin`. That shows BL31, UEFI, display and SD reads work, not that Windows boots.
   - `~/windows-on-switch-v2` — BL31/BL33 deployment, UEFI checkpoints, then driver diagnostics. Retail Wi-Fi support is unfinished.
   - `~/ios-on-switch-v2` — reuse `tools/hwtest`, panic reports, and the SwitchUSB and SwitchWLAN drivers. OLED results don't establish V2 compatibility.
7. Investigate watchdog recovery, native OS services, and a Hekate USB interface for pre-OS diagnostics. Keep stock Hekate usable until a recovery path is proven.

## Connection policy

Keep NX Connect usable without internet access. No cloud relay, public listener, port forwarding, or telemetry. Restrict wireless access to the configured home LAN. Reuse shared-token authentication for the initial Atmosphère LAN service. Plain HTTP leaves the token visible to anyone who can capture traffic. Defer TLS and account management. Keep SSH and ADB's built-in protections.

## What counts as a successful test

- Back up and verify affected firmware before replacing it. Verify the deployed hashes before booting. Block reboots during critical writes. After a disconnect, check what completed before retrying.
- Associate checkpoints, logs, and test results with the exact deployment. A reboot acknowledgment proves only that the request was accepted. Report an unknown outcome until the target provides evidence.
- Save checkpoints locally when live transport is unavailable and storage is safe to use. Retrieve them after recovery. Neither USB nor Wi-Fi guarantees access during early boot or a hard freeze.
