//! Optional DIRECT overlay: resolve, reload, prove, lease heartbeat. Not the connect stage owner.

use std::sync::Arc;
use std::time::Duration;
use tauri::AppHandle;
use tono_core::{
    EXIT_GROUP_NAME, CatalogRouting,
    config::{self, RuntimePorts, build_owned_runtime_with_ports},
    node::ValidatedNode,
    sing_box::expected_clash_api_rules,
};
use tono_logging::{Type, logging};
use tono_service_protocol::{
    DirectRuntimeReloadResult, KillSwitchStatus, KillSwitchStatusMode, OwnerSessionProof, ProxyEndpoint,
    ProxyProtocol, RuntimeBundle, ServiceLifecycleState, ServiceStatusSnapshot, StageRuntimeOutcome,
};
use crate::core::service;
use crate::process::AsyncHandler;
use crate::tono::{
    audit::{self, AuditEvent},
    commands, signed_apps,
    state::TonoState,
};
use super::BoxedTask;
use super::cleanup::ensure_fresh;
use super::controller::{
    CONTROLLER_HTTP_TIMEOUT, controller_client, controller_url, lock_kill_switch_with_retries, wait_controller,
};
use super::controller_error_detail;
use super::failure::StageFailure;
use super::probes::verify_tun_data_plane;

/// The WFP model has a hard endpoint budget. The runtime DIRECT plan and its permits must be
/// generated from the same complete set; silently truncating only the permits creates selective
/// blackholes that look like random application hangs.
pub(super) const MAX_DIRECT_ENDPOINTS: usize = 256;

/// Same spellings as `windows_kill_switch`. A non-strict renewal failure releases.
const DIRECT_RENEW_FAILED_PREFIX: &str = "TONO_DIRECT_RENEW_FAILED";
/// Same spelling as the Service. An explicit strict kill switch stays Blocked.
const DIRECT_RENEW_STRICT_BLOCKED_PREFIX: &str = "TONO_DIRECT_RENEW_STRICT_BLOCKED";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DirectRenewalFollowUp {
    /// Open the original network and keep AI-service destinations blocked.
    SelectiveRelease,
    /// The Service already narrowed to Blocked because strict mode is on.
    StrictKeepBlocked,
}

pub(super) fn direct_renewal_follow_up(error: &str) -> DirectRenewalFollowUp {
    if error.contains(DIRECT_RENEW_STRICT_BLOCKED_PREFIX) {
        DirectRenewalFollowUp::StrictKeepBlocked
    } else if error.contains(DIRECT_RENEW_FAILED_PREFIX) {
        DirectRenewalFollowUp::SelectiveRelease
    } else {
        // The Service handler never ran. Still release; do not cut the network.
        DirectRenewalFollowUp::SelectiveRelease
    }
}

/// A renewal that reached no Service verdict is retried on later ticks until this long after the
/// last granted one was sent. The Service committed that renewal no earlier than its send, so its
/// 60 s committed lease outlasts this window; the grace only stops one short IPC blip (a busy
/// pipe, a transient transport error) releasing protection while the Service still holds the
/// lease. It does not carry a session across a Service restart, which loses the in-memory lease,
/// or cover a renewal queued behind a long WFP operation, which gets no verdict only after its
/// own IPC timeout, past this window.
pub(super) const DIRECT_RENEWAL_AMBIGUITY_GRACE: Duration = Duration::from_secs(40);

/// When this heartbeat's last granted renewal was sent. Counting from its reply instead would
/// stretch the grace by however long a slow reply took, past the Service's lease.
#[derive(Debug, Default)]
pub(super) struct DirectRenewalGrace {
    last_granted_sent: Option<tokio::time::Instant>,
}

impl DirectRenewalGrace {
    /// Run one renewal, remembering when it was sent if the Service granted it.
    pub(super) async fn renew<T, E>(&mut self, renewal: impl std::future::Future<Output = Result<T, E>>) -> Result<T, E> {
        let sent = tokio::time::Instant::now();
        let result = renewal.await;
        if result.is_ok() {
            self.last_granted_sent = Some(sent);
        }
        result
    }

    /// Whether a failed renewal waits for the next tick instead of acting now. Only a renewal with
    /// no Service verdict qualifies, and only once this heartbeat had one granted: a rejection, a
    /// proof that does not match, or a first renewal without a verdict acts at once.
    pub(super) fn retries(&self, ambiguous: bool) -> bool {
        ambiguous
            && self
                .last_granted_sent
                .is_some_and(|sent| sent.elapsed() < DIRECT_RENEWAL_AMBIGUITY_GRACE)
    }
}

pub(super) async fn spawn_direct_lease_heartbeat(state: &Arc<TonoState>, generation: u64, heartbeat: DirectLeaseHeartbeat) {
    let task_state = Arc::clone(state);
    let handle = AsyncHandler::spawn(move || {
        Box::pin(direct_lease_heartbeat_loop(task_state, generation, heartbeat)) as BoxedTask
    });
    let mut inner = state.lock().await;
    if inner.connect_generation != generation || !inner.fsm.status().is_connected {
        handle.abort();
        return;
    }
    inner.tasks.abort_direct_lease_heartbeat();
    inner.tasks.direct_lease_heartbeat = Some(handle);
}

