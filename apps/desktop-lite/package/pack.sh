#!/bin/bash
# One test installer: pack.sh VERSION SOURCE OUTPUT
# SOURCE holds the app, the helper and the core.
set -euo pipefail
version=$1 source=$2 output=$3
here=$(cd "$(dirname "$0")" && pwd)
if [ "$(uname -s)" = Darwin ]; then
  exec "$here/macos.sh" "$version" "$source" "$output"
fi
MSYS2_ARG_CONV_EXCL='*' "/c/Program Files (x86)/Inno Setup 6/ISCC.exe" /Q "/DVersion=$version" \
  "/DSource=$(cygpath -aw "$source")" "/DOutput=$(cygpath -aw "$output")" "$(cygpath -aw "$here/windows.iss")"
