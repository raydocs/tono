//! Tono product state, injected as `tauri::State<TonoState>`.
//!
//! One tokio mutex guards the whole product layer: account session, catalog
//! tracker, selection, connect FSM, and the cached Service observations.
//! Long-running work (catalog sync, reconnect backoff, network monitoring)
//! lives in spawned tasks whose abort handles are registered here.

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

/// How many retired generations keep their H-1 intent; see `TonoInner::retired_intents`.
const RETIRED_INTENT_HISTORY: usize = 16;

use anyhow::{Context as _, Result};
use tono_service_protocol::KillSwitchStatus;
use tauri::async_runtime::JoinHandle;
use tokio_util::sync::CancellationToken;
use tono_core::{
    CatalogTracker,
    auth::{ApiClient, User, new_installation_id},
    catalog::CatalogCache,
    connection::ConnectionFsm,
    node::ValidatedNode,
};

use crate::{
    tono::{credentials::SessionCredentialStore, transport::TonoTransport},
    utils::dirs,
};

/// Concrete account API client used across the product layer.
pub type TonoApiClient = ApiClient<TonoTransport, SessionCredentialStore>;

/// Completion of a single owned lifecycle operation (release or account close). Waiting never
/// holds the product-state mutex, and later callers join even if the original UI waiter left.
pub struct LifecycleOperation {
    id: u64,
    result: StdMutex<Option<std::result::Result<(), String>>>,
    notify: tokio::sync::Notify,
}

impl LifecycleOperation {
    pub(crate) fn new(id: u64) -> Self {
        Self {
            id,
            result: StdMutex::new(None),
            notify: tokio::sync::Notify::new(),
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn complete(&self, result: std::result::Result<(), String>) {
        *self.result.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
        self.notify.notify_waiters();
    }

    pub async fn wait(&self) -> std::result::Result<(), String> {
        loop {
            // Register before reading the result so completion cannot slip between the check and
            // the await. `enable` is required for `notify_waiters`: merely constructing a
            // `Notified` future does not enroll it until its first poll.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(result) = self.result.lock().unwrap_or_else(PoisonError::into_inner).clone() {
                return result;
            }
            notified.as_mut().await;
        }
    }
}

/// Release joiners share completion and a final disposition. Explicit removal dominates the
/// automatic AI hold; only user Disconnect/failed-Prepare carries pending-update authority.
struct ReleaseOperation {
    operation: Arc<LifecycleOperation>,
    apply_narrow: bool,
    explicit_disconnect: bool,
}

/// Account state machine (macOS parity):
/// `restoring → signedOut | authenticating | ready | suspended | error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountState {
    Restoring,
    SignedOut,
    Authenticating,
    Ready,
    Suspended,
    Error(String),
}

impl AccountState {
    /// Stable wire key for the frontend (`TonoStatus.account_state`).
    pub fn key(&self) -> &'static str {
        match self {
            AccountState::Restoring => "restoring",
            AccountState::SignedOut => "signedOut",
            AccountState::Authenticating => "authenticating",
            AccountState::Ready => "ready",
            AccountState::Suspended => "suspended",
            AccountState::Error(_) => "error",
        }
    }
}

/// Abort handles for the spawned product tasks. All of them stop on
/// sign-out; the reconnect, switch, and network monitor tasks also stop on
/// an explicit disconnect.
#[derive(Default)]
pub struct TaskRegistry {
    pub catalog_sync: Option<JoinHandle<()>>,
    pub reconnect: Option<JoinHandle<()>>,
    pub network_monitor: Option<JoinHandle<()>>,
    /// Authenticated renewal for the Service-owned committed DIRECT lease. It is deliberately
    /// separate from the health monitor so a slow data-plane probe cannot starve liveness.
    pub direct_lease_heartbeat: Option<JoinHandle<()>>,
    pub pin_refresh: Option<JoinHandle<()>>,
    pub switch: Option<JoinHandle<()>>,
    /// R2-F2: bounded Service-truth poll while the FSM idles in Protected Offline (armed but
    /// unverified in the defect's original shape). The connected-lifetime monitor only runs
    /// while `is_connected`, so after a Service restart retired an unverified barrier nothing
    /// re-read that verdict and the UI kept claiming a block over an open machine. Registered
    /// on entry to that state, retired on exit; the loop itself also stops once the state is
    /// gone, so it is never a resident task.
    pub protection_resync: Option<JoinHandle<()>>,
    /// TCP proofs after a fail-open release. Disconnect aborts this task.
    /// It must not be aborted from inside its own connect attempt.
    pub unarmed_probe: Option<JoinHandle<()>>,
}

impl TaskRegistry {
    fn abort(slot: &mut Option<JoinHandle<()>>) {
        if let Some(handle) = slot.take() {
            handle.abort();
        }
    }

    pub fn abort_catalog_sync(&mut self) {
        Self::abort(&mut self.catalog_sync);
    }

    pub fn abort_reconnect(&mut self) {
        Self::abort(&mut self.reconnect);
    }

    pub fn abort_network_monitor(&mut self) {
        Self::abort(&mut self.network_monitor);
    }

    /// Replace the monitor slot with a freshly spawned monitor loop.
    ///
    /// A monitor-driven reconnect runs inline in the old monitor's own task, so by the time
    /// the connect tail registers the new monitor, this slot can still hold the calling
    /// task itself. Aborting that handle cancels the caller at its next await — after the
    /// FSM already committed Connected — dropping the pin-refresh registration and the
    /// optional DIRECT overlay for this session (`abort_network_monitor` has no way to
    /// know the handle is the caller; `retire_connection_generation` documents the same
    /// constraint for the generation bump). When the slot holds the current task, swap the
    /// slot only: the caller finishes its connect tail and then exits its loop on its own
    /// (`connection_loop_continues` is false once the reconnect is handed to the new
    /// session's monitor). Every other replacement — user Connect, reconnect backoff,
    /// node switch — still aborts the displaced monitor.
    pub fn register_network_monitor(&mut self, handle: JoinHandle<()>) {
        let replacing_itself = tokio::task::try_id().is_some_and(|current| {
            self.network_monitor
                .as_ref()
                .is_some_and(|registered| registered.inner().id() == current)
        });
        if !replacing_itself {
            self.abort_network_monitor();
        }
        self.network_monitor = Some(handle);
    }

    pub fn abort_direct_lease_heartbeat(&mut self) {
        Self::abort(&mut self.direct_lease_heartbeat);
    }

    pub fn abort_pin_refresh(&mut self) {
        Self::abort(&mut self.pin_refresh);
    }

    pub fn abort_switch(&mut self) {
        Self::abort(&mut self.switch);
    }

    pub fn abort_protection_resync(&mut self) {
        Self::abort(&mut self.protection_resync);
    }

    pub fn abort_unarmed_probe(&mut self) {
        Self::abort(&mut self.unarmed_probe);
    }

    /// Connection-scoped tasks: everything that drives the connect
    /// transaction or reacts to the tunnel. Aborted on disconnect and on a
    /// node switch; the catalog sync is account-scoped and survives both.
    pub fn abort_connection_tasks(&mut self) {
        self.abort_reconnect();
        self.abort_network_monitor();
        self.abort_direct_lease_heartbeat();
        self.abort_pin_refresh();
        self.abort_switch();
        self.abort_protection_resync();
        self.abort_unarmed_probe();
    }
}

/// Captured connect-time routing contract, never a live preference read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DesktopSessionMode {
    #[default]
    Stable,
    ThreeTier,
    AiHome,
}

impl DesktopSessionMode {
    /// Resolve the explicit user Connect preference against the installed catalog's Home line.
    /// Decision 131: `None` and `"ai-home"` default to `AiHome` when `home_socks5` is present on
    /// the account and fall back to `Stable` when the account has no `home_socks5`.
    pub fn resolve_explicit(preference: Option<&str>, has_home_socks5: bool) -> Self {
        match preference {
            Some("three-tier") => Self::ThreeTier,
            Some("stable") => Self::Stable,
            Some("ai-home") | None => {
                if has_home_socks5 {
                    Self::AiHome
                } else {
                    Self::Stable
                }
            }
            Some(_) => Self::Stable,
        }
    }

    pub const fn is_three_tier(self) -> bool {
        matches!(self, Self::ThreeTier)
    }

    pub const fn is_ai_home(self) -> bool {
        matches!(self, Self::AiHome)
    }

    /// True when the session runs a compiled sing-box graph (`ThreeTier` or `AiHome`) bound to a
    /// proven physical interface with no Mihomo fallback and no in-place DIRECT overlay.
    pub const fn uses_owned_graph(self) -> bool {
        matches!(self, Self::ThreeTier | Self::AiHome)
    }

