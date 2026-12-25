# 测试安装包

只给所有者自己试用，不发布，也不接更新通道。

- `pack.sh`：按当前系统选用下面两个脚本之一。
- `windows.iss`：Inno Setup 脚本，生成 `TonoLite-test-<版本>-setup.exe`。
- `macos.sh`：生成 `TonoLite-test-<版本>.pkg`，需要 Apple 芯片和 macOS 14 以上。
- 两个安装包都没有正式签名。Windows 会提示“未知发布者”；macOS 要在“系统设置 → 隐私与安全性”里放行一次。
  没有证书时，macOS 把每个新版本当成另一个程序，装新版后钥匙串会问一次是否允许读取登录信息。
- Windows 后台平时只认同一发布者签名的程序。测试包用 `unsigned-test-package` 编译，改为只认
  Program Files 里同一个文件夹中的未签名程序。正式版本不要打开它。

## 装了什么

| | Windows | macOS |
| --- | --- | --- |
| 程序 | `%ProgramFiles%\Tono Lite` | `/Applications/Tono Lite`、`/Library/PrivilegedHelperTools/com.raydocs.tono.lite` |
| 后台服务 | `TonoLiteService`，随系统启动 | `com.raydocs.tono.lite.helper`，随系统启动 |
| 后台数据 | `%ProgramData%\Tono Lite` | `/Library/Application Support/com.raydocs.tono.lite` |
| 用户设置 | `%LOCALAPPDATA%\Tono Lite` | `~/Library/Application Support/Tono Lite` |
| 虚拟网卡 | `Tono Lite` | `utun198` |

这些名字都和旧版 Tono 不同，两者可以同时装着，但同一时间只能连接一个。Segue 用的是同一把 AI 锁，
装了 Segue 的电脑会拒绝安装。

## 卸载

Windows 在“已安装的应用”里卸载；macOS 双击 `/Applications/Tono Lite/Uninstall Tono Lite.command`。
卸载会先断开、退出登录，再删掉服务、规则和上表的全部文件。系统凭据库里会留下一个随机的安装编号，
重装时不会被当成新设备，也就不会把别的设备挤下线。锁没有解开时卸载会停下，文件保留，可以再试一次。

## 更新

编译时设了这三个变量的版本才会查更新，现在的测试安装包都没有设：

| 变量 | 内容 |
| --- | --- |
| `TONO_LITE_BUILD` | 版本号，正整数。只装更大的 |
| `TONO_LITE_UPDATE_KEY` | 签发布信息的 Ed25519 公钥，base64 |
| `TONO_LITE_UPDATE_FEED` | 存放 `windows.json` 和 `macos.json` 的 https 目录 |

发布信息用 `cargo run -p tono-lite-release --example sign` 生成，私钥种子只从环境变量读。
后台自己再核对一遍签名、版本号、文件摘要和安装包的发布者，然后才运行安装包；更新期间 AI 锁不打开。

## 下载

仓库是公开的，所以 CI 上传的安装包用 `download.pem` 加密，只有持有对应私钥的人能打开：
`openssl cms -decrypt -binary -inform DER -inkey key.pem -in 文件.enc -out 文件`。
私钥丢了就重新生成一对，替换 `download.pem`。