pub(super) async fn direct_lease_heartbeat_loop(state: Arc<TonoState>, generation: u64, heartbeat: DirectLeaseHeartbeat) {
    let mut interval = tokio::time::interval(DIRECT_LEASE_HEARTBEAT_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut grace = DirectRenewalGrace::default();
    loop {
        // Tokio's first tick is immediate, closing the finalize-to-monitor handoff window.
        interval.tick().await;
        // The session this heartbeat belongs to; its selective release names it.
        let release_generation = {
            let inner = state.lock().await;
            if inner.connect_generation != generation || !inner.fsm.status().is_connected {
                return;
            }
            if !direct_lease_policy_is_current(inner.traffic_policy.as_ref(), &heartbeat.policy) {
                return;
            }
            inner.release_ticket.generation
        };
        let renewal = grace
            .renew(async {
                match service::tono_renew_direct_runtime_reload(
                    &heartbeat.session,
                    heartbeat.reload_id,
                    &heartbeat.endpoint_digest,
                )
                .await
                {
                    Ok(result) => validate_direct_reload_result(
                        &result,
                        &heartbeat.session,
                        Some(heartbeat.reload_id),
                        &heartbeat.endpoint_digest,
                    )
                    .map(|_| ())
                    .map_err(|error| (false, error)),
                    Err(error) => Err((error.is::<service::DirectRenewalAmbiguous>(), format!("{error:#}"))),
                }
            })
            .await;
        if let Err((ambiguous, error)) = renewal {
            let raw = format!("{error:#}");
            let follow_up = direct_renewal_follow_up(&raw);
            let redacted = audit::redact(&raw);
            state.audit().log(AuditEvent::HealthProbeFail {
                probe: "directLeaseHeartbeat",
                error: redacted.clone(),
            });
            // Read after the call returned, so time spent waiting on the Service counts.
            if grace.retries(ambiguous) {
                logging!(
                    warn,
                    Type::Service,
                    "Tono: DIRECT lease renewal reached no Service verdict; retrying on the next heartbeat: {redacted}"
                );
                continue;
            }
            // Do not reconnect from inside the heartbeat task: a successful fresh attempt would
            // replace this task and abort its own caller mid-commit. Do not restrict to Blocked.
            // A non-strict failure releases the original network and keeps AI destinations blocked.
            match follow_up {
                DirectRenewalFollowUp::StrictKeepBlocked => {
                    logging!(
                        error,
                        Type::Service,
                        "Tono: authenticated DIRECT lease renewal failed; explicit strict kill switch kept traffic Blocked: {redacted}"
                    );
                }
                DirectRenewalFollowUp::SelectiveRelease => {
                    logging!(
                        error,
                        Type::Service,
                        "Tono: authenticated DIRECT lease renewal failed; releasing general traffic and keeping AI-service destinations blocked: {redacted}"
                    );
                    match service::tono_release_kill_switch_applying_narrow(
                        service::teardown_release_generation(release_generation).await,
                    )
                    .await
                    {
                        Ok(status) => {
                            logging!(
                                warn,
                                Type::Service,
                                "Tono: DIRECT renewal failure released general traffic (wanted={}, live={}); AI-service destinations stay blocked",
                                status.wanted,
                                status.live
                            );
                        }
                        Err(release_error) => {
                            logging!(
                                error,
                                Type::Service,
                                "Tono: DIRECT renewal failure could not release general traffic; protection stays as the Service left it: {}",
                                audit::redact(&format!("{release_error:#}"))
                            );
                        }
                    }
                }
            }
            return;
        }
    }
}

// ---- WeChat-DIRECT cloud policy (Build 28) ----

/// Product priority: **Claude first**. Hard invariants any optional DIRECT path must preserve:
/// 1. Claude / Anthropic traffic always egresses via `Tono-Exit` (US/JP node), never via
///    `Tono-China-Direct` / the physical China path.
/// 2. System DNS / DoH for non-pinned names always uses `#Tono-Exit` (`1.1.1.1` / `8.8.8.8`
///    through the tunnel) — Claude must never resolve on a mainland recursive resolver.
/// 3. Health failure (WFP / protected DNS / core / data-plane) stays fail-closed: block and
///    reconnect; never fall open to the real NIC for Claude.
///
/// Release gate for the rev-10 fail-closed hot-reload path below. Enabled since 0.0.24: the
/// generation-mismatch defect that made `applyingCloudPolicy` fail deterministically is fixed in
/// `prove_service_reload_mode` (the desired-state proof binds the owner session generation, not
/// the unrelated per-owner write counter). On-device packet capture still gates any further
/// widening of the DIRECT set.
pub(super) const WINDOWS_OPTIONAL_DIRECT_ENABLED: bool = true;

/// The reviewed process ports `tono_core::sing_box::build_runtime` accepts. Not widened here:
/// a plan for sing-box keeps only its ports inside this set (#1247).
const SING_BOX_REVIEWED_DIRECT_PORTS: [u16; 4] = [80, 443, 8080, 8443];

/// Maximum resolved addresses kept per policy domain (Mac parity).
pub(super) const MAX_ADDRESSES_PER_DOMAIN: usize = 8;

/// A cloud policy can currently carry dozens of names. Launching all DoH
/// lookups at once overloaded otherwise healthy distant Reality exits on
/// real mainland-like links, so keep a small, deterministic in-flight cap.
pub(super) const CLOUD_DNS_QUERY_CONCURRENCY: usize = 8;

/// One transient controller/DoH failure must not tear down a protected
/// connection. Permanent controller errors still fail immediately.
pub(super) const CLOUD_DNS_QUERY_ATTEMPTS: u32 = 2;

pub(super) const CLOUD_DNS_QUERY_RETRY_DELAY: Duration = Duration::from_millis(200);

/// Both WeChat and web-domain sets share this one deadline. The enclosing
/// connect transaction remains the final fail-closed ceiling.
pub(super) const CLOUD_POLICY_RESOLUTION_TIMEOUT: Duration = Duration::from_secs(20);

pub(super) const DIRECT_CONFIG_RELOAD_ATTEMPTS: u32 = 2;

pub(super) const DIRECT_CONFIG_RELOAD_RETRY_DELAY: Duration = Duration::from_millis(350);

pub(super) const DIRECT_CONFIG_RELOAD_TIMEOUT: Duration = Duration::from_secs(60);

async fn mark_direct_reload_in_flight(state: &Arc<TonoState>, generation: u64) {
    let mut inner = state.lock().await;
    if inner.connect_generation != generation {
        return;
    }
    inner.direct_reload_until = Some((generation, std::time::Instant::now() + DIRECT_CONFIG_RELOAD_TIMEOUT));
}

async fn clear_direct_reload_in_flight(state: &Arc<TonoState>, generation: u64) {
    let mut inner = state.lock().await;
    if inner.connect_generation != generation {
        return;
    }
    inner.direct_reload_until = None;
}

/// #1228: the commit proof saw the replacement Core. Make it the monitor's baseline while the
/// owned-reload marker is still set, so the expected identity change never reads as a crash.
async fn adopt_replaced_core_baseline(state: &Arc<TonoState>, generation: u64, pid: u32, restart_count: u32) {
    let mut inner = state.lock().await;
    if inner.connect_generation != generation {
        return;
    }
    inner.last_core_pid = Some(pid);
    inner.last_restart_count = Some(restart_count);
}

/// Must stay comfortably below the Service's 60-second committed lease. A dedicated task keeps
/// renewal independent of the health monitor's potentially slow public data-plane probes.
pub(super) const DIRECT_LEASE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub(super) struct CapturedTrafficPolicy {
    pub(super) revision: i64,
    pub(super) digest: String,
    pub(super) document: tono_core::policy::TonoTrafficPolicy,
}

/// The signed response the captured policy was read from, for the Service to verify (#1280).
/// Only the exact response the document came from qualifies: same revision, same digest, and a
/// signature present. Anything else sends no overlay rather than a policy the Service would
/// have to take on trust.
pub(super) fn signed_policy_for(
    response: Option<&tono_core::policy::TonoTrafficPolicyResponse>,
    policy: &CapturedTrafficPolicy,
) -> Option<tono_service_protocol::SignedTrafficPolicy> {
    let response = response?;
    let signature = response.signature.as_deref().filter(|signature| !signature.is_empty())?;
    (response.revision == policy.revision && response.sha256 == policy.digest).then(|| {
        tono_service_protocol::SignedTrafficPolicy {
            revision: response.revision,
            json: response.json.clone(),
            signature: signature.to_owned(),
        }
    })
}

impl CapturedTrafficPolicy {
    /// Whether the document carries any DIRECT-targetable content — the same
    /// emptiness test `apply_cloud_policy` applies before staging the overlay,
    /// and the condition a physical-interface snapshot is captured for.
    pub(super) fn has_direct_content(&self) -> bool {
        !self.document.domains.is_empty()
            || !self.document.media_endpoints.is_empty()
            || !self.document.web_domains.is_empty()
            || !self.document.direct_suffixes.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ServiceCoreIdentity {
    pub(super) pid: u32,
    pub(super) generation: u32,
}

/// Exact proof retained only for the Connected lifetime. The owner-session token is memory-only,
/// and this type deliberately has no `Debug` implementation.
#[derive(Clone)]
pub(super) struct DirectLeaseHeartbeat {
    session: OwnerSessionProof,
    reload_id: u64,
    endpoint_digest: String,
    policy: tono_core::policy::TonoTrafficPolicy,
}

pub(super) fn direct_lease_policy_is_current(
    current: Option<&tono_core::policy::TonoTrafficPolicy>,
    committed: &tono_core::policy::TonoTrafficPolicy,
) -> bool {
    // Revision-only republishes change the signed JSON digest without changing routes.
    // Keep renewing unless validated behavior changed, matching policy_sync's reconnect decision.
    current == Some(committed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ControllerDirectRuleProof {
    pub(super) proxy: String,
    pub(super) payload: String,
}

/// Mihomo v1.19.29 `/rules` AND child type for `PROCESS-PATH-REGEX`.
///
/// The packaged sidecar's `/rules` payload uses `RuleType.String()`. The
/// captured PROCESS-NAME rows are `(ProcessName,…)`; this is the same table's
/// `ProcessPathRegex` entry, not a guessed alias.
pub(super) const MIHOMO_PROCESS_PATH_REGEX_TYPE: &str = "ProcessPathRegex";

/// Exact v1.19.29 `/rules` serialization for the trusted `DirectPlan` handed to the runtime
/// builder. Mihomo preserves top-level rule order and one API row per AND rule; `no-resolve` is an
/// internal child option and intentionally does not appear in `Payload()`.
pub(super) fn expected_controller_direct_rules(plan: &tono_core::config::DirectPlan) -> Vec<ControllerDirectRuleProof> {
    let mut expected = Vec::new();
    // Pinned per resolved endpoint, then process-scoped and bounded to the reviewed ports —
    // mirroring `runtime_value` exactly. A rule the runtime carries and this proof does not
    // expect fails the graph check and the connect with it, so the two must move together.
    for (host, address, port) in &plan.tcp_wechat_rules {
        expected.push(ControllerDirectRuleProof {
            proxy: config::DIRECT_GROUP_NAME.to_owned(),
            payload: format!(
                "((Network,tcp) && (DstPort,{port}) && (Domain,{}) && (IPCIDR,{address}/32))",
                host.to_ascii_lowercase()
            ),
        });
    }
    if !plan.tcp_wechat_rules.is_empty() {
        for port in &plan.reviewed_direct_ports {
            // Path regexes only: a `PROCESS-NAME` rule matches any binary with that filename,
            // which is not an identity worth pairing with an address-free port permit. See the
            // emitting side in tono-core/src/config.rs.
            for regex in &plan.wechat_process_path_regexes {
                expected.push(ControllerDirectRuleProof {
                    proxy: config::DIRECT_GROUP_NAME.to_owned(),
                    payload: format!(
                        "((Network,tcp) && (DstPort,{port}) && ({MIHOMO_PROCESS_PATH_REGEX_TYPE},{regex}))"
                    ),
                });
            }
        }
    }
    for (address, port) in &plan.udp_wechat_rules {
        for process in tono_core::config::REVIEWED_DIRECT_PROCESS_NAMES {
            expected.push(ControllerDirectRuleProof {
                proxy: config::DIRECT_GROUP_NAME.to_owned(),
                payload: format!(
                    "((Network,udp) && (DstPort,{port}) && (IPCIDR,{address}/32) && (ProcessName,{process}))"
                ),
            });
        }
        for regex in &plan.wechat_process_path_regexes {
            expected.push(ControllerDirectRuleProof {
                proxy: config::DIRECT_GROUP_NAME.to_owned(),
                payload: format!(
                    "((Network,udp) && (DstPort,{port}) && (IPCIDR,{address}/32) && ({MIHOMO_PROCESS_PATH_REGEX_TYPE},{regex}))"
                ),
            });
        }
    }
    for (host, address, port) in &plan.tcp_web_rules {
        expected.push(ControllerDirectRuleProof {
            proxy: config::WEB_DIRECT_GROUP_NAME.to_owned(),
            payload: format!(
                "((Network,tcp) && (DstPort,{port}) && (Domain,{}) && (IPCIDR,{address}/32))",
                host.to_ascii_lowercase()
            ),
        });
    }
    // Address-free web suffixes are emitted only when the signed native-app
    // path permit is present; that is the WFP port boundary they share.
    if !plan.tcp_wechat_rules.is_empty() && !plan.wechat_process_path_regexes.is_empty() {
        for (suffix, port) in &plan.web_suffix_rules {
            if !tono_core::config::is_address_free_web_suffix(suffix) {
                continue;
            }
            expected.push(ControllerDirectRuleProof {
                proxy: config::WEB_DIRECT_GROUP_NAME.to_owned(),
                payload: format!(
                    "((Network,tcp) && (DstPort,{port}) && (DomainSuffix,{suffix}))"
                ),
            });
        }
    }
    expected
}

pub(super) struct PendingDirectCommit {
    /// Held from the final policy snapshot check through exact endpoint commit, preventing a
    /// policy sync from revoking/replacing the set underneath this transaction.
    _policy_guard: tokio::sync::OwnedRwLockReadGuard<()>,
    policy: CapturedTrafficPolicy,
    selected_node: String,
    session: OwnerSessionProof,
    reload_id: u64,
    endpoints: Vec<ProxyEndpoint>,
    /// Declared to the Service so it renders the reviewed-port permit for exactly the ports
    /// this plan emitted process-scoped rules on — empty when it emitted none.
    reviewed_direct_ports: Vec<u16>,
    endpoint_digest: String,
    core_identity: ServiceCoreIdentity,
    controller_secret: String,
    controller_port: u16,
    expected_controller_rules: Vec<ControllerDirectRuleProof>,
    direct_interface: String,
    require_wechat_direct: bool,
    require_web_direct: bool,
    claude_home: bool,
    wechat_tcp: usize,
    web_tcp: usize,
    udp: usize,
    wechat_process_path_regexes: Vec<String>,
    /// sing-box already installed the Committed permits. Do not open the mihomo bracket.
    permits_already_committed: bool,
}

/// The applyingCloudPolicy stage. Discovery is optional and occurs while the proven full-tunnel
/// runtime remains untouched. Once the Service's begin operation retracts the TUN/DIRECT grants,
/// every later failure is fail-closed: no second StartClash and no fallback-to-restart path exist.
/// The returned commit keeps the policy read guard and exact endpoints until DNS plus the existing
/// post-lock barrier pass; only then may WFP install the physical-interface permits.
pub(super) fn spawn_optional_direct_after_connected(
    state: &Arc<TonoState>,
    app: &AppHandle,
    node: ValidatedNode,
    nodes: Vec<ValidatedNode>,
    home_node: Option<ValidatedNode>,
    home_socks5: Option<tono_core::CatalogHomeSocks5>,
    home_tunnel: Option<tono_core::CatalogHomeTunnel>,
    secret: String,
    controller_port: u16,
    mixed_port: u16,
    generation: u64,
    traffic_policy: Option<CapturedTrafficPolicy>,
    physical_interface: Option<String>,
    service_session: OwnerSessionProof,
) {
    let state = Arc::clone(state);
    let app = app.clone();
    AsyncHandler::spawn(move || async move {
        if state.lock().await.connect_generation != generation {
            return;
        }
        let committed_interface = physical_interface.clone();
        let pending = match apply_cloud_policy(
            &state,
            &node,
            &nodes,
            home_node.as_ref(),
            home_socks5.as_ref(),
            home_tunnel.as_ref(),
            generation,
            &secret,
            controller_port,
            mixed_port,
            traffic_policy,
            physical_interface,
            &service_session,
        )
        .await
        {
            Ok(pending) => pending,
            Err(error) => {
                clear_direct_reload_in_flight(&state, generation).await;
                logging!(
                    warn,
                    Type::Service,
                    "Tono: optional DIRECT after Connected skipped: {error:?}"
                );
                return;
            }
        };
        let Some(pending) = pending else {
            clear_direct_reload_in_flight(&state, generation).await;
            return;
        };
        if pending.permits_already_committed {
            let heartbeat = DirectLeaseHeartbeat {
                session: pending.session.clone(),
                reload_id: pending.reload_id,
                endpoint_digest: pending.endpoint_digest.clone(),
                policy: pending.policy.document.clone(),
            };
            clear_direct_reload_in_flight(&state, generation).await;
            let wechat_paths = pending.wechat_process_path_regexes.clone();
            let mut inner = state.lock().await;
            if inner.connect_generation != generation || !inner.fsm.status().is_connected {
                return;
            }
            inner.applied_wechat_path_regexes = Some(wechat_paths);
            inner.optional_direct_active = true;
            inner.applied_direct_interface = committed_interface;
            inner.optional_direct_skip = None;
            commands::emit_status(&app, &commands::status_of(&inner));
            drop(inner);
            spawn_direct_lease_heartbeat(&state, generation, heartbeat).await;
            return;
        }
        // Reload already mutated the runtime. Even a stale generation must pass through the
        // detached commit/reconciliation owner, which retracts only the captured Service session.
        let wechat_paths = pending.wechat_process_path_regexes.clone();
        match commit_direct_policy_cancellation_safe(&state, generation, pending).await {
            Ok((status, heartbeat)) => {
                clear_direct_reload_in_flight(&state, generation).await;
                let mut inner = state.lock().await;
                if inner.connect_generation != generation || !inner.fsm.status().is_connected {
                    return;
                }
                inner.kill_switch = Some(status);
                inner.applied_wechat_path_regexes = Some(wechat_paths);
                inner.optional_direct_active = true;
                inner.applied_direct_interface = committed_interface;
                inner.optional_direct_skip = None;
                commands::emit_status(&app, &commands::status_of(&inner));
                drop(inner);
                spawn_direct_lease_heartbeat(&state, generation, heartbeat).await;
            }
            Err(error) => {
                clear_direct_reload_in_flight(&state, generation).await;
                logging!(
                    warn,
                    Type::Service,
                    "Tono: optional DIRECT commit failed; Service reconciliation leaves traffic Blocked, not on a full tunnel: {error:?}"
                );
            }
        }
    });
}

pub(super) async fn apply_cloud_policy(
    state: &Arc<TonoState>,
    node: &ValidatedNode,
    nodes: &[ValidatedNode],
    home_node: Option<&ValidatedNode>,
    home_socks5: Option<&tono_core::CatalogHomeSocks5>,
    home_tunnel: Option<&tono_core::CatalogHomeTunnel>,
    generation: u64,
    original_secret: &str,
    controller_port: u16,
    mixed_port: u16,
    policy: Option<CapturedTrafficPolicy>,
    physical_interface: Option<String>,
    service_session: &OwnerSessionProof,
) -> Result<Option<PendingDirectCommit>, StageFailure> {
    let Some(policy) = policy else {
        return Ok(None);
    };
    if policy.document.domains.is_empty()
        && policy.document.media_endpoints.is_empty()
        && policy.document.web_domains.is_empty()
        && policy.document.direct_suffixes.is_empty()
        && policy.document.tcp_endpoints.is_empty()
        && policy.document.tcp_direct_addresses.is_empty()
    {
        return Ok(None);
    }
    let sing_box = state.lock().await.sing_box_core;
    if sing_box && !sing_box_direct_service_ready().await {
        // A revision-18 Service has no process-replace route. PUT /configs does
        // not apply, and the mihomo bracket would leave traffic Blocked.
        skip_optional_direct_policy(
            state,
            generation,
            "sing-box keeps the proven full tunnel; this Service cannot replace the process".to_string(),
        )
        .await;
        return Ok(None);
    }
    if !WINDOWS_OPTIONAL_DIRECT_ENABLED {
        skip_optional_direct_policy(
            state,
            generation,
            "optional Windows DIRECT policy is disabled; retaining the proven full-tunnel runtime".to_string(),
        )
        .await;
        return Ok(None);
    }

    let Some(interface) = physical_interface else {
        skip_optional_direct_policy(
            state,
            generation,
            "cloud DIRECT policy has no pre-TUN physical interface snapshot".to_string(),
        ).await;
        return Ok(None);
    };

    // Resolve through a small bounded pool. WeChat and web sets run in
    // sequence so their separate batches cannot double the global cap.
    // Signed-app discovery is local and independent of controller DNS, so
    // it overlaps the resolution budget instead of adding a serial wait.
    let wechat_path_regexes = tokio::task::spawn_blocking(
        signed_apps::discover_signed_reviewed_direct_path_regexes,
    );
    let resolution = tokio::time::timeout(CLOUD_POLICY_RESOLUTION_TIMEOUT, async {
        let wechat = resolve_direct_domains(original_secret, controller_port, &policy.document.domains, node).await?;
        let web = resolve_direct_domains(original_secret, controller_port, &policy.document.web_domains, node).await?;
        Ok::<_, String>((wechat, web))
    })
    .await
    .map_err(|_| {
        format!(
            "cloud DIRECT DNS resolution exceeded {}s",
            CLOUD_POLICY_RESOLUTION_TIMEOUT.as_secs()
        )
    })
    .and_then(|result| result);
    let (wechat_pins, web_pins) = match classify_optional_direct_resolution(resolution) {
        OptionalDirectResolution::Ready(pins) => pins,
        OptionalDirectResolution::Skip(reason) => {
            skip_optional_direct_policy(state, generation, reason).await;
            return Ok(None);
        }
    };
    let wechat_path_regexes = wechat_path_regexes.await.unwrap_or_default();
    let policy_trusted = {
        let inner = state.lock().await;
        signed_policy_for(inner.traffic_policy_response.as_ref(), &policy).is_some_and(|signed| {
            tono_core::policy_signature::verdict(&signed.json, Some(&signed.signature))
                == tono_core::policy_signature::SignatureVerdict::Trusted
        })
    };
    let (tcp_endpoints, tcp_direct_addresses) =
        if sing_box && sing_box_direct_tcp_endpoints_ready().await {
            (
                policy.document.tcp_endpoints.as_slice(),
                policy.document.tcp_direct_addresses.as_slice(),
            )
        } else {
            (&[][..], &[][..])
        };
    let (plan, direct_endpoints) = match build_direct_plan_with_signed_tcp(
        interface,
        &wechat_pins,
        &web_pins,
        &policy.document.media_endpoints,
        &policy.document.direct_suffixes,
        tcp_endpoints,
        tcp_direct_addresses,
        node,
        wechat_path_regexes,
        sing_box && policy_trusted,
    ) {
        Ok(plan) => plan,
        Err(reason) => {
            skip_optional_direct_policy(state, generation, reason).await;
            return Ok(None);
        }
    };
    if plan.hosts.is_empty()
        && plan.tcp_wechat_rules.is_empty()
        && plan.tcp_web_rules.is_empty()
        && plan.web_suffix_rules.is_empty()
        && plan.udp_wechat_rules.is_empty()
        && plan.tcp_direct_endpoints.is_empty()
        && plan.tcp_direct_addresses.is_empty()
    {
        return Ok(None);
    }
    // Declared to the Service exactly when `runtime_value` emits process-scoped rules, and with
    // the same condition it uses. A pin existing is not the same as process routing existing:
    // `direct_endpoints` is the union of the WeChat, web and media pins and the Service cannot
    // tell them apart, so left to infer it would widen the boundary for a web-only or
    // media-only policy that routes nothing there.
    let reviewed_direct_ports = if plan.tcp_wechat_rules.is_empty()
        || plan.wechat_process_path_regexes.is_empty()
    {
        Vec::new()
    } else {
        plan.reviewed_direct_ports.clone()
    };
    let direct_interface = plan.physical_interface.clone();
    if sing_box {
        return replace_sing_box_for_direct(
            state,
            node,
            nodes,
            home_node,
            home_socks5,
            home_tunnel,
            generation,
            original_secret,
            controller_port,
            mixed_port,
            &policy,
            service_session,
            &plan,
            direct_endpoints,
            reviewed_direct_ports,
            direct_interface,
        )
        .await;
    }

    let expected_controller_rules = expected_controller_direct_rules(&plan);
    // A suffix-only plan emits no rules without native-app pins. Opening the reload bracket
    // for an empty graph would retract the healthy TUN permit and then fail controller read-back.
    if expected_controller_rules.is_empty() {
        return Ok(None);
    }

    if home_tunnel.is_some() {
        skip_optional_direct_policy(
            state,
            generation,
            "optional Mihomo DIRECT reload refused while node-side residential routing is active".to_string(),
        )
        .await;
        return Ok(None);
    }

    // Build the staged bundle before the irreversible bracket. The controller secret and ports
    // stay byte-identical: this is an in-place reload, not a replacement Core generation.
    ensure_fresh(state, generation).await?;
    let runtime = match build_owned_runtime_with_ports(
        nodes,
        &node.name,
        original_secret,
        Some(&plan),
        home_node.map(|home| home.name.as_str()),
        home_socks5,
        RuntimePorts {
            mixed_port,
            controller_port,
        },
    ) {
        Ok(runtime) => runtime,
        Err(error) => {
            // The full-tunnel runtime is already proven. A bad optional overlay
            // must not tear that tunnel down.
            skip_optional_direct_policy(
                state,
                generation,
                format!("optional DIRECT runtime could not be built: {error}"),
            ).await;
            return Ok(None);
        }
    };
    ensure_fresh(state, generation).await?;
    let core_path = match service::tono_core_binary_path().await {
        Ok(path) => path,
        Err(error) => {
            skip_optional_direct_policy(
                state,
                generation,
                format!("optional DIRECT staging could not resolve the core path: {error}"),
            ).await;
            return Ok(None);
        }
    };
    let bundle = RuntimeBundle {
        yaml: runtime.yaml().to_string(),
        assets: Vec::new(),
        remote_providers: Vec::new(),
        core_path: core_path.to_string_lossy().into_owned(),
    };
    let endpoint_digest = match tono_service_protocol::direct_endpoint_digest(&direct_endpoints) {
        Ok(digest) => digest,
        Err(error) => {
            skip_optional_direct_policy(
                state,
                generation,
                format!("optional DIRECT endpoint digest could not be calculated: {error}"),
            ).await;
            return Ok(None);
        }
    };

    // Serialize the final snapshot check against policy sync, then retain the owned read guard in
    // `PendingDirectCommit` until exact endpoint commit finishes.
    let policy_guard = state.begin_policy_activation().await;
    if !direct_context_is_current(state, generation, &node.name, &policy).await {
        drop(policy_guard);
        skip_optional_direct_policy(
            state,
            generation,
            "cloud DIRECT policy changed before activation; retaining the full-tunnel runtime".to_owned(),
        )
        .await;
        return Ok(None);
    }
    let active_session = service::active_direct_runtime_reload_session().map_err(StageFailure::error)?;
    if active_session != *service_session {
        return Err(StageFailure::error(
            "service owner session changed before DIRECT runtime reload",
        ));
    }

    activate_direct_runtime_cancellation_safe(
        state,
        generation,
        node.name.clone(),
        policy,
        policy_guard,
        service_session.clone(),
        bundle,
        direct_endpoints,
        endpoint_digest,
        original_secret.to_owned(),
        controller_port,
        expected_controller_rules,
        reviewed_direct_ports,
        direct_interface,
        !plan.tcp_wechat_rules.is_empty() || !plan.udp_wechat_rules.is_empty(),
        // Suffix routes share the signed native-app WFP port permit; without
        // that permit they remain accepted policy but are intentionally
        // tunnelled.
        !plan.tcp_web_rules.is_empty()
            || (!plan.tcp_wechat_rules.is_empty()
                && !plan.wechat_process_path_regexes.is_empty()
                && plan
                    .web_suffix_rules
                    .iter()
                    .any(|(suffix, _)| tono_core::config::is_address_free_web_suffix(suffix))),
        home_node.is_some() || home_socks5.is_some() || home_tunnel.is_some(),
        plan.tcp_wechat_rules.len(),
        plan.tcp_web_rules.len(),
        plan.udp_wechat_rules.len(),
        plan.wechat_process_path_regexes.clone(),
    )
    .await
}

pub(super) async fn direct_context_is_current(
    state: &Arc<TonoState>,
    generation: u64,
    selected_node: &str,
    policy: &CapturedTrafficPolicy,
) -> bool {
    let inner = state.lock().await;
    inner.connect_generation == generation
        && inner.selected_node.as_deref() == Some(selected_node)
        && inner.policy_tracker.current_revision() == policy.revision
        && inner.policy_tracker.current_digest() == Some(policy.digest.as_str())
        && inner.traffic_policy.as_ref() == Some(&policy.document)
}

pub(super) fn validate_direct_reload_result(
    result: &tono_service_protocol::DirectRuntimeReloadResult,
    session: &OwnerSessionProof,
    expected_reload_id: Option<u64>,
    expected_digest: &str,
) -> Result<u64, String> {
    if result.owner_generation != session.generation {
        return Err(format!(
            "DIRECT commit proof belongs to Service generation {}, expected {}",
            result.owner_generation, session.generation
        ));
    }
    if result.reload_id == 0 {
        return Err("DIRECT commit proof omitted its Service reload identity".to_owned());
    }
    if let Some(expected) = expected_reload_id
        && result.reload_id != expected
    {
        return Err(format!(
            "DIRECT commit proof belongs to reload {}, expected {}",
            result.reload_id, expected
        ));
    }
    if result.endpoint_digest != expected_digest {
        return Err("DIRECT commit proof endpoint digest did not match the requested set".to_owned());
    }
    Ok(result.reload_id)
}

pub(super) fn prove_service_reload_mode(
    snapshot: &ServiceStatusSnapshot,
    session: &OwnerSessionProof,
    expected_mode: KillSwitchStatusMode,
) -> Result<(ServiceCoreIdentity, KillSwitchStatus), String> {
    if snapshot.active_operation.is_some() {
        return Err("Tono Service still reports an active lifecycle mutation".to_owned());
    }
    if !snapshot.is_active || snapshot.active_generation != Some(session.generation) {
        return Err(format!(
            "Tono Service active generation {:?} did not match the captured DIRECT session {}",
            snapshot.active_generation, session.generation
        ));
    }
    // `desired_generation` is the per-owner desired-state *write* counter: the Service bumps it
    // on every persist (start, stop, writer update — `update_owner_desired_state`), so after the
    // first release it permanently runs ahead of the owner *session* generation this proof
    // carries. The session binding is the `active_generation` check above; the desired-state
    // proof is the persisted value itself — this owner's file must say the Core should be
    // running and must have been readable. Comparing the two counters rejected every settled
    // runtime on any machine that had ever disconnected once.
    if snapshot.service_state != ServiceLifecycleState::Running
        || !snapshot.desired_core_should_be_running
        || snapshot.desired_state_unknown
    {
        return Err(format!(
            "Tono Service/Core lifecycle is not settled (state={:?}, desired={}, desired_generation={}, unknown={})",
            snapshot.service_state,
            snapshot.desired_core_should_be_running,
            snapshot.desired_generation,
            snapshot.desired_state_unknown
        ));
    }
    let pid = snapshot
        .core_pid
        .ok_or_else(|| "Tono Service has no running Core for DIRECT reload".to_owned())?;
    let kill_switch = snapshot
        .kill_switch
        .clone()
        .ok_or_else(|| "Tono Service omitted the Windows kill-switch snapshot".to_owned())?;
    let tunnel_expected = expected_mode == KillSwitchStatusMode::Locked;
    if !kill_switch.wanted
        || !kill_switch.live
        || kill_switch.mode != expected_mode
        || kill_switch.tunnel_permit_rendered != tunnel_expected
        || kill_switch.last_error.is_some()
    {
        return Err(format!(
            "DIRECT reload WFP proof failed (wanted={}, live={}, mode={:?}, tunnel={}, error={})",
            kill_switch.wanted,
            kill_switch.live,
            kill_switch.mode,
            kill_switch.tunnel_permit_rendered,
            kill_switch.last_error.is_some()
        ));
    }
    Ok((
        ServiceCoreIdentity {
            pid,
            generation: snapshot.core_generation,
        },
        kill_switch,
    ))
}

pub(super) fn prove_service_endpoint_digest(status: &KillSwitchStatus, expected_digest: &str) -> Result<(), String> {
    let observed = &status.direct_endpoint_digest;
    if observed.len() != 64
        || !observed
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err("Service returned an invalid DIRECT endpoint digest".to_owned());
    }
    if observed != expected_digest {
        return Err("Service WFP snapshot did not contain the expected exact DIRECT set".to_owned());
    }
    Ok(())
}

pub(super) async fn controller_json(
    client: &reqwest::Client,
    secret: &str,
    controller_port: u16,
    path: &str,
) -> Result<serde_json::Value, String> {
    let response = client
        .get(controller_url(controller_port, path))
        .bearer_auth(secret)
        .send()
        .await
        .map_err(|error| format!("controller {path} request failed: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        let detail = response
            .text()
            .await
            .ok()
            .and_then(|body| controller_error_detail(&body));
        return Err(match detail {
            Some(detail) => format!("controller {path} answered {status}: {detail}"),
            None => format!("controller {path} answered {status}"),
        });
    }
    response
        .json()
        .await
        .map_err(|error| format!("controller {path} returned invalid JSON: {error}"))
}

/// Controller waits may end when this connection is retired, while their detached owner still
/// retracts the captured Service session before dropping lifecycle admission. Never wrap a
/// mutating Service IPC here: its completion must remain owned through reconciliation.
async fn wait_direct_controller<T>(
    cancellation: &tokio_util::sync::CancellationToken,
    future: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, StageFailure> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(StageFailure::Stale),
        result = future => result.map_err(StageFailure::error),
    }
}

pub(super) async fn reload_controller_config(secret: &str, controller_port: u16, config_path: &str) -> Result<(), String> {
    let client = controller_client(DIRECT_CONFIG_RELOAD_TIMEOUT)?;
    let mut last = String::from("no response");
    for attempt in 1..=DIRECT_CONFIG_RELOAD_ATTEMPTS {
        match client
            .put(controller_url(controller_port, "/configs"))
            .bearer_auth(secret)
            .query(&[("force", true)])
            .json(&serde_json::json!({ "path": config_path }))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => return Ok(()),
            Ok(response) => {
                let status = response.status();
                let detail = response
                    .text()
                    .await
                    .ok()
                    .and_then(|body| controller_error_detail(&body));
                last = match detail {
                    Some(detail) => format!("config reload answered {status}: {detail}"),
                    None => format!("config reload answered {status}"),
                };
                if !status.is_server_error() && status != reqwest::StatusCode::TOO_MANY_REQUESTS {
                    return Err(last);
                }
            }
            Err(error) => last = format!("config reload request failed: {error}"),
        }
        if attempt < DIRECT_CONFIG_RELOAD_ATTEMPTS {
            tokio::time::sleep(DIRECT_CONFIG_RELOAD_RETRY_DELAY).await;
        }
    }
    Err(format!("mihomo config reload remained ambiguous after replay: {last}"))
}

pub(super) fn controller_direct_graph_is_active(
    rules: &serde_json::Value,
    proxies: &serde_json::Value,
    expected_direct_rules: &[ControllerDirectRuleProof],
    direct_interface: &str,
    require_wechat_direct: bool,
    require_web_direct: bool,
    claude_home: bool,
) -> Result<(), String> {
    if expected_direct_rules.is_empty() {
        return Err("controller proof was asked to accept an empty DIRECT graph".to_owned());
    }
    let expected_wechat = expected_direct_rules
        .iter()
        .any(|rule| rule.proxy == config::DIRECT_GROUP_NAME);
    let expected_web = expected_direct_rules
        .iter()
        .any(|rule| rule.proxy == config::WEB_DIRECT_GROUP_NAME);
    if expected_wechat != require_wechat_direct || expected_web != require_web_direct {
        return Err("controller proof inputs disagree about the expected DIRECT graph".to_owned());
    }

    let proxy_map = proxies
        .get("proxies")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| "controller /proxies omitted its proxy map".to_owned())?;
    if !proxy_map.contains_key(EXIT_GROUP_NAME) {
        return Err(format!("controller runtime omitted proxy {EXIT_GROUP_NAME}"));
    }
    fn prove_direct_outbound(
        proxy_map: &serde_json::Map<String, serde_json::Value>,
        name: &str,
        expected_interface: &str,
        required: bool,
    ) -> Result<(), String> {
        let proxy = proxy_map.get(name);
        if proxy.is_some() != required {
            return Err(format!(
                "controller DIRECT proxy {name} presence was {}, expected {required}",
                proxy.is_some()
            ));
        }
        let Some(proxy) = proxy else { return Ok(()) };
        if proxy.get("type").and_then(serde_json::Value::as_str) != Some("Direct")
            || proxy.get("interface").and_then(serde_json::Value::as_str) != Some(expected_interface)
        {
            return Err(format!(
                "controller DIRECT proxy {name} was not the exact staged physical-interface outbound"
            ));
        }
        Ok(())
    }

    let has_wechat_proxy = proxy_map.contains_key(config::DIRECT_GROUP_NAME);
    if has_wechat_proxy != require_wechat_direct {
        return Err(format!(
            "controller WeChat DIRECT proxy presence was {has_wechat_proxy}, expected {require_wechat_direct}"
        ));
    }
    let has_web_proxy = proxy_map.contains_key(config::WEB_DIRECT_GROUP_NAME);
    if has_web_proxy != require_web_direct {
        return Err(format!(
            "controller web DIRECT proxy presence was {has_web_proxy}, expected {require_web_direct}"
        ));
    }
    prove_direct_outbound(
        proxy_map,
        config::DIRECT_GROUP_NAME,
        direct_interface,
        require_wechat_direct,
    )?;
    prove_direct_outbound(
        proxy_map,
        config::WEB_DIRECT_GROUP_NAME,
        direct_interface,
        require_web_direct,
    )?;

    let rules = rules
        .get("rules")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "controller /rules omitted its ordered rule list".to_owned())?;

    fn expect_rule(
        rule: Option<&serde_json::Value>,
        index: usize,
        expected_type: &str,
        expected_payload: &str,
        expected_proxy: &str,
    ) -> Result<(), String> {
        let rule = rule.ok_or_else(|| format!("controller runtime omitted rule {index}"))?;
        let observed_type = rule.get("type").and_then(serde_json::Value::as_str);
        let observed_payload = rule.get("payload").and_then(serde_json::Value::as_str);
        let observed_proxy = rule.get("proxy").and_then(serde_json::Value::as_str);
        if observed_type != Some(expected_type)
            || observed_payload != Some(expected_payload)
            || observed_proxy != Some(expected_proxy)
        {
            return Err(format!(
                "controller rule {index} did not match the exact staged runtime graph"
            ));
        }
        Ok(())
    }

    // The owned runtime has no user-supplied rules: two loopback exceptions, the
    // exact home pins (domains/IPs first, then process names/path fragments), one row per staged
    // AND selector, and a single final MATCH. Requiring the complete
    // cardinality/order rejects broad, missing, duplicated, or stale DIRECT
    // selectors. With home-broadband split routing the home block also carries
    // CLAUDE_HOME_DOMAINS pointing at Tono-Claude-Home, followed by the same
    // assistant matchers rejecting UDP even when the selected exit is HY2.
    // Without that hop, a signed-app address-free TCP rule is preceded by the
    // same domains and the Anthropic range aimed at Tono-Exit.
    let claude_target = if claude_home {
        config::CLAUDE_HOME_GROUP_NAME
    } else {
        EXIT_GROUP_NAME
    };
    if claude_home && !proxy_map.contains_key(config::CLAUDE_HOME_GROUP_NAME) {
        return Err(format!(
            "controller runtime omitted proxy {}",
            config::CLAUDE_HOME_GROUP_NAME
        ));
    }
    let home_path_regexes = config::home_process_path_regexes();
    // Address-free TCP path rules send every reviewed port from a signed
    // WeChat/DingTalk/Feishu tree to the physical NIC. The runtime then emits
    // the assistant domain and Anthropic rows first, aimed at Tono-Exit.
    let assistant_shield = !claude_home
        && expected_direct_rules.iter().any(|rule| {
            rule.proxy == config::DIRECT_GROUP_NAME
                && rule.payload.contains("(Network,tcp)")
                && rule.payload.contains("ProcessPathRegex")
        });
    let mut home_rows = config::HOME_PROCESS_NAMES.len() + home_path_regexes.len();
    if claude_home {
        home_rows += config::CLAUDE_HOME_DOMAINS.len() + config::CLAUDE_HOME_IPV4_CIDRS.len();
        home_rows *= 2;
    } else if assistant_shield {
        home_rows += config::CLAUDE_HOME_DOMAINS.len() + config::CLAUDE_HOME_IPV4_CIDRS.len();
    }
    let cloud_rows = 2 * config::CLOUD_VIDEO_DOMAINS.len();
    // + 4 = two loopback rows, the UDP REJECT row, and the final MATCH.
    let expected_len = expected_direct_rules.len() + 3 + cloud_rows + home_rows + 1;
    if rules.len() != expected_len {
        return Err(format!(
            "controller runtime returned {} rules, expected the exact {expected_len}-rule graph",
            rules.len()
        ));
    }
    expect_rule(rules.first(), 0, "IPCIDR", "127.0.0.0/8", "DIRECT")?;
    expect_rule(rules.get(1), 1, "IPCIDR", "::1/128", "DIRECT")?;
    // Home pins are TCP-scoped ANDs so assistant UDP falls through to the REJECT
    // row instead of matching a group that cannot carry it and leaking DIRECT.
    let mut index = 2;
    // The cloud video prefix is part of the exact staged graph, not an
    // exception to cardinality/order checking.
    for domain in config::CLOUD_VIDEO_DOMAINS {
        expect_rule(rules.get(index), index, "AND",
            &format!("((Network,tcp) && (DomainSuffix,{domain}))"), EXIT_GROUP_NAME)?;
        index += 1;
        expect_rule(rules.get(index), index, "AND",
            &format!("((Network,udp) && (DomainSuffix,{domain}))"), "REJECT")?;
        index += 1;
    }
    if claude_home || assistant_shield {
        let domain_proxy = if claude_home {
            config::CLAUDE_HOME_GROUP_NAME
        } else {
            EXIT_GROUP_NAME
        };
        for domain in config::CLAUDE_HOME_DOMAINS {
            expect_rule(
                rules.get(index),
                index,
                "AND",
                &format!("((Network,tcp) && (DomainSuffix,{domain}))"),
                domain_proxy,
            )?;
            index += 1;
        }
        for cidr in config::CLAUDE_HOME_IPV4_CIDRS {
            expect_rule(
                rules.get(index),
                index,
                "AND",
                &format!("((Network,tcp) && (IPCIDR,{cidr}))"),
                domain_proxy,
            )?;
            index += 1;
        }
    }
    for process in config::HOME_PROCESS_NAMES {
        expect_rule(
            rules.get(index),
            index,
            "AND",
            &format!("((Network,tcp) && (ProcessName,{process}))"),
            claude_target,
        )?;
        index += 1;
    }
    for regex in &home_path_regexes {
        expect_rule(
            rules.get(index),
            index,
            "AND",
            &format!("((Network,tcp) && ({MIHOMO_PROCESS_PATH_REGEX_TYPE},{regex}))"),
            claude_target,
        )?;
        index += 1;
    }
    if claude_home {
        for domain in config::CLAUDE_HOME_DOMAINS {
            expect_rule(
                rules.get(index),
                index,
                "AND",
                &format!("((Network,udp) && (DomainSuffix,{domain}))"),
                "REJECT",
            )?;
            index += 1;
        }
        for cidr in config::CLAUDE_HOME_IPV4_CIDRS {
            expect_rule(
                rules.get(index),
                index,
                "AND",
                &format!("((Network,udp) && (IPCIDR,{cidr}))"),
                "REJECT",
            )?;
            index += 1;
        }
        for process in config::HOME_PROCESS_NAMES {
            expect_rule(
                rules.get(index),
                index,
                "AND",
                &format!("((Network,udp) && (ProcessName,{process}))"),
                "REJECT",
            )?;
            index += 1;
        }
        for regex in &home_path_regexes {
            expect_rule(
                rules.get(index),
                index,
                "AND",
                &format!("((Network,udp) && ({MIHOMO_PROCESS_PATH_REGEX_TYPE},{regex}))"),
                "REJECT",
            )?;
            index += 1;
        }
    }
    for (offset, expected) in expected_direct_rules.iter().enumerate() {
        let rule_index = index + offset;
        expect_rule(rules.get(rule_index), rule_index, "AND", &expected.payload, &expected.proxy)?;
    }
    // Vision cannot carry UDP; unpinned UDP must die here, never fall through to a
    // ruleless DIRECT dial.
    let udp_reject = index + expected_direct_rules.len();
    expect_rule(
        rules.get(udp_reject),
        udp_reject,
        "AND",
        "((Network,udp))",
        "REJECT",
    )?;
    let fallback = expected_len - 1;
    expect_rule(rules.get(fallback), fallback, "Match", "", EXIT_GROUP_NAME)?;
    Ok(())
}

pub(super) async fn verify_controller_direct_runtime(
    secret: &str,
    controller_port: u16,
    expected_controller_rules: &[ControllerDirectRuleProof],
    direct_interface: &str,
    require_wechat_direct: bool,
    require_web_direct: bool,
    claude_home: bool,
) -> Result<(), String> {
    let client = controller_client(CONTROLLER_HTTP_TIMEOUT)?;
    // `/configs` must remain readable from the same authenticated controller after reload. TUN
    // identity itself is proven by the Service lock/WFP snapshot below.
    let _ = controller_json(&client, secret, controller_port, "/configs").await?;
    let (rules, proxies) = tokio::join!(
        controller_json(&client, secret, controller_port, "/rules"),
        controller_json(&client, secret, controller_port, "/proxies"),
    );
    controller_direct_graph_is_active(
        &rules?,
        &proxies?,
        expected_controller_rules,
        direct_interface,
        require_wechat_direct,
        require_web_direct,
        claude_home,
    )
}

pub(super) async fn reconcile_direct_reload_failure(session: &OwnerSessionProof) -> Result<(), String> {
    let snapshot_before = service::tono_service_status_snapshot()
        .await
        .map_err(|error| format!("cannot inspect DIRECT reload ownership: {error:#}"))?;
    if snapshot_before.active_generation != Some(session.generation) {
        // A replacement StartClash owns the machine and its arm operation clears the volatile
        // DIRECT set. Never present a stale transaction's token to the new generation.
        return Ok(());
    }
    let result = service::tono_begin_direct_runtime_reload(session)
        .await
        .map_err(|error| format!("cannot restore the fail-closed DIRECT bracket: {error:#}"))?;
    let empty_digest = tono_service_protocol::direct_endpoint_digest(&[])
        .map_err(|error| format!("cannot calculate empty DIRECT digest: {error}"))?;
    validate_direct_reload_result(&result, session, None, &empty_digest)?;
    let snapshot = service::tono_service_status_snapshot()
        .await
        .map_err(|error| format!("cannot verify fail-closed DIRECT reconciliation: {error:#}"))?;
    let (_, status) = prove_service_reload_mode(&snapshot, session, KillSwitchStatusMode::Blocked)?;
    prove_service_endpoint_digest(&status, &empty_digest)?;
    Ok(())
}

#[allow(clippy::too_many_arguments, reason = "captures one immutable reload transaction")]
pub(super) async fn activate_direct_runtime_cancellation_safe(
    state: &Arc<TonoState>,
    generation: u64,
    selected_node: String,
    policy: CapturedTrafficPolicy,
    policy_guard: tokio::sync::OwnedRwLockReadGuard<()>,
    session: OwnerSessionProof,
    bundle: RuntimeBundle,
    endpoints: Vec<ProxyEndpoint>,
    endpoint_digest: String,
    controller_secret: String,
    controller_port: u16,
    expected_controller_rules: Vec<ControllerDirectRuleProof>,
    // Ports the Service should render the reviewed-port permit for. Non-empty only when this
    // plan emitted process-scoped rules, so the permit and the routing are one surface rather
    // than the Service inferring one from whichever pins happen to exist.
    reviewed_direct_ports: Vec<u16>,
    direct_interface: String,
    require_wechat_direct: bool,
    require_web_direct: bool,
    claude_home: bool,
    wechat_tcp: usize,
    web_tcp: usize,
    udp: usize,
    wechat_process_path_regexes: Vec<String>,
) -> Result<Option<PendingDirectCommit>, StageFailure> {
    let mutation_guard = state.begin_connect_mutation().await;
    if !direct_context_is_current(state, generation, &selected_node, &policy).await {
        drop(mutation_guard);
        return Err(StageFailure::Stale);
    }
    let cancellation = {
        let inner = state.lock().await;
        if inner.connect_generation != generation {
            return Err(StageFailure::Stale);
        }
        inner.connect_cancellation.clone()
    };
    let task_state = Arc::clone(state);
    let task = tokio::spawn(async move {
        let _mutation_guard = mutation_guard;
        let empty_digest = tono_service_protocol::direct_endpoint_digest(&[]).map_err(StageFailure::error)?;
        let reconcile_session = session.clone();
        let mut begin_attempted = false;
        let activation = async {
            let initial = service::tono_service_status_snapshot()
                .await
                .map_err(StageFailure::error)?;
            let (initial_identity, initial_kill_switch) = prove_service_reload_mode(
                &initial,
                &session,
                KillSwitchStatusMode::Locked,
            )
            .map_err(StageFailure::error)?;
            prove_service_endpoint_digest(&initial_kill_switch, &empty_digest)
                .map_err(StageFailure::error)?;

            // From the moment this request is sent its response may be the only thing lost. Every
            // later exit must therefore reconcile to an exact Blocked set; failures above this
            // line have not touched the proven full-tunnel runtime and must not tear it down here.
            begin_attempted = true;
            mark_direct_reload_in_flight(&task_state, generation).await;
            let begin = service::tono_begin_direct_runtime_reload(&session)
                .await
                .map_err(StageFailure::error)?;
            let reload_id = validate_direct_reload_result(&begin, &session, None, &empty_digest)
                .map_err(StageFailure::error)?;
            ensure_fresh(&task_state, generation).await?;

            let blocked = service::tono_service_status_snapshot()
                .await
                .map_err(StageFailure::error)?;
            let (blocked_identity, blocked_kill_switch) = prove_service_reload_mode(
                &blocked,
                &session,
                KillSwitchStatusMode::Blocked,
            )
            .map_err(StageFailure::error)?;
            if blocked_identity != initial_identity {
                return Err(StageFailure::error(
                    "Core identity changed while the DIRECT fail-closed bracket was opened",
                ));
            }
            prove_service_endpoint_digest(&blocked_kill_switch, &empty_digest)
                .map_err(StageFailure::error)?;

            let config_path = match service::tono_stage_runtime_for_direct_reload(&session, &bundle)
                .await
                .map_err(StageFailure::error)?
            {
                StageRuntimeOutcome::Staged { config_path } if !config_path.trim().is_empty() => {
                    config_path
                }
                StageRuntimeOutcome::Staged { .. } => {
                    return Err(StageFailure::error(
                        "Tono Service staged DIRECT runtime without a config path",
                    ));
                }
                StageRuntimeOutcome::RestartRequired { reason } => {
                    return Err(StageFailure::error(format!(
                        "Tono Service declined in-place DIRECT staging ({reason:?}); unsafe restart fallback is disabled"
                    )));
                }
            };
            ensure_fresh(&task_state, generation).await?;
            wait_direct_controller(&cancellation,
                reload_controller_config(&controller_secret, controller_port, &config_path),
            ).await?;
            wait_direct_controller(&cancellation,
                wait_controller(&controller_secret, controller_port),
            ).await?;
            wait_direct_controller(&cancellation,
                verify_controller_direct_runtime(
                    &controller_secret,
                    controller_port,
                    &expected_controller_rules,
                    &direct_interface,
                    require_wechat_direct,
                    require_web_direct,
                    claude_home,
                ),
            ).await?;
            ensure_fresh(&task_state, generation).await?;

            lock_kill_switch_with_retries(&session)
                .await
                .map_err(StageFailure::error)?;
            wait_direct_controller(&cancellation,
                wait_controller(&controller_secret, controller_port),
            ).await?;
            let locked = service::tono_service_status_snapshot()
                .await
                .map_err(StageFailure::error)?;
            let (core_identity, locked_kill_switch) =
                prove_service_reload_mode(&locked, &session, KillSwitchStatusMode::Locked)
                    .map_err(StageFailure::error)?;
            if core_identity != initial_identity {
                return Err(StageFailure::error(
                    "Core identity changed during in-place DIRECT runtime reload",
                ));
            }
            prove_service_endpoint_digest(&locked_kill_switch, &empty_digest)
                .map_err(StageFailure::error)?;
            // Do not run the ordinary App HTTPS probe in this bracket. WFP is already locked,
            // while the next connect stage has not yet moved Windows DNS to the protected TUN
            // resolver; a fresh reqwest client would therefore depend on the physical DNS path
            // that the fail-closed policy intentionally blocks. The authoritative TUN proof
            // runs in verify_post_lock after protected DNS and again before finalizing DIRECT
            // endpoints. Until those checks pass, exact physical permits remain absent.
            ensure_fresh(&task_state, generation).await?;

            Ok(PendingDirectCommit {
                _policy_guard: policy_guard,
                policy,
                selected_node,
                session,
                reload_id,
                endpoints,
                reviewed_direct_ports,
                endpoint_digest,
                core_identity,
                controller_secret,
                controller_port,
                expected_controller_rules,
                direct_interface,
                require_wechat_direct,
                require_web_direct,
                claude_home,
                wechat_tcp,
                web_tcp,
                udp,
                wechat_process_path_regexes,
                permits_already_committed: false,
            })
        }
        .await;

        if activation.is_err() && begin_attempted {
            if let Err(reconcile) = reconcile_direct_reload_failure(&reconcile_session).await {
                logging!(
                    error,
                    Type::Service,
                    "Tono: DIRECT reload failed and fail-closed reconciliation also failed: {reconcile}"
                );
            }
        }
        activation.map(Some)
    });
    task.await
        .map_err(|error| StageFailure::error(format!("DIRECT reload reconciliation task failed: {error}")))?
}

pub(super) async fn commit_direct_policy_cancellation_safe(
    state: &Arc<TonoState>,
    generation: u64,
    pending: PendingDirectCommit,
) -> Result<(KillSwitchStatus, DirectLeaseHeartbeat), StageFailure> {
    let task_state = Arc::clone(state);
    let task = tokio::spawn(async move {
        // Own the whole pending transaction, including its policy reader, before waiting for
        // lifecycle admission. Cancellation of the waiter must not discard a completed reload.
        let pending = pending;
        let _mutation_guard = task_state.begin_connect_mutation().await;
        let reconcile_session = pending.session.clone();
        let result = async {
            if !direct_context_is_current(&task_state, generation, &pending.selected_node, &pending.policy).await {
                return Err(StageFailure::Stale);
            }
            let empty_digest = tono_service_protocol::direct_endpoint_digest(&[]).map_err(StageFailure::error)?;
            let before = service::tono_service_status_snapshot()
                .await
                .map_err(StageFailure::error)?;
            let (identity_before, kill_before) =
                prove_service_reload_mode(&before, &pending.session, KillSwitchStatusMode::Locked)
                    .map_err(StageFailure::error)?;
            if identity_before != pending.core_identity {
                return Err(StageFailure::error(
                    "Core identity changed between DIRECT reload verification and endpoint commit",
                ));
            }
            prove_service_endpoint_digest(&kill_before, &empty_digest).map_err(StageFailure::error)?;

            let committed =
                service::tono_replace_direct_endpoints(
                    &pending.session,
                    pending.reload_id,
                    pending.endpoints.clone(),
                    pending.reviewed_direct_ports.clone(),
                )
                    .await
                    .map_err(StageFailure::error)?;
            validate_direct_reload_result(
                &committed,
                &pending.session,
                Some(pending.reload_id),
                &pending.endpoint_digest,
            )
            .map_err(StageFailure::error)?;
            ensure_fresh(&task_state, generation).await?;
            if !direct_context_is_current(&task_state, generation, &pending.selected_node, &pending.policy).await {
                return Err(StageFailure::Stale);
            }

            let after = service::tono_service_status_snapshot()
                .await
                .map_err(StageFailure::error)?;
            let (identity_after, kill_status) =
                prove_service_reload_mode(&after, &pending.session, KillSwitchStatusMode::Locked)
                    .map_err(StageFailure::error)?;
            if identity_after != pending.core_identity {
                return Err(StageFailure::error(
                    "Core identity changed while exact DIRECT endpoints were committed",
                ));
            }
            prove_service_endpoint_digest(&kill_status, &pending.endpoint_digest).map_err(StageFailure::error)?;
            wait_controller(&pending.controller_secret, pending.controller_port)
                .await
                .map_err(StageFailure::error)?;
            verify_controller_direct_runtime(
                &pending.controller_secret,
                pending.controller_port,
                &pending.expected_controller_rules,
                &pending.direct_interface,
                pending.require_wechat_direct,
                pending.require_web_direct,
                pending.claude_home,
            )
            .await
            .map_err(StageFailure::error)?;
            verify_tun_data_plane().await.map_err(StageFailure::error)?;
            ensure_fresh(&task_state, generation).await?;

            let finalized = service::tono_finalize_direct_runtime_reload(
                &pending.session,
                pending.reload_id,
                &pending.endpoint_digest,
            )
            .await
            .map_err(StageFailure::error)?;
            validate_direct_reload_result(
                &finalized,
                &pending.session,
                Some(pending.reload_id),
                &pending.endpoint_digest,
            )
            .map_err(StageFailure::error)?;
            ensure_fresh(&task_state, generation).await?;
            if !direct_context_is_current(&task_state, generation, &pending.selected_node, &pending.policy).await {
                return Err(StageFailure::Stale);
            }
            let finalized_snapshot = service::tono_service_status_snapshot()
                .await
                .map_err(StageFailure::error)?;
            let (finalized_identity, finalized_status) =
                prove_service_reload_mode(&finalized_snapshot, &pending.session, KillSwitchStatusMode::Locked)
                    .map_err(StageFailure::error)?;
            if finalized_identity != pending.core_identity {
                return Err(StageFailure::error(
                    "Core identity changed while the DIRECT lease was finalized",
                ));
            }
            prove_service_endpoint_digest(&finalized_status, &pending.endpoint_digest).map_err(StageFailure::error)?;

            task_state.audit().log(AuditEvent::PolicyActivated {
                wechat_tcp: pending.wechat_tcp,
                web_tcp: pending.web_tcp,
                udp: pending.udp,
            });
            Ok((
                finalized_status,
                DirectLeaseHeartbeat {
                    session: pending.session.clone(),
                    reload_id: pending.reload_id,
                    endpoint_digest: pending.endpoint_digest.clone(),
                    policy: pending.policy.document.clone(),
                },
            ))
        }
        .await;

        if result.is_err() {
            if let Err(reconcile) = reconcile_direct_reload_failure(&reconcile_session).await {
                logging!(
                    error,
                    Type::Service,
                    "Tono: DIRECT endpoint commit failed and exact-permit retraction also failed: {reconcile}"
                );
            }
        }
        // A selected-exit writer may proceed only after both commit and failure retraction.
        drop(pending);
        result
    });
    task.await
        .map_err(|error| StageFailure::error(format!("DIRECT endpoint reconciliation task failed: {error}")))?
}

/// Resolution failures only disable the optional DIRECT optimization. Keeping
/// the original runtime and its zero-DIRECT WFP policy is the fail-closed
/// outcome: every packet still has to traverse the protected tunnel.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum OptionalDirectResolution<T> {
    Ready(T),
    Skip(String),
}

