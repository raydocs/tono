//! Selected-exit switch and vanish. Generation bump stays with the parent connect owner.

use std::sync::Arc;
use std::time::Duration;
use tauri::AppHandle;
use tono_core::{node::ValidatedNode, EXIT_GROUP_NAME};
use tono_logging::{Type, logging};
use tono_plugin_core::{MihomoExt as _, models::Protocol};
use crate::core::service;
use crate::process::AsyncHandler;
use crate::tono::{
    audit::AuditEvent, catalog_sync, commands, connection_plan::guard_rejection_is_transient, state::TonoState,
};
use super::{
    Attempt, BoxedTask, attempt_for_generation, fail_connect, seed_autostart_after_connect,
};
use super::controller::{controller_client, controller_url, fetch_connections, select_exit_group, select_proxy_group};
use super::endpoints::{proxy_endpoints_for, unique_proxy_endpoints};
use super::probes::verify_tun_data_plane;
use super::reconnect::schedule_reconnect_for_generation;

/// The selected node vanished from a new catalog while a tunnel was up —
/// release non-strict protection through DNS → Core → WFP, then retain the AI hold.
/// Strict mode keeps blocking; both wait for a surviving node (no auto-reconnect).
pub async fn selected_node_vanished(state: Arc<TonoState>, app: AppHandle, expected_generation: u64) {
    // Own the writer in the detached worker so fail-open can transfer it to release.
    let result = tokio::spawn(async move {
        let resync_state = Arc::clone(&state);
        let resync_app = app.clone();
        let emit_app = app.clone();
        let release_state = Arc::clone(&state);
        let release_app = app.clone();
        selected_node_vanished_with(
            state,
            expected_generation,
            || super::monitor::spawn_protection_resync(&resync_state, &resync_app),
            move |status| commands::emit_status(&emit_app, &status),
            move |guard, apply_narrow| {
                let state = Arc::clone(&release_state);
                let app = release_app.clone();
                async move {
                    if apply_narrow {
                        super::disconnect::release_explicit_applying_narrow_with_guard(&state, &app, guard).await
                    } else {
                        super::disconnect::release_explicit_with_guard(&state, &app, guard).await
                    }
                }
            },
            || service::tono_stop_core(false),
            service::tono_service_status_snapshot,
            Duration::from_millis(500),
        )
        .await
    })
    .await;
    if let Err(error) = result {
        logging!(error, Type::Service, "Tono: catalog teardown worker failed; keeping protection: {error}");
    }
}

async fn selected_node_vanished_with<SpawnResync, EmitStatus, Release, ReleaseFut, Stop, StopFut, Snap, SnapFut>(
    state: Arc<TonoState>,
    expected_generation: u64,
    spawn_resync: SpawnResync,
    mut emit_status: EmitStatus,
    release: Release,
    stop_core: Stop,
    snapshot: Snap,
    retry_delay: Duration,
) -> bool
where
    SpawnResync: FnOnce() -> tauri::async_runtime::JoinHandle<()>,
    EmitStatus: FnMut(commands::TonoStatus),
    Release: FnOnce(Option<tokio::sync::OwnedRwLockWriteGuard<()>>, bool) -> ReleaseFut,
    ReleaseFut: std::future::Future<Output = Result<(), String>>,
    Stop: FnMut() -> StopFut,
    StopFut: std::future::Future<Output = anyhow::Result<()>>,
    Snap: FnMut() -> SnapFut,
    SnapFut: std::future::Future<Output = anyhow::Result<tono_service_protocol::ServiceStatusSnapshot>>,
{
    let mut guard = Some(state.begin_privileged_release().await);
    let releases = vanished_exit_releases(state.lock().await.session_mode.is_three_tier());
    let (generation, initial_status) = {
        let mut inner = state.lock().await;
        let active = inner.fsm.status().is_connected || inner.fsm.status().is_connecting;
        // A queued catalog decision cannot adopt a replacement runtime or undo
        // a newer user selection. Idle shrink must not stomp a releaser's intent.
        if inner.connect_generation != expected_generation || !inner.catalog_requires_choice || !active {
            return false;
        }
        // A non-strict catalog teardown also releases any late connection commit.
        inner.invalidate_connection(releases);
        if !releases {
            inner.pending_core_stop_reconciliation = true;
        }
        // Withdraw Connected before IPC so a new choice cannot hot-switch a
        // runtime being stopped. A retry must enter normal guarded startup.
        if inner.fsm.status().is_connected {
            inner.fsm.tunnel_died();
        } else {
            // Keep the armed latch for an unverified attempt; connect_failed
            // could clear it while the Service still blocks traffic.
            inner.fsm.initial_release_failed();
        }
        // R2-F2: a strict hold or failed release can idle in Protected Offline;
        // keep its Service-truth poll until release is proved.
        super::monitor::ensure_protection_resync_locked(&mut inner, spawn_resync);
        let initial_status = releases.then(|| commands::status_of(&inner));
        (inner.connect_generation, initial_status)
    };
    if let Some(status) = initial_status {
        emit_status(status);
    }
    let core_stop_confirmed = if releases {
        drop(stop_core);
        drop(snapshot);
        logging!(warn, Type::Service, "Tono: 选中节点从新目录中消失，释放非严格保护并等待选择");
        // Transfer the writer; reacquiring it here would deadlock the normal release.
        if let Err(error) = release_after_catalog_vanish(guard.take(), release).await {
            logging!(warn, Type::Service, "Tono: catalog fail-open requires reconciliation: {error}");
        }
        true
    } else {
        drop(release);
        logging!(warn, Type::Service, "Tono: 选中节点从新目录中消失，停止核心但保持严格封锁");
        // Stop(false) restricts WFP under the Service lifecycle lock. Reconcile
        // Core stop with a retry/snapshot check and retain pending reconciliation
        // for the protection resync loop if confirmation fails.
        reconcile_three_tier_core_stop_with(
            &state,
            generation,
            stop_core,
            snapshot,
            retry_delay,
        )
        .await
    };

    let (vanished_node, final_status, log_protected_offline) = {
        let mut inner = state.lock().await;
        // Disconnect may have retired us while waiting for the exclusive guard.
        // Its FSM state is authoritative, including an armed failed-release state.
        if inner.connect_generation != generation {
            return true;
        }
        inner.controller_secret = None;
        inner.controller_port = None;
        let vanished_node = inner.selected_node.clone();
        let protection_blocked = inner.fsm.status().is_protection_blocked;
        let core_stop_pending = inner.pending_core_stop_reconciliation;
        (
            vanished_node,
            commands::status_of(&inner),
            protection_blocked && core_stop_confirmed && !core_stop_pending,
        )
    };
    emit_status(final_status);
    if let Some(node) = vanished_node {
        state.audit().log(AuditEvent::SelectionVanished { node });
    }
    if log_protected_offline {
        state.audit().log(AuditEvent::ProtectedOffline {
            reason: "catalogSelectionVanished",
        });
    }
    true
}

