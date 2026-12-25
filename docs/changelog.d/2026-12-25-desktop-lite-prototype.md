## 2026-12-25 · 轻量桌面端原型（Windows 与 macOS 同一份代码）

- **归属/来源**：所有者要求 tono 更轻、更快，并且 Windows 与 macOS 只维护一份代码。新增
  `apps/desktop-lite`，自成 Cargo workspace，不进任何安装包，也不改旧版客户端。
- **组成**：`app` 是一个 NSH 窗口加托盘或菜单栏图标；`core` 负责邮箱登录和线路目录
  （账号接口与目录校验都用 `tono-core`），并编译 AI Home 的 sing-box 文档；`helper` 是特权服务，用 Segue 的服务核心持有 AI 锁并监管 sing-box。
  按平台分开的只有 `helper/src/windows.rs`、`helper/src/macos.rs` 和启动 NSH 的那一次调用。
- **登录与线路**：刷新令牌只存 Windows 凭据管理器或 macOS 钥匙串，名字与旧版不同，两个客户端不会
  互相挤下线；线路目录带凭据，只留在内存。连不上账号服务器时依次改走固定地址和中转。
- **断线检测**：AI 流量 2 秒没有回音就立刻检查线路，不再等 15 秒一次的定时检查；仍有数据回来时，
  一次失败的检查不算断线。
- **检查**：`.github/workflows/desktop-lite.yml` 在 Windows 和 macOS 托管机器上编译、测试，跑一次
  真实会话（登录、连接、换线路、线路断开、重连、后台被杀、退出登录），并用同一个脚本量旧版、Segue 和原型。
- **没有做**：另外两种模式、Hysteria 2 线路、目录的本地缓存与后台刷新、开机自启的服务注册、安装包、更新、正式签名、诊断。
  macOS 的后台只按用户限制连接，还不核对调用方签名。不能与已安装的 Segue 同时运行。