pub(super) fn classify_optional_direct_resolution<T>(result: Result<T, String>) -> OptionalDirectResolution<T> {
    match result {
        Ok(value) => OptionalDirectResolution::Ready(value),
        Err(reason) => OptionalDirectResolution::Skip(reason),
    }
}

async fn sing_box_direct_service_ready() -> bool {
    match tono_service_protocol::get_version().await {
        // Revision 22: the Service binds DIRECT to the signed policy we send. An older Service
        // would accept the document on its shape alone, so it gets no overlay (#1280).
        Ok(response) if response.code == 0 => response
            .data
            .as_ref()
            .is_some_and(tono_service_protocol::ProtocolInfo::supports_sing_box_direct_policy),
        _ => false,
    }
}

async fn sing_box_direct_tcp_endpoints_ready() -> bool {
    match tono_service_protocol::get_version().await {
        Ok(response) if response.code == 0 => response
            .data
            .as_ref()
            .is_some_and(tono_service_protocol::ProtocolInfo::supports_sing_box_direct_tcp_endpoints),
        _ => false,
    }
}

fn sing_box_rules_keep_ai_blocked(
    rules: &[tono_core::sing_box::ClashRuleProof],
    expect_process_path_regex: bool,
) -> bool {
    let keeps_ai_suffix = rules.iter().any(|rule| {
        rule.payload.contains("dashscope-intl.aliyuncs.com")
            && rule.proxy.starts_with("route(")
            && !rule.proxy.contains(config::DIRECT_GROUP_NAME)
    });
    let keeps_ai_cidr = rules.iter().any(|rule| {
        rule.payload.contains("160.79.104.0/21")
            && rule.proxy.starts_with("route(")
            && !rule.proxy.contains(config::DIRECT_GROUP_NAME)
    });
    let keeps_home_process = rules.iter().any(|rule| {
        rule.payload.contains("Claude.exe")
            && rule.proxy.starts_with("route(")
            && !rule.proxy.contains(config::DIRECT_GROUP_NAME)
    });
    let keeps_process_regex = !expect_process_path_regex
        || rules.iter().any(|rule| rule.payload.contains("process_path_regex="));
    keeps_ai_suffix && keeps_ai_cidr && keeps_home_process && keeps_process_regex
}

