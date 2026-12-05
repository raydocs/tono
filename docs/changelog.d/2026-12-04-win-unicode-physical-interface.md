## 2026-12-04 · Windows AI 家宽 / 三层路由接受中文等本地化网卡别名
- 归属：G1/G2 Windows 客户端 + Service；发现 `WIN-AIHOME-UNICODE-INTERFACE`。
- 来源：`main @ 74794d75f` → 分支 `fix/windows-unicode-physical-interface`，PR #1883（未合 main）。
- 缺陷修复：0.0.88 账号带 `home_socks5` 时默认进入 AI 家宽；中文 Windows 有线网卡别名为 `以太网`（或带括号如 `Ethernet (Realtek)`）时，`three_tier::physical_interface_ok` 的 ASCII 白名单拒绝该别名，`build_owned_graph_runtime` 把错误折叠成 `TONO_SINGBOX_UNSUPPORTED_POLICY`，每次在「准备服务」0.1s 失败（生产 D1：同一设备 0.0.88 起 25 次，跨 3 个节点；同账号 Wi-Fi 设备正常）。改为与 `DirectPlan::validate_physical_interface` 同一规则（非空、无首尾空白、≤256 UTF-16 单元、无控制字符），保留 `utun*`/`*tono*`/`*loopback*`/`lo`/`lo0` 排除。
- 新增/优化：Service 协议 `PROTOCOL_REVISION` 24 → 25（`MIN_SERVICE_REVISION_FOR_UNICODE_PHYSICAL_INTERFACE`，`ProtocolInfo::supports_unicode_physical_interface`）；App 在 `prepare_owned_core` 中，若别名超出旧语法而 Service 仍为 rev 24（更新后待重启替换），在 `StartClash` 前给出「安装当前服务」的明确提示，不再落到含糊的策略错误。`MIN_REQUIRED` 仍为 14。
- 工程与测试：先推 RED（CI run 47479762779：`tono-core` 与 Service 各失败于 `UnsupportedPolicy` / `"invalid ai-home binding"`），再推修复。新增 4 个回归测试（three_tier、sing_box runtime、Service admission、core_select）。
- 验证：本机 `git diff --check`、`records.mjs`；原生 `cargo test` 由托管 `windows-ci` 执行。
- 候选/发布：仅源码，无新包；随 0.0.89 发布。
- 剩余限制：待实机（中文别名有线网卡）验证。
