## 2026-12-24 · Windows Service 恢复被 sing-box 关掉的 weak host send
- 归属：G1 Windows 客户端；[WIN-SINGBOX-A13-WEAKHOST-RESTORE](../findings.d/WIN-SINGBOX-A13-WEAKHOST-RESTORE.md)，Windows 升到 alpha.13 以后版本的前置条件。
- 来源：分支 `claude/project-thread-do8idm`；未合 main。
- 缺陷修复：每次启动核心前，Service 把开着 weak host send 的网卡（按 LUID 与地址族）并入状态目录的 `weak-host-send.json`；断开、启动失败、放弃自动重启、Service 启动对账、卸载清理时，确认核心已停后重新打开。恢复失败的网卡留在记录里下次再试，网卡已不存在则删除。看门狗重启核心时只合并不覆盖，所以不会丢原值。
- 新增/优化：无。读写失败只记日志，不挡连接也不挡断开；不改 WFP。
- 工程与测试：`apps/windows/service/src/core/weak_host.rs`，3 个记录逻辑测试，1 个 Windows 原生测试（在 loopback 上关、开并还原）。
- 验证：3 个记录逻辑测试通过，`x86_64-pc-windows-gnu` 类型检查通过。Service 全套测试在 Linux 上有失败，原因是 Linux 没有断网保护等平台限制；和未改动的基线比较没有新增失败。原生测试由 Windows CI 运行。
- 候选/发布：仅源码。Windows 核心仍是 alpha.12。
- 剩余限制：核心运行期间才被系统打开的 weak host send（例如 Teredo）Service 看不到，不恢复。没有真机验证。