fn clash_rules_match(
    observed: &serde_json::Value,
    expected: &[tono_core::sing_box::ClashRuleProof],
) -> Result<(), String> {
    let rules = observed
        .get("rules")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "controller /rules omitted its ordered rule list".to_string())?;
    if rules.len() != expected.len() {
        return Err(format!(
            "controller returned {} sing-box rules, expected {}",
            rules.len(),
            expected.len()
        ));
    }
    for (index, (rule, expected)) in rules.iter().zip(expected).enumerate() {
        let type_name = rule.get("type").and_then(serde_json::Value::as_str);
        let payload = rule.get("payload").and_then(serde_json::Value::as_str);
        let proxy = rule.get("proxy").and_then(serde_json::Value::as_str);
        if type_name != Some(expected.type_name.as_str())
            || payload != Some(expected.payload.as_str())
            || proxy != Some(expected.proxy.as_str())
        {
            return Err(format!(
                "sing-box controller rule {index} did not match the alpha.12 string"
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments, reason = "one sing-box process replacement")]
async fn replace_sing_box_for_direct(
    state: &Arc<TonoState>,
    node: &ValidatedNode,
    nodes: &[ValidatedNode],
    home_node: Option<&ValidatedNode>,
    home_socks5: Option<&tono_core::CatalogHomeSocks5>,
    home_tunnel: Option<&tono_core::CatalogHomeTunnel>,
    generation: u64,
    secret: &str,
    controller_port: u16,
    mixed_port: u16,
    policy: &CapturedTrafficPolicy,
    session: &OwnerSessionProof,
    plan: &tono_core::config::DirectPlan,
    endpoints: Vec<ProxyEndpoint>,
    reviewed_direct_ports: Vec<u16>,
    direct_interface: String,
) -> Result<Option<PendingDirectCommit>, StageFailure> {
    let routing = CatalogRouting {
        home_proxy: home_node.map(|home| home.name.clone()),
        home_socks5: home_socks5.cloned(),
        home_tunnel: home_tunnel.cloned(),
        ..CatalogRouting::default()
    };
    let ports = RuntimePorts {
        mixed_port,
        controller_port,
    };
    // #1247: the compiler accepts reviewed process ports only inside its own set, and the plan
    // the App builds carries the mihomo set (`REVIEWED_DIRECT_PORTS`, with 8000). Hand the
    // compiler the plan's ports that are also in its set, which are exactly the ports the
    // Service will permit: 8443 is the compiler's but not WFP's, and a rule for a port with no
    // permit would match and then be dropped. The Service still keeps only what its own
    // `REVIEWED_DIRECT_PORTS` sanctions, so no WFP permit is added.
    let sing_box_ports: Vec<u16> = plan
        .reviewed_direct_ports
        .iter()
        .copied()
        .filter(|port| SING_BOX_REVIEWED_DIRECT_PORTS.contains(port))
        .collect();
    let plan = &tono_core::config::DirectPlan {
        reviewed_direct_ports: sing_box_ports,
        ..plan.clone()
    };
    let reviewed_direct_ports: Vec<u16> = reviewed_direct_ports
        .into_iter()
        .filter(|port| plan.reviewed_direct_ports.contains(port))
        .collect();
    let full_tunnel = super::core_select::sing_box_runtime_document(
        nodes,
        &node.name,
        &routing,
        secret,
        ports,
        None,
        super::core_select::next_fake_ip_slot(state),
    )
    .map_err(StageFailure::error)?;
    // The overlay is optional: a compiler refusal is a skip (the connection stays on the exit),
    // never a stage error that fails or cuts the connection.
    let compiled = super::core_select::sing_box_runtime_document(
        nodes,
        &node.name,
        &routing,
        secret,
        ports,
        Some(plan),
        super::core_select::next_fake_ip_slot(state),
    )
    .and_then(|document| expected_clash_api_rules(&document).map(|rules| (document, rules)));
    let (direct_document, expected) = match compiled {
        Ok(compiled) => compiled,
        Err(error) => {
            skip_optional_direct_policy(
                state,
                generation,
                format!("sing-box compiler refused the optional DIRECT overlay: {error}"),
            )
            .await;
            return Ok(None);
        }
    };
    if !sing_box_rules_keep_ai_blocked(
        &expected,
        !plan.tcp_wechat_rules.is_empty() && !plan.wechat_process_path_regexes.is_empty(),
    ) {
        skip_optional_direct_policy(
            state,
            generation,
            "sing-box DIRECT document did not keep AI suffixes off the physical NIC".to_string(),
        )
        .await;
        return Ok(None);
    }
    let signed_policy = {
        let inner = state.lock().await;
        signed_policy_for(inner.traffic_policy_response.as_ref(), policy)
    };
    let Some(signed_policy) = signed_policy else {
        skip_optional_direct_policy(
            state,
            generation,
            "no signed traffic policy to bind the sing-box DIRECT overlay to".to_string(),
        )
        .await;
        return Ok(None);
    };
    let (policy_guard, _mutation_guard) = admit_sing_box_replacement(state, generation, &node.name, policy).await?;
    // #1228: the replacement changes the Core pid. Own it like the mihomo bracket so the monitor
    // does not read it as a crash; the spawned owner clears the marker on every exit.
    mark_direct_reload_in_flight(state, generation).await;
    if let Err(error) =
        service::tono_replace_sing_box_runtime(session, direct_document.clone(), true, Some(signed_policy.clone())).await
    {
        skip_optional_direct_policy(
            state,
            generation,
            format!("sing-box process replacement did not keep the full tunnel: {error:#}"),
        )
        .await;
        return Ok(None);
    }
    // The connect-mutation reader is held from here on: a Disconnect waits for it, so a
    // stalled controller must not hold Disconnect for the full readiness timeout.
    let cancellation = state.lock().await.connect_cancellation.clone();
    let proved = tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err("the connection was cancelled".to_owned()),
        result = async {
            wait_controller(secret, controller_port).await?;
            let client = controller_client(CONTROLLER_HTTP_TIMEOUT)?;
            let rules = controller_json(&client, secret, controller_port, "/rules").await?;
            clash_rules_match(&rules, &expected)
        } => result,
    };
    if let Err(error) = proved {
        return restore_sing_box_full_tunnel(
            state,
            generation,
            session,
            full_tunnel,
            format!("sing-box /rules did not match; restored the full tunnel: {error}"),
        )
        .await;
    }
    let direct_tcp_addresses: Vec<String> = plan
        .tcp_direct_addresses
        .iter()
        .map(ToString::to_string)
        .collect();
    let expected_digest = tono_service_protocol::direct_endpoint_digest_with_tcp_addresses(
        &endpoints,
        &direct_tcp_addresses,
    )
    .map_err(StageFailure::error)?;
    let committed = match service::tono_commit_sing_box_direct(
        session,
        endpoints.clone(),
        reviewed_direct_ports.clone(),
        direct_tcp_addresses,
        Some(signed_policy),
    )
    .await
    {
        Ok(result) => result,
        Err(error) => {
            return restore_sing_box_full_tunnel(
                state,
                generation,
                session,
                full_tunnel,
                format!(
                    "sing-box DIRECT permits were not installed; restored the full tunnel: {error:#}"
                ),
            )
            .await;
        }
    };
    if committed.endpoint_digest != expected_digest {
        return restore_sing_box_full_tunnel(
            state,
            generation,
            session,
            full_tunnel,
            "sing-box DIRECT commit digest did not match the requested set; restored the full tunnel".to_owned(),
        )
        .await;
    }
    let endpoint_digest = committed.endpoint_digest.clone();
    let snapshot = match service::tono_service_status_snapshot().await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return restore_sing_box_full_tunnel(
                state,
                generation,
                session,
                full_tunnel,
                format!("sing-box DIRECT proof failed; restored the full tunnel: {error:#}"),
            )
            .await;
        }
    };
    let core_identity = match prove_service_reload_mode(
        &snapshot,
        session,
        KillSwitchStatusMode::Locked,
    )
    .and_then(|(identity, status)| {
        prove_service_endpoint_digest(&status, &endpoint_digest)?;
        Ok(identity)
    }) {
        Ok(identity) => identity,
        Err(error) => {
            return restore_sing_box_full_tunnel(
                state,
                generation,
                session,
                full_tunnel,
                format!("sing-box DIRECT proof failed; restored the full tunnel: {error}"),
            )
            .await;
        }
    };
    adopt_replaced_core_baseline(state, generation, core_identity.pid, snapshot.restart_count).await;
    Ok(Some(PendingDirectCommit {
        _policy_guard: policy_guard,
        policy: policy.clone(),
        selected_node: node.name.clone(),
        session: session.clone(),
        reload_id: committed.reload_id,
        endpoints,
        reviewed_direct_ports,
        endpoint_digest,
        core_identity,
        controller_secret: secret.to_string(),
        controller_port,
        expected_controller_rules: Vec::new(),
        direct_interface,
        require_wechat_direct: false,
        require_web_direct: false,
        claude_home: false,
        wechat_tcp: plan.tcp_wechat_rules.len(),
        web_tcp: plan.tcp_web_rules.len(),
        udp: plan.udp_wechat_rules.len(),
        wechat_process_path_regexes: plan.wechat_process_path_regexes.clone(),
        permits_already_committed: true,
    }))
}

