| ID | 问题（一句） | 状态 | Issue / PR | 等级 | 剩余限制 |
|---|---|---|---|---|---|
| WIN-AIHOME-UNICODE-INTERFACE | AI 家宽 / 三层路由图只收纯 ASCII 网卡别名，中文 Windows 的 `以太网` 等别名在「准备服务」被拒并报 `TONO_SINGBOX_UNSUPPORTED_POLICY` | in-progress | #1883 | 高·实证 | 需新 Service（协议 rev 25）；旧 rev 24 Service 待重启替换时 App 先给出明确提示。待实机 |

`three_tier::physical_interface_ok` 用 `is_ascii_alphanumeric` + `" -_.{}"` 白名单，而上一步 `DirectPlan::validate_physical_interface` 明确接受 Unicode 别名。生产实证：0.0.88 账号带 `home_socks5` 默认进入 AI 家宽，有线网卡别名为中文时每次连接 0.1s 失败，Wi-Fi（`WLAN`）设备正常。修复改为与 `DirectPlan` 同一套规则（非空、无首尾空白、≤256 UTF-16、无控制字符），保留 `utun`/`tono`/`loopback`/`lo` 排除。同一文件经 `#[path]` 编入 Service，故 Service 协议升到 25。回归：`localized_windows_interface_aliases_are_admitted_in_owned_graphs`、`owned_graphs_compile_and_admit_localized_windows_interface_aliases`、`service_admits_ai_home_and_three_tier_with_localized_interface_alias`、`a_localized_adapter_needs_a_revision_25_service`。