/// Transfer automatic catalog teardown's writer to the coordinated release.
/// Explicit user restoration and automatic recovery have different AI-hold intent.
async fn release_after_catalog_vanish<G, F>(
    guard: Option<G>,
    release: impl FnOnce(Option<G>, bool) -> F,
) -> Result<(), String>
where
    F: std::future::Future<Output = Result<(), String>>,
{
    release(guard, true).await
}

fn vanished_exit_releases(strict_kill_switch: bool) -> bool {
    !strict_kill_switch
}

/// Connected node switch: keep the core and WinTUN, widen WFP to old ∪ new,
/// move the Mihomo selector, prove the new exit, then drop leftover sockets
/// on the previous destination and shrink WFP to new-only.
///
/// `generation` is the connect generation the switch was spawned under; a
/// newer bump (another switch, disconnect, sign-out) retires it silently.
/// Put the selection back and tell the UI about it.
///
/// `tono_select_server` writes `selected_node` and emits before this task even
/// starts, so every branch below that gives up on the switch has to undo that
/// claim. Without it the node card, the tray, and the dashboard all showed the
/// exit the user picked while every byte still left through the old one — and
/// nothing ever corrected it, because the stored selection was the new name.
pub(super) async fn restore_selected_node(
    state: &Arc<TonoState>,
    app: &AppHandle,
    generation: u64,
    previous_name: &str,
) {
    if previous_name.is_empty() {
        return;
    }
    let mut inner = state.lock().await;
    // A newer operation owns the state; it will publish its own selection.
    if inner.connect_generation != generation {
        return;
    }
    if inner.selected_node.as_deref() == Some(previous_name) {
        return;
    }
    let catalog_dir = inner.catalog_dir.clone();
    if let Err(error) = restore_selection_value(&mut inner.selected_node, &catalog_dir, previous_name) {
        logging!(warn, Type::Service, "Tono: could not persist rolled-back selection: {error:#}");
    }
    // Under the lock, like every status publisher (H16-C-F3).
    commands::emit_status(app, &commands::status_of(&inner));
}

fn restore_selection_value(
    selected: &mut Option<String>,
    catalog_dir: &std::path::Path,
    previous_name: &str,
) -> anyhow::Result<()> {
    *selected = Some(previous_name.to_string());
    // The selection command persisted the requested node before dispatch. A proved rollback
    // must restore that file too, or next launch silently retries the rejected new node.
    crate::tono::state::save_selection(catalog_dir, previous_name)
}

/// What a switch worker does with the published selection once it owns the lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PendingSwitch {
    /// A newer generation owns the session. This includes the reconnect that a wake or
    /// network-change recovery admits while the worker waits: that attempt dials the published
    /// target, so rolling back would relabel it with the exit the user was leaving.
    Retired,
    /// A connect admitted before the selection was published is dialling the previous exit.
    RestorePrevious,
    /// Not connected: the published name is simply the choice for the next connect.
    KeepForNextConnect,
    Proceed,
}

pub(super) fn pending_switch(inner: &crate::tono::state::TonoInner, generation: u64) -> PendingSwitch {
    let status = inner.fsm.status();
    if inner.connect_generation != generation {
        PendingSwitch::Retired
    } else if status.is_connected {
        PendingSwitch::Proceed
    } else if status.is_connecting {
        PendingSwitch::RestorePrevious
    } else {
        PendingSwitch::KeepForNextConnect
    }
}

pub(super) fn hot_switch_allowed(previous: Option<&ValidatedNode>, next: &ValidatedNode) -> bool {
    previous.is_some_and(|previous| previous.is_hysteria2() == next.is_hysteria2())
}

pub(super) fn hot_switch_requires_cold_for_tun_exclusions(
    sing_box_core: bool,
    live_excluded_ips: &std::collections::BTreeSet<String>,
    new_endpoints: &[tono_service_protocol::ProxyEndpoint],
) -> bool {
    if !sing_box_core {
        return false;
    }
    let new_ips: std::collections::BTreeSet<&str> =
        new_endpoints.iter().map(|endpoint| endpoint.ip.as_str()).collect();
    live_excluded_ips.len() != new_ips.len()
        || !live_excluded_ips.iter().all(|ip| new_ips.contains(ip.as_str()))
}

