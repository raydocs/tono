## 2026-12-25 · 节点升级到 Xray v26.12.22 的脚本与步骤（尚未执行）

- 归属：线上出口维护；草稿 PR，见本条所在 PR。
- 来源：`d1d63da` → `claude/project-thread-ezlvb0`。未操作任何节点；新节点的 `XRAY_VERSION` 仍为 `v26.3.27`，等客户端都换到 sing-box `1.15.0-beta.5` 以上再改。
- 缺陷修复：无。
- 新增/优化：
  1. `upgrade-tono-xray.sh`：单台升级、查看状态、回滚。切换前先校验官方包和配置，切换后任何一步失败都自动恢复原版本。
  2. `--move-hy2`（可选，暂不推荐）：用 Xray 自带的 Hysteria 2 取代单独的服务，沿用原证书、端口和带宽，流量默认不计入套餐。
  3. 住宅出口验证名单加入 `26.12.22`（exit-agent 与控制面）。
- 验证（官方发布二进制，Linux x86_64，sha256 与发布的 `.dgst` 一致）：
  - 能力探针在 26.3.27 与 26.12.22 上均通过；`check_compat.py`：`beta.6` 全部通过，`alpha.12`、`alpha.13` 如预期连不上 26.12.22。
  - 用真实 Xray、hysteria、exit-agent 和 sing-box，以及替身 `systemctl` 和控制面，跑过升级、封号、回滚和升级失败自动恢复。
  - 模拟 150 ms 往返、200 Mbps、BBR：两个版本的 Reality 都约 50 Mbps（丢包 1%）和 30 Mbps（丢包 5%），本机直连都约 12 Gbps，每 GB 约 0.2 秒 CPU。Hysteria 2 同条件约 100 和 70 Mbps，每 GB 约 20 秒 CPU。`bbrProfile: aggressive` 和关闭 GSO 没有可见收益，不采用。
- 候选/发布：仅源码，无新候选。
- 剩余限制：未在真实节点、真实 systemd、arm64 上运行。重启任一种 hy2 服务后，已连接的客户最多要等 30 秒（QUIC 空闲超时）才会重连。Xray 自带的 hy2 在账号被移除又恢复后，客户要手动重连。26.12.22 提示 `blackhole` 出站将被移除，后续版本需要改写。
