## 2026-12-24 · segue-client 换用 sing-box 的可行性验证
- 归属：所有者要求的 tono 与 segue 底层合并第一步；不属于 G1–G4，也不是客户功能。影响：仅新增 crate `apps/windows/crates/tono-segue-core`。
- 来源：基线 `b921140`；分支 `claude/project-thread-gt96jz`，草稿 PR，未合 main。依赖 segue-app 同名分支的 `8247f000`，该 PR 合入后需改钉到其 main 提交。
- 缺陷修复：无。
- 新增/优化：把现有 sing-box 编译器接到 segue-client 的 `Core` 接口，稳定、三层、AI Home 三种图均可生成。配置内容与 `tono-core` 原输出逐字节相同。
- 工程与测试：`windows-ci.yml` 的 tono-core 测试和 lint 步骤加入新 crate。
- 验证：Linux 上新 crate 2 项测试通过；另 1 项用真实 sing-box `check` 三种图，在自行编译的 1.15.0-alpha.12 和 1.15.0-beta.6 上通过，CI 默认跳过。未执行：Windows、macOS、真实节点、真实联网。
- 候选/发布：无新包。App、Service 和安装包都不链接此 crate。
- 剩余限制：`check` 只证明配置可解析，不证明能连接。segue 的放行地址不区分 TCP/UDP，计划里也没有「不可用节点」字段，接入 Hysteria 2 前要补。稳定模式的 DIRECT 名单尚未带入。