pub async fn switch_selected_node(
    state: Arc<TonoState>,
    app: AppHandle,
    generation: u64,
    previous_name: String,
    next_name: String,
) {
    // The catalog owner keeps this worker detached and holds the policy writer. Own the Core
    // exclusively too, before reading its session: a retired switch must never adopt B's proof.
    let guard = state.begin_privileged_release().await;
    if state.lock().await.session_mode.is_three_tier() {
        restore_selected_node(&state, &app, generation, &previous_name).await;
        return;
    }
    let snapshot = {
        let inner = state.lock().await;
        match pending_switch(&inner, generation) {
            PendingSwitch::Proceed => {}
            PendingSwitch::Retired | PendingSwitch::KeepForNextConnect => return,
            PendingSwitch::RestorePrevious => {
                drop(inner);
                restore_selected_node(&state, &app, generation, &previous_name).await;
                return;
            }
        }
        // A17: the live runtime may dial the previous node's hy2 block automatically.
        // Judge the hot switch, its endpoints, rollback and socket cleanup by the exact
        // node the runtime dials (admitted before Connected); the base name stays the
        // UI selection only.
        let previous = match inner.hy2_switch.live_exit() {
            Some(live)
                if live.is_hysteria2()
                    && !tono_core::is_hy2_catalog_name(&previous_name)
                    && tono_core::catalog_base_name(&live.name) == previous_name =>
            {
                Some(live.clone())
            }
            _ => inner
                .nodes
                .iter()
                .find(|node| node.name == previous_name)
                .cloned(),
        };
        let next = inner.nodes.iter().find(|node| node.name == next_name).cloned();
        let routing = inner.routing.clone();
        let nodes = inner.nodes.clone();
        let secret = inner.controller_secret.clone();
        let port = inner.controller_port;
        let ai_home = inner.session_mode.is_ai_home();
        let sing_box_core = inner.sing_box_core;
        let live_tun_excluded_ips = inner.live_tun_excluded_ips.clone();
        (previous, next, routing, nodes, secret, port, ai_home, sing_box_core, live_tun_excluded_ips)
    };
    let (previous, next, routing, nodes, secret, port, ai_home, sing_box_core, live_tun_excluded_ips) = snapshot;
    // The controller proxy the runtime dials now (` · hy2` for an automatic hop).
    let previous_dial = previous
        .as_ref()
        .map_or_else(|| previous_name.clone(), |node| node.name.clone());
    let Some(next) = next else {
        restore_selected_node(&state, &app, generation, &previous_name).await;
        return;
    };
    // AI Home compiles `route_exclude_address` for the selected exit and forbids in-place
    // endpoint mutations; UDP fallback rules are also fixed when the runtime is built.
    if ai_home || !hot_switch_allowed(previous.as_ref(), &next) {
        cold_switch_selected_node(state, app, generation, guard).await;
        return;
    }
    let old_endpoints = previous
        .as_ref()
        .map(|node| proxy_endpoints_for(node, &nodes, routing.as_ref()))
        .unwrap_or_default();
    let new_endpoints = proxy_endpoints_for(&next, &nodes, routing.as_ref());
    if hot_switch_requires_cold_for_tun_exclusions(sing_box_core, &live_tun_excluded_ips, &new_endpoints) {
        cold_switch_selected_node(state, app, generation, guard).await;
        return;
    }
    let home_tunnel_switch = routing
        .as_ref()
        .and_then(|routing| routing.home_tunnel.as_ref())
        .map(|tunnel| {
            let old_home = tono_core::select_home_tunnel_exit(&previous_dial, &nodes, tunnel);
            let new_home = tono_core::select_home_tunnel_exit(&next_name, &nodes, tunnel);
            (
                old_home.map(|home| (home.name.clone(), home.server)),
                new_home.map(|home| (home.name.clone(), home.server)),
            )
        });
    let home_switch_tags = match home_tunnel_switch {
        Some((Some((old_name, old_ip)), Some((new_name, new_ip)))) if old_name != new_name => {
            if old_ip != new_ip {
                cold_switch_selected_node(state, app, generation, guard).await;
                return;
            }
            Some((
                format!("{}{}", tono_core::HOME_TUNNEL_OUTBOUND_PREFIX, old_name),
                format!("{}{}", tono_core::HOME_TUNNEL_OUTBOUND_PREFIX, new_name),
            ))
        }
        Some((old_home, new_home)) if old_home != new_home => {
            cold_switch_selected_node(state, app, generation, guard).await;
            return;
        }
        _ => None,
    };
    let union = unique_proxy_endpoints([&old_endpoints[..], &new_endpoints[..]].concat());
    if union.is_empty() {
        restore_selected_node(&state, &app, generation, &previous_name).await;
        return;
    }

    let session = match service::active_service_session() {
        Ok(session) => session,
        Err(error) => {
            logging!(
                warn,
                Type::Service,
                "Tono: hot switch missing Service session ({error:#}); falling back to cold switch"
            );
            cold_switch_selected_node(state, app, generation, guard).await;
            return;
        }
    };
    if let Err(error) = service::tono_replace_proxy_endpoints(&session, union).await {
        logging!(
            warn,
            Type::Service,
            "Tono: hot switch could not widen WFP ({error:#}); falling back to cold switch"
        );
        cold_switch_selected_node(state, app, generation, guard).await;
        return;
    }
    if state.lock().await.connect_generation != generation {
        let _ = service::tono_replace_proxy_endpoints(&session, old_endpoints).await;
        return;
    }

    let Some((secret, port)) = secret.zip(port) else {
        let _ = service::tono_replace_proxy_endpoints(&session, old_endpoints).await;
        cold_switch_selected_node(state, app, generation, guard).await;
        return;
    };
    if let Err(error) = select_exit_group(&secret, port, &next_name).await {
        logging!(
            warn,
            Type::Service,
            "Tono: selector switch failed ({error}); falling back to cold switch"
        );
        let _ = service::tono_replace_proxy_endpoints(&session, old_endpoints).await;
        // Keep the user's new selection. A catalog-grown node is missing from the live
        // controller; rebuilding the runtime with WFP still armed is the only way to admit it.
        cold_switch_selected_node(state, app, generation, guard).await;
        return;
    }
    if let Some((_, new_home_tag)) = &home_switch_tags {
        if let Err(error) = select_proxy_group(
            &secret,
            port,
            tono_core::config::HOME_SOCKS5_OUTBOUND_NAME,
            new_home_tag,
        )
        .await
        {
            logging!(
                warn,
                Type::Service,
                "Tono: home selector switch failed ({error}); falling back to cold switch"
            );
            let _ = select_exit_group(&secret, port, &previous_dial).await;
            let _ = service::tono_replace_proxy_endpoints(&session, old_endpoints).await;
            cold_switch_selected_node(state, app, generation, guard).await;
            return;
        }
    }
    if state.lock().await.connect_generation != generation {
        let _ = select_exit_group(&secret, port, &previous_dial).await;
        if let Some((old_home_tag, _)) = &home_switch_tags {
            let _ = select_proxy_group(
                &secret,
                port,
                tono_core::config::HOME_SOCKS5_OUTBOUND_NAME,
                old_home_tag,
            )
            .await;
        }
        let _ = service::tono_replace_proxy_endpoints(&session, old_endpoints).await;
        return;
    }

    if let Err(error) = verify_tun_data_plane().await {
        logging!(
            warn,
            Type::Service,
            "Tono: new exit failed protected probe ({error}); rolling back"
        );
        // A working probe alone cannot prove rollback: the selector and exact old-only
        // permissions must both have committed. Preserve the requested choice if either fails.
        let rollback = async {
            if previous_name.is_empty() {
                anyhow::bail!("previous exit is unavailable for rollback");
            }
            anyhow::ensure!(state.lock().await.connect_generation == generation, "switch retired");
            select_exit_group(&secret, port, &previous_dial).await.map_err(anyhow::Error::msg)?;
            if let Some((old_home_tag, _)) = &home_switch_tags {
                select_proxy_group(
                    &secret,
                    port,
                    tono_core::config::HOME_SOCKS5_OUTBOUND_NAME,
                    old_home_tag,
                )
                .await
                .map_err(anyhow::Error::msg)?;
            }
            verify_tun_data_plane().await.map_err(anyhow::Error::msg)?;
            anyhow::ensure!(state.lock().await.connect_generation == generation, "switch retired");
            service::tono_replace_proxy_endpoints(&session, old_endpoints.clone()).await?;
            Ok(())
        };
        if converge_or_recover(
            rollback,
            cold_switch_selected_node(Arc::clone(&state), app.clone(), generation, guard),
        ).await {
            restore_selected_node(&state, &app, generation, &previous_name).await;
        }
        return;
    }

    close_connections_bound_to(&state, generation, &previous_dial).await;
    if let Some((old_home_tag, _)) = &home_switch_tags {
        close_connections_bound_to(&state, generation, old_home_tag).await;
    }
    if state.lock().await.connect_generation != generation {
        return;
    }
    if !converge_or_recover(
        service::tono_replace_proxy_endpoints(&session, new_endpoints),
        cold_switch_selected_node(Arc::clone(&state), app.clone(), generation, guard),
    ).await {
        return;
    }
    let inner = state.lock().await;
    if inner.connect_generation == generation {
        commands::emit_status(&app, &commands::status_of(&inner));
    }
}

