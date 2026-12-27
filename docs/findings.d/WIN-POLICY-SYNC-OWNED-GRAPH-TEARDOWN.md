| ID | 问题（一句） | 状态 | Issue / PR | 等级 | 剩余限制 |
|---|---|---|---|---|---|
| WIN-POLICY-SYNC-OWNED-GRAPH-TEARDOWN | Windows 每次同步到有变化的流量策略都会重连，包括不使用该策略的 AI Home 和三层模式，已打开的连接全部中断 | fixed(eb024b2d) | [#1907](https://github.com/raydocs/tono/pull/1907) | 中·推导 | 稳定模式仍会重连，因为它的配置由该策略生成；未实机，needs-hardware |

依据：AI Home 和三层模式运行自带直连规则的编译图（`uses_owned_graph`），不读流量策略；macOS 的 `installManagedTrafficPolicy` 早已跳过。`apply_policy_change_disposition` 之前没有看会话模式。2026-12-26 读代码发现，回归测试在旧代码上失败，没有实机复现。