    pub const fn graph_variant(self) -> Option<tono_core::three_tier::Variant> {
        match self {
            Self::Stable => None,
            Self::ThreeTier => Some(tono_core::three_tier::Variant::ThreeTier),
            Self::AiHome => Some(tono_core::three_tier::Variant::AiHome),
        }
    }

    pub const fn wire_key(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::ThreeTier => "three-tier",
            Self::AiHome => "ai-home",
        }
    }
}

pub struct TonoInner {
    pub client: Arc<TonoApiClient>,
    /// Memory-first session credentials (never touches the vault on the
    /// calling thread; see `tono::credentials`).
    pub credentials: Arc<SessionCredentialStore>,
    /// Startup credential hydration completed (load task ran, whatever the
    /// outcome). Restore/sign-in wait for it before deciding anything.
    pub credentials_loaded: bool,
    /// Enrollment may use this ID only after its vault read or first-run write succeeds.
    pub installation_id_ready: bool,
    /// Vault read failure recorded by the load task (M1: drives the
    /// `error` account state instead of a mistaken signed-out).
    pub credential_error: Option<String>,
    pub account_state: AccountState,
    /// Admission stays closed through protected release AND server/local logout. The detached
    /// owner clears this slot only after its final state commit, even if its UI waiter leaves.
    pub account_close: Option<Arc<LifecycleOperation>>,
    /// Last verified account payload (`GET me` or the sign-in response).
    pub account: Option<User>,
    /// In-flight email sign-in challenge, consumed by `tono_sign_in_verify`.
    pub challenge_id: Option<String>,
    /// Generation of the current email-auth transaction. Starting/resending, signing out, or
    /// replacing a challenge invalidates network responses from every older transaction.
    pub sign_in_generation: u64,
    /// Decision 093: the outcome of the current sign-in request, for the sign-in screen.
    pub sign_in_recovery: crate::tono::sign_in_recovery::SignInRecoveryLedger,
    /// Who in this process answers for a pending session marker: the sign-in in flight, or the
    /// adopted sign-in whose commit task waits for its session to be durable.
    pub session_marker: crate::tono::credentials::SessionMarker,
    pub installation_id: String,
    /// Last answered Service capability for node-side residential routing (`Some(true/false)`),
    /// preserved across transient IPC timeouts so `X-Tono-Accept` does not flap.
    pub node_home_service_supported: Option<bool>,
    /// The core this connect armed. DIRECT in-place reload is mihomo-only.
    pub sing_box_core: bool,
    /// Endpoint IPs written into `route_exclude_address` when the current Core started.
    pub live_tun_excluded_ips: std::collections::BTreeSet<String>,
    /// True after a Strict Three-Tier teardown queued an unconfirmed Core stop that
    /// `protection_resync_loop` must keep retrying while WFP stays armed.
    pub pending_core_stop_reconciliation: bool,
    /// Captured connect-time routing contract, never a live preference read.
    pub session_mode: DesktopSessionMode,
    pub catalog_tracker: CatalogTracker,
    /// Directory holding `managed-exit-catalog.json` (`app_home_dir()/tono`).
    /// The cache itself is built on demand: `CatalogCache` boxes its safety
    /// check without `Send` bounds, so it cannot live behind the async mutex.
    pub catalog_dir: PathBuf,
    /// Nodes of the currently installed, fully validated catalog.
    pub nodes: Vec<ValidatedNode>,
    pub selected_node: Option<String>,
    /// Split-routing directives of the installed catalog, already sanitized
    /// against `nodes` (`homeProxy` = Claude→catalog home exit, `homeSocks5`
    /// = Claude→chained residential upstream, `defaultProxy` = admin fallback
    /// exit). `None` for unbound users.
    pub routing: Option<tono_core::CatalogRouting>,
    /// The selected node vanished from a newer catalog: auto-reconnect stays
    /// blocked until the user picks a surviving node (§3).
    pub catalog_requires_choice: bool,
    /// Wall-clock time of the latest successful account-scoped verified catalog fetch.
    pub catalog_last_synced_at_ms: Option<i64>,
    /// Latest catalog fetch/verification failure. The last verified catalog remains installed.
    pub catalog_sync_error: Option<String>,
    /// `TONO_STALE_SYSTEM_PROXY: <server>` when a dead loopback system proxy
    /// is present and Tono does not own it. The registry is unchanged.
    pub stale_system_proxy: Option<String>,
    /// The latest catalog sync ended on 503 `EXIT_IDENTITY_PROPAGATING`: the
    /// periodic task asks again after a short delay instead of a full period.
    pub catalog_identity_propagating: bool,
    /// Wall clock of the first continuous `EXIT_IDENTITY_PROPAGATING` in this
    /// streak. Cleared when a sync ends any other way. After five minutes the
    /// short retry stops and the error is `TONO_EXIT_IDENTITY_STUCK`.
    pub catalog_identity_since_ms: Option<i64>,
    /// Read-only server reachability batch. It never changes selection or connection state.
    pub server_test_generation: u64,
    pub server_test_cancellation: Option<CancellationToken>,
    /// Latest TCP reachability observations for the current catalog revision (from explicit
    /// server tests or background unarmed probes). Cleared on catalog replacement or sign-out.
    pub server_probe_results:
        std::collections::BTreeMap<String, crate::tono::commands::TonoServerTestResult>,
    pub server_probe_at_ms: Option<i64>,
    pub fsm: ConnectionFsm,
    /// Last observed kill switch aggregate.
    pub kill_switch: Option<KillSwitchStatus>,
    /// Read-only Service DNS advisory for this connect generation; never a health-failure leg.
    pub resolver_policy_warning: Option<String>,
    /// The last completed release kept the secondary AI hold (Quit or a replacement sign-in,
    /// decision 125). An idle App still owes the user a full release on an explicit Sign Out.
    pub ai_hold_retained: bool,
    /// Last observed `network_events.counter` from the Service `/status` feed.
    pub network_events_counter: Option<u64>,
    /// Per-start controller secret of the running runtime (memory only, §5).
    pub controller_secret: Option<String>,
    /// Per-generation loopback controller port. It is chosen before each first Core start and
    /// reused by the optional policy restart, so another local proxy cannot hold Tono hostage on
    /// a globally fixed 9090 listener.
    pub controller_port: Option<u16>,
    /// Monotonic epoch of the controller endpoint adopted by the UI. Unlike the connect
    /// transaction generation, this also advances for automatic recovery within one intent.
    pub controller_generation: u64,
    /// Connect transaction generation. Every admitted attempt, Disconnect, sign-out, and node
    /// switch bumps it; an in-flight attempt re-checks it at every stage
    /// boundary and exits without side effects when it moved.
    pub connect_generation: u64,
    /// The one loop retrying a refused health-failure release, with the generation it retries
    /// for. The token is held by the loop itself, so an aborted or finished loop frees it.
    pub retry_owner: Option<(u64, std::sync::Weak<()>)>,
    /// Immediate cancellation signal for read-only/current-stage work. Privileged IPC mutations
    /// are deliberately detached and reconcile after commit, but the user-facing transaction no
    /// longer waits for them after Disconnect, node replacement, Quit, or its absolute deadline.
    pub connect_cancellation: CancellationToken,
    /// The release ticket of the latest admitted attempt: taken when it began, then the
    /// generation the Service admitted it under. Teardowns of that session send its generation.
    pub release_ticket: crate::core::service::ReleaseTicket,
    /// The intent of the latest generation bump (H-1): `true` when the
    /// bumper releases the barrier (disconnect / sign-out / quit), `false`
    /// when it re-arms or keeps blocking (node switch, catalog teardown).
    /// A stale attempt past a committed StartClash patches the late arm
    /// only for the releasing kind — otherwise it would disarm the barrier
    /// the switch's fresh transaction is about to own.
    ///
    /// Read through [`TonoInner::release_intent_for`], never directly: on its own this is a
    /// single last-writer-wins bit, and a stale attempt returning after two bumps would read
    /// the newer bumper's intent rather than the intent of the bump that retired *it*.
    pub release_on_stale: bool,
    /// The same intent, recorded per retired generation.
    ///
    /// The global bit above is safe today only positionally: every non-releasing bumper
    /// requires `is_connected || is_connecting`, which `begin_disconnect()` clears atomically
    /// under the same guard, so a releasing intent cannot currently be overwritten by a later
    /// non-releasing one. Any future bumper firing from `is_disconnecting` or
    /// `is_protection_blocked` would silently downgrade a pending releasing intent to "keep
    /// blocking" and strand WFP armed after a completed Disconnect. The history is short
    /// because a stale attempt that has not returned within this many bumps lost every race it
    /// could have won long ago.
    /// The third field marks the automatic connect-timeout retirement (#1134).
    retired_intents: VecDeque<(u64, bool, bool)>,
    /// Last `core_pid` / `restart_count` seen in the Service `/status`
    /// feed (runtime crash / TUN rebuild detection, M4).
    pub last_core_pid: Option<u32>,
    pub last_restart_count: Option<u32>,
    /// Last time the network monitor invalidated Connected (P0-13
    /// debounce: bursts of counter changes within the window merge into one
    /// reconnect transaction).
    pub last_network_event_at: Option<std::time::Instant>,
    /// F3: per-step record of the latest connect transaction (reset at
    /// each attempt start, kept afterwards for the UI).
    pub connect_steps: Vec<crate::tono::steps::StepRecord>,
    /// When the currently-current step became current (per-step elapsed).
    pub step_started_at: Option<std::time::Instant>,
    /// When the current session last reached ConnectOk. Used for disconnect
    /// `elapsedMs` (time since that successful (re)connect, not the original
    /// attempt). Cleared when a new connect attempt starts (so a disconnect
    /// while Connecting cannot inherit hours from a previous session) and on
    /// a successful disconnect.
    pub connected_at: Option<std::time::Instant>,
    /// F3: last connect failure details (stage key, sanitized error, when).
    pub failed_stage: Option<&'static str>,
    pub connect_error: Option<String>,
    pub connect_error_at_ms: Option<i64>,
    /// Memory-only retained failure, independent of the current retry's UI fields.
    pub attempt_history: crate::tono::local_evidence::AttemptHistory,
    /// F3: retry bookkeeping — failed attempts so far and the scheduled
    /// reconnect deadline (epoch millis).
    pub retry_attempt: u32,
    pub next_retry_at_ms: Option<i64>,
    /// Catalog exits already tried in this fail-closed connect loop. Reset on
    /// a fresh user connect so a China GFW hit on one city can move on.
    pub catalog_failover_tried: std::collections::BTreeSet<String>,
    /// In-memory sticky dial. Never persisted and never applied while the
    /// barrier is up. See `tono_core::heal`.
    pub heal: tono_core::heal::Session,
    /// A17 same-node hy2 auto-switch: counters, backoff, and the remembered
    /// choices persisted next to the catalog cache. See `tono_core::hy2_switch`.
    pub hy2_switch: tono_core::hy2_switch::Hy2AutoSwitch,
    /// Cloud WeChat-DIRECT policy (Build 28): monotonic tracker plus the
    /// latest validated document. The cache shares the catalog's directory
    /// and safety checks (`managed-traffic-policy.json`).
    pub policy_tracker: tono_core::policy::PolicyTracker,
    pub traffic_policy: Option<tono_core::policy::TonoTrafficPolicy>,
    /// The signed response `traffic_policy` was read from, exactly as the control plane served
    /// it. The Service re-verifies the signature before it admits any sing-box DIRECT rule
    /// (#1280), so these bytes are forwarded unchanged and never rebuilt from the document.
    pub traffic_policy_response: Option<tono_core::policy::TonoTrafficPolicyResponse>,
    /// A policy *behavior change* that arrived while the FSM was Connecting
    /// (F5). `handle_network_change_inner` has nothing to act on mid-connect —
    /// no session exists to tear down — so the change is recorded here and the
    /// connect commit consumes it, re-running the optional-DIRECT decision
    /// against the latest installed policy. Holds the `connect_generation` at
    /// the time of deferral. Every generation retirement (Disconnect, a failed
    /// attempt, account close, the next attempt's admission) clears it, and
    /// the commit consumes it only for its own generation, so a record can
    /// never reach a later session or another account.
    pending_policy_change: Option<u64>,
    /// Signed WeChat PROCESS-PATH-REGEX rows last committed with the optional
    /// DIRECT overlay. `None` means the overlay is not active, so a later
    /// discovery must not force a reconnect.
    pub applied_wechat_path_regexes: Option<Vec<String>>,
    /// Optional WeChat/web DIRECT overlay after a successful connect.
    /// `None` = not active; `Some(None)` = active; `Some(Some(reason))` is unused.
    /// `optional_direct_skip` is the redacted skip reason when the overlay
    /// was not installed on an otherwise successful connect.
    pub optional_direct_active: bool,
    /// X2-1: the physical adapter alias the committed DIRECT outbound is bound to
    /// (`interface-name`). `None` whenever no overlay is committed. A network change may keep
    /// the session in place only while this adapter is still a usable uplink.
    pub applied_direct_interface: Option<String>,
    pub optional_direct_skip: Option<String>,
    /// Own DIRECT fail-closed bracket: `(connect_generation, deadline)`. While live, Blocked
    /// without a TUN permit is expected and must not tear the session down.
    pub direct_reload_until: Option<(u64, std::time::Instant)>,
    /// Display-only exit identity from the last successful lookup.
    pub exit_ip: Option<String>,
    pub exit_org: Option<String>,
    pub exit_location: Option<String>,
    /// Last successful HTTP generate_204 through the selected exit. Display and
    /// heartbeat only — never a connection verdict.
    pub last_exit_delay_ms: Option<u64>,
    pub last_exit_delay_at_ms: Option<i64>,
    pub last_exit_delay_node: Option<String>,
    /// Last successful TCP connect to a catalog endpoint. Same restriction.
    pub last_tcp_delay_ms: Option<u64>,
    pub last_tcp_delay_at_ms: Option<i64>,
    pub last_tcp_delay_node: Option<String>,
    /// When the connected route's data-plane probe started failing, one entry per drop.
    /// Display only: the health monitor's own counters decide teardown.
    pub route_drops_ms: Vec<i64>,
    pub route_drop_last_failure_ms: Option<i64>,
    pub route_drop_node: Option<String>,
    pub tasks: TaskRegistry,
    /// Offline admission and the server's verdicts on this session (#582). Shared with the
    /// tono-core verdict sink, which cannot take this mutex.
    pub offline: Arc<crate::tono::offline_grant::OfflineGate>,
}

