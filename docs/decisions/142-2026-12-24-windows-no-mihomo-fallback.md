## 2026-12-24 · Does Windows keep mihomo as a fallback core?

- Status: owner
- Chosen: no (owner, 2026-12-24: "不用备用mihomo"). The App starts sing-box or refuses the connect. Rejected: the automatic mihomo start when the sing-box image is missing or fails its digest, and the per-device `core: "mihomo"` record in `sing-box-core.json`, which is now ignored. This replaces the fallback part of [decision 040](040-2026-10-01-windows-default-core-sing-box.md) and its #1197 amendment.
- Why stricter: one core, one admission path. A missing or altered sing-box image is a broken installation, and the App says so before StartClash arms WFP. AI Home and Three-tier already refused the fallback, so this changes Stable only.
- Cost: a Protected Offline machine whose sing-box image is broken can no longer come back on mihomo. The way out is Disconnect / Restore, then reinstalling Tono.
- Not changed: `tono-core.exe` stays in the package. The updater, installer, release pins and update journal name it as a required member, so removing it needs its own migration and a real-device upgrade test. The Service still admits a mihomo runtime from an older App.
- Applied in: `tono-core` `sing_box/select.rs`, App `connection/core_select.rs`, `connection/direct.rs`.
