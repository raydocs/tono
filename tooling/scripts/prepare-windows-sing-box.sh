#!/bin/sh
# Disposable Linux CI build of the reviewed Windows sing-box input. No signing or publish.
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
  --target windows-amd64-v2 --output "$work/windows"
sh "$repo/tooling/scripts/build-sing-box.sh" verify \
  --candidate "$repo/tooling/scripts/sing-box/candidates/v1.15.0-beta.6.json" \
  --go "$work/go/bin/go" --target windows-amd64-v2 \
  --binary "$work/windows/sing-box.exe" --manifest "$work/windows/manifest.json" \
  --manifest-sha256 d53c3f9dd698c43b9986c9191806077691b1be64294232edc3ecf477c956f961
echo "a484ebee4dd0835ad6fab1b987f686774667a9532adf4ab586f07561be920125  $work/windows/sing-box.exe" | sha256sum -c -
mkdir -p "$repo/apps/windows/app/src-tauri/sidecar"
install -m 755 "$work/windows/sing-box.exe" "$repo/apps/windows/app/src-tauri/sidecar/sing-box-x86_64-pc-windows-msvc.exe"
