## 2026-11-27 · PR 3：桌面端（macOS / Windows）节点级 `homeTunnel` 与 `routingSha256` v2 支持
- 归属：Client 专项（[Node-Side Residential SOCKS5 RFC](../proposals/node-side-residential-socks5.md) PR 3）；影响模块 `apps/macos/`、`tooling/scripts/core-helper/`、`apps/windows/crates/tono-core/`、`apps/windows/service/`、`apps/windows/app/src-tauri/`。
- 来源：`main @ fa8fb8ad5`（PR #1876 合入后）→ 分支 `feat/node-home-pr3-desktop-clients`。
- 缺陷修复：
  - 修复 Windows `auth.rs` 在 `call` / `send` / `authorized_for_identity` 上补充 `extra_headers` 后的参数数量不一致。
  - 修复 macOS `AppState.claudeHomeDialEndpoints` 在退出节点与 `homeTunnel` 目标同为 VLESS 节点时的重复端点允许项问题，仅在所选节点与目标节点不同协议（如 ` · hy2` 配对 VLESS）时追加对应 TCP permit。
  - 修复 R1 双模型审查发现的问题：
    - **P1**：在 macOS Stable 模式启用 `homeTunnel` 时同步输出 `"Tono-Claude-Home"` 选择器指向 `"Tono-Home-Residential"`（Three-Tier / AI Home 仍剥离，Stable 通过 `sing-box check`）；在两端特权校验（`ThreeTierRoutingContract`、`tono-core::three_tier`）中强制校验 TLS + Reality 配置完整且一致，并跨全部云端 VLESS 出站及多 `Tono-Home-*` 节点禁止复用任何 `u:` UUID 或不一致 `h:` UUID。
    - **P2**：禁止在 Stable 下用非 `selector`/非 `socks` 的 `"Tono-Home-Residential"` 出站绕过成对校验；在目录入库前跨全量 VLESS 节点校验 `homeTunnel.clientUuid` 不碰撞并在 macOS `AppState+Catalog` 修正 `previousHome` / `validatedHomeTunnel` 检查；要求 `routingDigestVersion == 2` 或含 `homeTunnel` 时必须提供非空 `routingSha256` 并移除 macOS `recordOfflineGrant` 未校验回退；在 Windows `catalog_sync` 检查已认证 `sing-box` 镜像并在两端对 `X-Tono-Accept` 保留最近一次已确认能力状态以防瞬态 IPC 失败翻转目录形态；在 Windows `switch.rs` 对 `sing-box` 端点 IP 集合变化回退冷切换以更新 `route_exclude_address`；将 macOS `catalogRoutingV2Preimage` 与 `validatedHomeTunnel` 的去重改為原始 UTF-8 字节序（区分 NFC/NFD）。
    - **P3**：收紧 `HelperProtocolVersion.supportsNodeHome` 为严格三段纯数字校验；在 macOS `StrictRuntimeProof` 对 PF 物理出口地址去重；在 Windows `direct.rs` 显式拒绝在 `home_tunnel` 激活时执行 Mihomo DIRECT 重载。
- 新增/优化：
  1. **`routingSha256` v2 与能力协商（`X-Tono-Accept: hy2, node-home`）**：
     - 在 macOS（`AppState+Catalog.swift`）与 Windows（`tono-core/src/catalog.rs`）实现与 `tooling/scripts/tests/fixtures/routing-digest-v2-vectors.json` 一致的 `v2` 规范化 preimage、URL-safe Base64 SHA-256 摘要及控制字符/逗号/必填摘要/版本 Fail-Closed 校验，并将 `offline_grant.rs`、`AccountSession+Auth` 与 `ManagedCatalogProcessor` 接入双版本摘要验证；
     - 在 macOS（`HelperProtocolVersion.current = "4.52.80"`，`supportsNodeHome`）与 Windows（`PROTOCOL_REVISION = 25`，`supports_node_home` + 已认证 `sing-box` 二进制证明）门控请求头，在暂态 IPC 探针失败时保持上次已确认能力，防止能力头部与目录形态来回抖动。
  2. **成对 `"Tono-Home-Residential"` VLESS 直连拓扑（`homeTunnel` > `homeSocks5` > `homeProxy`）**：
     - 两端编译器在 Stable、Three-Tier 与 AI Home 三模式下均按 `exitBaseNames` 生成直出无 `detour` 的 `"Tono-Home-<Base>"` VLESS TCP 出站（使用 `clientUuid` / `h:` 身份），由 `"Tono-Home-Residential"` `selector`（`interrupt_exist_connections: true`）统一调度（Stable 下同时由 `"Tono-Claude-Home"` 选择器桥接），同时从 `"Tono-Exit"` 剔除并拒绝 `Tono-Home-*` 节点名碰撞；
     - `tono-core-helper`、`ThreeTierRoutingContract` 与 Windows `tono-service` / `tono-core` 同步校验 `homeTunnel` 成对不变量（禁止混用 `socks`、禁止跨全量云端出站复用 `u:` UUID、禁止 `detour`、强制完整 uTLS+Reality TLS、禁止非 VLESS/TCP 与 extra keys），并保持 `CONTRACT.sha256` 同期更新。
  3. **桌面运行时切换与直连/重连耦合（macOS + Windows `src-tauri`）**：
     - 更新 `core_select.rs` 在出现 `home_tunnel` 时强制要求支持 `node_home` 的 Service 且禁止回退到 Mihomo；
     - 更新 `endpoints.rs`、`stages.rs`、`direct.rs`、`attempt.rs`、`heal.rs`（`tunnel:<home_exit_id>`）、`commands/mod.rs`、`catalog_sync.rs`（追踪 `exitBaseNames` 对应 VLESS 节点变动）及 `switch.rs`（基于 `sing_box_core` 端点 IP 集合校验触发冷切换以刷新 `route_exclude_address`，同 IP 切换联动 `Tono-Home-Residential` 选择器与双向回滚）。
- 工程与测试：补充覆盖 `routing-digest-v2-vectors.json` 7 组共享向量、NFC/NFD 原始 UTF-8 字节序、`sing-box check` 三模式实检及篡改拒绝、能力头暂态保真与格式边界、特权跨节点 UUID 隔离与 Reality TLS 合同、端点 IP 集合冷切换及离线授予验证的 Rust（`tono-core`、`tono-service`、`src-tauri`）及 Swift（`TonoTests`、`KillSwitchTests`、`main.swift --self-test`）单元测试。
- 验证：本机已通过 `cargo +1.99.0 clippy --manifest-path apps/windows/Cargo.toml -p tono-core --all-targets -- -D warnings`、`cargo +1.99.0 test --manifest-path apps/windows/Cargo.toml -p tono-core`（`lib` 378 项 + 集成测试 31 项共 409/409 全绿）、`bash tooling/scripts/test-core-helper-contract-guard.sh`（PASS）、`node tooling/scripts/sync-routing-domains.mjs`（PASS）、`node --test "tooling/scripts/tests/*.test.mjs"`（168/168）、`bash tooling/scripts/test-suite-reachability.sh`（68/68）、`node tooling/scripts/records.mjs changelog` 与 `git diff --check`；未在本地运行 `xcodebuild` / `swift test` / `build-core-helper.sh` 及 Windows 专有 `tono-service` / `src-tauri` 套件，相关编译与测试由 Draft PR 的 hosted `ci-gate` 校验。
- 剩余限制：移动端 `homeTunnel` 消费将在 PR 3b 交付；`Los Angeles · Mesa` 灰度与真流 E2E 验收将在 PR 4 完成；明文 `homeSocks5` 退场将在 PR 5 完成。
