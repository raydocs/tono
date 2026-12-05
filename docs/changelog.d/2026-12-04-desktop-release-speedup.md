## 2026-12-04 · 桌面发版流水线编译与重复门禁提速

- 归属：发版工程优化（基于 `main @ 439af784f`）。
- 变更：
  - `apps/windows/app/Cargo.toml`：`[profile.release]` 改为 `codegen-units = 16`、`debug = false`、移除随后会被 `strip = "symbols"` 丢弃的 `split-debuginfo = "unpacked"`，保留 `lto = "thin"` 与 `opt-level = 3`。
  - `apps/windows/app/src-tauri/Cargo.toml`：`crate-type` 精简为 `["rlib"]`，移除桌面端无需的 `staticlib` / `cdylib` 链接产物。
  - `.github/workflows/release-qualification.yml`：新增 `platform` 输入（`all` / `macos` / `windows`），按目标发布平台跳过对端前置作业。
  - `.github/workflows/windows-release.yml`：`branch` 前置秒检，并行执行 `qualify(platform=windows)`、`pinned-core` 与 `sing-box-input`；`build-draft` 接入固定 SHA 的 `Swatinem/rust-cache`（`cache-workspace-crates: "false"` 仅缓存 `Cargo.lock` 锁定的第三方 crate，Tono 自有 crate 与 SHA-256 钉死值仍每次全新编译）。
  - `.github/workflows/macos-release.yml`：`branch` 前置、`qualify(platform=macos)`；移除 `build` 内与 `qualify / macos-policy` 完全重复的 `Multi-exit policy` / `macOS incident regressions`；新增 fail-closed 的 `ci-tests` 校验，同一 `GITHUB_SHA`（或整仓 `tree` 哈希完全一致的 Merge Commit 第二父节点）若已存在通过 `macos / unit-tests`（或 `macos-ci.yml` `unit-tests`）的成功运行则跳过重跑 `TonoTests`（提供 `force_full_tests` 开关可强制重跑，tree 分叉或 API 异常时自动回退全跑）。
  - 更新 `tooling/scripts/tests/macos-candidate-workflow.test.rb` 与 `tooling/scripts/tests/windows-ci-paths.test.cjs` 覆盖上述约束。
- 验证：本机运行工作流契约测试与 `records.mjs`，托管 `ci-gate` 验证 `windows` 与 `services` 编译及单测。
- 未运行：尚未实机触发下一次真实 `macos-release.yml` / `windows-release.yml` 正式发版（将在下次发版实测耗时）。