/// The mihomo bracket's admission, for the sing-box process replacement. A hot switch or policy
/// update holds the policy writer and the privileged writer until its selector and endpoints
/// settle. Restarting Core with the document compiled for the connect-time node after that
/// would dial an exit WFP no longer permits. Policy before mutation, as everywhere else.
async fn admit_sing_box_replacement(
    state: &Arc<TonoState>,
    generation: u64,
    selected_node: &str,
    policy: &CapturedTrafficPolicy,
) -> Result<
    (
        tokio::sync::OwnedRwLockReadGuard<()>,
        tokio::sync::OwnedRwLockReadGuard<()>,
    ),
    StageFailure,
> {
    let policy_guard = state.begin_policy_activation().await;
    let mutation_guard = state.begin_connect_mutation().await;
    if !direct_context_is_current(state, generation, selected_node, policy).await {
        return Err(StageFailure::Stale);
    }
    Ok((policy_guard, mutation_guard))
}

async fn restore_sing_box_full_tunnel(
    state: &Arc<TonoState>,
    generation: u64,
    session: &OwnerSessionProof,
    full_tunnel: String,
    reason: String,
) -> Result<Option<PendingDirectCommit>, StageFailure> {
    // restore_previous is false: a failed rollback must not write DIRECT rules back.
    let _ = service::tono_replace_sing_box_runtime(session, full_tunnel, false, None).await;
    skip_optional_direct_policy(state, generation, reason).await;
    Ok(None)
}

