mod channel;
mod core;

// Compile the one shared value model, not a local mirror. Pulling the complete
// portable product crate into this independent Service workspace would also pull
// catalog/session/async runtime dependencies into every installer binary.
#[cfg(any(feature = "client", feature = "standalone"))]
#[path = "../../crates/tono-core/src/update_contract.rs"]
pub mod update_contract;
#[cfg(any(feature = "client", feature = "standalone"))]
pub mod update_wire;
#[cfg(any(feature = "client", feature = "standalone", feature = "test"))]
pub mod release_wire;
#[cfg(any(feature = "client", feature = "standalone"))]
pub mod clean_goodbye;
// The DIRECT admission lists, compiled from the same source as the compilers.
#[cfg(any(feature = "client", feature = "standalone"))]
#[path = "../../crates/tono-core/src/direct_domains.rs"]
pub mod direct_domains;
// The finite three-tier compiler graph, not a caller-supplied country list.
#[cfg(any(feature = "client", feature = "standalone"))]
#[path = "../../crates/tono-core/src/three_tier.rs"]
pub mod three_tier;
// The traffic-policy signature check, compiled from the file the clients use (#1280).
#[cfg(any(feature = "client", feature = "standalone"))]
#[path = "../../crates/tono-core/src/policy_signature.rs"]
pub mod policy_signature;
#[cfg(any(feature = "client", feature = "standalone"))]
pub use core::{
    admit_mihomo_direct_rules, admit_sing_box_runtime, admit_sing_box_runtime_listed_by,
};
#[cfg(feature = "standalone")]
pub mod update_transaction;
#[cfg(all(feature = "standalone", windows))]
pub use core::update as update_native;

#[cfg(feature = "client")]
mod client;

pub use channel::{
    CHANNEL_IDENTITY, ChannelIdentity, LEGACY_MACOS_SERVICE_IDS, MACOS_APP_BUNDLE_ID,
    MACOS_SERVICE_ID, SERVICE_DISPLAY_NAME, SERVICE_SLUG, WINDOWS_SERVICE_NAME,
    WINDOWS_STATE_DIR_NAME,
};
pub use core::{
    AuthenticatedRequest, AuthenticatedSessionRequest, BootstrapPins, ClashConfig, CoreConfig,
    DirectRuntimeReloadResult, DnsProtectionStatus, FinalizeDirectRuntimeReloadRequest, IpcCommand,
    KillSwitchConfig, KillSwitchLockRequest, KillSwitchStatus, KillSwitchStatusMode,
    MacosKillSwitchConfig, MacosKillSwitchMode, MacosProxyConfig, LEGACY_OWNER_TOKEN_FILE_NAME,
    OWNER_TOKEN_FILE_NAME,
    OwnerCredentials, OwnerIdentity, OwnerSessionHandle, OwnerSessionProof, ProtocolInfo,
    ProtocolVersion, ProxyApplyOutcome, ProxyEndpoint, ProxyProtocol, PrepareCoreStartFreshness,
    PrepareCoreStartPayload, RemoteProvider,
    RenewDirectRuntimeReloadRequest, ReplaceDirectEndpointsRequest, ReplaceProxyEndpointsRequest,
    ReplaceSingBoxRuntimeRequest, SignedTrafficPolicy, CommitSingBoxDirectRequest,
    RuntimeAsset, RuntimeBundle,
    LEGACY_SERVICE_PROTOCOL_HEADER, SERVICE_PROTOCOL_HEADER, SESSION_TOKEN_HEX_LEN,
    ServiceErrorCode, ServiceLifecycleState,
    ServiceOperationKind, ServiceOperationSnapshot, ServiceStatusSnapshot, StageRejection,
    StageRuntimeOutcome, StartClashRequest, StartClashResult, StopClashOptions, StopClashPayload,
    WriterConfig, canonical_direct_endpoints, canonical_direct_tcp_addresses,
    direct_endpoint_digest, direct_endpoint_digest_with_tcp_addresses,
    is_protected_startup_replacement_candidate, mihomo_ipc_path, owner_key,
};
pub use core::{OwnerPaths, ServicePaths, service_paths};

