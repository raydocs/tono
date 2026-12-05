# 0.0.89 · Build 90
> Apple Silicon、macOS 26.3+。本版重点修复严格（Strict）模式早期断连未锁网误报、重连端口失配与非 VLESS 混入问题，并加固内置更新并发状态与 Helper 4.52.79 体验。

- 严格模式 PF 隔离与端口连续性修复（#1884）：严格模式限制仅选用 VLESS Reality 主节点并全面禁用 Hysteria2 备用/自动切换；未真正锁定 PF 时不再误报 Protected Offline 或在 bind 后 arm 前隐藏恢复按钮；重载普通配置与抢占式恢复失败时保留 `StrictSessionPersistence` 配对端口与密钥；原生更新释放网络成功后立即刷新恢复状态
- 应用内更新器与 Helper 4.52.79 优化（`054384b44`、`fd8984b6d`、#1884）：Helper 升级至 `4.52.79`；仅发现挂起更新凭据时不再误置 `nativeUpdatePending` 阻塞当前连接；串行化后台检查并保护下载中/已打开面板状态；忽略过期下载取消收尾并补全中文本地化条目
- Hysteria2 单节点下行带宽提示（#1872）：支持按节点配置读取并应用 Brutal 下行带宽提示

## 时间线
升级 Helper 至 `4.52.79`，修复严格模式边界与更新器并发竞态，全面提升重连与自更新稳定性。

## 限制
- 仅 Apple Silicon，需 macOS 26.3 或更高
- IPv6 全程关闭：TUN 与 fake-ip 只走 IPv4，AAAA 拨号由 Kill Switch 丢弃后客户端改试 IPv4
