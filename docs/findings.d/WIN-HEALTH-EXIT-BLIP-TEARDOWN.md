| ID | 问题（一句） | 状态 | Issue / PR | 等级 | 剩余限制 |
|---|---|---|---|---|---|
| WIN-HEALTH-EXIT-BLIP-TEARDOWN | Windows 已连接时节点拒绝连接（例如正在重启），探测立即失败，两次失败加一次原地复查约 4–6 秒就停 Core 重连，所有已打开的连接（含直连）全部中断 | fixed(17796382) | [#1907](https://github.com/raydocs/tono/pull/1907) | 中·推导 | 改为出口持续不可达满 30 秒才拆（[决定 143](../decisions/143-2026-12-25-macos-exit-outage-hold.md)，provisional）；节点真的失效并拒绝连接时，受保护范围在放行前的拦截从约 4–6 秒延长到约 30 秒；完全不响应的节点仍约 56 秒，与之前相同；网络变化触发的探测没有改；未实机，needs-hardware |

依据：`exit_probe_due` 在一次失败后于下一个 2 秒周期复查，`HEALTH_FAILURE_THRESHOLD` 为 2，`handle_network_change_inner` 再做一次原地证明后停 Core。节点不响应时每次探测要等满 18 秒超时，所以只有快速失败会这么早拆。macOS 同类问题见 [MAC-HEALTH-EXIT-BLIP-TEARDOWN](MAC-HEALTH-EXIT-BLIP-TEARDOWN.md)。2026-12-25 读代码发现，回归测试重现了判定，没有实机复现。