#[cfg(feature = "standalone")]
pub use core::{
    ActiveOwnerState, DesiredState, REPAIR_IN_PROGRESS_EXIT_CODE, ServiceOwnerGuard,
    ServiceRepairGate, acquire_service_owner, acquire_service_repair_gate,
    add_restored_kill_switch_tunnel, cleanup_stale_owner_state, emergency_disarm_kill_switch,
    emergency_disarm_windows_kill_switch, emergency_disarm_windows_kill_switch_applying_narrow,
    initialize_protected_dns_status, load_active_owner,
    load_owner_desired_state, note_core_replay_finished, owner_goodbye_requested,
    prepare_for_service_replacement, prepare_service_install_directory,
    reconcile_service_startup, relock_restored_tunnel, remove_tono_resolver_rule_within,
    residual_filters_present, restore_desired_state, restore_kill_switch,
    restore_windows_kill_switch, retire_unverified_windows_kill_switch, run_ipc_server,
    run_ipc_supervisor_until_shutdown, service_lifecycle_state, set_service_lifecycle_state,
    spawn_kill_switch_watchdog, spawn_protected_dns_watchdog, spawn_startup_dns_fallback_if_wanted,
    spawn_windows_kill_switch_watchdog, stop_ipc_server, SCM_STOP_WAIT_HINT,
    stop_pending_refresh_due,
};
#[cfg(all(feature = "standalone", windows))]
pub use core::{note_power_event, start_network_monitor};
#[cfg(all(feature = "standalone", windows, not(feature = "test")))]
pub use core::{
    release_service_recover_quarantine, release_service_remove, release_service_shutdown,
    release_service_spawn_install,
    release_worker_run, run_release_server_until,
};

#[cfg(feature = "test")]
pub use core::test_owner_credentials;
#[cfg(all(feature = "test", unix))]
pub use core::test_owner_credentials_for_uid;
#[cfg(all(feature = "standalone", feature = "test"))]
pub use core::write_core_runtime_record_for_tests;
#[cfg(all(feature = "standalone", feature = "test"))]
pub use core::{CoreWatchdogTestConfig, set_core_watchdog_config_for_tests};

#[cfg(feature = "client")]
pub use client::*;

#[cfg(all(
    target_os = "macos",
    not(feature = "test"),
    not(feature = "development-channel")
))]
pub static IPC_PATH: &str = "/var/run/tono-service/service.sock";
#[cfg(all(
    target_os = "macos",
    not(feature = "test"),
    feature = "development-channel"
))]
pub static IPC_PATH: &str = "/var/run/tono-service-dev/service.sock";
#[cfg(all(
    unix,
    not(target_os = "macos"),
    not(feature = "test"),
    not(feature = "development-channel")
))]
pub static IPC_PATH: &str = "/run/tono-service/service.sock";
#[cfg(all(
    unix,
    not(target_os = "macos"),
    not(feature = "test"),
    feature = "development-channel"
))]
pub static IPC_PATH: &str = "/run/tono-service-dev/service.sock";
#[cfg(all(windows, not(feature = "test"), not(feature = "development-channel")))]
pub static IPC_PATH: &str = r"\\.\pipe\tono-service";
#[cfg(all(windows, not(feature = "test"), feature = "development-channel"))]
pub static IPC_PATH: &str = r"\\.\pipe\tono-service-dev";

#[cfg(all(feature = "test", unix))]
pub static IPC_PATH: &str = "/tmp/tono-service-ipc-test/service.sock";
#[cfg(all(feature = "test", windows))]
pub static IPC_PATH: &str = r"\\.\pipe\tono-service-test";

#[cfg(any(feature = "standalone", feature = "client"))]
pub static IPC_AUTH_EXPECT: &str = r#"A thing of beauty is a joy for ever. Its loveliness increases; it will never pass into nothingness."#;

