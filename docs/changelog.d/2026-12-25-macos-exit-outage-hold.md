## 2026-12-25 · macOS 出口短暂中断时不再断开全部连接
- 归属：SHIP_PLAN G1.6，macOS 回归「不断开即坏」。
- 来源：`64083834`，见 [#1907](https://github.com/raydocs/tono/pull/1907)。
- 缺陷修复：[MAC-HEALTH-EXIT-BLIP-TEARDOWN](../findings.d/MAC-HEALTH-EXIT-BLIP-TEARDOWN.md)。出口不可达满 30 秒才停 Core 重连，之前约 10–16 秒就拆。
- 新增/优化：无。
- 工程与测试：新增 `testAShortExitOutageKeepsTheSession`；`testUnreachableExitDuringHealthKeepsTheChosenCity` 改为在中断满 30 秒后断言拆除。
- 验证：仅托管 macOS CI，结果见 PR。
- 候选/发布：仅源码，无新候选。
- 剩余限制：出口真的失效时，受保护范围多拦截约 20 秒才放行；未实机。
