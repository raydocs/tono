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
- 2026-12-24 续记（同一 PR，未操作任何节点）：
  - 缺陷修复：已连接的客户可经出口访问节点自身的管理接口 `127.0.0.1:10085`（v26.3.27 默认不拦，本地已复现）。`exit_metering_config.py` 与 exit-agent 对所有客户加两条拦截：按端口拦 10085（域名解析到回环也拦），按地址拦本机与内网网段，范围与 hy2 的 ACL 一致并加上未指定地址。
  - 新增/优化：`disable-node-mptcp.sh` 在现有节点关闭 MPTCP，`--check` 只读并报告内核修复是否能确认；`xray-compat.yml` 每周用客户在用的 sing-box 内核（`shipped-cores.txt`）连接最新 Xray，结果写入一个 issue，不改版本锁定。
  - 验证：`check_compat.py` 在本地自编译二进制上，26.3.27 对 alpha.12、alpha.13、beta.6 全部通过；26.12.22 对 beta.6 全部通过，对 alpha.12、alpha.13 如预期失败；去掉拦截规则后管理接口检查失败。MPTCP 脚本用真实 Xray 与替身 `systemctl` 跑过各分支。
  - 剩余限制：解析到回环的域名仍可访问节点上 10085 以外的本机服务，升级 Xray 后由其默认规则拦截；`xray-compat.yml` 要合入 `main` 后才能首次运行，下载官方二进制与 `go install` 两步尚未在 Actions 上验证。