/// Decision 054: three separate drops inside half an hour mark a route unstable.
const ROUTE_UNSTABLE_DROPS: usize = 3;
const ROUTE_UNSTABLE_WINDOW_MS: i64 = 30 * 60_000;
const ROUTE_DROP_GAP_MS: i64 = 60_000;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn matching_selected_delay(
    selected: Option<&str>,
    delay_ms: Option<u64>,
    delay_node: Option<&str>,
) -> Option<u64> {
    match (selected, delay_ms, delay_node) {
        (Some(selected), Some(ms), Some(node)) if selected == node && ms > 0 => Some(ms),
        _ => None,
    }
}

impl TonoInner {
    /// Record a delay that was measured while `measured_node` was selected.
    ///
    /// A same-generation hot switch updates `selected_node` before the in-flight
    /// probe returns. Labeling the sample with whatever is selected at commit
    /// time shows the previous exit's RTT on the new node. A sample whose node
    /// is no longer selected is dropped, and it does not overwrite a sample
    /// that still belongs to the current selection.
    pub fn record_exit_delay(&mut self, measured_node: &str, delay_ms: u64) {
        if delay_ms == 0 || measured_node.is_empty() {
            return;
        }
        if self.selected_node.as_deref() != Some(measured_node) {
            return;
        }
        self.last_exit_delay_ms = Some(delay_ms);
        self.last_exit_delay_at_ms = Some(now_ms());
        self.last_exit_delay_node = Some(measured_node.to_string());
    }

    /// Drop the displayed exit IP. A selection change must not keep showing the
    /// previous node's address under the new name.
    pub fn clear_exit_identity(&mut self) {
        self.exit_ip = None;
        self.exit_org = None;
        self.exit_location = None;
    }

    /// Store an exit-identity sample only when `measured_node` is still selected.
    /// Returns whether the sample was stored.
    pub fn commit_exit_identity(
        &mut self,
        measured_node: &str,
        ip: String,
        org: Option<String>,
        location: Option<String>,
    ) -> bool {
        if measured_node.is_empty() || self.selected_node.as_deref() != Some(measured_node) {
            return false;
        }
        self.exit_ip = Some(ip);
        self.exit_org = org;
        self.exit_location = location;
        true
    }

    pub fn record_tcp_delay(&mut self, node: &str, delay_ms: u64) {
        if delay_ms == 0 || node.is_empty() {
            return;
        }
        self.last_tcp_delay_ms = Some(delay_ms);
        self.last_tcp_delay_at_ms = Some(now_ms());
        self.last_tcp_delay_node = Some(node.to_string());
    }

