## 2026-12-24 · segue-client 换用 sing-box 的可行性验证
- 归属：所有者要求的 tono 与 segue 底层合并第一步；不属于 G1–G4，也不是客户功能。影响：仅新增 crate `apps/windows/crates/tono-segue-core`。
- 来源：基线 `b921140`；分支 `claude/project-thread-gt96jz`，草稿 PR，未合 main。依赖 segue-app 同名分支的 `8247f000`，该 PR 合入后需改钉到其 main 提交。
- 缺陷修复：无。
- 新增/优化：把现有 sing-box 编译器接到 segue-client 的 `Core` 接口，稳定、三层、AI Home 三种图均可生成。配置内容与 `tono-core` 原输出逐字节相同。
- 工程与测试：`windows-ci.yml` 的 tono-core 测试和 lint 步骤加入新 crate。
- 验证：Linux 上新 crate 2 项测试通过；另 1 项用真实 sing-box `check` 三种图，在自行编译的 1.15.0-alpha.12 和 1.15.0-beta.6 上通过，CI 默认跳过。未执行：Windows、macOS、真实节点、真实联网。
- 候选/发布：无新包。App、Service 和安装包都不链接此 crate。
- 剩余限制：`check` 只证明配置可解析，不证明能连接。segue 的放行地址不区分 TCP/UDP，计划里也没有「不可用节点」字段，接入 Hysteria 2 前要补。稳定模式的 DIRECT 名单尚未带入。

### 2026-12-25 续：放行地址区分 TCP/UDP，跑通真实连接
- 来源：segue-client 改钉 segue-app 同名分支的 `51be970e`，放行地址新增可选的 `transport`，缺省为 TCP。
- 新增/优化：计划直接带上所选节点的放行地址，取自编译结果的 `dial_endpoints`，因此选中 Hysteria 2 时会请求 UDP。DIRECT 地址不是出口，不放进这里，仍由 `direct_endpoints` 单独提供。
- 工程与测试：新增 `tests/live.rs`，用两个 Linux 网络命名空间、真实 sing-box 和 nftables 走完整流程：连接、内核被杀、恢复、断开、重连。默认跳过，运行方法写在文件开头。
- 验证：Linux 上用自行编译的 1.15.0-alpha.12 和 1.15.0-beta.6 各跑一遍均通过。覆盖稳定模式的 Reality 和 Hysteria 2，以及 AI Home 经家庭出口访问助手网段。内核被杀后裸连被拦住；断开后本机网络恢复。对照项：把放行地址一律当 TCP，Hysteria 2 连不上。
- 未执行：Windows、macOS、真实节点、AI Home 的 DIRECT 和 DoH 分流、断网与休眠唤醒。
- 剩余限制：测试里的防火墙是 nftables，不是 tono 的 WFP 或 PF。证据事件由测试实测后送入，不是产品代码。「不可用节点」字段和稳定模式的 DIRECT 名单仍未带入。
