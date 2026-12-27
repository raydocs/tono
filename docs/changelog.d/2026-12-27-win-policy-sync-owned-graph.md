## 2026-12-27 · Windows 策略更新不再断开 AI Home 和三层模式的连接
- 归属：SHIP_PLAN G1.6，「不断开即坏」。
- 来源：`eb024b2d`，见 [#1907](https://github.com/raydocs/tono/pull/1907)。
- 缺陷修复：[WIN-POLICY-SYNC-OWNED-GRAPH-TEARDOWN](../findings.d/WIN-POLICY-SYNC-OWNED-GRAPH-TEARDOWN.md)。这两种模式不使用流量策略，策略变化时不再重连；稳定模式不变。
- 新增/优化：无。
- 工程与测试：新增 `a_policy_change_leaves_sessions_that_do_not_use_the_policy_alone`，修复前在 Windows CI 上失败。
- 验证：托管 Windows CI，结果见 PR。
- 候选/发布：仅源码，无新候选。
- 剩余限制：未实机。