    /// Record one failed data-plane probe on a connected route. Probes that fail within
    /// [`ROUTE_DROP_GAP_MS`] of the previous failure belong to the same drop, so one outage
    /// counts once however long it lasts.
    pub fn record_route_probe_failure(&mut self, node: &str, at_ms: i64) {
        if node.is_empty() {
            return;
        }
        if self.route_drop_node.as_deref() != Some(node) {
            self.route_drop_node = Some(node.to_string());
            self.route_drops_ms.clear();
            self.route_drop_last_failure_ms = None;
        }
        let same_drop = self
            .route_drop_last_failure_ms
            .is_some_and(|last| (0..ROUTE_DROP_GAP_MS).contains(&(at_ms - last)));
        self.route_drop_last_failure_ms = Some(at_ms);
        if same_drop {
            return;
        }
        self.route_drops_ms
            .retain(|at| (0..ROUTE_UNSTABLE_WINDOW_MS).contains(&(at_ms - at)));
        self.route_drops_ms.push(at_ms);
    }

    /// Until when the selected route counts as unstable: it dropped
    /// [`ROUTE_UNSTABLE_DROPS`] times inside [`ROUTE_UNSTABLE_WINDOW_MS`]. A hint to try
    /// another route, never a connection verdict and never a reason to switch by itself.
    pub fn selected_route_unstable_until_ms(&self, now_ms: i64) -> Option<i64> {
        if self.selected_node.is_none() || self.selected_node != self.route_drop_node {
            return None;
        }
        let recent: Vec<i64> = self
            .route_drops_ms
            .iter()
            .copied()
            .filter(|at| (0..ROUTE_UNSTABLE_WINDOW_MS).contains(&(now_ms - at)))
            .collect();
        let oldest_counted = recent.len().checked_sub(ROUTE_UNSTABLE_DROPS)?;
        recent.get(oldest_counted).map(|at| at + ROUTE_UNSTABLE_WINDOW_MS)
    }

    pub fn selected_route_unstable(&self, now_ms: i64) -> bool {
        self.selected_route_unstable_until_ms(now_ms).is_some()
    }

    pub fn selected_exit_delay_ms(&self) -> Option<u64> {
        matching_selected_delay(
            self.selected_node.as_deref(),
            self.last_exit_delay_ms,
            self.last_exit_delay_node.as_deref(),
        )
    }

    pub fn selected_tcp_delay_ms(&self) -> Option<u64> {
        matching_selected_delay(
            self.selected_node.as_deref(),
            self.last_tcp_delay_ms,
            self.last_tcp_delay_node.as_deref(),
        )
    }

    pub fn selected_exit_delay_at_ms(&self) -> Option<i64> {
        self.selected_exit_delay_ms()
            .and(self.last_exit_delay_at_ms)
    }

    pub fn selected_tcp_delay_at_ms(&self) -> Option<i64> {
        self.selected_tcp_delay_ms().and(self.last_tcp_delay_at_ms)
    }

    pub fn cancel_server_tests(&mut self) {
        if let Some(cancellation) = self.server_test_cancellation.take() {
            cancellation.cancel();
            self.server_test_generation = self.server_test_generation.wrapping_add(1);
        }
    }

    pub fn record_server_probe_result(
        &mut self,
        result: crate::tono::commands::TonoServerTestResult,
    ) {
        if let Some(latency_ms) = result.latency_ms
            && self.selected_node.as_deref() == Some(result.name.as_str())
        {
            self.record_tcp_delay(&result.name, latency_ms);
        }
        self.server_probe_results.insert(result.name.clone(), result);
        self.server_probe_at_ms = Some(now_ms());
    }

    pub fn clear_server_probe_results(&mut self) {
        self.server_probe_results.clear();
        self.server_probe_at_ms = None;
    }

    /// Drop the latest attempt's live failure, steps and step clock. They belong to the account
    /// that made the attempt: account adoption and account close call this, while an ordinary
    /// same-account Disconnect keeps them for the UI and diagnostics.
    pub fn clear_live_connect_attempt(&mut self) {
        self.connect_steps = crate::tono::steps::pending_steps();
        self.step_started_at = None;
        self.failed_stage = None;
        self.connect_error = None;
        self.connect_error_at_ms = None;
    }

    /// Take the sole right to retry a refused health-failure release for `generation`, or
    /// `None` when another live loop already holds it (several health handlers can receive the
    /// same failed release) or when `generation` is no longer the current one. The loop keeps the returned token for
    /// as long as it retries.
    pub fn claim_health_retry(&mut self, generation: u64) -> Option<std::sync::Arc<()>> {
        // A late joiner of a retired session's failure claims nothing, and above all must not
        // overwrite the slot of the current session's owner.
        if generation != self.connect_generation {
            return None;
        }
        if let Some((owner, token)) = &self.retry_owner {
            if *owner == generation && token.strong_count() > 0 {
                return None;
            }
        }
        let token = std::sync::Arc::new(());
        self.retry_owner = Some((generation, std::sync::Arc::downgrade(&token)));
        Some(token)
    }

    /// Retire the current connection generation and wake every stage waiting on its cancellation
    /// token. `release_on_stale` preserves the existing late-commit contract: releasing flows
    /// patch a late arm; protected reconnect/switch flows keep the barrier.
    pub fn invalidate_connection(&mut self, release_on_stale: bool) {
        // Decision 088: the aborts below drop an in-flight automatic hy2 attempt before it can
        // report Stale; settle that hop first.
        crate::tono::connection::settle_stopped_auto_hop(self);
        self.retire_connection_generation(release_on_stale);
        self.tasks.abort_connection_tasks();
    }

    /// [`invalidate_connection`] minus the task aborts, for the connect-timeout path only. The
    /// timed-out attempt may itself be running inside a registered connection task (the
    /// reconnect loop, the network monitor's re-entry, a node switch); aborting the registry
    /// there would abort the caller at its next await, so `fail_connect` and the reconnect
    /// scheduling never run and the FSM is stranded in Connecting. The generation bump plus
    /// token cancellation already retire every other task's in-flight work at its next stage
    /// boundary.
    pub fn retire_connection_generation(&mut self, release_on_stale: bool) {
        self.retire_connection_generation_as(release_on_stale, false);
    }

    /// [`retire_connection_generation`] for the automatic connect timeout. A late StartClash
    /// commit of this generation is compensated with the secondary AI hold, as the failure
    /// release it pre-empts would have been (#1134).
    pub fn retire_timed_out_connection_generation(&mut self, release_on_stale: bool) {
        self.retire_connection_generation_as(release_on_stale, true);
    }

    fn retire_connection_generation_as(&mut self, release_on_stale: bool, automatic: bool) {
        let retired = self.connect_generation;
        self.connect_generation = self.connect_generation.wrapping_add(1);
        self.resolver_policy_warning = None;
        self.live_tun_excluded_ips.clear();
        self.pending_core_stop_reconciliation = false;
        // The retry loop of the retired session is aborted or stops at its next ownership
        // check; its right to retry must not outlive the session.
        self.retry_owner = None;
        self.release_on_stale = release_on_stale;
        // A deferred policy change belongs to the attempt being retired (F5).
        self.pending_policy_change = None;
        if self.retired_intents.len() == RETIRED_INTENT_HISTORY {
            self.retired_intents.pop_front();
        }
        self.retired_intents.push_back((retired, release_on_stale, automatic));
        self.connect_cancellation.cancel();
        self.connect_cancellation = CancellationToken::new();
    }

    /// Wake the stages waiting on this generation's cancellation token and keep the generation.
    /// For the automatic health release, which still owns the generation it is about to take
    /// down and only needs its in-flight controller waits to give up their lifecycle reader.
    pub fn cancel_connection_waits(&mut self) {
        self.connect_cancellation.cancel();
        self.connect_cancellation = CancellationToken::new();
    }

    /// The intent of the bump that retired `generation` (H-1).
    ///
    /// Callers pass the generation they were *running under*, so the answer describes the bump
    /// that made them stale rather than whatever happened most recently.
    #[must_use]
    pub fn release_intent_for(&self, generation: u64) -> bool {
        self.retired_intents
            .iter()
            .rev()
            .find_map(|(retired, intent, _)| (*retired == generation).then_some(*intent))
            // Older than the window: fall back to the global bit, which is what every caller
            // used to read unconditionally.
            .unwrap_or(self.release_on_stale)
    }

    /// Whether the automatic connect timeout retired `generation`. Outside the window this is
    /// false, so the compensation keeps the plain release it always used.
    #[must_use]
    pub fn automatic_retirement_for(&self, generation: u64) -> bool {
        self.retired_intents
            .iter()
            .rev()
            .find_map(|(retired, _, automatic)| (*retired == generation).then_some(*automatic))
            .unwrap_or(false)
    }

    /// Build the on-disk catalog cache rooted at the state's directory.
    pub fn catalog_cache(&self) -> CatalogCache {
        catalog_cache_at(&self.catalog_dir)
    }

    /// Build the on-disk traffic-policy cache (same directory, same
    /// platform safety policy as the catalog cache).
    pub fn policy_cache(&self) -> tono_core::policy::PolicyCache {
        policy_cache_at(&self.catalog_dir)
    }