/// The verified selector is not a completed switch until the exact endpoint set commits.
/// Both forward convergence and rollback use this boundary. The recovery future is lazy:
/// only failure enters the existing generation-checked, keep-armed cold-switch owner.
async fn converge_or_recover(
    convergence: impl std::future::Future<Output = anyhow::Result<()>>,
    recovery: impl std::future::Future<Output = ()>,
) -> bool {
    if let Err(error) = convergence.await {
        logging!(warn, Type::Service, "Tono: switch protection did not converge ({error:#}); recovering with WFP armed");
        recovery.await;
        return false;
    }
    true
}

pub(super) async fn cold_switch_selected_node(
    state: Arc<TonoState>, app: AppHandle, generation: u64,
    guard: tokio::sync::OwnedRwLockWriteGuard<()>,
) {
    {
        let mut inner = state.lock().await;
        if inner.connect_generation != generation || inner.session_mode.is_three_tier() {
            return;
        }
        if !inner.fsm.status().is_connected && !inner.fsm.status().is_connecting {
            return;
        }
        inner.controller_secret = None;
        inner.controller_port = None;
        if inner.fsm.status().is_connected {
            inner.fsm.tunnel_died();
        } else {
            inner.fsm.initial_release_failed();
        }
        commands::emit_status(&app, &commands::status_of(&inner));
        // R2-F2: same armed idle state as the strict vanish path; the re-entry attempt below may
        // be guard-rejected, and the barrier's Service truth must not go unwatched then.
        super::monitor::ensure_protection_resync_locked(&mut inner, || {
            super::monitor::spawn_protection_resync(&state, &app)
        });
    }
    let _ = service::tono_stop_core(false).await;
    // Startup and failure reconciliation acquire their own lifecycle ownership. Transfer only
    // the generation into re-entry; holding this writer across either path would deadlock.
    drop(guard);
    if state.lock().await.connect_generation != generation {
        return;
    }
    match attempt_for_generation(&state, &app, Some(generation)).await {
        Attempt::Failed { generation, error, account_owner } => {
            if fail_connect(&state, &app, generation, error, account_owner).await {
                super::reconnect::follow_failed_reconnect(&state, &app, generation).await;
            }
        }
        Attempt::GuardRejected(reason) if guard_rejection_is_transient(&reason) => {
            logging!(info, Type::Service, "Tono: 节点切换被暂态守卫拒绝，稍后重试: {reason}");
            schedule_reconnect_for_generation(&state, &app, generation).await;
        }
        Attempt::Connected => seed_autostart_after_connect(),
        Attempt::GuardRejected(_) | Attempt::Stale => {}
    }
}

pub(super) const STRICT_ROUTING_CHANGED_ERROR: &str =
    "TONO_STRICT_ROUTING_CHANGED: Your routing configuration changed. Strict mode is still blocking traffic. Click Restore internet before reconnecting.";

pub(super) fn prepare_three_tier_routing_change_teardown(
    inner: &mut crate::tono::state::TonoInner,
    generation: u64,
) -> Option<u64> {
    if inner.connect_generation != generation
        || !inner.session_mode.is_three_tier()
        || !inner.fsm.status().is_connected
        || inner.fsm.status().is_connecting
        || inner.fsm.status().is_disconnecting
    {
        return None;
    }
    inner.invalidate_connection(false);
    inner.pending_core_stop_reconciliation = true;
    let _ = inner.fsm.tunnel_died();
    inner.controller_secret = None;
    inner.controller_port = None;
    inner.connect_error = Some(STRICT_ROUTING_CHANGED_ERROR.to_string());
    inner.connect_error_at_ms = Some(commands::epoch_millis());
    Some(inner.connect_generation)
}

/// Ensure the stale Strict Three-Tier Core is stopped before declaring teardown
/// settled. Retries once on transient IPC error and checks Service snapshots to
/// see whether the Core already exited; if stop remains unproven, clears stale
/// live WFP evidence and keeps `pending_core_stop_reconciliation = true` so
/// `protection_resync_loop` keeps retrying while WFP remains armed.
pub(super) async fn reconcile_three_tier_core_stop_with<Stop, StopFut, Snap, SnapFut>(
    state: &Arc<TonoState>,
    teardown_generation: u64,
    mut stop_core: Stop,
    mut snapshot: Snap,
    retry_delay: Duration,
) -> bool
where
    Stop: FnMut() -> StopFut,
    StopFut: std::future::Future<Output = anyhow::Result<()>>,
    Snap: FnMut() -> SnapFut,
    SnapFut: std::future::Future<Output = anyhow::Result<tono_service_protocol::ServiceStatusSnapshot>>,
{
    for attempt in 1..=2 {
        match stop_core().await {
            Ok(()) => {
                let post_stop_kill_switch = snapshot().await.ok().and_then(|snap| snap.kill_switch);
                let mut inner = state.lock().await;
                if inner.connect_generation == teardown_generation {
                    inner.pending_core_stop_reconciliation = false;
                    if let Some(kill_switch) = post_stop_kill_switch {
                        commands::quit::apply_service_kill_switch(&mut inner, Some(kill_switch));
                    }
                }
                return true;
            }
            Err(error) => {
                logging!(
                    warn,
                    Type::Service,
                    "Tono: 严格模式停止旧核心失败（尝试 {attempt}/2）: {error:#}"
                );
                if let Ok(snap) = snapshot().await
                    && super::monitor::snapshot_proves_core_stopped(&snap)
                {
                    let mut inner = state.lock().await;
                    if inner.connect_generation == teardown_generation {
                        inner.pending_core_stop_reconciliation = false;
                        if let Some(kill_switch) = snap.kill_switch {
                            commands::quit::apply_service_kill_switch(&mut inner, Some(kill_switch));
                        }
                    }
                    logging!(
                        info,
                        Type::Service,
                        "Tono: 停止响应异常但 Service 状态已证明严格模式旧核心已停止"
                    );
                    return true;
                }
            }
        }
        if attempt == 1 {
            if !retry_delay.is_zero() {
                tokio::time::sleep(retry_delay).await;
            }
            if state.lock().await.connect_generation != teardown_generation {
                return false;
            }
        }
    }
    let mut inner = state.lock().await;
    if inner.connect_generation == teardown_generation {
        inner.kill_switch = None;
    }
    logging!(
        warn,
        Type::Service,
        "Tono: 严格模式旧核心停止未确认，保持严格封锁并交由保护同步循环继续重试停止"
    );
    false
}

