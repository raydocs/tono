pub mod command;
pub use command::IpcCommand;

pub mod structure;
pub use structure::{
    AuthenticatedRequest, AuthenticatedSessionRequest, BootstrapPins, ClashConfig, CoreConfig,
    DirectRuntimeReloadResult, DnsProtectionStatus, FinalizeDirectRuntimeReloadRequest,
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
    is_protected_startup_replacement_candidate, owner_key,
};

pub mod paths;
mod selective_fail_open;
#[cfg(feature = "standalone")]
pub use paths::prepare_service_install_directory;
pub use paths::{OwnerPaths, ServicePaths, mihomo_ipc_path, service_paths};

#[cfg(feature = "standalone")]
mod atomic_file;
#[cfg(feature = "standalone")]
mod bootstrap_pins;
#[cfg(feature = "standalone")]
mod auth;
#[cfg(feature = "standalone")]
mod boot_session;
#[cfg(feature = "standalone")]
mod desired;
#[cfg(feature = "standalone")]
mod dns;
#[cfg(feature = "standalone")]
mod legacy_cleanup;
#[cfg(feature = "standalone")]
mod logger;
#[cfg(feature = "standalone")]
mod macos_kill_switch;
#[cfg(feature = "standalone")]
mod maintenance;
#[cfg(feature = "standalone")]
mod manager;
#[cfg(all(feature = "standalone", windows))]
mod netmon;
#[cfg(feature = "standalone")]
mod operation;
#[cfg(feature = "standalone")]
mod owner;
#[cfg(feature = "standalone")]
mod process;
#[cfg(feature = "standalone")]
mod proxy;
#[cfg(feature = "standalone")]
mod reconcile;
#[cfg(feature = "standalone")]
pub(crate) mod release;
#[cfg(all(feature = "standalone", windows, not(feature = "test")))]
pub use release::daemon::{
    recover_quarantine as release_service_recover_quarantine, shutdown as release_service_shutdown,
};
#[cfg(all(feature = "standalone", windows, not(feature = "test")))]
pub use release::install::{
    remove as release_service_remove, spawn_ensure_installed as release_service_spawn_install,
};
#[cfg(all(feature = "standalone", windows, not(feature = "test")))]
pub use release::worker::run as release_worker_run;
#[cfg(all(feature = "standalone", windows, not(feature = "test")))]
pub use server::run_release_server_until;
#[cfg(feature = "standalone")]
mod repair;
#[cfg(feature = "standalone")]
mod runtime;
#[cfg(feature = "standalone")]
mod runtime_generation;
#[cfg(feature = "standalone")]
mod selective_layer;
#[cfg(feature = "standalone")]
mod server;
#[cfg(feature = "standalone")]
mod weak_host;
#[cfg(feature = "standalone")]
mod sing_box_direct;
#[cfg(feature = "standalone")]
mod sing_box_fake_ip;
#[cfg(any(feature = "standalone", feature = "client"))]
mod sing_box_runtime;
#[cfg(any(feature = "standalone", feature = "client"))]
mod direct_admission;
#[cfg(any(feature = "standalone", feature = "client"))]
mod direct_policy;
#[cfg(any(feature = "standalone", feature = "client"))]
pub use direct_admission::admit_mihomo_direct_rules;
#[cfg(any(feature = "standalone", feature = "client"))]
pub use sing_box_runtime::admit_owned_runtime as admit_sing_box_runtime;
/// For the App's compiler-compatibility tests: the owned runtime, DIRECT rules bound to the
/// entries a policy document lists. The Service itself always verifies the signature first
/// (`sing_box_direct`); this entry trusts `policy_json` and is never reached from the wire.
#[cfg(any(feature = "standalone", feature = "client"))]
pub fn admit_sing_box_runtime_listed_by(
    text: &str,
    policy_json: &str,
    revision: i64,
) -> Result<(), String> {
    let policy = direct_policy::DirectPolicy::from_json(policy_json, revision)?;
    sing_box_runtime::admit_owned_runtime_bound(
        text,
        direct_admission::DirectBinding::Policy(&policy),
    )
}
#[cfg(feature = "standalone")]
mod state;
#[cfg(feature = "standalone")]
mod status;
#[cfg(all(feature = "standalone", windows))]
pub mod update;
#[cfg(feature = "test")]
mod test_credentials;
#[cfg(all(feature = "standalone", unix))]
mod unix_security;
#[cfg(all(feature = "standalone", windows, not(feature = "test")))]
mod wfp;
#[cfg(feature = "standalone")]
mod wfp_model;
#[cfg(feature = "standalone")]
mod windows_kill_switch;
#[cfg(all(feature = "standalone", windows))]
mod windows_legacy_cleanup;
#[cfg(all(feature = "standalone", windows))]
mod windows_security;