    /// Record a policy behavior change that landed while Connecting (F5).
    /// Called under the state lock by the policy-change disposition path.
    pub fn record_pending_policy_change(&mut self) {
        self.pending_policy_change = Some(self.connect_generation);
    }

    /// Consume a deferred policy behavior change (F5). The connect commit
    /// calls this right after `connect_succeeded` with its own attempt
    /// generation; only a deferral recorded for that generation counts, and
    /// then the commit re-runs the optional-DIRECT decision with the latest
    /// installed policy instead of the snapshot captured before the first
    /// Core start. A record from any other generation is discarded.
    pub fn take_pending_policy_change(&mut self, generation: u64) -> bool {
        self.pending_policy_change.take() == Some(generation)
    }
}

/// The `tauri::State` handle. Every access goes through the async mutex;
/// commands take it, do their I/O, and drop it before emitting. The audit
/// handle is separate and lock-free (its own channel + atomic flag).
pub struct TonoState {
    inner: tokio::sync::Mutex<TonoInner>,
    audit: Arc<crate::tono::audit::Audit>,
    /// One frozen, account-owned manual upload preview. Never persisted or sent automatically.
    pub(crate) support_reports: parking_lot::Mutex<crate::tono::support_reports::SupportReports>,
    /// Per-route byte ledger, locked independently of `inner` so the sampler
    /// and the telemetry uploader never need the product mutex to ingest or
    /// read a delta.
    route_ledger: parking_lot::Mutex<crate::tono::route_ledger::RouteLedger>,
    /// Tracks active Mihomo connections so completed/closed flows emit
    /// byte totals and stall flags once per flow.
    connection_tracker: parking_lot::Mutex<crate::tono::connection_routes::ConnectionCloseTracker>,
    /// Serializes login, periodic, and user-initiated catalog fetches for one account session.
    catalog_sync_operation: tokio::sync::Mutex<()>,
    release_operation: tokio::sync::Mutex<Option<ReleaseOperation>>,
    /// A late StartClash or DNS-enable commit must settle before explicit release reaches the
    /// Service. Connect mutations hold a read guard inside their detached reconciliation task;
    /// admission also takes a reader. Detached failure/switch cleanup and the one release worker
    /// hold the writer; a full-release failure transfers its writer into that coordinator.
    privileged_transition: Arc<tokio::sync::RwLock<()>>,
    /// Prevent a validated cloud policy from being revoked/replaced between DIRECT runtime
    /// staging and the final exact WFP endpoint commit. Sync commits take the writer; one
    /// activation transaction retains an owned reader through its final proof.
    policy_activation: Arc<tokio::sync::RwLock<()>>,
    next_release_id: AtomicU64,
    /// Replaces an older unarmed probe. The probe task exits when this changes.
    pub(crate) unarmed_probe_ticket: AtomicU64,
    /// Recent TCP proofs, keyed by `ip:port`. Not a tunnel and not a route.
    pub(crate) unarmed_proofs: parking_lot::Mutex<tono_core::unarmed_probe::ProofCache>,
    /// #1258: the fake-IP slot the next sing-box document takes, and the file that carries
    /// the count across a relaunch.
    pub(crate) fake_ip_slot: parking_lot::Mutex<Option<usize>>,
    pub(crate) fake_ip_slot_file: PathBuf,
}

impl TonoState {
    pub fn create() -> Result<Self> {
        let catalog_dir = tono_data_dir()?;
        std::fs::create_dir_all(&catalog_dir)
            .with_context(|| format!("failed to create Tono data dir {}", catalog_dir.display()))?;
        let audit = crate::tono::audit::Audit::new(&catalog_dir.join("logs"), &catalog_dir);
        Self::with_catalog_dir(catalog_dir, audit, Arc::new(SessionCredentialStore::new()))
    }

    /// Diskless lifecycle fixture: no Tauri handle, credential vault, Service, or audit writer.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self::for_test_in(std::env::temp_dir().join(format!("tono-state-{}", new_installation_id())))
    }

    /// The same fixture over a caller-owned directory: a second instance is a relaunch that reads
    /// what the first one left on disk.
    #[cfg(test)]
    pub(crate) fn for_test_in(catalog_dir: PathBuf) -> Self {
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let audit = crate::tono::audit::Audit::for_test(sender, &catalog_dir, false);
        let mut state = Self::with_catalog_dir(catalog_dir, audit, Arc::new(SessionCredentialStore::for_test())).unwrap();
        // The memory-only fixture owns its identity without an OS vault.
        state.inner.get_mut().installation_id_ready = true;
        state
    }

    fn with_catalog_dir(
        catalog_dir: PathBuf, audit: Arc<crate::tono::audit::Audit>, credentials: Arc<SessionCredentialStore>,
    ) -> Result<Self> {
        // A19: each control-plane path that fails before another one runs goes on the timeline.
        let path_audit = audit.clone();
        let transport = TonoTransport::new()?.with_path_failure_sink(Box::new(move |failure| {
            path_audit.log(crate::tono::audit::AuditEvent::ControlPlanePathFail {
                from: failure.path,
                to: failure.next_path,
                reason: failure.reason,
                elapsed_ms: failure.elapsed_ms,
            });
        }));
        let fake_ip_slot_file = catalog_dir.join("fake-ip-slot");
        // The production client is built only here: every server answer on this session reaches
        // the offline gate (#582).
        let offline = Arc::new(crate::tono::offline_grant::OfflineGate::new(catalog_dir.clone(), credentials.clone()));
        let client = Arc::new(
            TonoApiClient::new(tono_core::auth::DEFAULT_BASE_URL, transport, credentials.clone())?
                .with_verdict_sink(offline.verdict_sink()),
        );

        // installationId: a fresh in-memory UUID for now — NO vault I/O on
        // the setup thread (a prompting macOS securityd blocked setup
        // forever). The startup load task hydrates the persisted id (or
        // persists this one) off-thread with a timeout.
        let installation_id = new_installation_id();

        Ok(Self {
            inner: tokio::sync::Mutex::new(TonoInner {
                client,
                credentials,
                credentials_loaded: false,
                installation_id_ready: false,
                credential_error: None,
                account_state: AccountState::SignedOut,
                account_close: None,
                account: None,
                challenge_id: None,
                sign_in_generation: 0,
                sign_in_recovery: Default::default(),
                session_marker: Default::default(),
                installation_id,
                node_home_service_supported: None,
                sing_box_core: false,
                live_tun_excluded_ips: std::collections::BTreeSet::new(),
                pending_core_stop_reconciliation: false,
                session_mode: DesktopSessionMode::Stable,
                catalog_tracker: CatalogTracker::new(),
                catalog_dir,
                nodes: Vec::new(),
                selected_node: None,
                routing: None,
                catalog_requires_choice: false,
                catalog_last_synced_at_ms: None,
                catalog_sync_error: None,
                stale_system_proxy: None,
                catalog_identity_propagating: false,
                catalog_identity_since_ms: None,
                server_test_generation: 0,
                server_test_cancellation: None,
                server_probe_results: std::collections::BTreeMap::new(),
                server_probe_at_ms: None,
                fsm: ConnectionFsm::new(),
                kill_switch: None,
                resolver_policy_warning: None,
                ai_hold_retained: false,
                network_events_counter: None,
                controller_secret: None,
                controller_port: None,
                controller_generation: 0,
                connect_generation: 0,
                retry_owner: None,
                connect_cancellation: CancellationToken::new(),
                release_ticket: Default::default(),
                release_on_stale: false,
                retired_intents: VecDeque::new(),
                last_core_pid: None,
                last_restart_count: None,
                last_network_event_at: None,
                // No transaction exists at process start. In particular, restoring a durable
                // fail-closed Service session must not fabricate a current Preparing step.
                connect_steps: crate::tono::steps::pending_steps(),
                step_started_at: None,
                connected_at: None,
                failed_stage: None,
                connect_error: None,
                connect_error_at_ms: None,
                attempt_history: Default::default(),
                retry_attempt: 0,
                next_retry_at_ms: None,
                catalog_failover_tried: std::collections::BTreeSet::new(),
                heal: tono_core::heal::Session::for_preferred("", "none"),
                hy2_switch: Default::default(),
                policy_tracker: tono_core::policy::PolicyTracker::new(),
                traffic_policy: None,
                traffic_policy_response: None,
                pending_policy_change: None,
                applied_wechat_path_regexes: None,
                optional_direct_active: false,
                applied_direct_interface: None,
                optional_direct_skip: None,
                direct_reload_until: None,
                exit_ip: None,
                exit_org: None,
                exit_location: None,
                last_exit_delay_ms: None,
                last_exit_delay_at_ms: None,
                last_exit_delay_node: None,
                last_tcp_delay_ms: None,
                last_tcp_delay_at_ms: None,
                last_tcp_delay_node: None,
                route_drops_ms: Vec::new(),
                route_drop_last_failure_ms: None,
                route_drop_node: None,
                tasks: TaskRegistry::default(),
                offline,
            }),
            audit,
            support_reports: parking_lot::Mutex::new(Default::default()),
            route_ledger: parking_lot::Mutex::new(crate::tono::route_ledger::RouteLedger::default()),
            connection_tracker: parking_lot::Mutex::new(
                crate::tono::connection_routes::ConnectionCloseTracker::default(),
            ),
            catalog_sync_operation: tokio::sync::Mutex::new(()),
            release_operation: tokio::sync::Mutex::new(None),
            privileged_transition: Arc::new(tokio::sync::RwLock::new(())),
            policy_activation: Arc::new(tokio::sync::RwLock::new(())),
            next_release_id: AtomicU64::new(1),
            unarmed_probe_ticket: AtomicU64::new(1),
            unarmed_proofs: parking_lot::Mutex::new(tono_core::unarmed_probe::ProofCache::default()),
            fake_ip_slot: parking_lot::Mutex::new(None),
            fake_ip_slot_file,
        })
    }

    pub fn audit(&self) -> &crate::tono::audit::Audit {
        &self.audit
    }

    pub fn route_ledger(&self) -> &parking_lot::Mutex<crate::tono::route_ledger::RouteLedger> {
        &self.route_ledger
    }

    pub(crate) fn connection_tracker(
        &self,
    ) -> &parking_lot::Mutex<crate::tono::connection_routes::ConnectionCloseTracker> {
        &self.connection_tracker
    }

    pub async fn lock(&self) -> tokio::sync::MutexGuard<'_, TonoInner> {
        self.inner.lock().await
    }

    /// Non-blocking lock. The unarmed probe starter is synchronous: connect
    /// calls it, and the probe later calls connect, so the starter cannot be
    /// an async function.
    pub(crate) fn try_lock(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, TonoInner>, tokio::sync::TryLockError> {
        self.inner.try_lock()
    }

    pub async fn lock_catalog_sync(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.catalog_sync_operation.lock().await
    }

    /// Start one release or join the already-running one. The boolean is true only for the caller
    /// responsible for spawning the supervisor.
    pub async fn begin_release(
        &self, explicit_disconnect: bool, apply_narrow: bool,
    ) -> (Arc<LifecycleOperation>, bool) {
        let mut slot = self.release_operation.lock().await;
        if let Some(release) = slot.as_mut() {
            release.apply_narrow &= apply_narrow;
            release.explicit_disconnect |= explicit_disconnect;
            return (Arc::clone(&release.operation), false);
        }
        let id = self.next_release_id.fetch_add(1, Ordering::Relaxed);
        let operation = Arc::new(LifecycleOperation::new(id));
        *slot = Some(ReleaseOperation { operation: Arc::clone(&operation), apply_narrow, explicit_disconnect });
        (operation, true)
    }

    pub async fn finish_release(&self, id: u64) {
        let mut slot = self.release_operation.lock().await;
        if slot.as_ref().is_some_and(|release| release.operation.id() == id) {
            slot.take();
        }
    }

    /// Atomically seal successful release or retain admission exclusion for its plain follow-up.
    /// The caller holds inner while sealing, so final metadata cannot race a new admission.
    pub async fn finish_release_if_applied(&self, id: u64, applied_narrow: bool) -> Option<(bool, bool)> {
        let mut slot = self.release_operation.lock().await;
        let release = slot.as_ref().filter(|release| release.operation.id() == id)?;
        if applied_narrow && !release.apply_narrow {
            return Some((release.explicit_disconnect, false));
        }
        slot.take();
        None
    }

    pub async fn release_in_progress(&self) -> bool {
        self.release_operation.lock().await.is_some()
    }

    pub async fn begin_connect_mutation(&self) -> tokio::sync::OwnedRwLockReadGuard<()> {
        Arc::clone(&self.privileged_transition).read_owned().await
    }

    pub async fn begin_privileged_release(&self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        Arc::clone(&self.privileged_transition).write_owned().await
    }

    pub async fn begin_policy_activation(&self) -> tokio::sync::OwnedRwLockReadGuard<()> {
        Arc::clone(&self.policy_activation).read_owned().await
    }

    pub async fn begin_policy_update(&self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        Arc::clone(&self.policy_activation).write_owned().await
    }
}

