| ID | 问题（一句） | 状态 | Issue / PR | 等级 | 剩余限制 |
|---|---|---|---|---|---|
| MAC-STRICT-PREARM-AND-UPDATER | Strict 模式存在预置状态与 PF/目录/持久端口失配及 `AppUpdater` 发现/取消竞态 | in-progress | #1884 | 高·实证 | 待实机（root Helper + PF + 自更新签发链路） |

涵盖 PR #1884 修复的全部 macOS 缺陷：
1. `AppUpdater` 发现 pending receipt 时误置 `nativeUpdatePending = true` 阻断接班进程在已连接下重连与提交更新；取消下载或后台检查并发时覆盖新一次 `.downloading`/打开面板状态。
2. 首次 Strict 连接在 PF arm 前休眠/中断/删节点时仅看 `strictRoutingSessionActive` 而未读 helper 状态，导致“未锁网误报 Protected Offline”或“bind 后 arm 前失败锁死 PF 却清空 `isProtectionBlocked`”。
3. Strict 模式把目录中的 `hysteria2` 编入图而被 Helper `StrictRuntimeProof`（仅认 `vless`）必拒，且未在 `tryBackupChannelManually` / `applyHy2AutoSwitchForConnect` 禁用备用切换。
4. `AppState+Persistence` 加载旧配置覆盖 `StrictSessionPersistence` 端口、连接时又优先取非默认普通端口；`Restore internet` 在确认释放前提前清除 Strict 参数；`retireDisconnectedNativeUpdate` 在 `ReleaseWorker` 已确认恢复后若二次 IPC 报错仍显示锁定；Strict hold 分支误上报 `TONO_CONNECT_RELEASED`。
