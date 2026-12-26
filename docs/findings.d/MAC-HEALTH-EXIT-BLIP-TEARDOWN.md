| ID | 问题（一句） | 状态 | Issue / PR | 等级 | 剩余限制 |
|---|---|---|---|---|---|
| MAC-HEALTH-EXIT-BLIP-TEARDOWN | macOS 已连接时出口短暂不可达，健康监测连续 2 次探测失败（约 10–16 秒）就停 Core 重连，所有已打开的连接（含直连）全部中断，即使出口马上恢复 | fixed(64083834) | [#1907](https://github.com/raydocs/tono/pull/1907) | 中·推导 | 改为出口持续不可达满 30 秒才拆（[决定 143](../decisions/143-2026-12-25-macos-exit-outage-hold.md)，provisional）；出口真的失效时，受保护范围在放行前的拦截从约 10–16 秒延长到约 30–38 秒；超过 30 秒的中断仍会断开全部连接；短暂中断后已有连接能否续上取决于两端的超时；未实机，needs-hardware |

依据：`AppState.runCoreMonitorTick` 对 `.coreExitUnreachable` 在第二次失败后直接走 `applyExhaustedArmedFailure`，停止 Core 并放开 PF，再重新连接。首次失败后监测间隔为 2 秒，单次失败探测最长约 6 秒。2026-12-24 读代码发现，没有实机复现。