pub static VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_EPOCH: u16 = 2;
/// Revision 7 replaces the three mutating PUT routes with POST. The pinned transport applies a
/// hidden two-attempt policy to PUT regardless of client configuration, which can replay a write
/// after the Service committed but its response was lost.
/// Revision 8 adds the mandatory verified-tunnel commit; accepting a revision 7 client would
/// leave a genuinely connected session indistinguishable from a stale first attempt on reboot.
/// Revision 9 is the Test 6 system-safety floor: lock-free status snapshots, strict DNS restore,
/// and the bounded Windows Service runtime ship as one inseparable App/Service contract.
/// Requiring it prevents a failed installer replacement from silently pairing the new App with
/// the older Test 5 Service that still has the original freeze/recovery semantics.
/// Revision 10 adds the mandatory fail-closed DIRECT runtime-reload bracket.
/// Revision 11 adds an authenticated pre-start orphan-core reconciliation. It must run before
/// the App probes loopback DNS so a Tono Core left by an interrupted upgrade cannot permanently
/// squat `127.0.0.1:53` and prevent the Service's existing safe reaper from ever being reached.
/// Revision 12 extends that contract to a Core the current Service still supervises or records:
/// only a completely verified fail-closed runtime may survive the preflight; an inactive Core is
/// stopped before its own DNS listener can strand every subsequent connection attempt.
/// Revision 13 adds GET/POST `/bootstrap-pins` so learned control-plane addresses persist under
/// the Service's ProgramData ACL. MIN_REQUIRED stays 12: an older Service is still safe, and the
/// App then keeps only the compiled pins.
/// Revision 14 adds the reviewed-port DIRECT permit (`wfp_model` rule H) and widens the
/// bootstrap API channel to `CONTROL_PLANE_PORTS`. Both are Service capabilities the App now
/// relies on: an App that emits process-scoped reviewed-app rules against a revision-13 Service gets
/// the routing without the permit, which is precisely the silent black hole rule H exists to
/// end. MIN_REQUIRED moves with it for that reason — this is not an additive field a client can
/// ignore, it is a behaviour the client's own rules assume.
/// Revision 15 adds `/kill-switch/proxy-endpoints` so a live node switch can widen or
/// shrink the Reality destination permit without restarting the core. MIN_REQUIRED stays 14:
/// an older Service is still fail-closed; the App falls back to a cold switch.
/// Revision 16 adds the Service-owned, detached-manifest update transaction.
/// Revision 17 binds `POST /clash/prepare-start` to the explicit-release epoch: the request
/// carries the client's `GET /version` snapshot of that epoch, and the Service refuses it —
/// touching no Core — once an explicit release has superseded the snapshot. This is the
/// freshness gate the session-gated routes get from `OwnerSessionProof`; a first connection
/// has no session yet, so the release epoch is the freshness token instead. MIN_SUPPORTED
/// stays 12 because an older App beside a newer Service must still be able to release WFP
/// and restore DNS, and the probe gates those routes too. Its epoch-less prepare request is
/// therefore accepted. The Service snapshots the epoch when the request arrives (the pre-17
/// behaviour) rather than passing the probe and then refusing every connection at this route.
/// Revision 18 is the sing-box image: `StartClash` accepts `sing-box.exe`, writes `config.json`,
/// launches `run -c`, and checks `TONO_SING_BOX_SHA256` instead of the mihomo pin. An older
/// Service would treat that image as mihomo (`-f` YAML, the mihomo digest) and refuse it.
/// MIN_REQUIRED stays 14 so an older App can still release WFP on a revision-18 Service, and a
/// new App falls back to mihomo only when the sing-box binary is missing or unauthenticated
/// before WFP is armed. A good binary beside a Service older than 18 is a refusal, not a swap.
/// Revision 19 replaces a running sing-box process for reviewed-app DIRECT and installs the
/// physical permits while the tunnel stays Locked. It does not use the mihomo reload bracket.
/// A revision-18 Service keeps the proven full tunnel. MIN_REQUIRED stays 14.
/// Revision 20 reports what decision 090 (W-A) already rendered: rule C permits the
/// [`API_RELAYS`] for the Tono app while armed without a tunnel. Nothing on the wire changed; the
/// App reads the number to decide whether, armed without a tunnel, it may send the control plane
/// through the relays alone (decision 091). An older Service, including a revision-19 build that
/// already carried the permit, keeps the App on the full walk. MIN_REQUIRED stays 14.
/// Revision 21 adds the release authority (PROPOSAL §10 v5): `StartClash` carries the release
/// generation the App last saw and is admitted only under the machine release lock, and the
/// separate `TonoRelease` service answers Restore internet on its own pipe. An older App sends
/// no generation and is admitted as before; MIN_REQUIRED stays 14.
/// Revision 22 binds sing-box DIRECT to the signed traffic policy (#1280, decision 110):
/// `ReplaceSingBoxRuntime` may carry `traffic_policy`, the Service verifies it with the policy key
/// compiled into it and admits only the DIRECT entries it lists. An older App sends none and its
/// DIRECT document is refused, which only skips the optional overlay. MIN_REQUIRED stays 14.
/// Revision 23 adds the AI Home routing contract (decision 130): `StartClash` accepts an
/// `ai-home` sing-box graph paired with `windows_kill_switch.ai_home_scoped`, installs the
/// AI-prefix-only WFP rule set without a whole-host block, and reports `KillSwitchStatus.ai_home_scoped`.
/// MIN_REQUIRED stays 14; an App refuses AI Home against an older Service rather than running the
/// AI Home graph under whole-host WFP.
/// Revision 24 extends sing-box DIRECT policy admission and CommitSingBoxDirect to support signed
/// custom-port TCP endpoints (`tcpEndpoints`) and signed non-DNS-port all-TCP `/32` IPv4 addresses
/// (`tcpDirectAddresses`, `traffic_policy` v4/v5). MIN_REQUIRED stays 14.
/// Revision 25 admits node-side residential (`homeTunnel`) outbounds: `"Tono-Home-Residential"`
/// `selector` choosing among paired hidden `"Tono-Home-<ExitBase>"` VLESS TCP outbounds (without
/// `detour`, distinct `h:` UUID, exact host/port/TLS/flow pairing with `"Tono-Exit"` VLESS exits)
/// across Three-Tier, AI Home, and Stable runtimes. MIN_REQUIRED stays 14.
pub const PROTOCOL_REVISION: u16 = 25;
/// First revision that admits node-side residential (`homeTunnel`) VLESS selector outbounds.
pub const MIN_SERVICE_REVISION_FOR_NODE_HOME: u16 = 25;
/// Revision that introduced the Service-owned, detached-manifest update transaction.
pub const MIN_SERVICE_REVISION_FOR_UPDATE_TRANSACTION: u16 = 16;
/// Revision whose `POST /clash/prepare-start` compares the request's client-snapshotted
/// release epoch under the lifecycle lock and refuses a superseded request before touching
/// any Core. An epoch-less legacy request uses the Service's arrival-time snapshot instead.
pub const MIN_SERVICE_REVISION_FOR_PREPARE_START_EPOCH: u16 = 17;
/// Revision whose `StartClash` runs a sing-box image (`config.json`, `run -c`, separate digest).
pub const MIN_SERVICE_REVISION_FOR_SING_BOX: u16 = 18;
/// Revision that restarts sing-box for reviewed-app DIRECT and reads the rules back.
/// Older Services keep the full tunnel; they do not enter the mihomo reload bracket.
pub const MIN_SERVICE_REVISION_FOR_SING_BOX_DIRECT: u16 = 19;
/// First revision that verifies the signed traffic policy a sing-box DIRECT document comes from.
pub const MIN_SERVICE_REVISION_FOR_SING_BOX_DIRECT_POLICY: u16 = 22;
/// First revision that admits the AI Home graph and installs the AI-prefix-only WFP scope.
pub const MIN_SERVICE_REVISION_FOR_AI_HOME: u16 = 23;
/// First revision that admits signed custom-port TCP endpoints and all-non-DNS-TCP IPv4 addresses.
pub const MIN_SERVICE_REVISION_FOR_SING_BOX_DIRECT_TCP_ENDPOINTS: u16 = 24;
/// First revision that reports the relay permit in rule C (decision 090) to the App.
pub const MIN_SERVICE_REVISION_FOR_API_RELAY_PERMIT: u16 = 20;
/// First revision that admits StartClash under the release authority and installs the
/// separate release service.
pub const MIN_SERVICE_REVISION_FOR_PREEMPTIVE_RELEASE: u16 = 21;
/// Revisions 7 through 12 are wire/behaviour incompatible with older peers. Reject a mismatch at
/// the protocol probe rather than failing later during a required mutation. Revision 13 is
/// additive: a revision-12 client may still pair.
pub const MIN_SUPPORTED_CLIENT_REVISION: u16 = 12;
pub const MIN_REQUIRED_SERVICE_REVISION: u16 = 14;

