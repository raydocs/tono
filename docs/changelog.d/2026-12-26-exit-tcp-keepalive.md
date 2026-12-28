## 2026-12-26 · Reality 出口连接空闲 45 秒就发保活
- 归属：所有者 2026-12-25 要求优先解决 Windows 和 Mac 的断联。与 beta.6 的 Windows 升级同在 [#1908](https://github.com/raydocs/tono/pull/1908)。
- 来源：分支 `claude/windows-singbox-beta6`；未合 main。
- 缺陷修复：sing-box 默认空闲 5 分钟才发第一个 TCP 保活，Xray 的监听端从不发。中间的 NAT 若更早忘记这条连接，两端都不知道，应用一直等到自己超时。现在 Windows 和 macOS 编译的每个 VLESS Reality 出站都写 `tcp_keep_alive`、`tcp_keep_alive_interval` 为 `45s`（与 Chrome 相同）。Hysteria 2 已有 5 秒保活，不变。
- 新增/优化：无。
- 工程与测试：两端编译器各加断言。
- 验证：Linux 网络命名空间里用真实 TUN、sing-box beta.6、Xray 26.12.22、170 ms 往返，中间节点 100 秒忘记空闲连接：服务端静默 150 秒后再发数据，默认设置收不到，45 秒保活能收到；空闲 400 秒也能收到，Xray 默认的 300 秒 `connIdle` 没有切断它。同一环境里试过不采用：`tcp_fast_open`（带后量子密钥的 ClientHello 超过一个包，首包仍是 3 个往返，528 ms）、加大 Hysteria 2 接收窗口、`bbr_profile`、更大的 TUN MTU 和 `multi_queue`（本机无延迟时 1500 已有约 4.2 Gbps，不是瓶颈）。
- 候选/发布：仅源码，无新候选。
- 剩余限制：没有 Windows、macOS 真机或真实运营商网络的测试；真实 NAT 的空闲时限未知。DIRECT 出站未改。Hysteria 2 服务进程重启时，客户端要等 28 秒空闲超时才重连（SIGTERM 与强杀相同），本次未处理。
