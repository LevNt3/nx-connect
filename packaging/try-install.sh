#!/bin/sh
# Tries install.sh with the ZIPs in the given folder. Runs it twice because updating uses the same line.
set -eu
python3 -m http.server -d "$1" 8000 &
server=$!
trap 'kill $server' EXIT
sleep 3
try=$(sed 's#https://github.com/.*/download#http://localhost:8000#' "$(dirname "$0")/../install.sh")
echo "$try" | grep localhost
echo "$try" | sh
echo "$try" | sh
# Without arguments the app prints its usage.
cd /
nx-connect 2>&1 | grep usage:
