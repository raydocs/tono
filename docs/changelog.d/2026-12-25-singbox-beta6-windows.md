## 2026-12-25 · sing-box Windows 核心从 alpha.12 升到 1.15.0-beta.6，并在 Windows CI 里用真实核心验证
- 归属：ops 计划（sing-box 分阶段，不是客户发布门）；所有者 2026-12-24 要求 tono 跟进最新 sing-box beta。叠在 [#1905](https://github.com/raydocs/tono/pull/1905) 之上：依赖其中的 beta.6 清单和 weak host send 恢复。
- 来源：分支 `claude/windows-singbox-beta6`；未合 main。
- 缺陷修复：WIN-GATE-GHOST-TUN 的旧修复在 Windows Server 2025 上无效：断开后虚拟网卡已移除，但遗留的 `Tono` 接口行读作 Down 而不是 NotPresent，手动安装和更新检查仍会当成还在连接而拒绝。现在 Down 且没有任何 IP 接口的行也算已移除。alpha.12 和 beta.6 表现相同，不是升级引入的。weak host send 的恢复逻辑在 #1905。
- 新增/优化：Windows 的 prepare 脚本、候选与发布 workflow、打包门、预检、安装器的核心摘要改到 beta.6。Reality 能连新版 Xray（beta.5 已测）；FakeIP 对 HTTPS/SVCB 查询回空应答，不再报错。
- 工程与测试：Windows CI 新增 `real-core`：用安装包里同一份 sing-box.exe 和真实 TUN，由 Service 的核心管理器执行连接、强杀后自动恢复、断开，并检查 weak host send 被核心关掉、断开后恢复，以及断开后 Service 判定虚拟网卡已不在、网络恢复直连。出口是直连，不经过节点，断网保护不启用。
- 验证：源码核对过的假设：FakeIP 仍只在内存且从范围开头分配，hysteria2 仍接受 `keep_alive_period`、默认 10 秒、Chrome 仿真空闲 30 秒，go 栈缓冲上限仍是发送 2 MiB、接收 4 MiB。CI 结果见 PR。
  - windows-amd64-v2：二进制 `a484ebee4dd0835ad6fab1b987f686774667a9532adf4ab586f07561be920125`，清单 `d53c3f9dd698c43b9986c9191806077691b1be64294232edc3ecf477c956f961`。
- 候选/发布：仅源码，无新候选。
- 剩余限制：没有 Windows 真机、真实节点、WFP 断网保护与新核心同时工作的测试。Android、iOS 仍是 alpha.12。
