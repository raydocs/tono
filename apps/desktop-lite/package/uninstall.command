#!/bin/bash
# 卸载 Tono Lite：断开连接，退出登录，删除后台服务、规则和全部文件。旧版 Tono 不受影响。
# Read whole before it runs, because it deletes itself.
main() {
  set -u
  local folder="/Applications/Tono Lite" tools=/Library/PrivilegedHelperTools/com.raydocs.tono.lite
  echo "正在卸载 Tono Lite，可能需要输入这台 Mac 的登录密码。"
  pkill -x TonoLite
  # Best effort: the account server may be out of reach.
  local answer
  answer=$(mktemp)
  "$folder/Tono Lite.app/Contents/MacOS/TonoLite" forget "$answer"
  rm -f "$answer"
  # The files stay when this fails, or nothing could open the lock.
  if ! sudo "$tools/tono-lite-helper" uninstall; then
    echo "没有卸载完，请再运行一次。"
    exit 1
  fi
  sudo rm -rf "$folder" "$tools"
  sudo pkgutil --forget com.raydocs.tono.lite > /dev/null
  echo "Tono Lite 已卸载。"
  exit 0
}
main