pub(super) async fn skip_optional_direct_policy(state: &Arc<TonoState>, generation: u64, reason: String) {
    let mut inner = state.lock().await;
    // Optional discovery is detached and can finish after Disconnect and a successor Connect.
    // Neither its failure evidence nor its audit event belongs to that successor.
    if inner.connect_generation != generation {
        return;
    }
    let reason = audit::redact(&reason);
    logging!(
        warn,
        Type::Service,
        "Tono: optional cloud DIRECT policy skipped; all traffic remains tunneled: {reason}"
    );
    state.audit().log(AuditEvent::PolicyActivationSkipped {
        reason: reason.clone(),
    });
    inner.optional_direct_active = false;
    inner.applied_direct_interface = None;
    inner.optional_direct_skip = Some(reason);
}

/// One (host, usable addresses, ports) pin per policy domain, resolved via
/// the mihomo controller's `/dns/query`. An error rejects the entire DIRECT
/// plan; the caller then continues with zero DIRECT permits.
pub(super) async fn resolve_direct_domains(
    secret: &str,
    controller_port: u16,
    domains: &[tono_core::policy::PolicyDomain],
    node: &ValidatedNode,
) -> Result<Vec<(String, Vec<std::net::Ipv4Addr>, Vec<u16>)>, String> {
    let client = controller_client(CONTROLLER_HTTP_TIMEOUT)?;
    let mut pins = Vec::with_capacity(domains.len());
    for batch in domains.chunks(CLOUD_DNS_QUERY_CONCURRENCY) {
        let queries = batch.iter().map(|domain| {
            let host = domain.host.clone();
            let ports = domain.ports.clone();
            let server = node.server;
            let secret = secret.to_string();
            let client = client.clone();
            async move {
                let addresses = dns_query_a_with_retry(&client, &secret, controller_port, &host).await?;
                let usable: Vec<std::net::Ipv4Addr> = addresses
                    .into_iter()
                    .filter(|ip| tono_core::node::is_public_ipv4(*ip))
                    .filter(|ip| *ip != server)
                    .filter(|ip| !tono_core::policy::is_permanently_protected(*ip))
                    .take(MAX_ADDRESSES_PER_DOMAIN)
                    .collect();
                Ok::<_, String>((host, usable, ports))
            }
        });
        for result in futures::future::join_all(queries).await {
            pins.push(result?);
        }
    }
    Ok(pins)
}

#[derive(Debug)]
pub(super) struct ControllerDnsFailure {
    message: String,
    retryable: bool,
}

