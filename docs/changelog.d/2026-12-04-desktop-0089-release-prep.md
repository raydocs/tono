## 2026-12-04 · 桌面 0.0.89 / macOS build 90 发布准备
- 归属：Windows + macOS `0.0.89`（macOS build `90`），`update_release_sequence = 8901`。
- 来源：基线 `main @ c7c341040`（含 Helper `4.52.79` 与更新器重构 #1872 Hysteria2 单节点下行带宽提示、#1883 Windows Unicode 物理网卡/Service rev 25 门禁/`AiHome` 国内探测/更新弹窗修复、#1884 macOS 严格模式 PF 隔离/端口连续性/VLESS 过滤与 `AppUpdater` 并发修复）。
- 变更：版本 0.0.88 → 0.0.89（`package.json`、`tauri.conf.json`、`Cargo.toml`、`Cargo.lock`、`project.pbxproj`、`TrayPanel.test.tsx`），macOS build 89 → 90；同步 `macos-release.yml`、`windows-candidate.yml`、`windows-installer-smoke.yml`、候选脚本与工作流契约测试，新增 `build90`/`0.0.89` 中英文 release notes。
- 发布范围：由已合入 `main` 的 `release/macos` 与 `release/windows` 分支分别触发 `macos-release.yml` 与 `windows-release.yml`（`version=0.0.89`，`update_release_sequence=8901`）。
- 未运行：本机不跑 `xcodebuild test` / `cargo` / Tauri 完整构建，由托管 CI 验证。
