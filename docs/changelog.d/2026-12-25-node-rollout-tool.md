## 2026-12-25 · 出口节点安全补丁与升级的统一入口（尚未执行）

- 归属：线上出口维护；草稿 PR，见本条所在 PR。
- 来源：`claude/project-thread-ezlvb0`。未操作任何节点，不改 Xray 版本锁定。
- 缺陷修复：`resume_agent` 改为先启动 timer 再跑一轮。原顺序与 2026-09-24 四台节点出现 `NEXT n/a` 的顺序相同。
- 新增/优化：
  1. `node-rollout.py`：在管理节点的电脑上运行，经 ops hub 查看、打补丁、更新内核、重启、升级、退回，每条命令只改一台。
  2. `patch-tono-node-security.sh`：把原来的三步合成一步。先校验，失败自动恢复配置、exit-agent 和 MPTCP 设置，可随时退回。
  3. `upgrade-tono-xray.sh` 可直接处理手工安装的目录布局，不必先跑迁移脚本。
- 验证：替身单测（升级 6 项、补丁 5 项、入口 3 项）。用官方 Xray 26.3.27 与 26.12.22、真实 hysteria、exit-agent 和 sing-box beta.6，配替身 `ssh`、`systemctl`、控制面，跑过打补丁、退回、升级、退回；补丁前客户能打开管理接口，补丁后不能，账号都在。
- 候选/发布：仅源码，无新候选。
- 剩余限制：未经真实 SSH、真实 systemd、真实节点；`kernel` 与 `reboot` 两条命令没有运行过。
