## 2026-12-15 · Rust 单包开发入口
- 归属：SHIP_PLAN G1，Windows 客户端的可移植 Rust 开发工具。
- 来源：`47f896eb4` → `wip/tono-subrosa`，见本条所在 PR。
- 缺陷修复：无业务改动。
- 新增/优化：`pnpm dev:rust` 仅在 Linux x64 glibc、Rust 1.99.0 的 tono-core 默认使用验签的 sr 0.2.0；`--cargo` 直接回退。
- 工程与测试：[两平台首轮](https://github.com/raydocs/tono/actions/runs/49451956193)、[Linux 复测](https://github.com/raydocs/tono/actions/runs/49452377522)和[入口验证](https://github.com/raydocs/tono/actions/runs/49452841105)见[逐阶段数据](../BUILD_AND_TEST.md#why-only-one-package-switched)。两工具 406 项测试名一致，注入失败后 sr 非零退出。
- 候选/发布：仅源码，无新候选。未用 sr 验收 Tauri、服务、跨编译、发布或关键全量测试，原路径保留。
- 2026-12-15 续记：#1899 首轮 CI 检出入口测试未注册，已接入 Windows CI 的 Linux core 作业，入口和测试文件变更均触发该作业。