/// Ports the staged core may reach directly on the physical NIC while a DIRECT plan is live.
///
/// This is the one place the number lives. `wfp_model::session_rules` renders the permit from
/// it, and the App feeds the same array into `DirectPlan::reviewed_direct_ports`, so the rules
/// that *route* a flow to the physical interface and the filters that *let it out* cannot name
/// different ports. Both crates import this constant rather than mirroring it — the shape this
/// codebase keeps getting wrong is two agreeing values written in two places.
///
/// Why a port set at all, rather than the exact `IP:port` pins beside it: WeChat resolves its
/// file and CDN endpoints through its own HTTPDNS and dials addresses no pin can know. Measured
/// on macOS, whose PF policy is the same shape: 21.2 MB of WeChat upload left through the port
/// permit and 95 KB through the 58 exact pins. Without this class, that 21.2 MB is what the
/// Windows block-all floor silently drops — the images and file transfers that hang.
///
/// The set mirrors the Mac helper's `reviewedBundleDirectPorts`, which has carried production
/// traffic. It is deliberately small and deliberately not "any port": a routing mistake can at
/// worst escape on a web or transfer port, and everything else still fails closed.
pub const REVIEWED_DIRECT_PORTS: [u16; 4] = [80, 443, 8000, 8080];

/// HTTPS ports the control plane is reachable on, most-preferred first.
///
/// 443 is the normal path. The rest are Cloudflare's alternate proxied HTTPS ports, which it
/// serves on every plan for the same zone, with the same certificate and the same SNI — so
/// reaching one of them is the same server over the same TLS identity, only on a different TCP
/// port.
///
/// That matters because of how the failure this fixes actually behaves. A customer in China saw
/// both transport paths fail with WSAECONNRESET, instantly, while other users on other networks
/// signed in fine. Both paths carry the same hostname and therefore the same SNI, so pinning
/// addresses cannot route around SNI-level interference, and retrying does not help either:
/// that kind of interference is stateful and holds the address:port for minutes, while the
/// client's four attempts all land inside half a second. Port 443 is what such blocklists are
/// keyed on; the alternates are not, which is why they are worth trying.
///
/// One constant, used by both sides. `wfp_model::session_rules` renders the bootstrap API
/// permit from it and the App's transport walks it, so a port the client will try cannot be one
/// the kill switch refuses — which is exactly what would happen if each side kept its own list.
pub const CONTROL_PLANE_PORTS: [u16; 6] = [443, 2053, 2083, 2087, 2096, 8443];

