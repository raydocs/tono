## 2026-12-24 · 节点端为 Xray v26.12.22 做兼容准备（不升级版本）

- 归属：线上出口维护；草稿 PR，见本条所在 PR。
- 来源：`b921140` → `claude/project-thread-ezlvb0`。`XRAY_VERSION` 仍为 `v26.3.27`，未操作任何节点。
- 缺陷修复：
  1. 住宅出口下发改用扁平 SOCKS 配置（`services/exit-agent/reconcile_and_report.py`）。v26.12.22 拒绝嵌套的 `settings.servers`，旧写法升级后住宅线路会全部下发失败；扁平写法在 v26.3.27 上同样可用。
  2. 两个 Xray systemd 单元加 `GODEBUG=multipathtcp=0`。v26.3.27 默认以 MPTCP 监听，这是 CVE-2026-98432 已演示的利用路径。它只缩小攻击面，不能代替升级 Linux 内核；只对新部署的单元生效，现有节点未改。
- 新增/优化：无。
- 工程与测试：能力探针改用扁平写法；工具链漂移 issue 注明升级 Xray 前先确认客户端兼容。
- 验证（Linux x86_64，由 Go 模块源码自编译的 26.3.27 与 26.12.22，不是官方发布二进制）：
  - 客户端对 26.12.22：sing-box `1.15.0-alpha.12`、`alpha.13` 失败（`x509: certificate signed by unknown authority`），`beta.5`、`beta.6` 成功；四者对 26.3.27 均成功。
  - 能力探针：旧写法在 26.12.22 上失败，新写法在两版上均通过。26.12.22 的 `rmo` 会切断已建立的连接，26.3.27 不会。
  - `strace`：26.3.27 监听使用 `IPPROTO_MPTCP`，加 `GODEBUG=multipathtcp=0` 后不再使用。
- 候选/发布：仅源码，无新候选。
- 剩余限制：未在真实节点、官方二进制、iOS、Android 上验证。`VERIFIED_NODE_HOME_XRAY_VERSIONS` 未加入 `26.12.22`，留待升级时用官方二进制复验。