async fn teardown_three_tier_for_catalog_routing_change_with<SpawnResync, EmitStatus, Stop, StopFut, Snap, SnapFut>(
    state: &Arc<TonoState>,
    generation: u64,
    spawn_resync: SpawnResync,
    mut emit_status: EmitStatus,
    stop_core: Stop,
    snapshot: Snap,
    retry_delay: Duration,
) -> bool
where
    SpawnResync: FnOnce() -> tauri::async_runtime::JoinHandle<()>,
    EmitStatus: FnMut(commands::TonoStatus),
    Stop: FnMut() -> StopFut,
    StopFut: std::future::Future<Output = anyhow::Result<()>>,
    Snap: FnMut() -> SnapFut,
    SnapFut: std::future::Future<Output = anyhow::Result<tono_service_protocol::ServiceStatusSnapshot>>,
{
    let teardown_generation = {
        let mut inner = state.lock().await;
        let Some(teardown_generation) =
            prepare_three_tier_routing_change_teardown(&mut inner, generation)
        else {
            return false;
        };
        super::monitor::ensure_protection_resync_locked(&mut inner, spawn_resync);
        teardown_generation
    };
    logging!(
        warn,
        Type::Service,
        "Tono: 严格模式目录路由已变更，停止旧核心并保持严格封锁等待恢复正常网络后重连"
    );
    let core_stop_confirmed = reconcile_three_tier_core_stop_with(
        state,
        teardown_generation,
        stop_core,
        snapshot,
        retry_delay,
    )
    .await;
    let (status, log_protected_offline) = {
        let inner = state.lock().await;
        if inner.connect_generation != teardown_generation {
            return true;
        }
        let protection_blocked = inner.fsm.status().is_protection_blocked;
        let core_stop_pending = inner.pending_core_stop_reconciliation;
        (
            commands::status_of(&inner),
            protection_blocked && core_stop_confirmed && !core_stop_pending,
        )
    };
    emit_status(status);
    if log_protected_offline {
        state.audit().log(AuditEvent::ProtectedOffline {
            reason: "catalogRoutingChanged",
        });
    }
    true
}

/// Called by the detached catalog owner while it retains selection/policy ownership.
pub(crate) async fn rebuild_for_catalog_routing_change(state: Arc<TonoState>, app: AppHandle, generation: u64) {
    let guard = state.begin_privileged_release().await;
    let is_three_tier = state.lock().await.session_mode.is_three_tier();
    if is_three_tier {
        let resync_state = Arc::clone(&state);
        let resync_app = app.clone();
        let _ = teardown_three_tier_for_catalog_routing_change_with(
            &state,
            generation,
            || super::monitor::spawn_protection_resync(&resync_state, &resync_app),
            |status| commands::emit_status(&app, &status),
            || service::tono_stop_core(false),
            service::tono_service_status_snapshot,
            Duration::from_millis(500),
        )
        .await;
        drop(guard);
        return;
    }
    {
        let inner = state.lock().await;
        // A queued catalog update must not tear down a replacement or an in-flight connect.
        if inner.connect_generation != generation
            || !inner.fsm.status().is_connected
            || inner.fsm.status().is_connecting
            || inner.fsm.status().is_disconnecting
        {
            return;
        }
    }
    cold_switch_selected_node(state, app, generation, guard).await;
}

/// Startup detected a catalog rotation at its Connected commit. Serialize its detached rebuild
/// with catalog publication and hot selection. The replacement attempt captures the installed
/// catalog anew. Do not acquire this writer inside startup: a catalog-driven startup may already
/// have a caller retaining it through the recovery transaction.
pub(super) fn spawn_deferred_catalog_rebuild(
    state: &Arc<TonoState>, app: &AppHandle, generation: u64,
) {
    let state = Arc::clone(state);
    let app = app.clone();
    let task: BoxedTask = Box::pin(async move {
        let _catalog_update = state.begin_policy_update().await;
        rebuild_for_catalog_routing_change(state, app, generation).await;
    });
    AsyncHandler::spawn(move || task);
}

pub(super) async fn close_connections_bound_to(state: &Arc<TonoState>, generation: u64, exit_name: &str) {
    if exit_name.is_empty() {
        return;
    }
    let (secret, port, cancellation) = {
        let inner = state.lock().await;
        if inner.connect_generation != generation {
            return;
        }
        match inner.controller_secret.clone().zip(inner.controller_port) {
            Some((secret, port)) => (secret, port, inner.connect_cancellation.clone()),
            None => return,
        }
    };
    bounded_connection_cleanup(&cancellation, async {
        let Some(payload) = fetch_connections(&secret, port).await else {
            return;
        };
        let Ok(client) = controller_client(Duration::from_secs(2)) else {
            return;
        };
        for connection in payload.connections {
            if state.lock().await.connect_generation != generation {
                return;
            }
            if !connection
                .chains
                .iter()
                .any(|hop| hop.eq_ignore_ascii_case(exit_name))
            {
                continue;
            }
            if connection.id.is_empty() {
                continue;
            }
            let Ok(mut url) = reqwest::Url::parse(&controller_url(port, "/connections")) else {
                continue;
            };
            if url.path_segments_mut().is_ok() {
                let _ = url.path_segments_mut().map(|mut segments| {
                    segments.push(&connection.id);
                });
            }
            match client.delete(url).bearer_auth(&secret).send().await {
                Ok(response) if response.status().is_success() => {}
                _ => break,
            }
        }
    }).await;
}

// A browser can leave hundreds of sockets behind. Cleanup holds the lifecycle writer, so
// a hung controller must not multiply its per-request timeout and delay Restore internet.
async fn bounded_connection_cleanup(
    cancellation: &tokio_util::sync::CancellationToken,
    cleanup: impl std::future::Future<Output = ()> + Send,
) {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => {}
        _ = tokio::time::timeout(Duration::from_secs(3), cleanup) => {}
    }
}

#[cfg(test)]
mod convergence_tests {
    use super::converge_or_recover;
    use tono_core::connection::ConnectionFsm;

