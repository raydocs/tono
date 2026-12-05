## 2026-12-04 · 桌面 0.0.89（macOS build 90）全量发布

- 归属：客户发布（用户在对话中明确指示「一起修完发0.0.89 然后推送给全部用户」）。
- 不可变源码提交：`f8670ebf2698a15ff3072ba88cbeb67d279bc2b5`（PR #1883、#1884、#1885，`release/macos` 与 `release/windows` 同源，`update_release_sequence = 8901`，macOS Helper 协议 `4.52.79`，Windows Service 协议 rev `25`）。
- 内容：
  - Windows（#1883）：`AI Home` / `three-tier` 路由放行合法 Unicode 物理网卡别名（如中文 Windows「以太网」），Service 协议升至 rev `25` 并对旧 Service 给出 `TONO_SERVICE_TOO_OLD:` 清晰提示；修复 `AI Home` 国内健康探测被 `resolve`/`sniff` 误拒及自管图 DNS 超时诊断；修复更新弹窗重查/按钮禁用/取消竞态与无障碍焦点回绕。
  - macOS（#1884）：Strict（`three-tier`）构建图严格仅保留 VLESS 节点并全面禁用 Strict 下 hy2 自动/手动切换；未真实锁网时不误报 Protected Offline 或隐藏恢复按钮；保留 `StrictSessionPersistence` 配对端口与密钥至确认释放；原生更新释放确认后立即刷新恢复态并补齐中文本地化。
  - 其余特性与加固：包含 Helper `4.52.79` 与更新器重构及 Hysteria2 单节点 `down-mbps` 带宽提示（#1872）。

### 构建与签名流水线
- `macos-release.yml`：https://github.com/raydocs/tono/actions/runs/47492190877 （success）；`Tono-0.0.89-build90-arm64.zip` sha256 `1c9b059c558a379cd74a14f9d4add2c09ffaec154d70e52c5d318c4568748376`
- `windows-release.yml`：https://github.com/raydocs/tono/actions/runs/47492193392 （success）；`Tono_0.0.89_x64-setup.exe` sha256 `a8520a5e3ee5abd185f92e4a18eb8343fa83a8fe7dbadf1844c1eba6f896f762`
- `macos-dmg.yml`：https://github.com/raydocs/tono/actions/runs/47494659922 （success）；`Tono-0.0.89-build90-arm64.dmg` sha256 `eddb933cb106a4622e79336829ca023ea4618db5dcbec5a6d5c93f237099d79e`
- `desktop-update-sign.yml`：https://github.com/raydocs/tono/actions/runs/47495428038 （success，从 `release/windows` 触发）；清单 `desktop/v1/9b61cc3f5d325b03355abd54eeb19051ca4fc62505f8faf0248d014eaba90bbb/manifest.json`
- `windows-update-promote.yml`：https://github.com/raydocs/tono/actions/runs/47495536702 。`windows-update-channel` 由 agent 按决策 023 批准（commit `f8670ebf2698a15ff3072ba88cbeb67d279bc2b5`，sequence `8901`），`windows-updates` 推进到 `4a03cc1e3be1383876da0670c80fb37086627878`。末步「Follow the channel on the download page」因 `main` 分支保护规则禁止直推而失败，与 0.0.85/0.0.86/0.0.88 相同，由本 PR 手工提交 `latest.json` 与下载页。

### 分发入口
- GitHub Releases：`tono-macos-0.0.89-build90`（zip + dmg）、`v0.0.89`（非草稿）。
- R2 `tono-releases`：已上传并逐个校验字节一致的 `.exe`、`.zip`、`.dmg` 与 `desktop/v1/9b61cc3f5d325b03355abd54eeb19051ca4fc62505f8faf0248d014eaba90bbb/*` 5 个不可变对象，随后推进 `desktop/v1/latest/manifest.json`。
- 传统更新源与下载页：`appcast.xml`（build 90 / 0.0.89）、`windows/latest.json`（0.0.89）、`releases/{index.html,manifest.json}`，`RELEASE_ASSET_REVISION` → `site-public-pages-20261205`。
- 未运行：真机升级验证。