/// `app_home_dir()/tono`, falling back to the pre-init data dir when the app
/// handle is not bound yet (early setup).
fn tono_data_dir() -> Result<PathBuf> {
    let base = dirs::app_home_dir().or_else(|_| dirs::preinit_app_data_dir())?;
    Ok(base.join("tono"))
}

/// Platform catalog cache (§3 cache safety).
fn catalog_cache_at(dir: &std::path::Path) -> CatalogCache {
    #[cfg(unix)]
    {
        CatalogCache::platform(dir)
    }
    #[cfg(windows)]
    {
        CatalogCache::new(dir, Box::new(WindowsCacheSafetyCheck))
    }
}

/// Platform traffic-policy cache (same directory, same safety policy).
fn policy_cache_at(dir: &std::path::Path) -> tono_core::policy::PolicyCache {
    #[cfg(unix)]
    {
        tono_core::policy::PolicyCache::new(dir, Box::new(tono_core::catalog::UnixCacheSafetyCheck))
    }
    #[cfg(windows)]
    {
        tono_core::policy::PolicyCache::new(dir, Box::new(WindowsCacheSafetyCheck))
    }
}

// ---- Selection persistence (L4) ----

/// File holding the last selected node inside the Tono data dir.
pub const SELECTION_FILE_NAME: &str = "selection.json";

#[derive(serde::Serialize, serde::Deserialize)]
struct SelectionFile {
    selected: String,
}

pub fn selection_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join(SELECTION_FILE_NAME)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SuccessfulSelection {
    selected: String,
    revision: i64,
    verified_at_ms: i64,
}

/// Historical hint only, never evidence of current reachability or a requested selection.
pub fn save_successful_selection(dir: &std::path::Path, selected: &str, revision: i64, now: i64) -> Result<()> {
    let record = SuccessfulSelection { selected: selected.to_owned(), revision, verified_at_ms: now };
    write_private_file(&dir.join("last-success.json"), &serde_json::to_vec(&record)?)
}

pub fn load_successful_selection(dir: &std::path::Path, revision: i64, now: i64) -> Option<String> {
    let record: SuccessfulSelection = serde_json::from_slice(
        &std::fs::read(dir.join("last-success.json")).ok()?,
    ).ok()?;
    let age = now.checked_sub(record.verified_at_ms)?;
    (revision >= 0 && record.revision == revision && (0..86_400_000).contains(&age)
        && !record.selected.is_empty() && record.selected.len() <= 128).then_some(record.selected)
}

/// Persist the selection with owner-only protection (0600 on unix, a
/// private DACL on Windows). Best-effort by contract: callers log and move
/// on, a lost selection file only costs one re-pick.
pub fn save_selection(dir: &std::path::Path, selected: &str) -> Result<()> {
    let body = serde_json::to_string(&SelectionFile {
        selected: selected.to_string(),
    })
    .context("failed to serialize the selection")?;
    write_private_file(&selection_path(dir), body.as_bytes())
}

/// Load a persisted selection. A missing or corrupt file is simply absent.
pub fn load_selection(dir: &std::path::Path) -> Option<String> {
    let body = std::fs::read_to_string(selection_path(dir)).ok()?;
    let parsed: SelectionFile = serde_json::from_str(&body).ok()?;
    let name = parsed.selected.trim();
    // Node names are bounded by the admission contract (<= 128 bytes).
    if name.is_empty() || name.len() > 128 {
        return None;
    }
    Some(name.to_string())
}

#[cfg(unix)]
pub(crate) fn write_private_file(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    // `mode` only applies to freshly created files; tighten pre-existing ones too.
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(())
}

