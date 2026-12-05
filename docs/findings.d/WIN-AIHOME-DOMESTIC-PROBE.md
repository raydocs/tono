| ID | 问题（一句） | 状态 | Issue / PR | 等级 | 剩余限制 |
|---|---|---|---|---|---|
| WIN-AIHOME-DOMESTIC-PROBE | AI 家宽健康探测只查规则是否缺 `outbound != AI_HOME_DIRECT`，把 `ai-home-template` 的 `$domestic_full` resolve 规则误判为非直连而必然报错 | in-progress | #1883 | 高·实证 | 待实机（健康降级兜底） |

`probes.rs` 中 `verify_owned_graph_domestic_data_plane` 检查 `www.jd.com` 时遍历规则判定 `rule["outbound"] != AI_HOME_DIRECT`，未排除 `action` 为 `resolve` / `sniff` 的非路由规则；`ai-home-template.json` 为 `$domestic_full` 先写了一条带 `server` 不带 `outbound` 的 `resolve` 规则，导致 AI 家宽国内探测必报 `"domestic health origin is not routed direct by the compiled graph"`。改为忽略 `resolve`/`sniff`（仍拦截 `reject` 等其他阻断规则）并抽出 `domestic_health_origin_routed_direct` 单测。
