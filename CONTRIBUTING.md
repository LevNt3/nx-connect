# Contributing to NX Connect

[Report an issue](https://github.com/LevNt3/nx-connect/issues) or open a pull request against `main`. Documentation fixes and test cases are welcome even if you don’t have a Switch.

## Report a problem

Include the release version, host OS, Switch model, firmware, Atmosphère version, USB or LAN, and the smallest steps that reproduce the problem. Tell us what you expected and what happened. For a failed update or reboot, include the last confirmed build ID and what appeared on the console.

Remove tokens, IP addresses, personal paths and account details. Never upload LAN configs, console keys, tickets, games or NAND dumps. Report security issues privately to the maintainer before posting details.

## Find the relevant code

- `src/main.rs` exposes commands through the CLI and MCP. Keep shared behavior in the Rust modules so both interfaces agree.
- `switch/` contains the Atmosphère background service. Check both ends of a protocol change, including older clients and modules.
- `docs/usage.md` covers commands and recovery. Keep the README focused on first-time setup.

## Build on Linux

Use Rust with edition 2024 support, a C compiler and Podman. The host builds its own libusb. The Switch build uses devkitA64, libnx and the devkitPro switch-libjpeg-turbo port. This software is based in part on the work of the Independent JPEG Group.

```sh
cargo test --locked
cargo build --release --locked
podman pull docker.io/devkitpro/devkita64@sha256:82575ea78651b530b2e232bb3799cfd1fe331514e053d5f724bb4b28191fb79d
podman run --rm --network=none -v "$PWD/switch:/src:Z" -w /src \
  docker.io/devkitpro/devkita64@sha256:82575ea78651b530b2e232bb3799cfd1fe331514e053d5f724bb4b28191fb79d make -B
```

With a local devkitPro installation and Python 3 use `make -C switch -B` instead. Include both license files from `switch/build/` with the sysmodule.

The Linux executable is `target/release/nx-connect`. The SD card layout is in `switch/build/sd/`. Follow the [installation instructions](README.md#install) to test on hardware.

## Before opening a pull request

1. Keep the change focused. Add a regression test for new behavior and update the relevant examples.
2. Run `cargo test --locked` and `git diff --check`. Rebuild the module if you changed Switch code. Keep build artifacts and local config out of Git.
3. For hardware tests, use a backed-up emuMMC and keep independent SD access available. Start with `status` and a screenshot. Use disposable files for transfer tests. Verify hashes before rebooting and the running build afterward.
4. Describe what you tested and what remains unverified. Separate a command acknowledgment from a confirmed outcome. If a connection drops, inspect the device before retrying writes, reboots or controller input.

## Release bundles

Run the Release workflow manually to build a test bundle without publishing. Check the ZIP on each platform before pushing a release tag. The tag must match the package version in `Cargo.toml`, prefixed with `v`. Use a new version for each release.

The source bundle includes the locked Rust dependencies. From its root, run `cargo build --offline --release --locked` with the build tools above. To modify and relink libusb, copy `vendor/libusb1-sys-*` to `libusb1-sys`, edit its `libusb/` sources, then run `cargo build --offline --release --config 'patch.crates-io.libusb1-sys.path="libusb1-sys"'`.

## License

Submit only work you have permission to share under [GPL-3.0-only](LICENSE). Keep third-party notices with any code you include.
