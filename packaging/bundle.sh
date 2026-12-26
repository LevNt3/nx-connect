#!/bin/sh
# Packs the builds in artifacts/ into the four release ZIPs in dist/, with checksums.
set -eu
cd "$(dirname "$0")/.."
dist=$PWD/dist
module=atmosphere/contents/420000004e584301
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir "$dist" "$tmp/linux" "$tmp/macos" "$tmp/windows"

# Everyone who gets the app also has to get the licenses of the code inside it.
cargo vendor --locked --versioned-dirs "$tmp/vendor" >/dev/null
(
  cat LICENSE
  cd "$tmp/vendor"
  find . -type f \( -iname 'license*' -o -iname 'copying*' -o -iname 'notice*' \) | LC_ALL=C sort |
    while read -r file; do printf '\n===== %s =====\n\n' "${file#./}"; cat "$file"; done
) > "$tmp/LICENSES.txt"
grep -q 'libusb1-sys.*COPYING' "$tmp/LICENSES.txt"

install -m 755 artifacts/host-linux/target/release/nx-connect "$tmp/linux/"
install -m 644 artifacts/host-linux/packaging/70-nx-connect.rules "$tmp/linux/"
install -m 755 artifacts/host-macos/nx-connect "$tmp/macos/"
install -m 755 artifacts/host-windows/nx-connect.exe "$tmp/windows/"
for os in linux macos windows; do
  cp "$tmp/LICENSES.txt" "$tmp/$os/"
  (cd "$tmp/$os" && zip -qr "$dist/nx-connect-$os.zip" .)
done

mkdir -p "$tmp/switch/$module/flags"
cp "artifacts/switch-sd/build/sd/$module/exefs.nsp" "$tmp/switch/$module/"
cp "artifacts/switch-sd/build/sd/$module/flags/boot2.flag" "$tmp/switch/$module/flags/"
cat LICENSE artifacts/switch-sd/libnx-LICENSE.md artifacts/switch-sd/libjpeg-turbo-LICENSE.md > "$tmp/switch/$module/LICENSES.txt"
(cd "$tmp/switch" && zip -qr "$dist/nx-connect-switch.zip" atmosphere)
cd "$dist"
sha256sum ./*.zip | sed "s#\./##" > SHA256SUMS