/// The platform's answer to "make this private to the service".
///
/// Two adapters, one name: every caller below asks `platform_security` and none of them repeats
/// the `unix`/`windows` pair that used to sit at each call site.
#[cfg(all(feature = "standalone", unix))]
pub(in crate::core) use unix_security as platform_security;
#[cfg(all(feature = "standalone", windows))]
pub(in crate::core) use windows_security as platform_security;

#[cfg(feature = "standalone")]
pub use desired::{
    ActiveOwnerState, DesiredState, load_active_owner, load_owner_desired_state,
    restore_desired_state,
};
#[cfg(feature = "standalone")]
pub use dns::{
    initialize_status_cache as initialize_protected_dns_status, remove_tono_resolver_rule_within,
    spawn_status_watchdog as spawn_protected_dns_watchdog,
};
#[cfg(feature = "standalone")]
pub use macos_kill_switch::{
    add_restored_kill_switch_tunnel, emergency_disarm_kill_switch, restore_kill_switch,
    spawn_kill_switch_watchdog,
};
#[cfg(feature = "standalone")]
pub use maintenance::cleanup_stale_owner_state;
#[cfg(all(feature = "standalone", feature = "test"))]
pub use manager::{CoreWatchdogTestConfig, set_core_watchdog_config_for_tests};
#[cfg(all(feature = "standalone", windows))]
pub use netmon::{note_power_event, start as start_network_monitor};
#[cfg(feature = "standalone")]
pub use owner::{ServiceOwnerGuard, acquire_service_owner};
#[cfg(feature = "standalone")]
pub use proxy::{apply_proxy, apply_proxy_or_direct, clear_proxy, validate_proxy_config};
#[cfg(feature = "standalone")]
pub use reconcile::reconcile_service_startup;
#[cfg(feature = "standalone")]
pub use repair::{REPAIR_IN_PROGRESS_EXIT_CODE, ServiceRepairGate, acquire_service_repair_gate};
#[cfg(all(feature = "standalone", feature = "test"))]
pub use runtime::write_core_runtime_record_for_tests;
#[cfg(feature = "standalone")]
pub use server::{
    owner_goodbye_requested, run_ipc_server, run_ipc_supervisor_until_shutdown, stop_ipc_server,
};
#[cfg(feature = "standalone")]
pub use state::{service_lifecycle_state, set_service_lifecycle_state};
#[cfg(feature = "test")]
pub use test_credentials::test_owner_credentials;
#[cfg(all(feature = "test", unix))]
pub use test_credentials::test_owner_credentials_for_uid;
#[cfg(feature = "standalone")]
pub use windows_kill_switch::{
    emergency_disarm_windows_kill_switch, emergency_disarm_windows_kill_switch_applying_narrow,
    note_core_replay_finished,
    prepare_for_service_replacement, relock_restored_tunnel, residual_filters_present,
    restore_on_service_start as restore_windows_kill_switch,
    retire_unverified_on_service_start as retire_unverified_windows_kill_switch,
    SCM_STOP_WAIT_HINT, spawn_startup_dns_fallback_if_wanted, spawn_windows_kill_switch_watchdog,
    stop_pending_refresh_due,
};