#[cfg(windows)]
pub(crate) fn write_private_file(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;

    let mut file = crate::core::owner_identity::open_or_create_private_current_user_file(path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    file.set_len(0)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Open a log file for appending with owner-only protection (0600 on unix,
/// a private DACL on Windows). Used by the audit writer (§8).
#[cfg(unix)]
pub(crate) fn open_private_append(path: &std::path::Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(file)
}

/// Open a log file for appending with owner-only protection (0600 on unix,
/// a private DACL on Windows). Used by the audit writer (§8).
#[cfg(windows)]
pub(crate) fn open_private_append(path: &std::path::Path) -> Result<std::fs::File> {
    use std::io::{Seek as _, SeekFrom};

    let mut file = crate::core::owner_identity::open_or_create_private_current_user_file(path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    file.seek(SeekFrom::End(0))?;
    Ok(file)
}

/// A directory held open so the path that named it cannot be re-pointed behind a later reopen
/// (win2-F3). The audit writer pins its folder once; a respawn after a crash reopens the log by
/// path again, and the private-file primitive checks only the final path component, so a parent
/// replaced by a junction or symlink in between would redirect the write. On Windows the handle
/// is held with traversal access and without `FILE_SHARE_DELETE`, so the folder itself cannot be
/// renamed or replaced while it is open (an ancestor junction can still be re-pointed; the
/// path checks catch that unless it is swapped back in between), and [`Self::still_names`] proves the path still resolves to it.
#[derive(Debug)]
pub(crate) struct PinnedDirectory {
    #[cfg(windows)]
    handle: std::fs::File,
    #[cfg(unix)]
    identity: (u64, u64),
}

#[cfg(unix)]
impl PinnedDirectory {
    fn identity(path: &std::path::Path) -> Result<(u64, u64)> {
        use std::os::unix::fs::MetadataExt as _;

        let metadata = std::fs::symlink_metadata(path)
            .with_context(|| format!("failed to inspect {}", path.display()))?;
        if !metadata.is_dir() {
            anyhow::bail!("{} is not a plain directory", path.display());
        }
        Ok((metadata.dev(), metadata.ino()))
    }

    pub(crate) fn open(path: &std::path::Path) -> Result<Self> {
        Ok(Self { identity: Self::identity(path)? })
    }

    pub(crate) fn still_names(&self, path: &std::path::Path) -> Result<()> {
        if Self::identity(path)? != self.identity {
            anyhow::bail!("{} no longer names the directory it was pinned to", path.display());
        }
        Ok(())
    }
}

#[cfg(windows)]
impl PinnedDirectory {
    /// Open `path` as a directory, refusing a reparse point (junction or symlink) at the path.
    fn open_handle(path: &std::path::Path, share_delete: bool) -> Result<std::fs::File> {
        use std::os::windows::{ffi::OsStrExt as _, io::{AsRawHandle as _, FromRawHandle as _}};
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, GetFileInformationByHandle, OPEN_EXISTING,
        };

        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | if share_delete { FILE_SHARE_DELETE } else { 0 };
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                // Attribute-only access does not take part in Windows' share check, so it would not
                // stop a rename; FILE_TRAVERSE does.
                FILE_TRAVERSE | FILE_READ_ATTRIBUTES,
                share,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("failed to open directory {}", path.display()));
        }
        let file = unsafe { std::fs::File::from_raw_handle(handle) };
        let mut information = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("failed to inspect directory {}", path.display()));
        }
        if information.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
            || information.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            anyhow::bail!("{} is not a plain directory", path.display());
        }
        Ok(file)
    }

    fn identity(file: &std::fs::File) -> Result<(u32, u32, u32)> {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};

        let mut information = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
            return Err(std::io::Error::last_os_error()).context("failed to read directory identity");
        }
        Ok((information.dwVolumeSerialNumber, information.nFileIndexHigh, information.nFileIndexLow))
    }

    pub(crate) fn open(path: &std::path::Path) -> Result<Self> {
        Ok(Self { handle: Self::open_handle(path, false)? })
    }

    pub(crate) fn still_names(&self, path: &std::path::Path) -> Result<()> {
        let current = Self::open_handle(path, true)?;
        if Self::identity(&current)? != Self::identity(&self.handle)? {
            anyhow::bail!("{} no longer names the directory it was pinned to", path.display());
        }
        Ok(())
    }
}

/// Windows cache safety (§3): no reparse points, a regular file owned by the
/// current user whose DACL grants exactly the owner, SYSTEM, and
/// Administrators full access — nobody else.
#[cfg(windows)]
pub(crate) struct WindowsCacheSafetyCheck;

#[cfg(windows)]
impl tono_core::catalog::CacheSafetyCheck for WindowsCacheSafetyCheck {
    /// `CatalogCache::store` calls this on the temp file right before the
    /// rename: apply exactly the DACL `check_open` below demands (protected,
    /// owner + SYSTEM + Administrators full control, nobody else). The two
    /// sides are deliberately symmetric — without this the cache could be
    /// written but never read back (H3).
    fn secure_written_file(&self, path: &std::path::Path) -> std::io::Result<()> {
        use std::os::windows::ffi::OsStrExt as _;
        use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
        };
        use windows_sys::Win32::Security::{
            ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
        };

        let io_other = |message: String| std::io::Error::new(std::io::ErrorKind::Other, message);

        let sid = current_user_sid_text().map_err(|err| io_other(err.to_string()))?;
        // The exact SDDL `check_open` verifies.
        let sddl = format!("O:{sid}D:P(A;;FA;;;{sid})(A;;FA;;;SY)(A;;FA;;;BA)");
        let mut sddl_wide: Vec<u16> = sddl.encode_utf16().collect();
        sddl_wide.push(0);
        let mut descriptor = std::ptr::null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl_wide.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
            || descriptor.is_null()
        {
            return Err(std::io::Error::last_os_error());
        }
        let descriptor = SecurityDescriptorGuard(descriptor);

        let mut present = 0;
        let mut defaulted = 0;
        let mut dacl: *mut ACL = std::ptr::null_mut();
        if unsafe { GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted) } == 0
            || present == 0
            || dacl.is_null()
        {
            return Err(std::io::Error::last_os_error());
        }

        // The store's own handle lacks WRITE_DAC; open a fresh one by path.
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                READ_CONTROL | WRITE_DAC,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let file = unsafe { std::fs::File::from_raw_handle(handle) };
        let status = unsafe {
            SetSecurityInfo(
                file.as_raw_handle() as _,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null_mut(),
            )
        };
        if status != 0 {
            return Err(io_other(format!(
                "failed to protect the cache DACL: Windows error {status}"
            )));
        }
        Ok(())
    }
    fn check_path(&self, path: &std::path::Path) -> Result<(), tono_core::CatalogError> {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

        let metadata = std::fs::symlink_metadata(path).map_err(|err| tono_core::CatalogError::Io(err.to_string()))?;
        if metadata.file_type().is_symlink() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(tono_core::CatalogError::Io("cache path is a reparse point".to_string()));
        }
        Ok(())
    }

    fn check_open(&self, file: &std::fs::File) -> Result<(), tono_core::CatalogError> {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
        use windows_sys::Win32::Security::{
            ACCESS_ALLOWED_ACE, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetSecurityDescriptorControl,
            IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSID, SE_DACL_PROTECTED, WinBuiltinAdministratorsSid,
            WinLocalSystemSid,
        };
        use windows_sys::Win32::Storage::FileSystem::{FILE_ALL_ACCESS, FILE_TYPE_DISK, GetFileType};

        let io = |message: &str| tono_core::CatalogError::Io(message.to_string());

        let metadata = file
            .metadata()
            .map_err(|err| tono_core::CatalogError::Io(err.to_string()))?;
        if !metadata.file_type().is_file() {
            return Err(io("cache is not a regular file"));
        }
        let size = metadata.len();
        if size == 0 || size > tono_core::catalog::MAX_CACHE_FILE_BYTES {
            return Err(io("cache size out of bounds"));
        }
        if unsafe { GetFileType(file.as_raw_handle() as _) } != FILE_TYPE_DISK {
            return Err(io("cache is not on a disk device"));
        }

        let mut owner: PSID = std::ptr::null_mut();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut security = std::ptr::null_mut();
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle() as _,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut security,
            )
        };
        if status != 0 || security.is_null() {
            return Err(io("cache security descriptor is unreadable"));
        }
        let security = SecurityDescriptorGuard(security);
        if owner.is_null() || dacl.is_null() {
            return Err(io("cache has no owner or DACL"));
        }

        let current = CurrentUserSid::query()?;
        // The writer is this same process, and Windows records Builtin Administrators — not the
        // user — as the owner of whatever an elevated administrator creates (`secure_written_file`
        // sets only the DACL, never the owner). Accept the group as an alias for the user: a
        // non-administrator cannot assign it (it needs `SE_GROUP_OWNER` on the group or
        // `SeRestorePrivilege`), and the protected three-principal DACL below is unchanged.
        if unsafe { EqualSid(owner, current.0) } == 0
            && unsafe { IsWellKnownSid(owner, WinBuiltinAdministratorsSid) } == 0
        {
            return Err(io("cache is owned by another user"));
        }

        let mut control = 0_u16;
        let mut revision = 0_u32;
        if unsafe { GetSecurityDescriptorControl(security.0, &mut control, &mut revision) } == 0
            || control & SE_DACL_PROTECTED == 0
        {
            return Err(io("cache DACL is not protected"));
        }
        let mut owner_ace = false;
        let mut system_ace = false;
        let mut administrators_ace = false;
        for index in 0..unsafe { (*dacl).AceCount } as u32 {
            let mut ace = std::ptr::null_mut();
            if unsafe { GetAce(dacl, index, &mut ace) } == 0 || ace.is_null() {
                return Err(io("cache DACL could not be inspected"));
            }
            let allowed = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
            // ACCESS_ALLOWED_ACE_TYPE == 0, no inheritance flags, full
            // access only — exactly what `secure_written_file` writes (L-3).
            if allowed.Header.AceType != 0
                || allowed.Header.AceFlags != 0
                || allowed.Mask & FILE_ALL_ACCESS != FILE_ALL_ACCESS
            {
                return Err(io("cache DACL contains an unexpected ACE"));
            }
            let ace_sid: PSID = std::ptr::addr_of!(allowed.SidStart).cast_mut().cast();
            if unsafe { EqualSid(ace_sid, current.0) } != 0 {
                owner_ace = true;
            } else if unsafe { IsWellKnownSid(ace_sid, WinLocalSystemSid) } != 0 {
                system_ace = true;
            } else if unsafe { IsWellKnownSid(ace_sid, WinBuiltinAdministratorsSid) } != 0 {
                administrators_ace = true;
            } else {
                return Err(io("cache DACL grants another principal"));
            }
        }
        if unsafe { (*dacl).AceCount } != 3 || !owner_ace || !system_ace || !administrators_ace {
            return Err(io("cache DACL is missing a required principal"));
        }
        Ok(())
    }
}

