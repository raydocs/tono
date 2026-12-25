## 2026-12-25 · 轻量桌面端原型（Windows 与 macOS 同一份代码）

- **归属/来源**：所有者要求 tono 更轻、更快，并且 Windows 与 macOS 只维护一份代码。新增
  `apps/desktop-lite`，自成 Cargo workspace，不进任何安装包，也不改旧版客户端。
- **组成**：`app` 是一个 NSH 窗口加托盘或菜单栏图标；`core` 读配置文件并用 `tono-core` 编译
  AI Home 的 sing-box 文档；`helper` 是特权服务，用 Segue 的服务核心持有 AI 锁并监管 sing-box。
  按平台分开的只有 `helper/src/windows.rs`、`helper/src/macos.rs` 和启动 NSH 的那一次调用。
- **检查**：`.github/workflows/desktop-lite.yml` 在 Windows 和 macOS 托管机器上编译、测试，跑一次
  真实会话（连接、线路断开、重连、后台被杀、断开），并用同一个脚本量旧版、Segue 和原型。
- **没有做**：登录与目录下发、另外两种模式、开机自启的服务注册、安装包、更新、正式签名、诊断。
  macOS 的后台只按用户限制连接，还不核对调用方签名。不能与已安装的 Segue 同时运行。
