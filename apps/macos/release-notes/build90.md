# Tono 0.0.89 (build 90)

Requires Apple Silicon and macOS 26.3+.

## Changes since build 89

- **Strict mode PF isolation, port continuity & VLESS admission** (#1884): Refused non-VLESS selections and disabled Hysteria2 backup/auto-switch during Strict mode, queried real Helper PF state instead of blindly publishing Protected Offline on early/unarmed connect failures or removed catalog nodes, preserved `StrictSessionPersistence` secret and paired ports across ordinary config reloads and preemptive restore failures, and published network restoration immediately once strict release succeeds during native updates.
- **AppUpdater concurrency & Tahoe updater polish** (`054384b44`, `fd8984b6d`, #1884): Upgraded Helper to `4.52.79`, kept `nativeUpdatePending` clear on mere discovery of a pending receipt, serialized background checks so active downloads and open status panels are never overwritten, ignored stale cancelled-download errors, and refined the native updater UI and Localization coverage.
- **Per-node Hysteria2 bandwidth hints** (#1872): Added opt-in per-node `down-mbps` Brutal bandwidth hints from node catalog metadata.