    #[tokio::test(start_paused = true)]
    async fn connection_cleanup_bounds_the_lifecycle_writer_for_many_sockets() {
        let state = std::sync::Arc::new(crate::tono::state::TonoState::for_test());
        let guard = state.begin_privileged_release().await;
        let release = state.begin_privileged_release();
        tokio::pin!(release);
        let cancellation = tokio_util::sync::CancellationToken::new();
        let mut completed = 0;
        let started = tokio::time::Instant::now();

        let cleanup_finished = tokio::select! {
            biased;
            _ = super::bounded_connection_cleanup(&cancellation, async {
                for _ in 0..100 {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    completed += 1;
                }
            }) => true,
            _ = &mut release => false,
        };

        assert!(cleanup_finished, "release must wait for the switch's lifecycle writer");
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(3));
        assert_eq!(completed, 1, "cleanup must not spend two seconds on every socket");
        drop(guard);
        let _released = release.await;
    }

    #[tokio::test]
    async fn automatic_catalog_release_keeps_ai_blocked_and_transfers_its_writer() {
        let writer = std::sync::Arc::new(tokio::sync::RwLock::new(()));
        let guard = writer.clone().write_owned().await;
        let mut general_blocked = true;
        let mut ai_blocked = true;
        let general = &mut general_blocked;
        let ai = &mut ai_blocked;
        let result = super::release_after_catalog_vanish(Some(guard), |guard, apply_narrow| async move {
            let _guard = guard.expect("catalog teardown must transfer its existing writer");
            assert!(writer.try_write().is_err(), "release must retain exclusive lifecycle ownership");
            *general = false;
            *ai = apply_narrow;
            Ok(())
        }).await;
        assert_eq!(result, Ok(()));
        assert!(!general_blocked, "a vanished exit must restore ordinary internet");
        assert!(ai_blocked, "automatic catalog recovery must retain the secondary AI hold");
    }

    #[test]
    fn vanished_exit_releases_only_without_strict_kill_switch() {
        assert!(super::vanished_exit_releases(false), "a removed exit must restore non-strict internet");
        assert!(!super::vanished_exit_releases(true), "an explicit strict kill switch keeps blocking");
    }

    #[test]
    fn verified_rollback_restores_the_selection_used_on_next_launch() {
        let directory = std::env::temp_dir().join(format!("tono-switch-selection-{}", nanoid::nanoid!()));
        std::fs::create_dir_all(&directory).unwrap();
        let _cleanup = scopeguard::guard(directory.clone(), |path| { let _ = std::fs::remove_dir_all(path); });
        crate::tono::state::save_selection(&directory, "new-exit").unwrap();
        let mut selected = Some("new-exit".to_string());
        super::restore_selection_value(&mut selected, &directory, "old-exit").unwrap();
        assert_eq!(selected.as_deref(), Some("old-exit"));
        assert_eq!(crate::tono::state::load_selection(&directory).as_deref(), Some("old-exit"));
    }

    /// Windows mirror of macOS X1-5 (`NodeSwitchSleepTests`). The selection command publishes
    /// B, then the worker queues for lifecycle ownership. A wake recovery takes it first, stops
    /// the tunnel and admits a reconnect, which dials the published B. The late worker must
    /// not roll the selection back to A, the exit the user was leaving.
    #[tokio::test]
    async fn wake_recovery_during_a_pending_switch_keeps_the_switch_target() {
        use super::{PendingSwitch, pending_switch};
        let state = crate::tono::state::TonoState::for_test();
        let mut inner = state.lock().await;
        inner.fsm.begin_connect();
        inner.fsm.mark_kill_switch_armed();
        inner.fsm.mark_session_verified();
        inner.fsm.connect_succeeded().unwrap();
        inner.selected_node = Some("B".to_owned());
        let switch_generation = inner.connect_generation;
        assert_eq!(pending_switch(&inner, switch_generation), PendingSwitch::Proceed);

        inner.fsm.tunnel_died();
        assert_eq!(pending_switch(&inner, switch_generation), PendingSwitch::KeepForNextConnect,
            "an idle protected session keeps B as the choice for the next connect");

        let (reconnect_generation, _, _) = super::super::attempt::begin_attempt(&mut inner, switch_generation)
            .await
            .expect("the wake reconnect is admitted while the switch worker waits");
        assert!(inner.fsm.status().is_connecting);
        assert_eq!(pending_switch(&inner, switch_generation), PendingSwitch::Retired,
            "the wake reconnect dials B; the old worker must not restore A over it");
        assert_eq!(pending_switch(&inner, reconnect_generation), PendingSwitch::RestorePrevious,
            "a switch published after that admission still rolls back to what the attempt dials");
    }

    #[tokio::test]
    async fn failed_exact_endpoint_commit_recovers_instead_of_completing_the_switch() {
        let mut fsm = ConnectionFsm::new();
        fsm.begin_connect();
        fsm.mark_kill_switch_armed();
        fsm.mark_session_verified();
        fsm.connect_succeeded().unwrap();
        let mut recovery_ran = false;
        // Union/selector/probe have succeeded; only the final Service replacement fails.
        let completed = converge_or_recover(
            async { anyhow::bail!("injected final endpoint replacement failure") },
            async {
                recovery_ran = true;
                fsm.tunnel_died();
            },
        ).await;
        assert!(!completed, "no caller may publish switch completion");
        assert!(recovery_ran);
        assert!(!fsm.status().is_connected);
        assert!(fsm.status().is_protection_blocked);
        assert!(fsm.session_verified(), "retain the protected reconnect eligibility");
    }

    #[tokio::test]
    async fn three_tier_routing_change_teardown_stops_connected_session_with_protection_held() {
        use super::{STRICT_ROUTING_CHANGED_ERROR, prepare_three_tier_routing_change_teardown};
        use crate::tono::state::DesktopSessionMode;

        let state = crate::tono::state::TonoState::for_test();
        let mut inner = state.lock().await;
        inner.session_mode = DesktopSessionMode::ThreeTier;
        inner.fsm.begin_connect();
        inner.fsm.mark_kill_switch_armed();
        inner.fsm.mark_session_verified();
        inner.fsm.connect_succeeded().unwrap();
        inner.controller_secret = Some("secret".into());
        inner.controller_port = Some(9097);
        let generation = inner.connect_generation;

        // Wrong generation is ignored.
        assert_eq!(prepare_three_tier_routing_change_teardown(&mut inner, generation + 1), None);

        let teardown_gen = prepare_three_tier_routing_change_teardown(&mut inner, generation)
            .expect("matching Three-Tier connected session must tear down");
        assert_eq!(teardown_gen, inner.connect_generation);
        assert_ne!(teardown_gen, generation);
        assert!(!inner.fsm.status().is_connected);
        assert!(inner.fsm.status().is_protection_blocked);
        assert!(inner.pending_core_stop_reconciliation);
        assert_eq!(inner.controller_secret, None);
        assert_eq!(inner.controller_port, None);
        assert_eq!(
            inner.connect_error.as_deref(),
            Some(STRICT_ROUTING_CHANGED_ERROR)
        );
        assert!(inner.connect_error_at_ms.is_some());

        // Non-Three-Tier session is ignored by the strict-only teardown helper.
        inner.session_mode = DesktopSessionMode::Stable;
        let stable_gen = inner.connect_generation;
        assert_eq!(prepare_three_tier_routing_change_teardown(&mut inner, stable_gen), None);
    }

    fn stopped_snapshot_for_switch_test() -> tono_service_protocol::ServiceStatusSnapshot {
        tono_service_protocol::ServiceStatusSnapshot {
            snapshot_generation: 1,
            active_operation: None,
            is_active: false,
            active_generation: None,
            service_state: tono_service_protocol::ServiceLifecycleState::Running,
            core_pid: None,
            core_generation: 0,
            core_started_at: None,
            last_core_exit_reason: None,
            restart_count: 0,
            last_recovery_at: None,
            desired_core_should_be_running: false,
            desired_generation: 0,
            desired_updated_at: 0,
            desired_state_unknown: false,
            macos_kill_switch_wanted: false,
            macos_kill_switch_live: false,
            macos_kill_switch_mode: Default::default(),
            kill_switch: None,
            network_events: Default::default(),
            update_attempt_pending: None,
            release_generation: None,
            kill_switch_held_by_another_user: false,
            ai_hold_retained: None,
        }
    }

    fn test_kill_switch(
        mode: tono_service_protocol::KillSwitchStatusMode,
        tunnel_permit_rendered: bool,
    ) -> tono_service_protocol::KillSwitchStatus {
        tono_service_protocol::KillSwitchStatus {
            wanted: true,
            verified: true,
            live: true,
            mode,
            tunnel_permit_rendered,
            endpoints: Vec::new(),
            direct_endpoint_digest: String::new(),
            last_error: None,
            reconnect_after_release: false,
            ai_home_scoped: false,
        }
    }

    #[tokio::test]
    async fn three_tier_core_stop_reconciliation_retries_and_tracks_pending_state() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Duration;
        use super::{prepare_three_tier_routing_change_teardown, reconcile_three_tier_core_stop_with};
        use crate::tono::state::DesktopSessionMode;

        // 1) Succeeds on first stop call and clears reconciliation flag.
        let state = Arc::new(crate::tono::state::TonoState::for_test());
        let teardown_gen = {
            let mut inner = state.lock().await;
            inner.session_mode = DesktopSessionMode::ThreeTier;
            inner.fsm.begin_connect();
            inner.fsm.mark_kill_switch_armed();
            inner.fsm.mark_session_verified();
            inner.fsm.connect_succeeded().unwrap();
            let initial_gen = inner.connect_generation;
            prepare_three_tier_routing_change_teardown(&mut inner, initial_gen).unwrap()
        };
        let calls = AtomicUsize::new(0);
        let settled = reconcile_three_tier_core_stop_with(
            &state,
            teardown_gen,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
            || async { anyhow::bail!("unused") },
            Duration::ZERO,
        )
        .await;
        assert!(settled);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!state.lock().await.pending_core_stop_reconciliation);

        // 2) Stop error + snapshot proving Core stopped settles immediately without retry.
        state.lock().await.pending_core_stop_reconciliation = true;
        let stop_calls = AtomicUsize::new(0);
        let settled = reconcile_three_tier_core_stop_with(
            &state,
            teardown_gen,
            || {
                stop_calls.fetch_add(1, Ordering::SeqCst);
                async { anyhow::bail!("reply lost") }
            },
            || async { Ok(stopped_snapshot_for_switch_test()) },
            Duration::ZERO,
        )
        .await;
        assert!(settled);
        assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
        assert!(!state.lock().await.pending_core_stop_reconciliation);

        // 3) First stop fails with active Core, second attempt succeeds.
        state.lock().await.pending_core_stop_reconciliation = true;
        let stop_calls = AtomicUsize::new(0);
        let settled = reconcile_three_tier_core_stop_with(
            &state,
            teardown_gen,
            || {
                let n = stop_calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        anyhow::bail!("transient ipc error")
                    } else {
                        Ok(())
                    }
                }
            },
            || async {
                let mut active = stopped_snapshot_for_switch_test();
                active.is_active = true;
                active.core_pid = Some(999);
                Ok(active)
            },
            Duration::ZERO,
        )
        .await;
        assert!(settled);
        assert_eq!(stop_calls.load(Ordering::SeqCst), 2);
        assert!(!state.lock().await.pending_core_stop_reconciliation);

        // 4) Persistent failure with active Core keeps pending_core_stop_reconciliation = true
        // and clears stale live kill_switch evidence.
        {
            let mut inner = state.lock().await;
            inner.pending_core_stop_reconciliation = true;
            inner.kill_switch = Some(test_kill_switch(
                tono_service_protocol::KillSwitchStatusMode::Locked,
                true,
            ));
        }
        let settled = reconcile_three_tier_core_stop_with(
            &state,
            teardown_gen,
            || async { anyhow::bail!("ipc down") },
            || async {
                let mut active = stopped_snapshot_for_switch_test();
                active.is_active = true;
                active.core_pid = Some(999);
                Ok(active)
            },
            Duration::ZERO,
        )
        .await;
        assert!(!settled);
        let inner = state.lock().await;
        assert!(inner.pending_core_stop_reconciliation);
        assert!(inner.kill_switch.is_none());
    }

    #[tokio::test]
    async fn strict_selected_node_vanished_publishes_unconfirmed_until_core_stop_confirmed() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Duration;
        use tono_service_protocol::KillSwitchStatusMode;
        use super::selected_node_vanished_with;
        use crate::tono::state::DesktopSessionMode;

        // Subcase A: stop fails twice and snapshot still shows active Core ->
        // emits once with kill_switch = None (protectionUnknown), keeps resync pending.
        let state = Arc::new(crate::tono::state::TonoState::for_test());
        let expected_generation = {
            let mut inner = state.lock().await;
            inner.session_mode = DesktopSessionMode::ThreeTier;
            inner.catalog_requires_choice = true;
            inner.selected_node = Some("Los Angeles · Mesa".into());
            inner.fsm.begin_connect();
            inner.fsm.mark_kill_switch_armed();
            inner.fsm.mark_session_verified();
            inner.fsm.connect_succeeded().unwrap();
            inner.kill_switch = Some(test_kill_switch(KillSwitchStatusMode::Locked, true));
            inner.connect_generation
        };
        let mut emitted = Vec::new();
        let resync_spawns = AtomicUsize::new(0);
        let ran = selected_node_vanished_with(
            Arc::clone(&state),
            expected_generation,
            || {
                resync_spawns.fetch_add(1, Ordering::SeqCst);
                tauri::async_runtime::spawn(std::future::pending::<()>())
            },
            |status| emitted.push(status),
            |_guard, _apply_narrow| async {
                if true {
                    panic!("strict vanish must not release WFP");
                } else {
                    Ok(())
                }
            },
            || async { anyhow::bail!("stop ipc unreachable") },
            || async {
                let mut active = stopped_snapshot_for_switch_test();
                active.is_active = true;
                active.core_pid = Some(1001);
                active.kill_switch = Some(test_kill_switch(KillSwitchStatusMode::Locked, true));
                Ok(active)
            },
            Duration::ZERO,
        )
        .await;
        assert!(ran);
        assert_eq!(resync_spawns.load(Ordering::SeqCst), 1);
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].ui_state, "protectedOffline");
        assert!(emitted[0].protection_blocked);
        assert!(emitted[0].kill_switch.is_none());
        {
            let mut inner = state.lock().await;
            assert!(inner.pending_core_stop_reconciliation);
            assert!(inner.kill_switch.is_none());
            assert!(inner.fsm.status().is_protection_blocked);
            assert!(!inner.fsm.status().is_connected);
            inner.tasks.abort_protection_resync();
        }

        // Subcase B: stop succeeds and post-stop snapshot returns live Blocked proof ->
        // emits once with Blocked kill_switch and clears pending_core_stop_reconciliation.
        let state = Arc::new(crate::tono::state::TonoState::for_test());
        let expected_generation = {
            let mut inner = state.lock().await;
            inner.session_mode = DesktopSessionMode::ThreeTier;
            inner.catalog_requires_choice = true;
            inner.selected_node = Some("Los Angeles · Mesa".into());
            inner.fsm.begin_connect();
            inner.fsm.mark_kill_switch_armed();
            inner.fsm.mark_session_verified();
            inner.fsm.connect_succeeded().unwrap();
            inner.kill_switch = Some(test_kill_switch(KillSwitchStatusMode::Locked, true));
            inner.connect_generation
        };
        let mut emitted = Vec::new();
        let ran = selected_node_vanished_with(
            Arc::clone(&state),
            expected_generation,
            || tauri::async_runtime::spawn(std::future::pending::<()>()),
            |status| emitted.push(status),
            |_guard, _apply_narrow| async {
                if true {
                    panic!("strict vanish must not release WFP");
                } else {
                    Ok(())
                }
            },
            || async { Ok(()) },
            || async {
                let mut stopped = stopped_snapshot_for_switch_test();
                stopped.kill_switch = Some(test_kill_switch(KillSwitchStatusMode::Blocked, false));
                Ok(stopped)
            },
            Duration::ZERO,
        )
        .await;
        assert!(ran);
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].ui_state, "protectedOffline");
        assert!(emitted[0].protection_blocked);
        assert!(emitted[0].kill_switch.as_ref().is_some_and(|ks| {
            ks.wanted && ks.live && ks.mode == KillSwitchStatusMode::Blocked
        }));
        let mut inner = state.lock().await;
        assert!(!inner.pending_core_stop_reconciliation);
        inner.tasks.abort_protection_resync();
    }

    #[tokio::test]
    async fn strict_routing_change_teardown_publishes_unconfirmed_until_core_stop_confirmed() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Duration;
        use tono_service_protocol::KillSwitchStatusMode;
        use super::teardown_three_tier_for_catalog_routing_change_with;
        use crate::tono::state::DesktopSessionMode;

        // Subcase A: persistent stop failure with active Core publishes kill_switch = None.
        let state = Arc::new(crate::tono::state::TonoState::for_test());
        let generation = {
            let mut inner = state.lock().await;
            inner.session_mode = DesktopSessionMode::ThreeTier;
            inner.fsm.begin_connect();
            inner.fsm.mark_kill_switch_armed();
            inner.fsm.mark_session_verified();
            inner.fsm.connect_succeeded().unwrap();
            inner.kill_switch = Some(test_kill_switch(KillSwitchStatusMode::Locked, true));
            inner.connect_generation
        };
        let mut emitted = Vec::new();
        let resync_spawns = AtomicUsize::new(0);
        let ran = teardown_three_tier_for_catalog_routing_change_with(
            &state,
            generation,
            || {
                resync_spawns.fetch_add(1, Ordering::SeqCst);
                tauri::async_runtime::spawn(std::future::pending::<()>())
            },
            |status| emitted.push(status),
            || async { anyhow::bail!("ipc down") },
            || async {
                let mut active = stopped_snapshot_for_switch_test();
                active.is_active = true;
                active.core_pid = Some(2002);
                active.kill_switch = Some(test_kill_switch(KillSwitchStatusMode::Locked, true));
                Ok(active)
            },
            Duration::ZERO,
        )
        .await;
        assert!(ran);
        assert_eq!(resync_spawns.load(Ordering::SeqCst), 1);
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].ui_state, "protectedOffline");
        assert!(emitted[0].protection_blocked);
        assert!(emitted[0].kill_switch.is_none());
        {
            let mut inner = state.lock().await;
            assert!(inner.pending_core_stop_reconciliation);
            assert!(inner.kill_switch.is_none());
            inner.tasks.abort_protection_resync();
        }

        // Subcase B: stop call errors once, snapshot proves Core stopped with Blocked proof ->
        // publishes Protected Offline immediately and clears reconciliation.
        let state = Arc::new(crate::tono::state::TonoState::for_test());
        let generation = {
            let mut inner = state.lock().await;
            inner.session_mode = DesktopSessionMode::ThreeTier;
            inner.fsm.begin_connect();
            inner.fsm.mark_kill_switch_armed();
            inner.fsm.mark_session_verified();
            inner.fsm.connect_succeeded().unwrap();
            inner.kill_switch = Some(test_kill_switch(KillSwitchStatusMode::Locked, true));
            inner.connect_generation
        };
        let mut emitted = Vec::new();
        let ran = teardown_three_tier_for_catalog_routing_change_with(
            &state,
            generation,
            || tauri::async_runtime::spawn(std::future::pending::<()>()),
            |status| emitted.push(status),
            || async { anyhow::bail!("reply lost") },
            || async {
                let mut stopped = stopped_snapshot_for_switch_test();
                stopped.kill_switch = Some(test_kill_switch(KillSwitchStatusMode::Blocked, false));
                Ok(stopped)
            },
            Duration::ZERO,
        )
        .await;
        assert!(ran);
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].ui_state, "protectedOffline");
        assert!(emitted[0].protection_blocked);
        assert!(emitted[0].kill_switch.as_ref().is_some_and(|ks| {
            ks.wanted && ks.live && ks.mode == KillSwitchStatusMode::Blocked
        }));
        let mut inner = state.lock().await;
        assert!(!inner.pending_core_stop_reconciliation);
        inner.tasks.abort_protection_resync();
    }
}
