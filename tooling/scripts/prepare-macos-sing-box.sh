#!/bin/sh
# Disposable Linux CI build of the reviewed macOS input. No signing or publish.
set -eu
repo=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT HUP INT TERM
# Retry the tarball and the pinned fetch. A dropped HTTP/2 stream (curl 92)
# failed the macOS input job once; the checksum and the commit below still
# have to match or the script exits.
curl --fail --location --proto '=https' --tlsv1.2 \
  --retry 5 --retry-all-errors --retry-delay 2 \
  https://go.dev/dl/go1.27.1.linux-amd64.tar.gz -o "$work/go.tar.gz"
echo "63d339f0da5ab53635a56f2490a7984dfe12dfcff22ad749f63edaf590168445  $work/go.tar.gz" | sha256sum -c -
tar -xzf "$work/go.tar.gz" -C "$work"
git init -q "$work/source"
attempt=0
while true; do
  if git -C "$work/source" fetch -q --depth=1 https://github.com/SagerNet/sing-box \
    ad93cbc1c4088f025dcc57842f66e76cb8c29085; then
    break
  fi
  attempt=$((attempt + 1))
  if [ "$attempt" -ge 5 ]; then
    echo "pinned sing-box fetch failed" >&2
    exit 1
  fi
  sleep 2
done
git -C "$work/source" checkout -q --detach FETCH_HEAD
export PATH="$work/go/bin:$PATH" GOENV=off GOWORK=off GOTOOLCHAIN=local
export GOFLAGS=-mod=readonly GOTELEMETRY=off
# Explicit cache preparation, not a fallback inside the offline builder.
go -C "$work/source" mod download
sh "$repo/tooling/scripts/build-sing-box.sh" build \
  --candidate "$repo/tooling/scripts/sing-box/candidates/v1.15.0-beta.6.json" \
  --source "$work/source" --go "$work/go/bin/go" \
  --target darwin-arm64 --output "$work/darwin"
sh "$repo/tooling/scripts/build-sing-box.sh" verify \
  --candidate "$repo/tooling/scripts/sing-box/candidates/v1.15.0-beta.6.json" \
  --go "$work/go/bin/go" --target darwin-arm64 \
  --binary "$work/darwin/sing-box" --manifest "$work/darwin/manifest.json" \
  --manifest-sha256 e605707bddeb612f71f6b1975381c45ae1e082d3c298ff146e796d0916a4ed56
echo "365e9c4fd5109d8fa95fa064ed9492379ccc37bc2150cc75a7cbf92e5e9ad955  $work/darwin/sing-box" | sha256sum -c -
install -m 755 "$work/darwin/sing-box" "$repo/apps/macos/Tono/Resources/sing-box"
