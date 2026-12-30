# Contributing to NX Connect

[Report an issue](https://github.com/LevNt3/nx-connect/issues) or open a pull request against `main`. Documentation fixes and test cases are welcome even if you don’t have a Switch.

## Report a problem

Include the release version, host OS, Switch model, firmware, Atmosphère version, USB or LAN, and the smallest steps that reproduce the problem. Tell us what you expected and what happened. For a failed update or reboot, include the last confirmed build ID and what appeared on the console.

Remove tokens, IP addresses, personal paths and account details. Never upload LAN configs, console keys, tickets, games or NAND dumps. Report security issues through the [private form](https://github.com/LevNt3/nx-connect/security/advisories/new), not a public issue.

## Find the relevant code

- `src/main.rs` exposes commands through the CLI and MCP. Keep shared behavior in the Rust modules so both interfaces agree.
- `switch/` contains the Atmosphère background service. Check both ends of a protocol change, including older clients and modules.
- `docs/usage.md` covers commands and recovery. Keep the README focused on first-time setup.

## Build from source

You can work on the computer app without building the Switch module, and the other way around.

### Computer app

Install the latest stable [Rust](https://rustup.rs/) and a C compiler. The build compiles its own libusb.

| OS | C compiler |
|---|---|
| Linux | `sudo apt install build-essential` (Debian, Ubuntu) or `sudo dnf install gcc` (Fedora) |
| macOS | `xcode-select --install` |
| Windows | [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) with **Desktop development with C++** |

Then run this from the repository folder on any OS:

```sh
cargo test --locked
cargo build --release --locked
```

The app is `target/release/nx-connect`, or `target\release\nx-connect.exe` on Windows. To use your build as `nx-connect` from any folder, run `cargo install --path . --locked`. If it can't access the console over USB, see [Troubleshooting](README.md#troubleshooting).

### Switch module

Install [Podman](https://podman.io/docs/installation) or [Docker](https://docs.docker.com/get-started/get-docker/). The container includes devkitA64, libnx and the devkitPro switch-libjpeg-turbo port. Run this in a Linux or macOS terminal, or in Windows PowerShell:

```sh
podman run --rm --platform linux/amd64 --network=none -v "${PWD}/switch:/src" -w /src docker.io/devkitpro/devkita64@sha256:82575ea78651b530b2e232bb3799cfd1fe331514e053d5f724bb4b28191fb79d make -B
```

- With Docker, replace `podman` with `docker`.
- On Fedora and other SELinux systems, change `/switch:/src` to `/switch:/src:Z`.
- With a local devkitPro installation and Python 3, run `make -C switch -B` instead.

The files for the SD card are in `switch/build/sd/`. Follow the [installation instructions](README.md#install) to test on hardware. If you share the module, include both license files from `switch/build/`. This software is based in part on the work of the Independent JPEG Group.

## Before opening a pull request

1. Keep the change focused. Add a regression test for new behavior and update the relevant examples.
2. Run `cargo test --locked` and `git diff --check`. If you changed Switch code, rebuild the module and run `make -C switch test` on Linux or macOS. Keep build artifacts and local config out of Git.
3. For hardware tests, use a backed-up emuMMC and keep independent SD access available. You can run the unattended disposable verification script `packaging/hw-verify.sh --bin target/release/nx-connect` (~20–30 s, 0 restarts; pass `--reboot` or `--update <exefs.nsp>` for a single emuMMC reboot check, ~75–95 s). Start with `status` and a screenshot. Use disposable files for transfer tests. Verify hashes before rebooting and the running build afterward.
4. Describe what you tested and what remains unverified. Separate a command acknowledgment from a confirmed outcome. If a connection drops, inspect the device before retrying writes, reboots or controller input.

## Releases

Run the Release workflow manually to build the release and try the installers without publishing. If GitHub has no free machine for a job, the run restarts by itself up to five times. `packaging/bundle.sh` makes four ZIPs: one app per OS and the Switch module, plus `SHA256SUMS`. `install.sh` and `install.ps1` download the latest published ones. Check the ZIPs before pushing a release tag. The tag must match the package version in `Cargo.toml`, prefixed with `v`. Use a new version for each release.

The source for each release is its Git tag, with dependencies locked in `Cargo.lock`. To modify and relink libusb, run `cargo vendor --locked --versioned-dirs`, copy `vendor/libusb1-sys-*` to `libusb1-sys`, edit its `libusb/` sources, then run `cargo build --release --config 'patch.crates-io.libusb1-sys.path="libusb1-sys"'`.

## License

Submit only work you have permission to share under [GPL-3.0-only](LICENSE). Keep third-party notices with any code you include.