pub(super) fn controller_dns_status_is_retryable(status: reqwest::StatusCode) -> bool {
    status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

pub(super) async fn dns_query_a_with_retry(
    client: &reqwest::Client,
    secret: &str,
    controller_port: u16,
    host: &str,
) -> Result<Vec<std::net::Ipv4Addr>, String> {
    let mut last = String::from("no response");
    for attempt in 1..=CLOUD_DNS_QUERY_ATTEMPTS {
        match dns_query_a(client, secret, controller_port, host).await {
            Ok(addresses) => return Ok(addresses),
            Err(error) => {
                last = error.message;
                if !error.retryable {
                    return Err(last);
                }
            }
        }
        if attempt < CLOUD_DNS_QUERY_ATTEMPTS {
            tokio::time::sleep(CLOUD_DNS_QUERY_RETRY_DELAY).await;
        }
    }
    Err(format!(
        "dns query for {host} failed after {CLOUD_DNS_QUERY_ATTEMPTS} attempts: {last}"
    ))
}

/// `GET /dns/query?name=<host>&type=A` through the controller; the response
/// shape is tolerated by collecting every IPv4 literal in the JSON tree.
pub(super) async fn dns_query_a(
    client: &reqwest::Client,
    secret: &str,
    controller_port: u16,
    host: &str,
) -> Result<Vec<std::net::Ipv4Addr>, ControllerDnsFailure> {
    let mut url =
        reqwest::Url::parse(&controller_url(controller_port, "/dns/query")).map_err(|err| ControllerDnsFailure {
            message: err.to_string(),
            retryable: false,
        })?;
    url.query_pairs_mut().append_pair("name", host).append_pair("type", "A");
    crate::tono::integration_profile::delay_remote_operation().await;
    let response = client
        .get(url)
        .bearer_auth(secret)
        .send()
        .await
        .map_err(|err| ControllerDnsFailure {
            message: err.to_string(),
            retryable: true,
        })?;
    if !response.status().is_success() {
        let status = response.status();
        let retryable = controller_dns_status_is_retryable(status);
        let detail = response
            .text()
            .await
            .ok()
            .and_then(|body| controller_error_detail(&body));
        let message = match detail {
            Some(detail) => format!("dns query for {host} answered {status}: {detail}"),
            None => format!("dns query for {host} answered {status}"),
        };
        return Err(ControllerDnsFailure { message, retryable });
    }
    let value: serde_json::Value = response.json().await.map_err(|err| ControllerDnsFailure {
        message: format!("dns query for {host} returned invalid JSON: {err}"),
        retryable: false,
    })?;
    Ok(collect_ipv4_literals(&value))
}

/// Collect every IPv4 literal from a JSON tree (mihomo's dns.Msg JSON nests
/// answers under Header/A fields; shape drift must not break resolution).
pub fn collect_ipv4_literals(value: &serde_json::Value) -> Vec<std::net::Ipv4Addr> {
    fn walk(value: &serde_json::Value, out: &mut Vec<std::net::Ipv4Addr>) {
        match value {
            serde_json::Value::String(text) => {
                if let Ok(ip) = text.parse::<std::net::Ipv4Addr>() {
                    out.push(ip);
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(|item| walk(item, out)),
            serde_json::Value::Object(map) => map.values().for_each(|item| walk(item, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, &mut out);
    out.sort_unstable();
    out.dedup();
    out
}

/// Assemble the runtime plan and the WFP permit tuples. Media addresses are
/// re-checked against the node IP and the permanently protected resolvers
/// (defense in depth on top of sync-time validation). Suffix-level web rules
/// pin no IP: they need no DNS resolution and never join the WFP endpoint
/// set — only the exact (host, IP, port) tuples do.
pub fn build_direct_plan(
    interface: String,
    wechat_pins: &[(String, Vec<std::net::Ipv4Addr>, Vec<u16>)],
    web_pins: &[(String, Vec<std::net::Ipv4Addr>, Vec<u16>)],
    media: &[tono_core::policy::PolicyMedia],
    suffixes: &[tono_core::policy::PolicyDomain],
    node: &ValidatedNode,
    wechat_process_path_regexes: Vec<String>,
) -> Result<(tono_core::config::DirectPlan, Vec<ProxyEndpoint>), String> {
    build_direct_plan_with_trust(
        interface,
        wechat_pins,
        web_pins,
        media,
        suffixes,
        node,
        wechat_process_path_regexes,
        false,
    )
}

pub fn build_direct_plan_with_trust(
    interface: String,
    wechat_pins: &[(String, Vec<std::net::Ipv4Addr>, Vec<u16>)],
    web_pins: &[(String, Vec<std::net::Ipv4Addr>, Vec<u16>)],
    media: &[tono_core::policy::PolicyMedia],
    suffixes: &[tono_core::policy::PolicyDomain],
    node: &ValidatedNode,
    wechat_process_path_regexes: Vec<String>,
    policy_trusted: bool,
) -> Result<(tono_core::config::DirectPlan, Vec<ProxyEndpoint>), String> {
    build_direct_plan_with_signed_tcp(
        interface,
        wechat_pins,
        web_pins,
        media,
        suffixes,
        &[],
        &[],
        node,
        wechat_process_path_regexes,
        policy_trusted,
    )
}

#[allow(clippy::too_many_arguments, reason = "direct plan inputs across policy versions")]
pub fn build_direct_plan_with_signed_tcp(
    interface: String,
    wechat_pins: &[(String, Vec<std::net::Ipv4Addr>, Vec<u16>)],
    web_pins: &[(String, Vec<std::net::Ipv4Addr>, Vec<u16>)],
    media: &[tono_core::policy::PolicyMedia],
    suffixes: &[tono_core::policy::PolicyDomain],
    tcp_endpoints: &[tono_core::policy::PolicyMedia],
    tcp_direct_addresses_input: &[String],
    node: &ValidatedNode,
    wechat_process_path_regexes: Vec<String>,
    policy_trusted: bool,
) -> Result<(tono_core::config::DirectPlan, Vec<ProxyEndpoint>), String> {
    let mut hosts: Vec<(String, String)> = Vec::new();
    let mut wechat_tcp = Vec::new();
    let mut web_tcp = Vec::new();
    for (is_web, pins) in [(false, wechat_pins), (true, web_pins)] {
        for (host, addresses, ports) in pins {
            for ip in addresses {
                // The selected node's own IP must never become a DIRECT target
                // (resolution already filters it; the plan builder re-checks).
                if *ip == node.server || tono_core::policy::is_permanently_protected(*ip) {
                    continue;
                }
                hosts.push((host.clone(), ip.to_string()));
                for port in ports {
                    if is_web {
                        web_tcp.push((host.clone(), *ip, *port));
                    } else {
                        wechat_tcp.push((host.clone(), *ip, *port));
                    }
                }
            }
        }
    }
    let mut udp: Vec<(std::net::Ipv4Addr, u16)> = Vec::new();
    for entry in media {
        let Ok(ip) = entry.address.parse::<std::net::Ipv4Addr>() else {
            continue;
        };
        if ip == node.server || tono_core::policy::is_permanently_protected(ip) {
            continue;
        }
        for port in &entry.ports {
            udp.push((ip, *port));
        }
    }
    wechat_tcp.sort_unstable();
    wechat_tcp.dedup();
    web_tcp.sort_unstable();
    web_tcp.dedup();
    udp.sort_unstable();
    udp.dedup();
    // One (suffix, port) row per entry port; validated ports are already a
    // [80, 443] subset, so this only normalizes order and duplicates.
    let mut web_suffix_rules: Vec<(String, u16)> = Vec::new();
    for entry in suffixes {
        // Address-free WFP path: Bilibili family plus product China suffixes, or
        // any non-protected suffix authorized by a signature-verified policy.
        if !(tono_core::config::is_address_free_web_suffix(&entry.host)
            || (policy_trusted && tono_core::config::is_valid_signed_web_suffix(&entry.host)))
        {
            continue;
        }
        for port in &entry.ports {
            web_suffix_rules.push((entry.host.clone(), *port));
        }
    }
    // Product China suffixes whenever native-app DIRECT pins exist. Without
    // those pins the WFP port permit is not installed and a suffix rule hangs.
    if !wechat_tcp.is_empty() {
        for suffix in tono_core::config::ALWAYS_ADDRESS_FREE_WEB_SUFFIXES {
            for port in [80_u16, 443] {
                web_suffix_rules.push((suffix.to_string(), port));
            }
        }
    }
    web_suffix_rules.sort_unstable();
    web_suffix_rules.dedup();

    let mut tcp_direct_endpoints: Vec<(std::net::Ipv4Addr, u16)> = Vec::new();
    let mut tcp_direct_addresses: Vec<std::net::Ipv4Addr> = Vec::new();
    if policy_trusted {
        for entry in tcp_endpoints {
            let Ok(ip) = entry.address.parse::<std::net::Ipv4Addr>() else {
                continue;
            };
            if ip == node.server
                || !tono_core::node::is_public_ipv4(ip)
                || tono_core::policy::is_protected_direct_ipv4(ip)
            {
                continue;
            }
            for &port in &entry.ports {
                if port != 0 && port != 53 && port != 853 {
                    tcp_direct_endpoints.push((ip, port));
                }
            }
        }
        tcp_direct_endpoints.sort_unstable();
        tcp_direct_endpoints.dedup();

        let tcp_endpoint_ips: std::collections::BTreeSet<std::net::Ipv4Addr> =
            tcp_direct_endpoints.iter().map(|(ip, _)| *ip).collect();
        for raw in tcp_direct_addresses_input {
            let Ok(ip) = raw.parse::<std::net::Ipv4Addr>() else {
                continue;
            };
            if ip == node.server
                || !tono_core::node::is_public_ipv4(ip)
                || tono_core::policy::is_protected_direct_ipv4(ip)
                || tcp_endpoint_ips.contains(&ip)
            {
                continue;
            }
            tcp_direct_addresses.push(ip);
        }
        tcp_direct_addresses.sort_unstable();
        tcp_direct_addresses.dedup();
    }

    let mut endpoint_keys: std::collections::BTreeSet<(std::net::Ipv4Addr, u16, bool)> = wechat_tcp
        .iter()
        .chain(web_tcp.iter())
        .map(|(_, ip, port)| (*ip, *port, false))
        .collect();
    endpoint_keys.extend(udp.iter().map(|(ip, port)| (*ip, *port, true)));
    endpoint_keys.extend(tcp_direct_endpoints.iter().map(|(ip, port)| (*ip, *port, false)));
    if endpoint_keys.len() + tcp_direct_addresses.len() > MAX_DIRECT_ENDPOINTS {
        return Err(format!(
            "cloud DIRECT policy resolved to {} unique endpoints; maximum is {MAX_DIRECT_ENDPOINTS}",
            endpoint_keys.len() + tcp_direct_addresses.len()
        ));
    }
    let endpoints = endpoint_keys
        .into_iter()
        .map(|(ip, port, is_udp)| ProxyEndpoint {
            ip: ip.to_string(),
            port,
            protocol: if is_udp { ProxyProtocol::Udp } else { ProxyProtocol::Tcp },
        })
        .collect();

    let mut wechat_process_path_regexes: Vec<String> = wechat_process_path_regexes
        .into_iter()
        .filter(|pattern| pattern.starts_with('^') && config::is_rule_payload_safe(pattern))
        .collect();
    wechat_process_path_regexes.sort();
    wechat_process_path_regexes.dedup();
    wechat_process_path_regexes.truncate(config::MAX_WECHAT_PROCESS_PATH_REGEXES);

    let plan = tono_core::config::DirectPlan {
        physical_interface: interface,
        hosts,
        tcp_wechat_rules: wechat_tcp,
        tcp_web_rules: web_tcp,
        web_suffix_rules,
        udp_wechat_rules: udp,
        tcp_direct_endpoints,
        tcp_direct_addresses,
        wechat_process_path_regexes,
        // Straight from the Service crate, not a second copy of the numbers: the rules emitted
        // from this plan and the WFP permit the Service renders are then the same surface by
        // construction. That is the whole reason the constant lives in
        // `tono_service_protocol` rather than once in each crate that needs it.
        reviewed_direct_ports: tono_service_protocol::REVIEWED_DIRECT_PORTS.to_vec(),
    };
    Ok((plan, endpoints))
}

#[cfg(test)]
mod tests {
    use super::{
        DIRECT_RENEW_FAILED_PREFIX, DIRECT_RENEW_STRICT_BLOCKED_PREFIX, DIRECT_RENEWAL_AMBIGUITY_GRACE,
        DirectRenewalFollowUp, DirectRenewalGrace, direct_renewal_follow_up,
    };
    use crate::core::service::DirectRenewalAmbiguous;
    use std::time::Duration;

    /// WIN-DIRECT-RENEW-AMBIGUITY: two renewal attempts that reached no Service verdict released a
    /// working session at once and ended its heartbeat, while the Service lease still held. That
    /// case alone now waits, within a grace counted from when the last granted renewal was sent:
    /// a slow reply must not stretch it past the Service's lease. A Service rejection acts at once.
    #[tokio::test(start_paused = true)]
    async fn transport_ambiguity_grace_counts_from_the_granted_send() {
        let ambiguous = anyhow::Error::from(DirectRenewalAmbiguous("pipe busy".into()));
        assert!(ambiguous.is::<DirectRenewalAmbiguous>());
        let rejected = anyhow::anyhow!("{DIRECT_RENEW_FAILED_PREFIX}: proof mismatched");
        assert!(!rejected.is::<DirectRenewalAmbiguous>());

        let mut grace = DirectRenewalGrace::default();
        assert!(!grace.retries(true), "no grace before this heartbeat had a renewal granted");
        let reply_delay = Duration::from_secs(30);
        grace
            .renew(async {
                tokio::time::sleep(reply_delay).await;
                Ok::<(), ()>(())
            })
            .await
            .unwrap();
        tokio::time::sleep(DIRECT_RENEWAL_AMBIGUITY_GRACE - reply_delay - Duration::from_secs(1)).await;
        assert!(grace.retries(true), "just inside the grace counted from the granted send");
        assert!(!grace.retries(false), "a Service verdict acts at once");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!grace.retries(true), "past it: the slow reply must not extend the grace");
    }

    #[test]
    fn a_direct_renewal_failure_releases_unless_the_kill_switch_is_strict() {
        assert_eq!(
            direct_renewal_follow_up(&format!(
                "{DIRECT_RENEW_FAILED_PREFIX}: proof mismatched; WFP was left unchanged"
            )),
            DirectRenewalFollowUp::SelectiveRelease
        );
        assert_eq!(
            direct_renewal_follow_up("connection refused"),
            DirectRenewalFollowUp::SelectiveRelease,
            "a transport failure never reached the handler and must not stay Blocked"
        );
        assert_eq!(
            direct_renewal_follow_up(&format!(
                "{DIRECT_RENEW_STRICT_BLOCKED_PREFIX}: strict kill switch kept traffic Blocked"
            )),
            DirectRenewalFollowUp::StrictKeepBlocked
        );
    }

    /// The Service admits DIRECT rules only in compiler shapes. Every rule the real
    /// compilers emit for a full plan (exact pins, signed-app paths, reviewed process
    /// media, China suffixes) must still pass, or DIRECT would never apply.
    #[test]
    fn the_service_admits_what_both_compilers_emit_for_direct() {
        let reference: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../../../docs/reports/sing-box-evaluation/migration-m0/reference.json"
        ))
        .unwrap();
        let nodes: Vec<tono_core::node::ValidatedNode> = reference["input"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| tono_core::node::admit_node(&serde_yaml_ng::to_value(node).unwrap()).unwrap())
            .collect();
        let plan = tono_core::config::DirectPlan {
            physical_interface: "Ethernet".into(),
            hosts: vec![("qq.com".into(), "101.1.2.3".into())],
            tcp_wechat_rules: vec![("qq.com".into(), "101.1.2.3".parse().unwrap(), 443)],
            tcp_web_rules: vec![],
            web_suffix_rules: vec![("aliyuncs.com".into(), 443), ("bilibili.com".into(), 80)],
            udp_wechat_rules: vec![("101.1.2.4".parse().unwrap(), 8000)],
            tcp_direct_endpoints: vec![],
            tcp_direct_addresses: vec![],
            wechat_process_path_regexes: vec![r"^C:\\Program Files\\Tencent\\WeChat\\".into()],
            reviewed_direct_ports: vec![80, 443, 8080],
        };
        let secret = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        let ports = tono_core::config::RuntimePorts {
            mixed_port: 29190,
            controller_port: 29191,
        };
        let routing = tono_core::CatalogRouting::default();
        let sing_box = super::super::core_select::sing_box_runtime_document(
            &nodes,
            "Fixture Beta",
            &routing,
            secret,
            ports,
            Some(&plan),
            0,
        )
        .unwrap();
        assert!(sing_box.contains("process_path_regex"));
        assert_eq!(tono_service_protocol::admit_sing_box_runtime(&sing_box), Ok(()));
        // #1280: the Service admits DIRECT only when the verified policy lists it, so what the
        // compiler derives from a plan must be listed by the policy that plan came from.
        let listing = r#"{"version":3,
            "domains":[{"host":"qq.com","ports":[443]}],
            "mediaEndpoints":[{"address":"101.1.2.4","ports":[8000]}],
            "directSuffixes":[{"host":"aliyuncs.com","ports":[443]},{"host":"bilibili.com","ports":[80]}]}"#;
        assert_eq!(
            tono_service_protocol::admit_sing_box_runtime_listed_by(&sing_box, listing, 1),
            Ok(())
        );
        let without_media = listing.replace("101.1.2.4", "101.1.2.99");
        assert!(
            tono_service_protocol::admit_sing_box_runtime_listed_by(&sing_box, &without_media, 1).is_err(),
            "a media address the policy does not list is refused"
        );

        let mihomo = tono_core::config::build_owned_runtime_with_ports(
            &nodes,
            "Fixture Beta",
            secret,
            Some(&plan),
            None,
            None,
            ports,
        )
        .unwrap();
        let yaml: serde_yaml_ng::Value = serde_yaml_ng::from_str(mihomo.yaml()).unwrap();
        let text = |value: &serde_yaml_ng::Value| value.as_str().unwrap_or("").to_string();
        let rules: Vec<String> = yaml["rules"].as_sequence().unwrap().iter().map(text).collect();
        assert!(
            rules
                .iter()
                .any(|rule| rule.contains("PROCESS-PATH-REGEX") && rule.ends_with("Tono-China-Direct"))
        );
        let proxies: Vec<(String, String)> = yaml["proxies"]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|proxy| (text(&proxy["name"]), text(&proxy["type"])))
            .collect();
        let groups: Vec<(String, Vec<String>)> = yaml["proxy-groups"]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|group| {
                let members = group["proxies"].as_sequence().unwrap().iter().map(text).collect();
                (text(&group["name"]), members)
            })
            .collect();
        let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
        let proxies: Vec<(&str, &str)> = proxies
            .iter()
            .map(|(name, kind)| (name.as_str(), kind.as_str()))
            .collect();
        let groups: Vec<(&str, Vec<&str>)> = groups
            .iter()
            .map(|(name, members)| (name.as_str(), members.iter().map(String::as_str).collect()))
            .collect();
        assert_eq!(
            tono_service_protocol::admit_mihomo_direct_rules(&rules, &proxies, &groups),
            Ok(())
        );
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;

    #[tokio::test]
    async fn sing_box_direct_replacement_waits_for_a_hot_switch_and_then_goes_stale() {
        let state = Arc::new(TonoState::for_test());
        let document = tono_core::policy::TonoTrafficPolicy {
            version: 1,
            domains: Vec::new(),
            media_endpoints: Vec::new(),
            web_domains: Vec::new(),
            direct_suffixes: Vec::new(),
            tcp_endpoints: Vec::new(),
            tcp_direct_addresses: Vec::new(),
        };
        let policy = CapturedTrafficPolicy {
            revision: 7,
            digest: "digest".into(),
            document: document.clone(),
        };
        {
            let mut inner = state.lock().await;
            inner.connect_generation = 12;
            inner.selected_node = Some("A".into());
            inner.policy_tracker = tono_core::policy::PolicyTracker::from_installed(7, "digest".into());
            inner.traffic_policy = Some(document);
        }
        // A hot switch to B owns the policy writer while its selector and endpoints settle.
        let switch = state.begin_policy_update().await;
        let admission = admit_sing_box_replacement(&state, 12, "A", &policy);
        tokio::pin!(admission);
        assert!(
            futures::poll!(&mut admission).is_pending(),
            "replacement must wait for the switch"
        );
        state.lock().await.selected_node = Some("B".into());
        drop(switch);
        let result = tokio::time::timeout(Duration::from_secs(5), admission).await.unwrap();
        assert!(
            matches!(result, Err(StageFailure::Stale)),
            "Core must not restart on the node the switch left"
        );
    }

    #[tokio::test]
    async fn stale_optional_discovery_cannot_clear_the_successors_direct_evidence() {
        let state = Arc::new(TonoState::for_test());
        {
            let mut inner = state.lock().await;
            inner.connect_generation = 12;
            inner.optional_direct_active = true;
            inner.applied_direct_interface = Some("successor-uplink".into());
            inner.optional_direct_skip = None;
        }
        // The detached predecessor's resolver completes after generation 12 committed DIRECT.
        skip_optional_direct_policy(&state, 11, "predecessor DNS timed out".into()).await;
        let inner = state.lock().await;
        assert!(inner.optional_direct_active, "a predecessor cannot disable the current overlay evidence");
        assert_eq!(inner.applied_direct_interface.as_deref(), Some("successor-uplink"));
        assert!(inner.optional_direct_skip.is_none(), "a stale failure must not be attributed to the successor");
    }

    fn signed_response(revision: i64, digest: &str, signature: Option<&str>) -> tono_core::policy::TonoTrafficPolicyResponse {
        tono_core::policy::TonoTrafficPolicyResponse {
            revision,
            json: r#"{"version":1}"#.into(),
            sha256: digest.into(),
            updated_at: None,
            signature: signature.map(str::to_owned),
        }
    }

    async fn sing_box_replacement_fixture(
        plan: &tono_core::config::DirectPlan,
        current_node: &str,
    ) -> (Arc<TonoState>, Result<Option<PendingDirectCommit>, StageFailure>) {
        sing_box_replacement_fixture_with(plan, current_node, Some(signed_response(7, "digest", Some("c2ln")))).await
    }

    async fn sing_box_replacement_fixture_with(
        plan: &tono_core::config::DirectPlan,
        current_node: &str,
        response: Option<tono_core::policy::TonoTrafficPolicyResponse>,
    ) -> (Arc<TonoState>, Result<Option<PendingDirectCommit>, StageFailure>) {
        let reference: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../../../docs/reports/sing-box-evaluation/migration-m0/reference.json"
        ))
        .unwrap();
        let nodes: Vec<tono_core::node::ValidatedNode> = reference["input"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| tono_core::node::admit_node(&serde_yaml_ng::to_value(node).unwrap()).unwrap())
            .collect();
        let state = Arc::new(TonoState::for_test());
        let document = tono_core::policy::TonoTrafficPolicy {
            version: 1,
            domains: Vec::new(),
            media_endpoints: Vec::new(),
            web_domains: Vec::new(),
            direct_suffixes: Vec::new(),
            tcp_endpoints: Vec::new(),
            tcp_direct_addresses: Vec::new(),
        };
        let policy = CapturedTrafficPolicy {
            revision: 7,
            digest: "digest".into(),
            document: document.clone(),
        };
        {
            let mut inner = state.lock().await;
            inner.connect_generation = 12;
            inner.selected_node = Some(current_node.into());
            inner.policy_tracker = tono_core::policy::PolicyTracker::from_installed(7, "digest".into());
            inner.traffic_policy = Some(document);
            inner.traffic_policy_response = response;
        }
        let session = OwnerSessionProof {
            generation: 3,
            token: "token".into(),
        };
        let node = nodes.iter().find(|node| node.name == "Fixture Beta").unwrap();
        let result = replace_sing_box_for_direct(
            &state,
            node,
            &nodes,
            None,
            None,
            None,
            12,
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
            29191,
            29190,
            &policy,
            &session,
            plan,
            Vec::new(),
            tono_service_protocol::REVIEWED_DIRECT_PORTS.to_vec(),
            plan.physical_interface.clone(),
        )
        .await;
        (state, result)
    }

    fn sing_box_fixture_plan() -> tono_core::config::DirectPlan {
        tono_core::config::DirectPlan {
            physical_interface: "Ethernet".into(),
            hosts: vec![("qq.com".into(), "101.1.2.3".into())],
            tcp_wechat_rules: vec![("qq.com".into(), "101.1.2.3".parse().unwrap(), 443)],
            tcp_web_rules: vec![],
            web_suffix_rules: vec![],
            udp_wechat_rules: vec![],
            tcp_direct_endpoints: vec![],
            tcp_direct_addresses: vec![],
            wechat_process_path_regexes: vec![r"^C:\\Program Files\\Tencent\\WeChat\\".into()],
            // What `build_direct_plan` hands over: the mihomo set, with 8000.
            reviewed_direct_ports: tono_service_protocol::REVIEWED_DIRECT_PORTS.to_vec(),
        }
    }

    /// #1247: the sing-box compiler refuses a reviewed process port outside {80, 443, 8080,
    /// 8443}. The App's plan carries 8000, so the compile used to be refused for every real
    /// plan. The plan is now compiled with the compiler's own set, and the stage moves on to the
    /// admission step, which here reports a hot switch (Stale) so no Service call is reached.
    #[tokio::test]
    async fn the_apps_reviewed_ports_reach_the_sing_box_compiler() {
        let (_state, result) = sing_box_replacement_fixture(&sing_box_fixture_plan(), "Another Node").await;
        assert!(
            matches!(result, Err(StageFailure::Stale)),
            "the compiler must accept the App's plan and the stage must reach admission"
        );
    }

    /// #1280: the Service binds DIRECT to the signed policy it is sent, so the App sends the
    /// exact signed response the captured document came from, or no overlay at all.
    #[test]
    fn only_the_signed_response_the_policy_came_from_is_sent_to_the_service() {
        let policy = CapturedTrafficPolicy {
            revision: 7,
            digest: "digest".into(),
            document: tono_core::policy::TonoTrafficPolicy {
                version: 1,
                domains: Vec::new(),
                media_endpoints: Vec::new(),
                web_domains: Vec::new(),
                direct_suffixes: Vec::new(),
                tcp_endpoints: Vec::new(),
                tcp_direct_addresses: Vec::new(),
            },
        };
        let sent = signed_policy_for(Some(&signed_response(7, "digest", Some("c2ln"))), &policy).unwrap();
        assert_eq!((sent.revision, sent.json.as_str(), sent.signature.as_str()), (7, r#"{"version":1}"#, "c2ln"));
        assert!(signed_policy_for(None, &policy).is_none());
        assert!(signed_policy_for(Some(&signed_response(7, "digest", None)), &policy).is_none());
        assert!(signed_policy_for(Some(&signed_response(7, "digest", Some(""))), &policy).is_none());
        assert!(signed_policy_for(Some(&signed_response(8, "digest", Some("c2ln"))), &policy).is_none());
        assert!(signed_policy_for(Some(&signed_response(7, "other", Some("c2ln"))), &policy).is_none());
    }

    #[tokio::test]
    async fn a_missing_signed_policy_skips_the_overlay_and_keeps_the_exit() {
        let (state, result) =
            sing_box_replacement_fixture_with(&sing_box_fixture_plan(), "Fixture Beta", None).await;
        assert!(matches!(result, Ok(None)), "no signed policy must not be a stage error");
        let inner = state.lock().await;
        assert!(!inner.optional_direct_active);
        assert!(
            inner
                .optional_direct_skip
                .as_deref()
                .is_some_and(|reason| reason.contains("no signed traffic policy")),
            "{:?}",
            inner.optional_direct_skip
        );
    }

    /// #1247: the DIRECT overlay is optional, so a compiler refusal leaves the connection on the
    /// exit. It used to surface as a stage error that fails the connect.
    #[tokio::test]
    async fn a_sing_box_compile_refusal_skips_the_overlay_and_keeps_the_exit() {
        let mut plan = sing_box_fixture_plan();
        // The compiler refuses a web suffix when no signed-app path regex is present.
        plan.web_suffix_rules = vec![("aliyuncs.com".into(), 443)];
        plan.wechat_process_path_regexes = Vec::new();
        let (state, result) = sing_box_replacement_fixture(&plan, "Fixture Beta").await;
        assert!(matches!(result, Ok(None)), "a refused overlay must not be a stage error");
        let inner = state.lock().await;
        assert!(!inner.optional_direct_active);
        assert!(
            inner
                .optional_direct_skip
                .as_deref()
                .is_some_and(|reason| reason.contains("refused the optional DIRECT overlay")),
            "{:?}",
            inner.optional_direct_skip
        );
    }

    #[test]
    fn signed_v5_tcp_direct_only_plan_emits_sing_box_rules_and_keeps_ai_blocked() {
        let reference: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../../../docs/reports/sing-box-evaluation/migration-m0/reference.json"
        ))
        .unwrap();
        let nodes: Vec<tono_core::node::ValidatedNode> = reference["input"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| tono_core::node::admit_node(&serde_yaml_ng::to_value(node).unwrap()).unwrap())
            .collect();
        let node = nodes.iter().find(|n| n.name == "Fixture Beta").unwrap();
        let tcp_eps = vec![tono_core::policy::PolicyMedia {
            address: "139.224.114.71".into(),
            ports: vec![55300],
        }];
        let tcp_addrs = vec!["103.253.207.41".to_string(), "81.69.152.51".to_string()];
        let (plan, endpoints) = build_direct_plan_with_signed_tcp(
            "Ethernet".into(),
            &[],
            &[],
            &[],
            &[],
            &tcp_eps,
            &tcp_addrs,
            node,
            Vec::new(),
            true,
        )
        .unwrap();
        assert_eq!(plan.tcp_direct_endpoints, vec![("139.224.114.71".parse().unwrap(), 55300)]);
        assert_eq!(
            plan.tcp_direct_addresses,
            vec![
                "81.69.152.51".parse::<std::net::Ipv4Addr>().unwrap(),
                "103.253.207.41".parse::<std::net::Ipv4Addr>().unwrap(),
            ]
        );
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].port, 55300);

        let document = super::super::core_select::sing_box_runtime_document(
            &nodes,
            "Fixture Beta",
            &tono_core::CatalogRouting::default(),
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
            tono_core::config::RuntimePorts {
                mixed_port: 29190,
                controller_port: 29191,
            },
            Some(&plan),
            0,
        )
        .unwrap();
        let expected = expected_clash_api_rules(&document).unwrap();
        assert!(sing_box_rules_keep_ai_blocked(&expected, false));
        assert!(expected.iter().any(|r| {
            r.payload.contains("139.224.114.71/32")
                && r.payload.contains("port=55300")
                && r.proxy == "route(Tono-China-Direct)"
        }));
        assert!(expected.iter().any(|r| {
            r.payload.contains("103.253.207.41/32") && r.proxy == "route(Tono-China-Direct)"
        }));
    }
    use tokio::io::AsyncReadExt as _;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn disconnect_cancels_a_stalled_direct_reload_before_release_writer_admission() {
        let state = Arc::new(TonoState::for_test());
        let cancellation = state.lock().await.connect_cancellation.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (requested, request_seen) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut bytes = [0; 1024];
            while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                let count = socket.read(&mut bytes).await.unwrap();
                assert!(count > 0 && request.len() < 4096);
                request.extend_from_slice(&bytes[..count]);
            }
            assert!(request.starts_with(b"PUT /configs?force=true "));
            requested.send(()).unwrap();
            // One stalled Core handler: it accepts the actual reload but never answers.
            std::future::pending::<()>().await;
        });
        let mutation = state.begin_connect_mutation().await;
        let (reconciling, reconciliation_started) = oneshot::channel();
        let (reconciled, reconciliation_done) = oneshot::channel();
        let worker = tokio::spawn(async move {
            let _mutation = mutation;
            let result = wait_direct_controller(&cancellation,
                reload_controller_config("fixture-secret", port, "fixture.yaml"),
            ).await;
            reconciling.send(matches!(result, Err(StageFailure::Stale))).unwrap();
            // Inject only the Service retraction boundary. The real owner retains its reader
            // until this non-cancellable step has finished.
            reconciliation_done.await.unwrap();
        });
        tokio::time::timeout(Duration::from_secs(5), request_seen).await.unwrap().unwrap();
        state.lock().await.invalidate_connection(true);
        let cancelled = tokio::time::timeout(Duration::from_secs(5), reconciliation_started).await;
        if cancelled.is_err() {
            worker.abort();
            server.abort();
        }
        assert!(cancelled.expect("Restore must not wait for both 60-second reload attempts").unwrap());
        let writer = state.begin_privileged_release();
        tokio::pin!(writer);
        assert!(futures::poll!(&mut writer).is_pending(), "retraction still owns the reader");
        reconciled.send(()).unwrap();
        drop(tokio::time::timeout(Duration::from_secs(5), writer).await.unwrap());
        worker.await.unwrap();
        server.abort();
    }
}