/// Tono-owned API relays outside Cloudflare (decision 077), in the order the App walks them.
///
/// Each is an nginx `stream` listener that admits only the SNIs `api.afk.ccwu.cc` and
/// `releases.afk.ccwu.cc` and passes the unterminated TLS session to the Cloudflare edge, so the
/// client still validates Cloudflare's certificate for the hostname.
///
/// One compiled list, used by both sides, like [`CONTROL_PLANE_PORTS`]: the App's transport and
/// updater walk it (`bootstrap::API_RELAYS` re-exports this), and `wfp_model::session_rules`
/// renders it into the app-scoped bootstrap API channel (rule C) while armed without a tunnel
/// (owner decision W-A, decision 090, which amends 077). Exact IPv4 literal and port, TCP only,
/// never resolved — a relay the client tries but rule C refuses would look like the network.
pub const API_RELAYS: [(std::net::Ipv4Addr, u16); 2] = [
    // Los Angeles · Westwood (DMIT); moved from 179.253.233.220 (blocked) on 2026-11-17
    (std::net::Ipv4Addr::new(179, 253, 244, 3), 2053),
    // Los Angeles · Mesa (DMIT)
    (std::net::Ipv4Addr::new(179, 255, 154, 17), 2053),
];
/// Revision that introduced GET/POST `/bootstrap-pins`.
pub const MIN_SERVICE_REVISION_FOR_BOOTSTRAP_PINS: u16 = 13;
pub const MIN_SERVICE_REVISION_FOR_DIRECT_RUNTIME_RELOAD: u16 = 10;
/// Revision that introduced `/clash/stage-runtime`.
pub const MIN_SERVICE_REVISION_FOR_RUNTIME_STAGING: u16 = 2;
/// Revision that introduced the service-owned macOS PF kill switch.
pub const MIN_SERVICE_REVISION_FOR_MACOS_KILL_SWITCH: u16 = 3;
/// Revision that introduced a non-mutating host PF ownership preflight.
pub const MIN_SERVICE_REVISION_FOR_MACOS_KILL_SWITCH_PREFLIGHT: u16 = 4;
/// Revision that introduced the Windows WFP kill switch, the cross-platform
/// [`KillSwitchConfig`]/[`KillSwitchStatus`] wire types, and the `/kill-switch/*` + `/dns/*`
/// routes.
pub const MIN_SERVICE_REVISION_FOR_WINDOWS_KILL_SWITCH: u16 = 5;
/// Revision that introduced `POST /kill-switch/release`: the owner-gated explicit release that
/// breaks the Protected Offline deadlock (a stop invalidates the session, so a session-gated
/// release could never run after one).
pub const MIN_SERVICE_REVISION_FOR_KILL_SWITCH_RELEASE: u16 = 6;
/// Revision that introduced logical-session verification persistence.
pub const MIN_SERVICE_REVISION_FOR_KILL_SWITCH_VERIFICATION: u16 = 8;
