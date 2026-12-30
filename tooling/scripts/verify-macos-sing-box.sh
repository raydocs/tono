#!/bin/sh
# Check unsigned input BEFORE Xcode CodeSignOnCopy changes its bytes.
set -eu
repo=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
binary="$repo/apps/macos/Tono/Resources/sing-box"
echo "365e9c4fd5109d8fa95fa064ed9492379ccc37bc2150cc75a7cbf92e5e9ad955  $binary" | shasum -a 256 -c -
