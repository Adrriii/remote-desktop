#!/bin/sh
# Installs the SideScreen viewer for the current user. No root needed.
set -eu
[ "$(uname -m)" = x86_64 ] || { echo "SideScreen is built for x86_64 only." >&2; exit 1; }
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
curl -fsSL -o "$dir/sidescreen" "${SIDESCREEN_URL:-https://remote.adri-web.dev}/dl/sidescreen-linux-x86_64"
chmod +x "$dir/sidescreen"
"$dir/sidescreen" install