#[cfg(windows)]
struct SecurityDescriptorGuard(windows_sys::Win32::Security::PSECURITY_DESCRIPTOR);

#[cfg(windows)]
impl Drop for SecurityDescriptorGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { windows_sys::Win32::Foundation::LocalFree(self.0.cast()) };
        }
    }
}

/// The current user's SID text, with a cheap shape check (L-3, defense in
/// depth: anything reaching an SDDL string must look like `S-<digits>`).
#[cfg(windows)]
fn is_valid_sid_text(sid: &str) -> bool {
    let Some(rest) = sid.strip_prefix("S-") else {
        return false;
    };
    !rest.is_empty()
        && rest
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The current user's SID string, validated.
#[cfg(windows)]
fn current_user_sid_text() -> Result<String, tono_core::CatalogError> {
    let identity = crate::core::owner_identity::current_owner_identity()
        .map_err(|err| tono_core::CatalogError::Io(err.to_string()))?;
    let tono_service_protocol::OwnerIdentity::Windows { sid } = identity else {
        return Err(tono_core::CatalogError::Io("not a Windows identity".to_string()));
    };
    if !is_valid_sid_text(&sid) {
        return Err(tono_core::CatalogError::Io(
            "current user SID has an unexpected shape".to_string(),
        ));
    }
    Ok(sid)
}

/// The current user's SID as a `PSID`, freed on drop.
#[cfg(windows)]
struct CurrentUserSid(windows_sys::Win32::Security::PSID);

#[cfg(windows)]
impl CurrentUserSid {
    fn query() -> Result<Self, tono_core::CatalogError> {
        use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;

        let sid = current_user_sid_text()?;
        let mut wide: Vec<u16> = sid.encode_utf16().collect();
        wide.push(0);
        let mut psid: windows_sys::Win32::Security::PSID = std::ptr::null_mut();
        if unsafe { ConvertStringSidToSidW(wide.as_ptr(), &mut psid) } == 0 || psid.is_null() {
            return Err(tono_core::CatalogError::Io(
                "current user SID is unavailable".to_string(),
            ));
        }
        Ok(Self(psid))
    }
}

#[cfg(windows)]
impl Drop for CurrentUserSid {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { windows_sys::Win32::Foundation::LocalFree(self.0.cast()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{matching_selected_delay, AccountState, LifecycleOperation};
    use std::{sync::Arc, time::Duration};

    #[test]
    fn successful_selection_is_private_recent_revision_bound_history() {
        let dir = std::env::temp_dir().join(format!("tono-success-{}", tono_core::auth::new_installation_id()));
        std::fs::create_dir_all(&dir).unwrap();
        super::save_successful_selection(&dir, "Tokyo · Fuji", 54, 1000).unwrap();
        assert_eq!(super::load_successful_selection(&dir, 54, 1001).as_deref(), Some("Tokyo · Fuji"));
        assert!(super::load_successful_selection(&dir, 55, 1001).is_none());
        assert!(super::load_successful_selection(&dir, 54, 999).is_none());
        assert!(super::load_successful_selection(&dir, 54, 1000 + 86_400_000).is_none());
        assert!(super::load_selection(&dir).is_none(), "success must not overwrite explicit selection");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn account_state_keys_are_stable() {
        assert_eq!(AccountState::Restoring.key(), "restoring");
        assert_eq!(AccountState::SignedOut.key(), "signedOut");
        assert_eq!(AccountState::Authenticating.key(), "authenticating");
        assert_eq!(AccountState::Ready.key(), "ready");
        assert_eq!(AccountState::Suspended.key(), "suspended");
        assert_eq!(AccountState::Error("x".to_string()).key(), "error");
    }

    #[tokio::test]
    async fn release_operation_wakes_every_joiner_and_replays_the_result() {
        let operation = Arc::new(LifecycleOperation::new(7));
        let first = tokio::spawn({
            let operation = Arc::clone(&operation);
            async move { operation.wait().await }
        });
        let second = tokio::spawn({
            let operation = Arc::clone(&operation);
            async move { operation.wait().await }
        });
        tokio::task::yield_now().await;
        operation.complete(Err("kept protected".to_string()));

        for waiter in [first, second] {
            let result = tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .expect("every registered waiter must wake")
                .expect("waiter task must not fail");
            assert_eq!(result, Err("kept protected".to_string()));
        }
        assert_eq!(operation.wait().await, Err("kept protected".to_string()));
    }

    #[test]
    fn delay_samples_only_count_for_the_selected_node() {
        assert_eq!(
            matching_selected_delay(Some("Tokyo · Fuji"), Some(80), Some("Tokyo · Neon")),
            None
        );
        assert_eq!(
            matching_selected_delay(Some("Tokyo · Fuji"), Some(80), Some("Tokyo · Fuji")),
            Some(80)
        );
        assert_eq!(
            matching_selected_delay(Some("Tokyo · Fuji"), Some(0), Some("Tokyo · Fuji")),
            None
        );
    }

    #[tokio::test]
    async fn a_route_that_keeps_dropping_is_reported_unstable() {
        let state = super::TonoState::for_test();
        let mut inner = state.lock().await;
        inner.selected_node = Some("Los Angeles · Pacific".into());
        let start = 1_800_000_000_000_i64;
        // One outage fails several probes seconds apart: one drop, not three.
        inner.record_route_probe_failure("Los Angeles · Pacific", start);
        inner.record_route_probe_failure("Los Angeles · Pacific", start + 2_000);
        inner.record_route_probe_failure("Los Angeles · Pacific", start + 4_000);
        assert!(!inner.selected_route_unstable(start + 5_000));

        inner.record_route_probe_failure("Los Angeles · Pacific", start + 8 * 60_000);
        inner.record_route_probe_failure("Los Angeles · Pacific", start + 20 * 60_000);
        assert!(inner.selected_route_unstable(start + 21 * 60_000));
        // The drops age out, and another route does not inherit them.
        assert!(!inner.selected_route_unstable(start + 51 * 60_000));
        inner.selected_node = Some("Tokyo · Fuji".into());
        assert!(!inner.selected_route_unstable(start + 21 * 60_000));
    }

    #[tokio::test]
    async fn a_sample_from_the_previous_exit_is_not_shown_on_the_new_node() {
        let state = super::TonoState::for_test();
        let mut inner = state.lock().await;
        inner.selected_node = Some("Tokyo · Neon".into());
        inner.record_exit_delay("Tokyo · Neon", 80);
        inner.exit_ip = Some("203.0.113.8".into());
        assert_eq!(inner.selected_exit_delay_ms(), Some(80));

        inner.selected_node = Some("Tokyo · Fuji".into());
        inner.clear_exit_identity();
        inner.record_exit_delay("Tokyo · Neon", 400);
        assert_eq!(inner.selected_exit_delay_ms(), None);
        assert_eq!(inner.last_exit_delay_node.as_deref(), Some("Tokyo · Neon"));
        assert!(inner.exit_ip.is_none());
        assert!(!inner.commit_exit_identity(
            "Tokyo · Neon",
            "203.0.113.8".into(),
            None,
            None,
        ));
        assert!(inner.exit_ip.is_none());

        inner.record_exit_delay("Tokyo · Fuji", 120);
        assert_eq!(inner.selected_exit_delay_ms(), Some(120));
        assert!(inner.commit_exit_identity(
            "Tokyo · Fuji",
            "203.0.113.9".into(),
            None,
            Some("JP".into()),
        ));
        assert_eq!(inner.exit_ip.as_deref(), Some("203.0.113.9"));
    }
}
