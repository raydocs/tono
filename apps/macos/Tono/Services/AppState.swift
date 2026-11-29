import SwiftUI
import Observation
import Security
import CryptoKit
import Darwin

// MARK: - App State

@Observable
final class AppState {
    nonisolated static let managedCatalogRegionID = ManagedCatalogIdentity.regionID
    nonisolated static let managedCatalogSourceID = ManagedCatalogIdentity.sourceID
    // Navigation
    var selectedPage: AppPage = .dashboard {
        didSet {
            guard selectedPage != oldValue else { return }
            updateLiveStreamSubscriptions()
        }
    }
    var isMainWindowVisible = false

    // Dashboard
    var isConnected: Bool = false {
        didSet {
            guard isConnected != oldValue else { return }
            LocalTrafficAudit.shared.recordEvent(
                isConnected ? "connected" : "disconnected",
                details: auditProtectionDetails()
            )
        }
    }
    var isConnecting: Bool = false
    var isDisconnecting: Bool = false
    var connectionStage: ConnectionStage = .preparing {
        didSet {
            guard connectionStage != oldValue else { return }
            let now = Date()
            var details = [
                "stage": connectionStage.rawValue,
                "stage_key": connectionStage.wireKey,
            ]
            if isConnecting {
                completedConnectionStages.insert(oldValue)
                if let connectionStageStartedAt {
                    let elapsedMs = max(
                        0,
                        Int(now.timeIntervalSince(connectionStageStartedAt) * 1_000)
                    )
                    details["previous_stage"] = oldValue.rawValue
                    details["previous_stage_key"] = oldValue.wireKey
                    details["previous_stage_duration_ms"] = String(elapsedMs)
                    // The audit log already carried this, but only as JSONL on
                    // disk, so nothing could show a user or support which step
                    // actually consumed the connect time.
                    if lastConnectionStageDurations.count < 32 {
                        lastConnectionStageDurations.append(
                            StageDuration(stage: oldValue, milliseconds: elapsedMs)
                        )
                    }
                    let cumulative = connectionStartedAt.map {
                        max(0, Int(now.timeIntervalSince($0) * 1_000))
                    }
                    ConnectionTelemetryBuffer.shared.record(
                        "stage",
                        stage: oldValue.telemetryKey,
                        elapsedMs: cumulative,
                        delayMs: elapsedMs
                    )
                }
                connectionStageStartedAt = now
            }
            LocalTrafficAudit.shared.recordEvent(
                "connection_stage",
                details: details
            )
        }
    }
    struct StageDuration: Identifiable {
        let stage: ConnectionStage
        let milliseconds: Int
        var id: String { stage.rawValue }
    }

    /// Per-step timings for the most recent connect transaction, surfaced on
    /// the Support page so a slow connect can be attributed to a step.
    var lastConnectionStageDurations: [StageDuration] = []
    var disconnectionStage: DisconnectionStage = .finishingOperation
    var connectionStartedAt: Date?
    /// When the current session became connected; consumed once at teardown.
    @ObservationIgnored var connectedSessionStartedAt: Date?
    var connectionStageStartedAt: Date?
    var disconnectionStartedAt: Date?
    var completedConnectionStages: Set<ConnectionStage> = []
    var lastConnectionFailure: ConnectionFailure?
    /// Next dial chosen by ExitHeal while PF is down. Nil keeps the selected node.
    var unarmedDialName: String?
    var unarmedReconnectAttempt = 0
    /// Uplink the unarmed ladder last restarted for. Kept apart from
    /// `lastUplinkSnapshot`, which belongs to a connected session.
    @ObservationIgnored var unarmedUplinkBaseline: NetworkUplinkSnapshot?
    @ObservationIgnored var unarmedNetworkKickTask: Task<Void, Never>?
    /// Test seam. Nil uses a TCP connect that does not install PF.
    /// Not observed: an optional MainActor closure cannot be yielded by Observation.
    @ObservationIgnored
    var unarmedTcpProof: (@MainActor @Sendable (String) async -> Bool)?
    /// Failed update journal still on disk. Dashboard tells the customer to
    /// disconnect and reinstall; a later connect must not hide this.
    var updateIncomplete: Bool = UpdateHandoffStore.showsIncompleteUpdate()
    /// UI interlock only. The helper's private pending receipt is authoritative.
    var nativeUpdatePending = false
    var nativeUpdateDisconnectTask: Task<Void, Never>?
    /// A user Restore arrived for the running pending-update release.
    @ObservationIgnored var nativeUpdateExplicitReleaseRequested = false
    /// Helper transport only; pending-update release ownership stays in AppState.
    var nativeUpdateDisconnect: () async throws -> HelperManager.UpdateStatus = {
        try await PrivilegedRuntimeCoordinator.shared.nativeUpdate("disconnect")
    }
    var nativeUpdateReleaseAfterFailure: () async throws -> HelperManager.UpdateStatus = {
        try await PrivilegedRuntimeCoordinator.shared.nativeUpdate("release")
    }
    var nativeUpdateStatus: () async throws -> HelperManager.UpdateStatus = {
        try await PrivilegedRuntimeCoordinator.shared.nativeUpdate("status")
    }
    @ObservationIgnored var nativeUpdateStrictRelease: (@MainActor () async throws -> Void)?
    var isProtectedReconnectScheduled = false
    var protectedReconnectAttempt = 0
    var protectedReconnectNextAttemptAt: Date?
    /// A connect failure that only the user can resolve (a denied
    /// administrator prompt, a failed helper installation) pauses the
    /// automatic reconnect loop: retrying the identical transaction would
    /// re-trigger the same prompt or fail the same way forever. PF stays
    /// fail-closed; Retry Now and Protected Offline remain available.
    var protectedReconnectPausedForUserAction = false {
        didSet {
            if !protectedReconnectPausedForUserAction, helperRejectedStatusRead {
                helperRejectedStatusRead = false
            }
        }
    }
    /// The pause above came from a helper that rejects this copy of Tono, so
    /// nothing this app asks is answered. With the Core down the helper's
    /// watchdog releases PF about 30 s later, and the app cannot read that.
    /// Ends with the pause, or with the first status read the helper answers.
    var helperRejectedStatusRead = false
    /// Protected Offline is still the app's verdict and its actions stay, but
    /// surfaces say the protection state is unknown instead of claiming a
    /// block the helper may have lifted (#1305).
    var isProtectionBlockUnreadable: Bool {
        isProtectionBlocked && helperRejectedStatusRead
    }
    /// A repeated-failure pause is new-information-sensitive: a network-change
    /// kick may lift it (the environment changed, the outcome may differ). A
    /// user-action pause (denied admin prompt) must never be lifted by a route
    /// flap, or the credential dialog would re-appear uninvited.
    var protectedReconnectPauseLiftsOnNetworkChange = false
    var lastProtectedFailureSignature: String?
    /// Last TUN origin that proved the data plane. Health checks start this
    /// one first so a live session is not hit by three cold TLS races.
    var lastSuccessfulProbeOrigin: String?
    var consecutiveProtectedFailureCount = 0
    /// Times the helper's PF supervisor had to reinstall protection under a
    /// connected session. A successful reconnect does not reset it: another
    /// program that keeps stopping PF or reloading the main ruleset would
    /// otherwise disconnect the session every minute without end. Only an
    /// explicit Retry now, Restore internet, or a confirmed external release
    /// clears it.
    var consecutiveProtectionRepairCount = 0
    /// `.broken` Protected DNS audits since the last `.intact` one. A connect
    /// that succeeds does not reset it: the connect preflight cannot see the
    /// default resolver the audit checks, so a mismatch that outlives
    /// reconnects would otherwise tear the tunnel down forever.
    var consecutiveProtectedDNSBrokenAudits = 0
    /// Publishes a failure release's "back on normal internet" text once
    /// that release has settled open. Tests await it.
    var failureReleaseNoticeTask: Task<Void, Never>?
    /// Reads the helper once after a withdrawn transport stopped the Core
    /// with PF kept. Tests await it.
    var withdrawnTransportReconcileTask: Task<Void, Never>?
    /// Past the helper's core-down watchdog: three checks 10 s apart.
    var withdrawnTransportReconcileDelay: Duration = .seconds(40)
    /// Connect attempts in a row that found no primary network service.
    /// Kept apart from `consecutiveProtectedFailureCount`, which exempts
    /// this environmental failure from its three-strike pause.
    var consecutiveNoNetworkServiceFailures = 0
    /// The protected path failed and PF is intentionally still blocking direct
    /// egress. Keep this distinct from ordinary "Not Connected" so the user
    /// can explicitly restore normal Internet instead of unknowingly retrying
    /// into another fail-closed transition.
    var isProtectionBlocked: Bool = false {
        // Every write is a published verdict and replaces launch's doubt.
        didSet { if isProtectionUnconfirmed { isProtectionUnconfirmed = false } }
    }
    /// Launch found a fail-closed intent from an earlier session that no
    /// authenticated helper answer confirmed or cleared. Surfaces say the
    /// protection state is unknown: neither Standby nor Protected Offline.
    var isProtectionUnconfirmed = false
    /// A narrow recovery floor is not full tunnel or fail-closed protection.
    var selectiveAIRecoveryPending = false
    /// Orders launch verdicts and the activation answer that resolves one:
    /// an answer read before a newer verdict was published is stale.
    @ObservationIgnored var launchProtectionSequence: UInt64 = 0
    /// The protection generation a confirmed external release opened. While
    /// it is still the current generation, no protection operation followed
    /// that release.
    @ObservationIgnored var confirmedReleaseGeneration: UInt64? = nil
    /// Default uplink captured when this session became connected. Nil until
    /// that capture succeeds. Reconciliation compares against it and does not
    /// replace it with an inconclusive reading.
    var lastUplinkSnapshot: NetworkUplinkSnapshot?
    var switchingNodeId: String? = nil
    var proxyMode: ProxyMode = .rule
    var activeNode: ProxyNode? = nil
    var networkInfo: NetworkInfo = NetworkInfo()
    var trafficStats: TrafficStats = TrafficStats()
    /// True after `/traffic` has delivered at least one frame for this session.
    var trafficFeedLive = false
    /// True after `/connections` has delivered at least one frame for this session.
    var connectionsFeedLive = false
    var errorMessage: String? = nil {
        didSet {
            guard let errorMessage, errorMessage != oldValue else { return }
            LocalTrafficAudit.shared.recordEvent(
                "user_visible_error",
                details: ["message": errorMessage]
            )
        }
    }
    var isProxyDegraded: Bool = false
    var isRecoveringProtectedConnection: Bool = false
    /// Presentation context only; ConnectionCoordinator still owns all work.
    var recoveryCause: RecoveryCause?
    var lastClassifiedFailure: ProtectedFailure?
    var healthCounters = ProtectedHealthCounters()
    var tonoTransport: TonoTransportDescriptor? = nil
    private(set) var cloudOnlyTransportReady = false
    var isTonoReady: Bool {
        // Leftover imported names such as `US-VLESS-Reality` used to make
        // Tono look ready even when the signed catalog had not loaded. Those
        // imports never completed a China connect in the customer log.
        if defaultCloudExitNode() != nil { return true }
        if tonoTransport != nil { return true }
        return false
    }
    var isOwnedTonoMode: Bool {
        tonoTransport != nil || cloudOnlyTransportReady
    }
    var strictRoutingSessionActive: Bool {
        coreRuntime.routingMode == "three-tier"
            || connectionCoordinator.capturedRoutingMode == "three-tier"
            || AppProfile.defaults.string(forKey: SettingsKey.routingSession) == "three-tier"
            || AppProfile.defaults.bool(forKey: "strictRoutingSessionIntent")
    }
    var effectiveRoutingMode: String {
        if strictRoutingSessionActive { return "three-tier" }
        if coreRuntime.routingMode != "stable" { return coreRuntime.routingMode }
        if let captured = connectionCoordinator.capturedRoutingMode,
           SettingsKey.desktopRoutingModeOptions.contains(captured) {
            return captured
        }
        if let session = AppProfile.defaults.string(forKey: SettingsKey.routingSession),
           SettingsKey.desktopRoutingModeOptions.contains(session) {
            return session
        }
        return coreRuntime.routingMode
    }

    // Proxies
    var proxyRegions: [ProxyRegion] = []
    var selectedNodeId: String? = nil
    var routePreferences = LocalRoutePreferences()
    /// A17: same-node hy2 after repeated Reality connect failures, when the
    /// exit catalog permits it. Changes only the dialed selection.
    @ObservationIgnored var hy2AutoSwitch = Hy2AutoSwitch()

    // Rules
    var rules: [RuleItem] = []
    var activeRules: [APIRule] = []
    var ruleProviders: [String: APIRuleProvider] = [:]
    /// Cached provider rules for search (lazy-loaded on first search)
    var providerRulesCache: [APIRule] = []
    var isLoadingProviderRules = false
    var providerRulesLoaded = false

    /// Total rule count: inline rules + all provider rules
    var totalRuleCount: Int {
        let inline = isConnected && !activeRules.isEmpty
            ? activeRules.count
            : rules.count
        let providerTotal = ruleProviders.values.reduce(0) { $0 + $1.ruleCount }
        return inline + providerTotal
    }

    /// All searchable rules: inline active rules + cached provider rules
    var allSearchableRules: [APIRule] {
        activeRules + providerRulesCache
    }

    // Activity
    var connections: [ConnectionEntry] = []
    /// True when live flows (after hiding loopback DNS) exceed the displayed cap.
    var connectionsDisplayLimited = false
    /// Per-app totals with a route split. Fed from every connections
    /// snapshot, not only while the Activity page is visible.
    let appTrafficLedger = AppTrafficLedger()
    /// Oldest currently-open proxied flow, used to hold a disruptive pin
    /// refresh until streaming responses have finished.
    var oldestProxiedConnectionStart: Date?
    var pinRefreshDeferralCount = 0
    /// Catalog applies held back so far for the same reason a pin refresh is
    /// held back: the reload that follows one closes every open connection.
    var catalogApplyDeferralCount = 0
    static let catalogApplyMaximumDeferrals = 3
    var lastManagedDirectActivity: Date?

    // Logs
    var logEntries: [LogEntry] = []
    var logLevel: String = "info"

    // Subscriptions
    var subscriptions: [SubscriptionInfo] = []
    var autoUpdateTimer: Timer?
    private var proxyGuardTimer: Timer?
    private var latencyTestTimer: Timer?
    /// One guard reapply can still be waiting on the privileged coordinator
    /// (a bounded-but-slow administrator prompt); a new guard tick must not
    /// queue another reapply behind it.
    private var proxyReapplyInFlight = false
    /// Catalog exits already tried in this fail-closed connect loop. Reset on
    /// a fresh user connect so a China GFW hit on one city can move on.
    private var catalogFailoverNamesTried: Set<String> = []
    var resumeProtectionAfterWake = false
    var initialDataLoaded = false
    var autoConnectRequested = false
    /// The Mac restarted while a session was up and was never released (a
    /// kernel panic, a power loss). Decided in `init`, before any automatic
    /// connect could record this boot; while set, no automatic path (launch
    /// resume, the reconnect loop, wake recovery) connects. Lifted by the
    /// user's connect or Retry, or by a completed release.
    var automaticResumeHeldAfterRestart = false
    var managedCatalogRevision = -1
    var managedCatalogDigest: String?
    /// Freshness of the sibling routing document. The fleet-wide revision and
    /// the YAML digest both describe the proxies list only, so a routing-only
    /// rotation — a new home SOCKS5 credential, or a rebind onto a different
    /// catalog home exit — is invisible to either.
    var managedCatalogRoutingToken: String?
    var managedCatalogRouting: TonoExitCatalogRouting?

    /// Read-only view of the cloud-assigned residential line, for display.
    /// The assistant lanes (Claude, ChatGPT, Grok) egress through it.
    var residentialHomeHost: String? { managedCatalogRouting?.homeSocks5?.host }

    /// Whether Claude / assistant traffic is dynamically routed via residential upstream.
    var isClaudeHomeActive: Bool {
        guard isConnected else { return false }
        return managedCatalogRouting?.hasResidentialHome == true || managedCatalogRouting?.homeProxy != nil
    }
    var isClaudeHomeConfigured: Bool {
        managedCatalogRouting?.hasResidentialHome == true || managedCatalogRouting?.homeProxy != nil
    }
    struct CatalogRuntimeBaseline {
        let selectedNodeName: String?
        let selectedNode: ProxyNode?
        let homeNode: ProxyNode?
        let homeTunnel: TonoExitCatalogHomeTunnel?
        let homeTunnelExits: [ProxyNode]
        let routingToken: String?
    }
    var managedCatalogReloadPending = false
    var connectingCatalogBaseline: CatalogRuntimeBaseline?
    var managedTrafficPolicy = TonoTrafficPolicy(
        version: 1,
        domains: [],
        mediaEndpoints: []
    )
    var managedTrafficPolicyRevision = -1
    var managedTrafficPolicyDigest: String?
    /// Signature of the revision currently installed, so an unsigned copy of a
    /// revision the server has since signed is not mistaken for already applied.
    var managedTrafficPolicySignature: String?
    /// The installed revision number was named inside verified signed bytes,
    /// not only by the unsigned envelope (#317).
    var managedTrafficPolicyRevisionAuthenticated = false
    var activeDirectPolicy: ConfigPipeline.ManagedDirectRuntimePolicy?
    var catalogSelectionRequiresChoice = false
    let initialDataLoader = InitialDataLoader()
    var initialDataLoadTask: Task<InitialDiskSnapshot, Never>?
    /// Claimed synchronously in `loadInitialData` before that call awaits.
    /// A second WindowGroup scene joins this task instead of applying the
    /// same disk snapshot again.
    @ObservationIgnored
    var initialDataApplyTask: Task<Void, Never>?
    /// Test seam. Production leaves this nil. The claimed apply parks here,
    /// before it reads disk, so a test can observe a second caller joining.
    @ObservationIgnored
    var initialDataApplySuspension: (() async -> Void)?
    /// How many times the claimed apply body has started.
    @ObservationIgnored
    private(set) var initialDataApplyCount = 0
    /// How many callers found an apply already claimed.
    @ObservationIgnored
    private(set) var initialDataApplyJoinCount = 0

    /// `private(set)` setters are file-private. The persistence extension
    /// lives in another file, so it records through these.
    func recordInitialDataApplyJoined() {
        initialDataApplyJoinCount += 1
    }

    func recordInitialDataApplyStarted() {
        initialDataApplyCount += 1
    }
    /// Test seam, called synchronously when a caller joins an in-flight apply
    /// and before it awaits that task.
    @ObservationIgnored
    var initialDataApplyJoined: (() -> Void)?
    /// Test seam. When set, the apply uses this snapshot and does not read
    /// `ConfigStorage.shared`.
    @ObservationIgnored
    var initialDataSnapshotOverride: InitialDiskSnapshot?
    let managedCatalogProcessor = ManagedCatalogProcessor()
    let managedTrafficPolicyProcessor = ManagedTrafficPolicyProcessor()
    let persistenceWriter = AppStatePersistenceWriter()
    var persistenceTask: Task<Void, Never>?

    // Runtime config
    var config: RuntimeConfig = RuntimeConfig()

    // Core components
    let coreRuntime = CoreRuntimeManager()
    let connectionCoordinator = ConnectionCoordinator()
    var networkProtection = NetworkProtectionOperations()
    /// Connect admission's durable-write boundary, before any network mutation.
    var recordConnectBootSession: () throws -> Void = {
        try RuntimeCleanup.recordConnectBootSession()
    }
    /// System boundary for the connect tail's native-update resume, the same
    /// pattern as `networkProtection`.
    var nativeUpdateResume = NativeUpdateResumeOperations()
    /// System boundary for the core monitor's owned-TUN existence probe, the
    /// same pattern as `networkProtection`: production reads the real
    /// interface index; tests substitute the syscall so a single monitor tick
    /// can be driven without the privileged helper.
    var tunInterfaceExists: (String) -> Bool = { KillSwitchService.interfaceExists($0) }
    /// Health-tick traffic race. Production probes the real origins. Tests
    /// return a won race so one tick can reach the healthy branch without TLS.
    @ObservationIgnored
    var raceHealthTrafficProbes: @MainActor (Int, String?) async -> OriginRace = { timeout, preferred in
        await ProtectedConnectivityVerifier.raceSystemTUNProbes(
            timeoutSeconds: timeout,
            preferredLabel: preferred
        )
    }
    /// The account's say over Connect (#582), given the catalog digest and
    /// routing token Connect would dial: nil lets it proceed, a message
    /// refuses it. The app installs the account session's offline grant gate;
    /// the same pattern as `networkProtection`, so AppState never reaches
    /// into the account.
    var accountConnectRefusal: (_ catalogDigest: String?, _ routingToken: String?) -> String? = { _, _ in nil }
    /// System boundary for the connected session's read-only DNS and PF
    /// audits, the same pattern as `tunInterfaceExists`.
    var protectionAudits = ProtectionAuditOperations()
    /// System boundary for the Chromium Secure DNS scan, the same pattern as
    /// `protectionAudits`. Chromium writes Local State by replace/rename, so
    /// production retries once off the main actor — a harmless in-flight
    /// atomic save must not read as a permanent scan gap; a second incomplete
    /// result stays fail-closed. Tests substitute the report so one monitor
    /// tick can drive the blocking verdict without Chrome or Edge installed.
    var scanBrowserProtectedDNS: () async -> BrowserDNSDiagnostics.Report = {
        let first = await Task.detached(priority: .userInitiated) {
            BrowserDNSDiagnostics.scan()
        }.value
        guard first.outcome == .incomplete, !Task.isCancelled else { return first }
        try? await Task.sleep(for: .milliseconds(150))
        guard !Task.isCancelled else { return first }
        return await Task.detached(priority: .userInitiated) {
            BrowserDNSDiagnostics.scan()
        }.value
    }
    /// System boundary for the post-connect optional-policy background
    /// replacement. Production (nil) resolves the managed web-domain pins and
    /// performs the privileged arm → writeRuntimeConfig → /core/sync → reload
    /// → TUN-verify sequence inline; tests substitute a closure (typically one
    /// that throws) to model a failure after replacement starts without DNS,
    /// the helper, or sing-box — the same pattern as `networkProtection` and
    /// `tunInterfaceExists`.
    var optionalPolicyRuntimeMutation: (() async throws -> Void)?
    /// Tests replace privileged replacement after the real desired-policy preparation.
    @ObservationIgnored
    var optionalPolicyPreparedRuntimeMutation: ((ConfigPipeline.ManagedDirectRuntimePolicy?) async throws -> Void)?
    /// Test seam for `applyOptionalDirectPolicyInBackground`'s `/core/sync` IPC
    /// boundary. Production calls `PrivilegedRuntimeCoordinator.shared.syncCoreConfig`.
    @ObservationIgnored
    var optionalPolicySyncCoreConfig: ((_ configDirectory: String, _ configSHA256: String) async throws -> String)?
    /// Test seam for `restoreInternetPreemptively()`. Production runs
    /// `HelperManager.requestRelease` and `SystemProxy.clearTonoOwnedProxy`.
    @ObservationIgnored
    var preemptiveReleaseOperation: (@Sendable (
        _ requestID: String,
        _ expectedGeneration: UInt64?,
        _ sessionPorts: Set<Int>
    ) async -> (result: Result<HelperManager.ReleaseOutcome, Error>, tonoProxyRemains: Bool?))?
    let subscriptionManager = SubscriptionManager()
    let proxyService = ProxyService()
    private let providerRuleLoader = ProviderRuleLoader()
    var coreController: CoreControllerClient?
    var webSocket: CoreWebSocket?
    /// Digest of the config the running core actually loaded, as opposed to the
    /// last one written to disk. A rewrite that reproduces these bytes has
    /// nothing to reload, and the reload is what closes every open connection.
    var loadedRuntimeConfigDigest: String?
    var residentialRouteAuditContext: ResidentialRouteAuditContext?
    var residentialRouteAuditGeneration: UInt64 = 0
    var pendingFullConfigReload = false
    /// D7: the "Allow local network devices" fault shown under the setting,
    /// or nil (see `LocalNetworkDevicesSync`).
    var localNetworkDevicesFaultMessage: String?
    /// The automatic-reconnect pause was set by a held A29 fault (and is
    /// lifted with it), not by another cause.
    var localNetworkDevicesHoldPaused = false
    var pendingOptionalPolicyReload = false
    /// Applies of one accepted document that failed on this session before
    /// touching the Core and were queued again.
    @ObservationIgnored
    var optionalPolicyRetry: (generation: UInt64, revision: Int, count: Int) = (0, -1, 0)
    private static let optionalPolicyRetryLimit = 2
    var pendingRemovedCatalogExit = false
    var pendingDirectPolicyReload:
        ConfigPipeline.ManagedDirectRuntimePolicy?
    var networkInfoTask: Task<Void, Never>?
    var protectedDNSService: String?
    /// A system network change that arrived while a connect or disconnect was
    /// still in flight (R1-F5, the macOS counterpart of the Windows W8/#259
    /// pending-notification fix). The transition window cannot reconcile it
    /// yet — a connect only captures the baseline the comparison needs when
    /// it settles — so the observation is held here instead of dropped and
    /// consumed by `consumePendingNetworkChange()` at that settling point.
    var pendingNetworkChangeCheck = false

    // MARK: - Init

    init() {
        if AppProfile.defaults.bool(forKey: "strictRoutingSessionIntent")
            || DesktopRoutingModeAdmission.persistedSession() == "three-tier",
           let strict = StrictSessionPersistence.load() {
            config.secret = strict.secret
            config.mixedPort = strict.mixedPort
            config.externalController = "127.0.0.1:\(strict.controllerPort)"
        } else {
            config.secret = Self.controllerSecret()
        }
        RuntimeCleanup.launchProtectionConsumer = { [weak self] protection in
            self?.adoptLaunchProtection(protection)
        }
        // A17: sign-out or another account leaves no hy2 auto-switch state.
        ManagedExitCatalogOwnership.accountTeardownObserver = { [weak self] in
            self?.hy2AutoSwitch.discardAccount()
        }
        automaticResumeHeldAfterRestart = RuntimeCleanup.holdsAutomaticResume(
            recordedBootSession: RuntimeCleanup.recordedConnectBootSession,
            currentBootSession: RuntimeCleanup.currentBootSession()
        )
        LocalTrafficAudit.shared.recordEvent(
            "app_state_initialized",
            details: [
                "app_version": Bundle.main.object(
                    forInfoDictionaryKey: "CFBundleShortVersionString"
                ) as? String ?? "unknown",
                "build": Bundle.main.object(
                    forInfoDictionaryKey: "CFBundleVersion"
                ) as? String ?? "unknown",
            ]
        )
    }

    func setLocalTrafficAuditEnabled(_ enabled: Bool) {
        LocalTrafficAudit.shared.setEnabled(enabled)
        updateLiveStreamSubscriptions()
    }

    func setClaudeTrafficResearchEnabled(_ enabled: Bool) {
        LocalTrafficAudit.shared.setClaudeTrafficResearchEnabled(enabled)
        updateLiveStreamSubscriptions()
    }

    func setAggregatedAppRoutingResearchEnabled(_ enabled: Bool) {
        AppRoutingResearch.shared.setEnabled(enabled)
        updateLiveStreamSubscriptions()
    }

    func appRoutingResearchActivationChanged() {
        updateLiveStreamSubscriptions()
    }

    func setMainWindowVisible(_ visible: Bool) {
        guard isMainWindowVisible != visible else { return }
        isMainWindowVisible = visible
        updateLiveStreamSubscriptions()
    }

    private(set) var isScreenLocked: Bool = false

    func handleScreenLockChanged(isLocked: Bool) {
        guard isScreenLocked != isLocked else { return }
        isScreenLocked = isLocked
        updateLiveStreamSubscriptions()
    }

    /// Dynamic-store notifications replace the old five-second route and DNS
    /// command polling. Debounce the burst emitted by one macOS transition,
    /// then inspect the committed primary service and root-owned DNS state
    /// once. PF remains the synchronous leak boundary while this runs.
    func handleSystemNetworkChange() {
        if isConnecting || isDisconnecting {
            // The transition window cannot judge a network change yet: the
            // connect has not captured the baseline the reconciliation
            // compares against, and the coordinator's own arm/start/teardown
            // tasks are mid-flight. W8/#259 taught the Windows service to
            // keep such notifications pending and reconcile once its window
            // closed; macOS dropped them outright, so a mid-connect service
            // switch only surfaced through the ~60 s command audit — after
            // `onCoreStarted` had already adopted the new topology as its
            // baseline. Hold the observation and let
            // `consumePendingNetworkChange()` run the ordinary comparison
            // when the transition settles. PF stays armed the whole time;
            // this only defers existing reconciliation paths.
            pendingNetworkChangeCheck = true
            LocalTrafficAudit.shared.recordEvent(
                "network_change_held_pending",
                details: auditProtectionDetails()
            )
            return
        }
        if !isConnected {
            // A released host can be minutes into the unarmed backoff, and
            // the network coming back is what ends most of those outages.
            // A new or returning uplink starts again from the first delay.
            // Later notifications of the same transition leave that wait
            // alone, so a flapping network cannot keep pushing the first
            // probe back. The loop stays unarmed: no PF, no tunnel.
            if unarmedReconnectAwaitsNetwork {
                if connectionCoordinator.unarmedReconnectOwner?.restarted != true {
                    scheduleUnarmedNetworkKick()
                }
                return
            }
            // PF still armed after the user's Restore internet failed is not
            // a session to recover; only the user's next Connect is (X1-2).
            guard KillSwitchService.isArmed, isTonoReady,
                  !connectionCoordinator.disconnectQueueRequestsRelease else { return }
            // Wake recovery owns its barrier/retry sequence. Dynamic Store
            // emits several route and DNS notifications during the same wake;
            // they must not create a second coordinator that races its connect.
            guard connectionCoordinator.wakeRecoveryTask == nil else { return }
            LocalTrafficAudit.shared.recordEvent(
                "protected_reconnect_network_kick",
                details: auditProtectionDetails()
            )
            recoveryCause = .networkChange
            scheduleProtectedReconnect(immediate: true)
            return
        }
        LocalTrafficAudit.shared.recordEvent(
            "system_network_change_observed",
            details: auditProtectionDetails()
        )
        scheduleNetworkEnvironmentReconciliation()
    }

    /// Every notification used to restart the unarmed ladder, and DNS-only
    /// ones on the same uplink (Tono's own DNS restore among them) kept a
    /// dead exit on the two-second rung, each rung a full armed connect.
    /// Restart only for a moved or newly filled uplink. A dropped reading
    /// becomes the baseline without a restart, so the same network coming
    /// back still restarts.
    private func scheduleUnarmedNetworkKick() {
        unarmedNetworkKickTask?.cancel()
        let owner = connectionCoordinator.unarmedReconnectOwner?.id
        unarmedNetworkKickTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(750))
            guard let self, !Task.isCancelled else { return }
            let uplink = await self.protectionAudits.uplinkSnapshot()
            guard !Task.isCancelled, self.unarmedReconnectAwaitsNetwork,
                  let current = self.connectionCoordinator.unarmedReconnectOwner,
                  current.id == owner, !current.restarted,
                  !self.isConnected, !self.isConnecting, !self.isDisconnecting else { return }
            switch NetworkUplinkSnapshot.classify(from: self.unarmedUplinkBaseline, to: uplink) {
            case .stay:
                return
            case .inconclusive:
                self.unarmedUplinkBaseline = uplink
                return
            case .moved, .adopt:
                self.unarmedUplinkBaseline = uplink
            }
            guard uplink.isConcrete else { return }
            LocalTrafficAudit.shared.recordEvent(
                "unarmed_reconnect_network_kick",
                details: self.auditProtectionDetails()
            )
            self.unarmedReconnectAttempt = 0
            self.scheduleUnarmedReconnect(afterNetworkChange: true)
        }
    }

    /// Reconcile a network change that was held pending through a connect or
    /// disconnect window (R1-F5). Runs where the transition settles: after
    /// `onCoreStarted` published connected, and when a disconnect completed.
    /// A connected session gets the same debounced environment comparison a
    /// live notification gets (the reconciliation's own debounce waits out
    /// the connect epilogue); that comparison is what excludes Tono's own
    /// DNS writes. A settled disconnect only clears the marker: the held
    /// observation is most often Tono's own `enableProtectedDNS` /
    /// `restoreDNS` write, and replaying it as an immediate kick would lift
    /// the repeated-failure pause, reset the backoff, and auto-reconnect an
    /// explicit release whose disarm failed. Every preserve teardown already
    /// schedules its own recovery or pauses on purpose, and a release must
    /// not reconnect. Consumption opens no direct bypass.
    func consumePendingNetworkChange() {
        guard pendingNetworkChangeCheck else { return }
        pendingNetworkChangeCheck = false
        guard isConnected else { return }
        LocalTrafficAudit.shared.recordEvent(
            "pending_network_change_reconciled",
            details: auditProtectionDetails()
        )
        scheduleNetworkEnvironmentReconciliation()
    }

    /// Debounced reconciliation of the committed network environment against
    /// the session's captured uplink: default service, interface, address and
    /// gateway, plus root-owned DNS integrity. Tono's own DNS writes do not
    /// change that uplink, so they are not a roam. Shared by the connected
    /// branch of `handleSystemNetworkChange()` and by
    /// `consumePendingNetworkChange()` so a deferred observation runs exactly
    /// the comparison a live one would.
    private func scheduleNetworkEnvironmentReconciliation() {
        connectionCoordinator.networkEnvironmentTask?.cancel()
        connectionCoordinator.networkEnvironmentTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(750))
            guard let self, !Task.isCancelled, self.isConnected,
                  !self.isConnecting, !self.isDisconnecting else { return }
            let currentUplink = await self.protectionAudits.uplinkSnapshot()
            let dnsIntegrity = if let service = self.protectedDNSService {
                await self.protectedDNSIntegrityConfirmingBroken(service: service)
            } else {
                PrivilegedRuntimeCoordinator.ProtectedDNSIntegrity.broken
            }
            guard !Task.isCancelled, self.isConnected else { return }
            let transition = NetworkUplinkSnapshot.classify(
                from: self.lastUplinkSnapshot,
                to: currentUplink,
                protectedService: self.protectedDNSService
            )
            switch transition {
            case .stay, .adopt:
                if self.lastUplinkSnapshot != currentUplink {
                    self.lastUplinkSnapshot = currentUplink
                }
            case .inconclusive, .moved:
                break
            }
            let networkMoved = transition == .moved
            // An unreachable helper is not evidence that DNS was tampered with.
            // A real uplink move still reconnects; withholding that because the
            // helper missed one read left the session on the old gateway.
            guard dnsIntegrity != .unverifiable || networkMoved else {
                self.connectionCoordinator.networkEnvironmentTask = nil
                return
            }
            if dnsIntegrity == .intact { self.consecutiveProtectedDNSBrokenAudits = 0 }
            if !networkMoved, case .supplementalConflict(let resolvers) = dnsIntegrity {
                self.connectionCoordinator.networkEnvironmentTask = nil
                self.holdProtectedDNSSupplementalConflict(resolvers)
                return
            }
            guard networkMoved || dnsIntegrity == .broken else {
                self.connectionCoordinator.networkEnvironmentTask = nil
                return
            }
            // Only a mismatch on an unchanged network counts: a moved
            // network is new information a reconnect can act on.
            if !networkMoved, self.pauseIfProtectedDNSKeepsFailing() {
                self.connectionCoordinator.networkEnvironmentTask = nil
                return
            }
            self.connectionCoordinator.networkEnvironmentTask = nil
            LocalTrafficAudit.shared.recordEvent(
                "system_network_change_requires_reconnect",
                details: self.auditProtectionDetails()
            )
            if networkMoved { self.noteProtectionLoss(NetworkLossReport.networkLoss) }
            self.recoveryCause = .networkChange
            self.disconnect(releaseKillSwitch: false)
            self.errorMessage = networkMoved
                ? String(localized: "The active network changed; Kill Switch is blocking traffic while Tono protects the new connection.")
                : String(localized: "Protected DNS stopped; Kill Switch is blocking traffic while Tono retries.")
            self.scheduleProtectedReconnect(immediate: true)
        }
    }

    /// Snapshot update evidence before any runtime ownership is retired.
    func softwareUpdateJournal(nextVersion: String) -> UpdateHandoffJournal {
        UpdateHandoffJournal(
            phase: .updatePrepared,
            previousAppVersion: Bundle.main.object(
                forInfoDictionaryKey: "CFBundleShortVersionString"
            ) as? String ?? "unknown",
            nextAppVersion: nextVersion,
            // The helper does not attest the running binary's version/digest,
            // and this bundle has no source-commit field. Preserve unknowns;
            // a packaged input or CFBundleVersion cannot supply those facts.
            coreVersion: "unknown",
            coreSHA256: "",
            buildCommit: "",
            // Required contract for this app, not an observed helper identity.
            helperProtocolVersion: HelperProtocolVersion.current,
            wasConnected: isConnected || isConnecting || isProtectionBlocked,
            keepKillSwitchArmed: isConnected || isConnecting || isProtectionBlocked || KillSwitchService.isArmed,
            selectedNodeAnonymousId: selectedExitNode()?.id,
            catalogRevision: managedCatalogVersion,
            connectionGeneration: connectionCoordinator.protectionOperationGeneration
        )
    }

    /// Legacy diagnostics only; the native updater uses installNativeUpdate.
    /// Quiesce connect/health/switch work before a legacy handoff. PF stays
    /// armed until cleanup proves DNS + core stop, or the journal records a
    /// fail-closed handoff.
    func prepareForSoftwareUpdate(nextVersion: String) async throws -> UpdateHandoffJournal {
        let journal = softwareUpdateJournal(nextVersion: nextVersion)
        let runtimeMayOwnNetwork = journal.keepKillSwitchArmed
            || coreRuntime.isRunning
            || AppProfile.defaults.bool(forKey: SettingsKey.didStartCore)
            || HelperManager.hasInstalledHelperArtifact
        let needsDisconnect = journal.keepKillSwitchArmed || coreRuntime.isRunning
            || AppProfile.defaults.bool(forKey: SettingsKey.didStartCore)
            || isDisconnecting || connectionCoordinator.configReloadTask != nil
        let requestGeneration = connectionCoordinator.protectionOperationGeneration
        return try await UpdatePreparation.run(journal) {
            guard self.connectionCoordinator.protectionOperationGeneration == requestGeneration else {
                throw CancellationError()
            }
            // Do not disturb a healthy connection until the new journal is
            // durable. A failed archive/write must leave its monitors running.
            self.connectionCoordinator.bumpGeneration()
            self.connectionCoordinator.coreMonitorTask?.cancel()
            self.connectionCoordinator.nodeSwitchTask?.cancel()
            self.connectionCoordinator.protectedReconnectTask?.cancel()
            self.connectionCoordinator.connectTask?.cancel()
            self.isProtectedReconnectScheduled = false
            // Protected Offline and pending reloads need the same task drain as
            // Connected. A pristine install must not arm PF just to update.
            if needsDisconnect {
                self.disconnect(releaseKillSwitch: false)
            }
            let generation = self.connectionCoordinator.protectionOperationGeneration
            await self.finishPendingDisconnect()
            guard self.connectionCoordinator.protectionOperationGeneration == generation else {
                throw CancellationError()
            }
            if runtimeMayOwnNetwork {
                try await PrivilegedRuntimeCoordinator.shared.prepareForSoftwareUpdate(
                    keepKillSwitchArmed: journal.keepKillSwitchArmed
                )
            }
            guard self.connectionCoordinator.protectionOperationGeneration == generation else {
                throw CancellationError()
            }
            try Task.checkCancellation()
            self.isProtectionBlocked = journal.keepKillSwitchArmed
        }
    }

    func prepareForSystemSleep() {
        guard !nativeUpdatePending else { return } // Root power monitor still tightens PF.
        // An explicit Restore internet can still be draining its privileged
        // release — held on the serialized queue, possibly blocked for up to
        // 180 s on the administrator repair prompt. Sleep must not rewrite
        // that pending user intent into preserve-and-reconnect: the release
        // stays the queue's owner, finishes after wake, and publishes the
        // released state itself (R1-F2).
        let releaseInFlight = connectionCoordinator.disconnectQueueRequestsRelease
        let shouldResume = !releaseInFlight
            && (isConnected || isConnecting || isProtectionBlocked
                || KillSwitchService.isArmed)
        resumeProtectionAfterWake = shouldResume
        var sleepDetails = auditProtectionDetails()
        sleepDetails["release_teardown_in_flight"] = String(releaseInFlight)
        LocalTrafficAudit.shared.recordEvent(
            "system_will_sleep",
            details: sleepDetails
        )
        guard shouldResume else { return }
        connectionCoordinator.bumpGeneration()
        connectionCoordinator.wakeRecoveryTask?.cancel()
        connectionCoordinator.wakeRecoveryTask = nil
        connectionCoordinator.sleepRestrictTask?.cancel()
        connectionCoordinator.sleepRestrictTask = nil
        connectionCoordinator.networkEnvironmentTask?.cancel()
        connectionCoordinator.networkEnvironmentTask = nil
        connectionCoordinator.protectedReconnectTask?.cancel()
        connectionCoordinator.protectedReconnectTask = nil
        connectionCoordinator.protectedReconnectID = nil
        connectionCoordinator.lastProtectedReconnectKick = nil
        isProtectedReconnectScheduled = false
        protectedReconnectAttempt = 0
        protectedReconnectNextAttemptAt = nil
        // Repeated-failure strikes describe the network they were earned on,
        // and sleep ends it. Wake's connect gets a fresh budget of three, as
        // a network-change kick would give it; otherwise its first identical
        // failure pauses again with nothing scheduled. A pause that needs the
        // user (a denied administrator prompt, a rejected helper) is not a
        // network fact and is kept.
        if !protectedReconnectPausedForUserAction
            || protectedReconnectPauseLiftsOnNetworkChange {
            protectedReconnectPausedForUserAction = false
            protectedReconnectPauseLiftsOnNetworkChange = false
            lastProtectedFailureSignature = nil
            consecutiveProtectedFailureCount = 0
        }
        if isConnected || isConnecting || coreRuntime.isRunning {
            disconnect(releaseKillSwitch: false)
        } else if KillSwitchService.isArmed || isProtectionBlocked {
            connectionCoordinator.sleepRestrictTask?.cancel()
            connectionCoordinator.sleepRestrictTask = Task {
                try? await PrivilegedRuntimeCoordinator.shared
                    .restrictKillSwitchToBootstrap()
            }
        }
    }

    /// A wake never inherits a green UI or stale TUN/DNS assumption. Reassert
    /// PF, wait briefly for macOS to publish its new primary service, and run
    /// the full transactional connect path again. Until that commits, traffic
    /// remains fail-closed.
    func resumeAfterSystemWake() {
        guard !nativeUpdatePending else { return }
        // The release teardown sleep deferred to can still own the queue: its
        // administrator prompt could only be answered after wake, so PF may
        // read armed even though the user asked for an open host. Wake
        // recovery would enqueue a preserve teardown over the release and
        // reconnect — converting the explicit release into re-protection.
        // Let the release finish; its completion publishes the outcome. A
        // release the sleep gate refused keeps the intent too: PF still reads
        // armed, but the user asked for an open host, not a reconnect (X1-2).
        let releaseInFlight = connectionCoordinator.disconnectQueueRequestsRelease
        let shouldResume = !releaseInFlight
            && (resumeProtectionAfterWake || KillSwitchService.isArmed)
        resumeProtectionAfterWake = false
        var wakeDetails = auditProtectionDetails()
        wakeDetails["release_teardown_in_flight"] = String(releaseInFlight)
        LocalTrafficAudit.shared.recordEvent(
            "system_did_wake",
            details: wakeDetails
        )
        guard shouldResume else { return }
        recoveryCause = .wake
        connectionCoordinator.bumpGeneration()
        connectionCoordinator.networkEnvironmentTask?.cancel()
        connectionCoordinator.networkEnvironmentTask = nil
        connectionCoordinator.wakeRecoveryTask?.cancel()
        connectionCoordinator.wakeRecoveryTask = Task { [weak self] in
            guard let self else { return }
            if self.isConnected || self.isConnecting || self.coreRuntime.isRunning {
                self.disconnect(releaseKillSwitch: false)
            }
            _ = await self.connectionCoordinator.sleepRestrictTask?.value
            self.connectionCoordinator.sleepRestrictTask = nil
            await self.finishPendingDisconnect()
            var barrierReady = false
            // Only a reassert that armed holds this Mac offline. With no
            // stored armed intent it arms nothing, and publishing Protected
            // Offline would claim a barrier over an open host (INT610-F1).
            var barrierArmed = false
            for delay in [0, 1, 2, 5, 10, 30] {
                if delay > 0 {
                    try? await Task.sleep(for: .seconds(delay))
                }
                guard !Task.isCancelled else { return }
                if !barrierReady {
                    do {
                        barrierArmed = try await self.networkProtection.reassertKillSwitch()
                        guard !Task.isCancelled else { return }
                        barrierReady = true
                    } catch {
                        guard !Task.isCancelled else { return }
                        // A failed reassert proves nothing about PF: the
                        // stored intent can outlive a helper that is not
                        // running. Show the unknown state launch uses, not
                        // Protected Offline, and keep retrying (INT610-F1).
                        self.isProtectionBlocked = false
                        self.isProtectionUnconfirmed = true
                        self.errorMessage = String(
                            localized: "Wake protection could not be confirmed; Tono keeps retrying. Direct Internet may still be blocked. \(error.localizedDescription)"
                        )
                        continue
                    }
                }
                // A pause that waits for the user (a failure that needs their
                // action, a helper that rejects this app) survives sleep: a
                // wake reconnect would only reach the same verdict again.
                // Pauses that lift on a network change do not stop here.
                // Neither does a wake connect after an unexpected restart.
                // Nothing reconnects, so a barrier the reassert above armed
                // takes the automatic release (AI hold kept) at once; holding
                // it only lasted until the helper's core-down watchdog lifted
                // it about 30 s later under a UI that still claimed a block
                // (decision 031, decision 044, MAC-PAUSE-WATCHDOG-STALE-BLOCK).
                if self.protectedReconnectPausedForUserAction
                    && !self.protectedReconnectPauseLiftsOnNetworkChange
                    || self.automaticResumeHeldAfterRestart {
                    if !Task.isCancelled {
                        self.connectionCoordinator.wakeRecoveryTask = nil
                        if barrierArmed {
                            let reason = String(localized: "Tono did not reconnect after wake because automatic retries are paused.")
                            self.releaseAfterPausedFailure(
                                pending: reason + " "
                                    + String(localized: "Tono is restoring this Mac's normal internet; AI services stay blocked."),
                                released: reason + " "
                                    + String(localized: "This Mac is back on its normal internet and AI services stay blocked. Connect again when you are ready."),
                                strictMessage: reason + " "
                                    + String(localized: "Strict mode is still blocking traffic. Click Restore internet to resume normal internet access.")
                            )
                        }
                    }
                    return
                }
                guard self.isTonoReady else {
                    if barrierArmed {
                        self.isProtectionBlocked = true
                        self.errorMessage = String(
                            localized: "Waiting for the protected route after wake; Internet remains blocked."
                        )
                    }
                    continue
                }
                // macOS names the new primary service a moment after wake. A
                // connect before that fails on "no network service" and, with
                // PF armed, takes the automatic release, so a quick wake ended
                // open. Hold the barrier up to eight seconds for the service;
                // then connect and let its ordinary failure handling run.
                let generation = self.connectionCoordinator.protectionOperationGeneration
                let serviceDeadline = ContinuousClock.now + .seconds(8)
                while await self.protectionAudits.primaryNetworkService() == nil,
                      ContinuousClock.now < serviceDeadline {
                    try? await Task.sleep(for: .milliseconds(250))
                    guard !Task.isCancelled else { return }
                }
                guard !Task.isCancelled else { return }
                guard self.connectionCoordinator.protectionOperationGeneration == generation else {
                    self.connectionCoordinator.wakeRecoveryTask = nil
                    return
                }
                guard !self.isConnected, !self.isConnecting,
                      !self.isDisconnecting else {
                    // A connect may already have started from another
                    // transport-ready callback. Do not leave a completed task
                    // handle that suppresses every later route-change kick.
                    if !Task.isCancelled {
                        self.connectionCoordinator.wakeRecoveryTask = nil
                    }
                    return
                }
                if barrierArmed {
                    self.isProtectionBlocked = true
                    self.errorMessage = String(
                        localized: "Re-protecting this Mac after wake. Kill Switch is blocking direct traffic."
                    )
                }
                self.connect()
                self.connectionCoordinator.wakeRecoveryTask = nil
                return
            }
            self.connectionCoordinator.wakeRecoveryTask = nil
            // Exhausting the wake delays must not strand a fail-closed host
            // with nothing scheduled: sleep preparation cancelled the standard
            // reconnect loop, and on a stable network no route-change kick may
            // ever arrive. Hand ownership to the persistent loop, exactly as
            // post-connect failures do. The wake owes its connect whether the
            // barrier is armed, unconfirmed or was never armed (a connect the
            // lid interrupted before its first arm); the loop needs no
            // Protected Offline claim to retry.
            if !Task.isCancelled, !self.isConnected {
                self.scheduleProtectedReconnect()
            }
        }
    }

    private static func controllerSecret() -> String {
        var bytes = [UInt8](repeating: 0, count: 32)
        guard SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes) == errSecSuccess else { return UUID().uuidString }
        return Data(bytes).base64EncodedString()
    }

    /// Starts the mandatory TUN automatically once both the authenticated
    /// Tailscale descriptor and local persisted state are ready. A nil
    /// descriptor is a protected-path failure: stop Mihomo, retain PF.
    func acceptTonoTransport(_ descriptor: TonoTransportDescriptor?) async {
        tonoTransport = descriptor
        cloudOnlyTransportReady = false
        guard descriptor != nil else {
            autoConnectRequested = false
            if isDisconnecting {
                await finishPendingDisconnect()
            } else if isConnected || isConnecting || coreRuntime.isRunning {
                await disconnectAndWait(releaseKillSwitch: false)
            }
            if isProtectionBlocked, isTransportWithdrawn {
                reconcileAfterWithdrawnTransport()
            }
            return
        }
        autoConnectRequested = RuntimeCleanup.nativeUpdateRecovery == nil
            || RuntimeCleanup.nativeUpdateRecovery == .connected
        attemptAutomaticConnect()
    }

    /// No transport of either kind: the account is not ready to connect.
    private var isTransportWithdrawn: Bool {
        tonoTransport == nil && !cloudOnlyTransportReady
    }

    /// A withdrawn transport (a refused account, a sign-out on 401) leaves
    /// the Core stopped with PF kept, and nothing reconnects until the user
    /// acts: the withdrawal's own teardown, one it joined, or a block a
    /// reconnect loop already held (the loop skips its read while the account
    /// is not ready). The helper's core-down watchdog lifts that hold about
    /// 30 s later (AI hold kept), and only activation read it back, so the
    /// account gate and the menu bar kept claiming a block over an open host.
    /// Read the helper once after the watchdog has had its turn. PF is not
    /// touched here: only the helper's own confirmed release clears anything,
    /// as on activation. A transport accepted meanwhile retires the read; its
    /// own connect, retry or repair owns the helper from then on.
    private func reconcileAfterWithdrawnTransport() {
        withdrawnTransportReconcileTask?.cancel()
        let delay = withdrawnTransportReconcileDelay
        withdrawnTransportReconcileTask = Task { [weak self] in
            try? await Task.sleep(for: delay)
            guard let self, !Task.isCancelled, self.isTransportWithdrawn else { return }
            self.reconcileExternalProtectionState()
        }
    }

    /// Makes the authenticated cloud-only session ready for an explicit user
    /// connection. Only a validated managed cloud exit may be selected; the
    /// owned runtime omits Home-US entirely.
    func acceptCloudOnlyTransport(resumeProtection: Bool = false) throws {
        tonoTransport = nil
        cloudOnlyTransportReady = true
        let selected = selectedExitNode()
            ?? defaultCloudExitNode()
        guard let selected else {
            cloudOnlyTransportReady = false
            autoConnectRequested = false
            throw TonoSidecarService.Error.commandFailed(
                "No managed cloud exit is available."
            )
        }
        guard applyProxySelection(selected.name) else {
            cloudOnlyTransportReady = false
            autoConnectRequested = false
            throw TonoSidecarService.Error.commandFailed(
                "The managed cloud exit could not be selected."
            )
        }
        // A sweep's rotation reaches here through `proxyService.activeNodeName`,
        // and it has proven nothing yet; saving it would lose the user's own
        // region to a detour. The persist after a successful connect commits it.
        if !isUnprovenFailoverTarget(selected.name) {
            persistProxySelection(selected.name)
        }
        catalogSelectionRequiresChoice = false
        // A normal signed-in launch remains an explicit user choice. After a
        // crash, however, PF is already fail-closed; recover the selected route
        // automatically instead of leaving the machine offline at a dashboard.
        // The restore read that intent before now: a confirmed release
        // accepted since then (the root emergency disarm) cleared the armed
        // intent and supersedes it.
        let resume = resumeProtection && KillSwitchService.isArmed
        autoConnectRequested = resume
        if resume, automaticResumeHeldAfterRestart {
            holdAutomaticResumeAfterUnexpectedRestart()
        }
        attemptAutomaticConnect()
    }

    /// Launch asked to resume protection, but `automaticResumeHeldAfterRestart`
    /// holds it, so only the user reconnects. When the helper has confirmed
    /// a barrier, take the automatic release (AI hold kept) and say why; an
    /// unconfirmed one keeps the unknown state launch published. Holding PF
    /// here was never real: with the Core down the helper's watchdog
    /// released it about 30 s later under a UI that still claimed a block
    /// (decision 031, decision 044, MAC-PAUSE-WATCHDOG-STALE-BLOCK).
    func holdAutomaticResumeAfterUnexpectedRestart() {
        autoConnectRequested = false
        guard isProtectionBlocked else { return }
        noteProtectionLoss(NetworkLossReport.crashWhileProtected)
        LocalTrafficAudit.shared.recordEvent("automatic_resume_held_after_restart")
        let reason = String(localized: "This Mac restarted unexpectedly while Tono was connected, so Tono did not reconnect automatically.")
        releaseAfterPausedFailure(
            pending: reason + " "
                + String(localized: "Tono is restoring this Mac's normal internet; AI services stay blocked."),
            released: reason + " "
                + String(localized: "This Mac is back on its normal internet and AI services stay blocked. Connect again when you are ready."),
            strictMessage: reason + " "
                + String(localized: "Strict mode is still blocking traffic. Click Restore internet to resume normal internet access.")
        )
    }

    func attemptAutomaticConnect() {
        guard !nativeUpdatePending, !RuntimeCleanup.nativeUpdateBlocksConnect,
              !automaticResumeHeldAfterRestart,
              autoConnectRequested, initialDataLoaded, isTonoReady,
              !connectionCoordinator.hasPendingDeferredConnect,
              accountConnectRefusal(managedCatalogDigest, managedCatalogRoutingToken) == nil,
              !catalogSelectionRequiresChoice, !isConnected, !isConnecting else { return }
        // connect() silently no-ops while a previous disconnect drains. The
        // intent flag must survive that window, or a crash-recovery launch
        // stays fail-closed at the dashboard with nothing scheduled.
        if isDisconnecting {
            Task { [weak self] in
                await self?.finishPendingDisconnect()
                self?.attemptAutomaticConnect()
            }
            return
        }
        autoConnectRequested = false
        connect()
    }

    // Computed
    var totalNodes: Int {
        proxyRegions.flatMap(\.nodes).count
    }

    var isCoreAvailable: Bool {
        coreRuntime.findBinary() != nil
    }

    var customNodes: [ProxyNode] {
        proxyRegions.filter { $0.id == "custom" }.flatMap(\.nodes)
    }

    var managedCatalogNodeCount: Int {
        proxyRegions.first(where: { $0.id == Self.managedCatalogRegionID })?.nodes.count ?? 0
    }

    var managedCatalogVersion: Int? {
        managedCatalogRevision >= 0 ? managedCatalogRevision : nil
    }

    /// Restore the route the user actually selected. While Home-US is disabled,
    /// every authenticated session takes the managed-cloud startup path.
    var prefersManagedCloudExit: Bool {
        !AppProfile.homeExitEnabled || selectedExitNode() != nil
    }

    var importedExitNodes: [ProxyNode] {
        proxyRegions.flatMap(\.nodes)
    }

    func selectedExitNode() -> ProxyNode? {
        guard let target = currentProxySelectionTarget() else { return nil }
        guard target != ConfigPipeline.homeNodeName else { return nil }
        if let node = localProxyNode(matching: target) {
            return node
        }
        return nil
    }

    private var savedProxyTargetName: String? {
        normalizedProxyTarget(AppProfile.defaults.string(forKey: SettingsKey.selectedProxyTargetName))
    }

    private func normalizedProxyTarget(_ value: String?) -> String? {
        guard let value else { return nil }
        let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    func currentProxySelectionTarget() -> String? {
        normalizedProxyTarget(proxyService.activeNodeName)
            ?? normalizedProxyTarget(activeNode?.name)
            ?? normalizedProxyTarget(selectedNodeId)
            ?? savedProxyTargetName
    }

    func persistProxySelection(_ target: String?) {
        // An automatic hy2 dial is a detour of the user's Reality choice.
        if let target = normalizedProxyTarget(target).map({ hy2AutoSwitch.persistedTarget(for: $0) }) {
            noteCatalogFailoverLanding(on: target)
            AppProfile.defaults.set(target, forKey: SettingsKey.selectedProxyTargetName)
        } else {
            AppProfile.defaults.removeObject(forKey: SettingsKey.selectedProxyTargetName)
        }
    }

    func localProxyNode(matching target: String) -> ProxyNode? {
        proxyRegions.flatMap(\.nodes).first {
            proxyTarget($0.name, matches: target) || proxyTarget($0.id, matches: target)
        }
    }

    /// Prefer the requested US Reality exit across catalog naming variants. If
    /// it is temporarily absent, retain availability with the first verified
    /// managed-cloud node.
    /// Catalog exits are the only ones proven for Tono. A leftover imported
    /// name such as `US-VLESS-Reality` never passed from a China network in
    /// the customer log; if the signed catalog is present, use it.
    var managedCatalogNodes: [ProxyNode] {
        proxyRegions
            .first(where: { $0.id == Self.managedCatalogRegionID })?
            .nodes ?? []
    }

    func preferManagedCatalogExitForConnect() -> ProxyNode? {
        let selected = selectedExitNode()
        let catalog = managedCatalogNodes
        guard !catalog.isEmpty else { return selected }
        if let selected,
           catalog.contains(where: {
               $0.id == selected.id || proxyTarget($0.name, matches: selected.name)
           }) {
            return selected
        }
        guard let preferred = defaultCloudExitNode() else { return selected }
        _ = applyProxySelection(preferred.name)
        persistProxySelection(preferred.name)
        LocalTrafficAudit.shared.recordEvent(
            "connect_retargeted_to_catalog",
            details: [
                "from": selected?.name ?? "none",
                "to": preferred.name,
            ]
        )
        return preferred
    }

    func defaultCloudExitNode() -> ProxyNode? {
        let nodes = managedCatalogNodes
        if let preferred = managedCatalogRouting?.defaultProxy,
           let node = nodes.first(where: { proxyTarget($0.name, matches: preferred) }) {
            return node
        }
        return ConfigPipeline.preferredCloudExit(
            in: nodes,
            named: AppProfile.defaultCloudExitName
        )
    }

    /// Next signed catalog city. Leftover imported names are never candidates.
    func nextCatalogExit(
        after current: ProxyNode?,
        in catalog: [ProxyNode]
    ) -> ProxyNode? {
        guard !catalog.isEmpty else { return nil }
        if let current, let currentIndex = catalog.firstIndex(where: { $0.id == current.id }) {
            let rotated = Array(catalog.dropFirst(currentIndex + 1))
                + Array(catalog.prefix(currentIndex + 1))
            return rotated.first(where: { node in
                ProxyNode.isCityFailoverCandidate(node.name, after: current.name)
            })
        }
        if let preferred = defaultCloudExitNode(),
           ProxyNode.isCityFailoverCandidate(preferred.name, after: current?.name) {
            return preferred
        }
        return catalog.first(where: { node in
            ProxyNode.isCityFailoverCandidate(node.name, after: current?.name)
        })
    }

    /// The city the user chose, and the city a failover sweep is currently
    /// trying instead. A rotation is a recovery detour, not a new preference:
    /// nothing reaches the saved selection until a session has actually come up
    /// on the rotated city.
    private var catalogFailoverOriginalTarget: String?
    private var catalogFailoverAttemptTarget: String?

    /// Commits a failover detour to the saved selection once the connection it
    /// was made for is live, and says so — the user picked another city and is
    /// otherwise never told that theirs could not be reached.
    private func noteCatalogFailoverLanding(on target: String) {
        guard let original = catalogFailoverOriginalTarget,
              let attempted = catalogFailoverAttemptTarget else { return }
        // Anything reaching the saved target ends the detour: a landed rotation
        // because it landed, and any other selection — an explicit switch, a
        // catalog default — on its own terms. A detour left armed outlives the
        // sweep and commits itself against whatever connect comes next, naming
        // a city the user chose as one Tono had to fall back to.
        catalogFailoverOriginalTarget = nil
        catalogFailoverAttemptTarget = nil
        guard proxyTarget(attempted, matches: target), isConnected else { return }
        guard !proxyTarget(original, matches: target) else { return }
        LocalTrafficAudit.shared.recordEvent(
            "connect_catalog_failover_committed",
            details: [
                "from": original,
                "to": target,
            ]
        )
        errorMessage = String(
            localized: "\(original) could not be reached, so Tono connected through \(target) and made it the selected cloud server."
        )
    }

    /// Whether this name is the rotation a sweep is currently trying. It has
    /// carried no session yet, so nothing may save it as the user's own region;
    /// the persist that follows a successful connect is what commits it.
    private func isUnprovenFailoverTarget(_ name: String) -> Bool {
        guard let attempted = catalogFailoverAttemptTarget else { return false }
        return proxyTarget(attempted, matches: name)
    }

    /// Ends a failover sweep: the counter of cities already tried, and the
    /// detour that has not landed. Both belong to one sweep, so both go together
    /// — an attempt left behind arms a banner against an unrelated connect.
    func clearCatalogFailoverSweep() {
        catalogFailoverNamesTried = []
        catalogFailoverOriginalTarget = nil
        catalogFailoverAttemptTarget = nil
    }

    /// Next unused catalog city for a failover sweep. Not called on the live
    /// `CORE_EXIT_UNREACHABLE` path: that TLS close repeats on every city from
    /// China, and hopping only moved the picker. `CatalogCityFailover` keeps
    /// it off until G2.8 has home-broadband proof.
    @discardableResult
    func rotateCatalogExitAfterConnectFailure() -> Bool {
        let catalog = managedCatalogNodes
        let current = selectedExitNode()
        if let current {
            catalogFailoverNamesTried.insert(current.name)
        }
        guard let next = nextCatalogExit(after: current, in: catalog),
              !catalogFailoverNamesTried.contains(next.name) else {
            LocalTrafficAudit.shared.recordEvent(
                "connect_catalog_failover_exhausted",
                details: [
                    "tried": catalogFailoverNamesTried.sorted().joined(separator: ","),
                    "catalog": String(catalog.count),
                ]
            )
            return false
        }
        catalogFailoverNamesTried.insert(next.name)
        if catalogFailoverOriginalTarget == nil {
            catalogFailoverOriginalTarget = savedProxyTargetName ?? current?.name
        }
        catalogFailoverAttemptTarget = next.name
        // In memory only. This city has proven nothing yet, and a sweep that
        // ends without a connection must leave the user's own choice saved.
        _ = applyProxySelection(next.name)
        lastProtectedFailureSignature = nil
        consecutiveProtectedFailureCount = 0
        LocalTrafficAudit.shared.recordEvent(
            "connect_catalog_failover",
            details: [
                "from": current?.name ?? "none",
                "to": next.name,
            ]
        )
        return true
    }

    /// Build 10 corrects the previous exact-name-only default once. After this
    /// migration, an explicit JP selection remains sticky across launches.
    @discardableResult
    func migrateCloudExitDefaultIfNeeded() -> Bool {
        let currentVersion = AppProfile.defaults.integer(
            forKey: SettingsKey.cloudExitDefaultPolicyVersion
        )
        guard currentVersion < 1, let preferred = defaultCloudExitNode() else {
            return false
        }
        selectedNodeId = preferred.id
        activeNode = preferred
        proxyService.activeNodeName = preferred.name
        persistProxySelection(preferred.name)
        AppProfile.defaults.set(1, forKey: SettingsKey.cloudExitDefaultPolicyVersion)
        return true
    }

    func isMainProxyGroup(_ name: String) -> Bool {
        name == ConfigPipeline.exitGroupName || name == "PROXY" || name == "Proxies"
    }

    private func mainProxyGroups(containing target: String) -> [ProxyService.MihomoGroup] {
        let candidates = proxyService.groups.filter { $0.isSelector && $0.all.contains(target) }
        let preferred = candidates.filter { isMainProxyGroup($0.name) }
        if !preferred.isEmpty { return preferred }

        if let activeGroupName = proxyService.activeGroupName,
           let active = candidates.first(where: { $0.name == activeGroupName }) {
            return [active]
        }

        return candidates.first.map { [$0] } ?? []
    }

    func restoreProxySelection(preferredTarget: String? = nil, persistFallback: Bool = false) {
        if let target = normalizedProxyTarget(preferredTarget) ?? savedProxyTargetName,
           applyProxySelection(target) {
            return
        }

        applyDefaultProxySelection(persist: persistFallback)
    }

    @discardableResult
    func applyProxySelection(_ target: String) -> Bool {
        let localNodes = proxyRegions.flatMap(\.nodes)
        if target == ConfigPipeline.homeNodeName {
            guard AppProfile.homeExitEnabled else { return false }
            selectedNodeId = ConfigPipeline.homeNodeName
            activeNode = nil
            proxyService.activeNodeName = ConfigPipeline.homeNodeName
            return true
        }
        if let node = localProxyNode(matching: target) {
            selectedNodeId = node.id
            activeNode = node
            proxyService.activeNodeName = node.name
            return true
        }

        if let node = proxyService.nodes.first(where: { proxyTarget($0.name, matches: target) }) {
            selectedNodeId = node.name
            activeNode = localNodes.first(where: { proxyTarget($0.name, matches: node.name) })
            proxyService.activeNodeName = node.name
            return true
        }

        if let groupName = proxyGroupNames().first(where: { proxyTarget($0, matches: target) }) {
            selectedNodeId = groupName
            activeNode = nil
            proxyService.activeNodeName = groupName
            return true
        }

        return false
    }

    func applyDefaultProxySelection(persist: Bool) {
        if let node = defaultCloudExitNode() {
            selectedNodeId = node.id
            activeNode = node
            proxyService.activeNodeName = node.name
            if persist { persistProxySelection(node.name) }
        } else if AppProfile.homeExitEnabled {
            selectedNodeId = ConfigPipeline.homeNodeName
            activeNode = nil
            proxyService.activeNodeName = ConfigPipeline.homeNodeName
            if persist { persistProxySelection(ConfigPipeline.homeNodeName) }
        } else {
            selectedNodeId = nil
            activeNode = nil
            proxyService.activeNodeName = nil
            if persist { persistProxySelection(nil) }
        }
    }

    func proxyTarget(_ candidate: String, matches target: String) -> Bool {
        if candidate == target { return true }
        let cleanCandidate = ConfigParser.extractFlag(from: candidate).cleanName
        let cleanTarget = ConfigParser.extractFlag(from: target).cleanName
        return cleanCandidate == target || candidate == cleanTarget || cleanCandidate == cleanTarget
    }

    private func proxyGroupNames() -> [String] {
        var names = proxyService.groups.map(\.name)
        guard AppProfile.isDev else { return Array(Set(names)) }
        if let yaml = ConfigStorage.shared.loadSubscriptionYAML() {
            names.append(contentsOf: ConfigParser.parseClashYAMLProxyGroups(yaml).map(\.name))
        }
        return Array(Set(names))
    }

    // MARK: - Proxy Guard

    /// Periodically verify system proxy hasn't been tampered with by other software.
    func startProxyGuard() {
        stopProxyGuard()
        proxyGuardTimer = Timer.scheduledTimer(withTimeInterval: 10, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, !self.nativeUpdatePending, self.isConnected, SystemProxy.didSetProxy else { return }
                let intact = await PrivilegedRuntimeCoordinator.shared.systemProxyIsIntact()
                guard !self.nativeUpdatePending, self.isConnected, SystemProxy.didSetProxy else { return }
                if !intact {
                    // Each tick spawns its own Task, so without this guard a
                    // slow reapply (an administrator prompt) accumulates one
                    // queued reapply per 10 s tick behind it on the actor.
                    guard !self.proxyReapplyInFlight else { return }
                    self.proxyReapplyInFlight = true
                    defer { self.proxyReapplyInFlight = false }
                    do {
                        try await PrivilegedRuntimeCoordinator.shared.reapplySystemProxy()
                        self.isProxyDegraded = false
                    } catch {
                        self.isProxyDegraded = true
                        self.errorMessage = String(localized: "System proxy lost: \(error.localizedDescription)")
                    }
                } else if self.isProxyDegraded {
                    self.isProxyDegraded = false
                }
            }
        }
    }

    func stopProxyGuard() {
        proxyGuardTimer?.invalidate()
        proxyGuardTimer = nil
    }

    // MARK: - Periodic Latency Test

    func startLatencyTestTimer() {
        stopLatencyTestTimer()
        // Bulk subscription sweeps stay banned in Tono mode — they would probe
        // the whole catalog. But the selected exit still needs re-measuring, or
        // the badge shows the number from connect time for the whole session
        // even after the line degrades.
        let interval: TimeInterval = isOwnedTonoMode ? 120 : 300
        latencyTestTimer = Timer.scheduledTimer(withTimeInterval: interval, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, self.isConnected else { return }
                if self.isOwnedTonoMode {
                    guard let selected = self.proxyService.activeNodeName else { return }
                    _ = await self.proxyService.testLatency(name: selected)
                } else {
                    await self.proxyService.testAllLatency()
                }
            }
        }
    }

    func stopLatencyTestTimer() {
        latencyTestTimer?.invalidate()
        latencyTestTimer = nil
    }

    // MARK: - Apply Setting Changes at Runtime

    /// Dynamically apply a setting change via PATCH /configs without reconnecting.
    func applySettingChange(key: String, value: Any) {
        guard !nativeUpdatePending, !RuntimeCleanup.nativeUpdateBlocksConnect else { return }
        if isOwnedTonoMode {
            if key == "tun", let tun = value as? [String: Any], tun["enable"] as? Bool == false {
                errorMessage = String(localized: "Tono requires TUN mode while cloud protection is active.")
                return
            }
            if key == "allow-lan", value as? Bool == true {
                errorMessage = String(localized: "Tono does not expose the protected route to LAN clients.")
                return
            }
        }
        guard isConnected, let api = coreController else { return }

        Task {
            do {
                try await api.patchConfig([key: value])

                // If port changed, re-configure system proxy with new port
                if key == "mixed-port" || key == "port" || key == "socks-port" {
                    if let port = value as? Int {
                        config.mixedPort = port
                        config.port = port
                        config.socksPort = port
                    }
                    if !config.tunEnabled {
                        do {
                            try await PrivilegedRuntimeCoordinator.shared
                                .replaceSystemProxy(
                                    httpPort: config.mixedPort,
                                    socksPort: config.mixedPort
                                )
                        } catch {
                            self.errorMessage = String(
                                localized: "System proxy: \(error.localizedDescription)"
                            )
                        }
                    }
                }

                if key == "allow-lan", let val = value as? Bool {
                    config.allowLan = val
                }

                // TUN hot-switch: toggle system proxy accordingly
                if key == "tun", let tunDict = value as? [String: Any], let enable = tunDict["enable"] as? Bool {
                    config.tunEnabled = enable
                    if enable {
                        // TUN handles routing — disable system proxy
                        stopProxyGuard()
                        do {
                            try await PrivilegedRuntimeCoordinator.shared
                                .disableSystemProxyIfNeeded()
                            isProxyDegraded = false
                        } catch {
                            isProxyDegraded = true
                            errorMessage = String(
                                localized: "System proxy: \(error.localizedDescription)"
                            )
                        }
                    } else {
                        // TUN off — enable system proxy
                        do {
                            try await PrivilegedRuntimeCoordinator.shared
                                .enableSystemProxy(
                                    httpPort: config.mixedPort,
                                    socksPort: config.mixedPort
                                )
                            startProxyGuard()
                            isProxyDegraded = false
                        } catch {
                            isProxyDegraded = true
                            errorMessage = String(
                                localized: "System proxy: \(error.localizedDescription)"
                            )
                        }
                    }
                }
            } catch {
                errorMessage = String(
                    localized: "Could not apply the setting: \(error.localizedDescription)"
                )
            }
        }
    }

    // MARK: - API Data Fetching


    func fetchActiveRules() async {
        guard let api = coreController else {
            print("[Tono]","fetchActiveRules: no API")
            return
        }
        for delay in [0, 1, 2, 5] {
            if delay > 0 {
                try? await Task.sleep(for: .seconds(delay))
            }
            guard isConnected else { return }
            do {
                let rulesResponse = try await api.getRules()
                let providersResponse = try? await api.getRuleProviders()
                let providerTotal = providersResponse?.providers.values.reduce(0) { $0 + $1.ruleCount } ?? 0
                print("[Tono]","fetchActiveRules: \(rulesResponse.rules.count) inline rules, \(providersResponse?.providers.count ?? 0) providers (\(providerTotal) total)")
                await MainActor.run {
                    self.activeRules = rulesResponse.rules
                    self.ruleProviders = providersResponse?.providers ?? [:]
                }
                if providerTotal > 0 { return }
            } catch {
                print("[Tono]","fetchActiveRules failed: \(error)")
            }
        }
    }

    /// Load all provider rules for search by reading local cache files.
    /// mihomo API doesn't expose provider rule contents, so we read the YAML files directly.
    func loadProviderRulesForSearch() {
        guard isConnected, !providerRulesLoaded, !isLoadingProviderRules else { return }
        isLoadingProviderRules = true

        let providers = ruleProviders
        let inlineRules = activeRules
        let rulesetDir = coreRuntime.configDirectory.appendingPathComponent("ruleset")
        Task { [weak self] in
            guard let self else { return }
            let allRules = await providerRuleLoader.load(
                providers: providers,
                inlineRules: inlineRules,
                directory: rulesetDir
            )
            guard isConnected else {
                isLoadingProviderRules = false
                return
            }
            providerRulesCache = allRules
            providerRulesLoaded = true
            isLoadingProviderRules = false
        }
    }

    /// Run curl on a background thread through either Mihomo's explicit local
    /// proxy or the ordinary system route that applications use.
    private func curlHTTPS(
        _ urlString: String,
        timeout: Int = 6,
        useExplicitProxy: Bool
    ) async -> String? {
        guard URL(string: urlString)?.scheme?.lowercased() == "https" else {
            return nil
        }
        let port = config.mixedPort
        let processBox = CancellableProcessBox()
        return await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                DispatchQueue.global(qos: .userInitiated).async {
                    let proc = Process()
                    guard processBox.register(proc) else {
                        continuation.resume(returning: nil)
                        return
                    }
                    defer { processBox.clear(proc) }
                    proc.executableURL = URL(fileURLWithPath: "/usr/bin/curl")
                    proc.environment = [
                        "PATH": "/usr/bin:/bin",
                        "LC_ALL": "C",
                    ]
                    var arguments = [
                        "--silent",
                        "--show-error",
                        "--fail",
                        "--proto", "=https",
                        "--proto-redir", "=https",
                        "--max-redirs", "0",
                        "--max-filesize", "\(64 * 1_024)",
                        "--max-time", "\(timeout)",
                    ]
                    if useExplicitProxy {
                        arguments += [
                            "--proxy", "http://127.0.0.1:\(port)",
                            "--noproxy", "",
                        ]
                    } else {
                        arguments += ["--noproxy", "*"]
                    }
                    arguments.append(urlString)
                    proc.arguments = arguments
                    let pipe = Pipe()
                    proc.standardOutput = pipe
                    proc.standardError = FileHandle.nullDevice
                    do {
                        try proc.run()
                        var data = Data()
                        var exceededLimit = false
                        while let chunk = try pipe.fileHandleForReading.read(upToCount: 16 * 1_024),
                              !chunk.isEmpty {
                            guard chunk.count <= 64 * 1_024 - data.count else {
                                exceededLimit = true
                                if proc.isRunning { proc.terminate() }
                                try? pipe.fileHandleForReading.close()
                                break
                            }
                            data.append(chunk)
                        }
                        proc.waitUntilExit()
                        guard !exceededLimit, proc.terminationStatus == 0 else {
                            continuation.resume(returning: nil)
                            return
                        }
                        continuation.resume(returning: String(decoding: data, as: UTF8.self))
                    } catch {
                        if proc.isRunning { proc.terminate() }
                        continuation.resume(returning: nil)
                    }
                }
            }
        } onCancel: {
            processBox.cancel()
        }
    }

    /// Verify the actual user-visible TUN route without consulting macOS proxy
    /// settings. This intentionally runs as the signed-in user: a root/helper
    /// probe or Mihomo's controller delay endpoint can succeed even when normal
    /// application packets are blocked before reaching the core.
    private func testSystemTUNDataPlaneWithRetry(
        timeout: Int = 8,
        attempts: Int = 2,
        retryIntervalMs: UInt64 = 500
    ) async -> Bool {
        let attemptCount = max(1, attempts)
        for attempt in 0..<attemptCount {
            if Task.isCancelled { return false }
            if case .won = await ProtectedConnectivityVerifier.raceSystemTUNProbes(
                timeoutSeconds: timeout
            ) {
                return true
            }

            guard attempt + 1 < attemptCount else { break }
            do {
                try await Task.sleep(for: .milliseconds(retryIntervalMs))
            } catch {
                return false
            }
        }
        return false
    }

    @TaskLocal nonisolated private static var bypassDelayGateForDiagnosticAdvisory = false

    func advisoryControllerExitProbe(
        api: CoreControllerClient,
        selectedExit: ProxyNode?,
        ignoreDelayGate: Bool = false
    ) async -> ProbeCheck {
        guard selectedExit != nil else { return .ok }
        let bypassDelayGate = ignoreDelayGate || Self.bypassDelayGateForDiagnosticAdvisory
        let health = await api.testProxyDelay(
            name: ConfigPipeline.exitGroupName,
            url: ProtectedProbeOrigin.google.url,
            timeout: 5_000,
            ignoreDelayGate: bypassDelayGate
        )
        if !bypassDelayGate, health.message == SingBoxDelayGate.deferredMessage {
            return .ok
        }
        if let delay = health.delay, delay > 0 {
            return .ok
        }
        return .failed(health.message ?? "controller delay unavailable")
    }

    func verifyProtectedConnection(
        controller: ProbeCheck? = nil,
        controllerTask: Task<ProbeCheck, Never>? = nil,
        advisoryProbe: (@MainActor () -> Task<ProbeCheck, Never>)? = nil,
        mixedPort: Int,
        generation: UInt64,
        rounds: Int,
        // I/O seam only: tests hold the origin race, not classification,
        // generation checks, catalog publication or history insertion.
        raceProbes: @escaping @MainActor (Int, Int?, String?) async -> OriginRace = { timeout, proxyPort, preferred in
            await ProtectedConnectivityVerifier.raceSystemTUNProbes(
                timeoutSeconds: timeout, mixedProxyPort: proxyPort, preferredLabel: preferred
            )
        }
    ) async -> ConnectivityVerdict {
        // Check again after every suspension: cancellation/generation retirement
        // while network I/O is held cannot publish a preferred origin or event.
        func interrupted(_ round: Int) -> ConnectivityVerdict? {
            let detail: String
            if Task.isCancelled {
                detail = "cancelled"
            } else if generation != connectionCoordinator.protectionOperationGeneration {
                detail = "stale generation"
            } else {
                return nil
            }
            return .failed(ProtectedConnectivity.failure(
                .unknownClassifiedFailure,
                stage: "verifyingTraffic",
                attempt: round,
                generation: generation,
                detail: detail
            ))
        }
        defer { controllerTask?.cancel() }
        var lastFailure: ProtectedFailure?
        for round in 1...max(1, rounds) {
            if let result = interrupted(round) { return result }
            let includeMixed = round == max(1, rounds)
            // Diagnostic only. Start alongside the last TUN round so a failed
            // TUN does not add a fresh eight-second wait. Deliberately not an
            // async-let/group child: a winning TUN must not drain a losing probe.
            let mixedTask: Task<OriginRace, Never>? = includeMixed ? Task {
                guard !Task.isCancelled else { return .lost([]) }
                return await raceProbes(8, mixedPort, nil)
            } : nil
            defer { mixedTask?.cancel() }
            let race = await withTaskCancellationHandler {
                await raceProbes(12, nil, lastSuccessfulProbeOrigin)
            } onCancel: {
                mixedTask?.cancel()
                controllerTask?.cancel()
            }
            if let result = interrupted(round) { return result }
            if case .won(let label) = race {
                mixedTask?.cancel()
                lastSuccessfulProbeOrigin = label
            }
            let tun = race.tunCheck
            // The TUN race has failed, so there is no tunnel to protect from the
            // advisory /delay handshake: run it beside the eight-second mixed
            // diagnostic instead of after it. Only the production shape
            // (advisoryProbe alone) starts here; controller/controllerTask keep
            // their own timing. A proved tunnel keeps the deferred start below.
            let earlyAdvisoryTask: Task<ProbeCheck, Never>?
            if includeMixed, case .failed = tun, controller == nil,
               controllerTask == nil, let advisoryProbe {
                earlyAdvisoryTask = Self.$bypassDelayGateForDiagnosticAdvisory.withValue(true) {
                    advisoryProbe()
                }
            } else {
                earlyAdvisoryTask = nil
            }
            defer { earlyAdvisoryTask?.cancel() }
            let mixed: ProbeCheck?
            if let mixedTask, case .failed = tun {
                let diagnostic = await withTaskCancellationHandler {
                    await mixedTask.value
                } onCancel: {
                    mixedTask.cancel()
                    controllerTask?.cancel()
                    earlyAdvisoryTask?.cancel()
                }
                if let result = interrupted(round) { return result }
                switch diagnostic {
                case .won:
                    mixed = .ok
                case .lost(let probes):
                    mixed = .failed(probes.map(\.redactedDetail).joined(separator: "; "))
                }
            } else {
                mixed = nil
            }
            let controllerResult: ProbeCheck
            if case .ok = tun {
                controllerResult = controller ?? .ok
                // The tunnel is already proved. Wait so the first page does not
                // share that tunnel with the advisory /delay handshake.
                if controllerTask == nil, let advisoryProbe {
                    let capturedGeneration = generation
                    Task { @MainActor in
                        do {
                            try await Task.sleep(for: .milliseconds(
                                ProtectedConnectivity.advisoryDelayDeferralMilliseconds
                            ))
                        } catch {
                            return
                        }
                        guard !Task.isCancelled else { return }
                        guard capturedGeneration == self.connectionCoordinator.protectionOperationGeneration else {
                            return
                        }
                        _ = advisoryProbe()
                    }
                }
            } else if includeMixed {
                if let controller {
                    controllerResult = controller
                } else if let controllerTask {
                    controllerResult = await withTaskCancellationHandler {
                        await controllerTask.value
                    } onCancel: {
                        controllerTask.cancel()
                    }
                    if let result = interrupted(round) { return result }
                } else if let task = earlyAdvisoryTask {
                    controllerResult = await withTaskCancellationHandler {
                        await task.value
                    } onCancel: {
                        task.cancel()
                    }
                    if let result = interrupted(round) { return result }
                } else {
                    controllerResult = .ok
                }
            } else {
                controllerResult = controller ?? .ok
            }
            let decision = ProtectedConnectivity.classifyPostLock(
                controller: controllerResult,
                tun: tun,
                mixed: mixed,
                networkOffline: PhysicalNetworkReachability.shared
                    .isPhysicallyOffline,
                stage: "verifyingTraffic",
                attempt: round,
                generation: generation
            )
            switch decision {
            case .connected(let advisory):
                ConnectionTelemetryBuffer.shared.record(
                    "probeResult",
                    reason: "ok",
                    counter: round,
                    generation: Int(generation)
                )
                return .connected(controllerAdvisory: advisory)
            case .retry(let failure):
                lastFailure = failure
                ConnectionTelemetryBuffer.shared.record(
                    "probeResult",
                    reason: failure.code.rawValue,
                    error: failure.detail,
                    counter: round,
                    generation: Int(generation)
                )
                if round < max(1, rounds) {
                    let delayRange = ProtectedConnectivity.postLockRoundDelayMsRange
                    let delay = UInt64.random(
                        in: UInt64(delayRange.lowerBound)...UInt64(delayRange.upperBound)
                    )
                    try? await Task.sleep(for: .milliseconds(delay))
                }
            }
        }
        return .failed(
            lastFailure ?? ProtectedConnectivity.failure(
                .unknownClassifiedFailure,
                stage: "verifyingTraffic",
                attempt: rounds,
                generation: generation,
                detail: "verification exhausted"
            )
        )
    }

    func scheduleBackgroundOptionalPolicy() {
        guard isConnected, !isDisconnecting else { return }
        guard effectiveRoutingMode != "ai-home", effectiveRoutingMode != "three-tier" else {
            pendingOptionalPolicyReload = false
            pendingDirectPolicyReload = nil
            return
        }
        let policy = managedTrafficPolicy
        let revision = managedTrafficPolicyRevision
        // A full accepted document supersedes pins derived from earlier
        // authorization. Read the newest document when the shared owner drains.
        pendingDirectPolicyReload = nil
        // Arming PF, rewriting config.yaml, syncing it to the helper and
        // reloading the controller is the same runtime mutation the reload and
        // node-switch paths perform, and the helper hard-enforces the synced
        // digest. Take the shared serialization handle so two of them cannot
        // interleave, and so disconnect drains this one with the others rather
        // than letting it re-arm PF after a release.
        guard connectionCoordinator.configReloadTask == nil, switchingNodeId == nil else {
            pendingOptionalPolicyReload = true
            ConnectionTelemetryBuffer.shared.record(
                "optionalPolicyRollback",
                reason: "runtime_mutation_in_flight",
                generation: Int(connectionCoordinator.protectionOperationGeneration)
            )
            return
        }
        pendingOptionalPolicyReload = false
        guard activeDirectPolicy != nil || !policy.domains.isEmpty || !policy.webDomains.isEmpty
            || !policy.directSuffixes.isEmpty || !policy.mediaEndpoints.isEmpty
            || !policy.tcpEndpoints.isEmpty else { return }
        ConnectionTelemetryBuffer.shared.record(
            "optionalPolicyBegin",
            revision: managedTrafficPolicyRevision,
            generation: Int(connectionCoordinator.protectionOperationGeneration)
        )
        connectionCoordinator.configReloadRequestID += 1
        let requestID = connectionCoordinator.configReloadRequestID
        connectionCoordinator.configReloadTask = Task { [weak self] in
            guard let self else { return }
            await self.applyOptionalDirectPolicyInBackground(policy: policy, revision: revision)
            self.finishConfigReloadRequest(requestID)
        }
    }

    enum OptionalPolicyFailureAction: Equatable {
        case keepSession
        case teardown
    }

    static func optionalPolicyFailureAction(replacementStarted: Bool) -> OptionalPolicyFailureAction {
        replacementStarted ? .teardown : .keepSession
    }

    static func optionalPolicyReplacementStarted(afterSyncError error: Error) -> Bool {
        syncReplyWasLost(error)
    }

    /// Rebuild authorization from the accepted document before filling its current DNS pins.
    func prepareOptionalDirectPolicy(
        policy: TonoTrafficPolicy,
        base: ConfigPipeline.ManagedDirectRuntimePolicy?,
        api: CoreControllerClient
    ) async throws -> ConfigPipeline.ManagedDirectRuntimePolicy? {
        guard !policy.domains.isEmpty || !policy.webDomains.isEmpty || !policy.directSuffixes.isEmpty
            || !policy.mediaEndpoints.isEmpty || !policy.tcpEndpoints.isEmpty else { return nil }
        let physicalInterface: String?
        if let existing = base?.physicalInterface {
            physicalInterface = existing
        } else {
            physicalInterface = await PrivilegedRuntimeCoordinator.shared.primaryNetworkInterface()
        }
        guard let physicalInterface else { throw ConfigPipeline.TonoInjectionError.unsafeOverlay }
        let seed = try initialDirectPolicy(physicalInterface: physicalInterface, policy: policy)
        guard let resolved = await resolveManagedDirectDomains(
            policy: policy, base: seed, api: api,
            preservingSessionEndpoints: base?.sessionEndpoints ?? []
        ) else {
            throw ConfigPipeline.TonoInjectionError.unsafeOverlay
        }
        return resolved
    }

    private func applyOptionalDirectPolicyInBackground(policy: TonoTrafficPolicy, revision: Int) async {
        guard isConnected, !isDisconnecting, !Task.isCancelled,
              effectiveRoutingMode != "ai-home", effectiveRoutingMode != "three-tier",
              let api = coreController else { return }
        let generation = connectionCoordinator.protectionOperationGeneration
        let base = activeDirectPolicy
        var replacementStarted = false
        // What the first arm of this apply admitted for the exit. Nil until
        // then: nothing touched PF, so a failure has nothing to restore.
        var armedProxyEndpoints: [ConfigPipeline.DialEndpoint]?
        ConnectionTelemetryBuffer.shared.record(
            "optionalPolicyBegin",
            action: "resolve",
            revision: managedTrafficPolicyRevision,
            generation: Int(generation)
        )
        do {
            // Test seam: `optionalPolicyRuntimeMutation` stands in for the
            // resolver pass plus the privileged runtime replacement so the
            // failure after replacement starts can be driven deterministically.
            if let runtimeMutation = optionalPolicyRuntimeMutation {
                replacementStarted = true
                try await runtimeMutation()
                return
            }
            let resolved = try await prepareOptionalDirectPolicy(policy: policy, base: base, api: api)
            guard generation == connectionCoordinator.protectionOperationGeneration, isConnected,
                  !Task.isCancelled else { return }
            guard resolved != base else {
                ConnectionTelemetryBuffer.shared.record(
                    "optionalPolicyRollback",
                    reason: "unchanged_or_unresolved",
                    generation: Int(generation)
                )
                return
            }
            // A catalog that removed the selected exit while this owner was
            // busy has queued its switch behind it. That exit has no endpoint
            // left to arm, so an arm here would block the exit the Core still
            // dials. The switch goes first; this document applies after it.
            guard !pendingRemovedCatalogExit else {
                pendingOptionalPolicyReload = true
                ConnectionTelemetryBuffer.shared.record(
                    "optionalPolicyRollback",
                    reason: "catalog_removal_pending",
                    generation: Int(generation)
                )
                return
            }
            if let runtimeMutation = optionalPolicyPreparedRuntimeMutation {
                replacementStarted = true
                try await runtimeMutation(resolved)
                guard generation == connectionCoordinator.protectionOperationGeneration,
                      isConnected, !Task.isCancelled else { return }
                activeDirectPolicy = resolved
                return
            }
            // Retain the old runtime's grants until its replacement is installed.
            let transitionEndpoints = Array(Set((base?.sessionEndpoints ?? []) + (resolved?.sessionEndpoints ?? [])))
            let transitionTCPAddresses = Array(Set((base?.tcpDirectAddresses ?? []) + (resolved?.tcpDirectAddresses ?? []))).sorted()
            let transitionReviewedPermit = base?.requiresAddressFreeDirectPermit == true
                || resolved?.requiresAddressFreeDirectPermit == true
            // One selection for the whole replacement. A catalog installed
            // during the awaits below must not change which exit PF admits
            // or the document names while the Core dials the captured one.
            let proxyEndpoints = currentProxyEndpoints()
            let runtimeNodes = importedExitNodes
            let overlay = currentOwnedRuntimeOverlay()
            armedProxyEndpoints = proxyEndpoints
            try await PrivilegedRuntimeCoordinator.shared.armKillSwitch(
                apiHosts: [],
                tunnelInterfaces: [ConfigPipeline.tonoTunInterface],
                proxyEndpoints: proxyEndpoints,
                sessionDirectEndpoints: transitionEndpoints,
                sessionDirectTCPAddresses: transitionTCPAddresses,
                tailscaleBootstrapEnabled: AppProfile.homeExitEnabled && tonoTransport != nil,
                helperPrepared: true,
                reviewedBundleDirect: transitionReviewedPermit
            )
            guard generation == connectionCoordinator.protectionOperationGeneration,
                  !Task.isCancelled else { return }
            let digest = try await coreRuntime.writeRuntimeConfig(
                overlay: overlay,
                customNodes: runtimeNodes,
                directPolicy: resolved,
                installed: loadedRuntimeConfigDigest
            )
            guard generation == connectionCoordinator.protectionOperationGeneration,
                  !Task.isCancelled else { return }
            let runtimeConfigPath: String
            do {
                if let syncOverride = optionalPolicySyncCoreConfig {
                    runtimeConfigPath = try await syncOverride(
                        coreRuntime.configDirectory.path,
                        digest
                    )
                } else {
                    runtimeConfigPath = try await PrivilegedRuntimeCoordinator.shared
                        .syncCoreConfig(
                            configDirectory: coreRuntime.configDirectory.path,
                            configSHA256: digest
                        )
                }
            } catch {
                if Self.optionalPolicyReplacementStarted(afterSyncError: error) {
                    loadedRuntimeConfigDigest = nil
                    replacementStarted = true
                }
                throw error
            }
            replacementStarted = true
            try await api.reloadConfig(path: runtimeConfigPath)
            // Disconnect cancels this task and then waits for it before it
            // restores DNS and disarms PF, so anything past here is time a user
            // who tapped Restore internet spends waiting. The verification
            // below is eight seconds of exactly that, and the session it would
            // verify is already going away.
            guard generation == connectionCoordinator.protectionOperationGeneration,
                  !Task.isCancelled else { return }
            loadedRuntimeConfigDigest = digest
            commitResidentialRouteAuditContext(
                overlay: overlay,
                nodes: runtimeNodes,
                digest: digest
            )
            // /core/sync withheld the reviewed-bundle permit while the Core
            // restarted without its utun (#608). It returns only through an
            // arm with the flag once the new tunnel exists.
            let checkedOwnedTunnel: Bool
            if transitionReviewedPermit
                || Set(transitionEndpoints) != Set(resolved?.sessionEndpoints ?? [])
                || Set(transitionTCPAddresses) != Set(resolved?.tcpDirectAddresses ?? []) {
                guard await Self.waitForOwnedTunnelInterface() else {
                    throw KillSwitchService.Error.commandFailed(
                        "Mihomo did not recreate the owned \(ConfigPipeline.tonoTunInterface) interface."
                    )
                }
                checkedOwnedTunnel = true
                try await PrivilegedRuntimeCoordinator.shared.armKillSwitch(
                    apiHosts: [],
                    tunnelInterfaces: [ConfigPipeline.tonoTunInterface],
                    proxyEndpoints: proxyEndpoints,
                    sessionDirectEndpoints: resolved?.sessionEndpoints ?? [],
                    sessionDirectTCPAddresses: resolved?.tcpDirectAddresses ?? [],
                    tailscaleBootstrapEnabled: AppProfile.homeExitEnabled && tonoTransport != nil,
                    helperPrepared: true,
                    reviewedBundleDirect: resolved?.requiresAddressFreeDirectPermit == true
                )
                guard generation == connectionCoordinator.protectionOperationGeneration,
                      !Task.isCancelled else { return }
            } else {
                checkedOwnedTunnel = false
            }
            if !checkedOwnedTunnel {
                guard await Self.waitForOwnedTunnelInterface() else {
                    guard generation == connectionCoordinator.protectionOperationGeneration,
                          !Task.isCancelled else { return }
                    throw KillSwitchService.Error.commandFailed(
                        "Mihomo did not recreate the owned \(ConfigPipeline.tonoTunInterface) interface."
                    )
                }
                guard generation == connectionCoordinator.protectionOperationGeneration,
                      !Task.isCancelled else { return }
            }
            guard await testLocalProtectedDNS() else {
                guard generation == connectionCoordinator.protectionOperationGeneration,
                      !Task.isCancelled else { return }
                throw CoreControllerError.protectionFailed("sing-box replacement failed TUN verification")
            }
            guard generation == connectionCoordinator.protectionOperationGeneration,
                  !Task.isCancelled else { return }
            let tun = await ProtectedConnectivityVerifier.raceSystemTUNProbes(timeoutSeconds: 8)
            guard generation == connectionCoordinator.protectionOperationGeneration else { return }
            if case .lost = tun {
                throw CoreControllerError.protectionFailed("sing-box replacement failed TUN verification")
            }
            activeDirectPolicy = resolved
            ConnectionTelemetryBuffer.shared.record(
                "optionalPolicyCommit",
                revision: managedTrafficPolicyRevision,
                generation: Int(generation)
            )
        } catch {
            ConnectionTelemetryBuffer.shared.record(
                "optionalPolicyRollback",
                error: error.localizedDescription,
                generation: Int(generation)
            )
            guard !Task.isCancelled, !isDisconnecting,
                  generation == connectionCoordinator.protectionOperationGeneration else { return }
            if Self.optionalPolicyFailureAction(replacementStarted: replacementStarted) == .keepSession {
                do {
                    // A full disk or failed arm before /core/sync left Core
                    // untouched. Restore its original PF exceptions rather
                    // than stopping the working tunnel for an optional overlay.
                    if let armedProxyEndpoints {
                        try await PrivilegedRuntimeCoordinator.shared.armKillSwitch(
                            apiHosts: [],
                            tunnelInterfaces: [ConfigPipeline.tonoTunInterface],
                            proxyEndpoints: armedProxyEndpoints,
                            sessionDirectEndpoints: base?.sessionEndpoints ?? [],
                            sessionDirectTCPAddresses: base?.tcpDirectAddresses ?? [],
                            tailscaleBootstrapEnabled: AppProfile.homeExitEnabled && tonoTransport != nil,
                            helperPrepared: true,
                            reviewedBundleDirect: base?.requiresAddressFreeDirectPermit == true
                        )
                        guard !Task.isCancelled, !isDisconnecting,
                              generation == connectionCoordinator.protectionOperationGeneration else { return }
                    }
                    // The accepted document is still not the one in force.
                    // Queue it again so a revoked grant does not outlive a
                    // transient failure; after the limit the message stands
                    // until the next document or Connect.
                    let retried = optionalPolicyRetry.generation == generation
                        && optionalPolicyRetry.revision == revision ? optionalPolicyRetry.count : 0
                    if retried < Self.optionalPolicyRetryLimit {
                        optionalPolicyRetry = (generation, revision, retried + 1)
                        pendingOptionalPolicyReload = true
                        return
                    }
                    errorMessage = error.localizedDescription
                    return
                } catch {
                    ConnectionTelemetryBuffer.shared.record(
                        "optionalPolicyRollback",
                        reason: "session_restore_failed",
                        error: error.localizedDescription,
                        generation: Int(generation)
                    )
                }
            }
            guard !Task.isCancelled, !isDisconnecting,
                  generation == connectionCoordinator.protectionOperationGeneration else { return }
            // Replacement already touched Core, or restoring the previous PF
            // arm failed. macOS stores no `permanent` strict switch. The
            // existing automatic release restores ordinary traffic and keeps
            // the secondary AI hold instead of holding bootstrap. A ready hook
            // must not be disarmed. Strict still holds and retries.
            let disposition = ExhaustedFailureNetwork.afterFailure(
                strictKillSwitchExplicit: strictRoutingSessionActive,
                selectiveAiBlockReady: false
            )
            switch disposition {
            case .failOpen:
                disconnect(releaseKillSwitch: true, automaticFailureRelease: true)
                errorMessage = String(
                    localized: "Secure app routing could not be applied. This Mac is back on its normal internet."
                )
            case .keepStrictBlock:
                disconnect(releaseKillSwitch: false)
                errorMessage = String(
                    localized: "Secure app routing could not be applied. Strict mode is still blocking traffic while Tono retries."
                )
                scheduleProtectedReconnect()
            case .selectiveFailOpen:
                errorMessage = String(
                    localized: "Secure app routing could not be applied. Ordinary internet stays open and AI services stay blocked."
                )
            }
        }
    }

    private func testSystemTUNDataPlane(
        timeout: Int = 8,
        resolvedAddress: String? = nil
    ) async -> Bool {
        guard config.tunEnabled else { return true }
        let processBox = CancellableProcessBox()
        return await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                DispatchQueue.global(qos: .userInitiated).async {
                    let proc = Process()
                    guard processBox.register(proc) else {
                        continuation.resume(returning: false)
                        return
                    }
                    defer { processBox.clear(proc) }
                    proc.executableURL = URL(fileURLWithPath: "/usr/bin/curl")
                    proc.environment = [
                        "PATH": "/usr/bin:/bin",
                        "LC_ALL": "C",
                    ]
                    var arguments = [
                        "--silent",
                        "--show-error",
                        "--output", "/dev/null",
                        "--write-out", "%{http_code}",
                        "--proto", "=https",
                        "--max-redirs", "0",
                        "--connect-timeout", "\(max(2, timeout - 2))",
                        "--max-time", "\(max(3, timeout))",
                        "--noproxy", "*",
                    ]
                    if let resolvedAddress {
                        arguments += [
                            "--resolve",
                            "www.gstatic.com:443:\(resolvedAddress)",
                        ]
                    }
                    arguments.append("https://www.gstatic.com/generate_204")
                    proc.arguments = arguments
                    let output = Pipe()
                    proc.standardOutput = output
                    proc.standardError = FileHandle.nullDevice
                    do {
                        try proc.run()
                        proc.waitUntilExit()
                        let data = output.fileHandleForReading.readDataToEndOfFile()
                        let status = String(decoding: data, as: UTF8.self)
                            .trimmingCharacters(in: .whitespacesAndNewlines)
                        continuation.resume(
                            returning: proc.terminationStatus == 0 && status == "204"
                        )
                    } catch {
                        if proc.isRunning { proc.terminate() }
                        continuation.resume(returning: false)
                    }
                }
            }
        } onCancel: {
            processBox.cancel()
        }
    }

    /// Fixed, parameter-free probes used only by the explicitly opted-in
    /// Claude research action. Raw IPs remain in the local mode-0600 audit;
    /// the control plane receives only bounded verdicts.
    func claudeTrafficResearchSnapshot() async
        -> TonoClaudeTrafficResearchSnapshot {
        guard LocalTrafficAudit.isClaudeTrafficResearchEnabled else {
            return LocalTrafficAudit.shared.claudeTrafficResearchSnapshot()
        }
        async let exitIdentity = probeExitIdentityConsistency()
        async let physicalBypass = probePhysicalInterfaceBypass()
        return LocalTrafficAudit.shared.claudeTrafficResearchSnapshot(
            exitIdentityConsistency: await exitIdentity,
            physicalBypassProbe: await physicalBypass
        )
    }

    private func probeExitIdentityConsistency() async -> String {
        guard isConnected, !isProtectionBlocked else { return "INCONCLUSIVE" }
        async let systemRaw = curlHTTPS(
            "https://api.ipapi.is",
            timeout: 8,
            useExplicitProxy: false
        )
        async let proxyRaw = curlHTTPS(
            "https://api.ipapi.is",
            timeout: 8,
            useExplicitProxy: true
        )
        let systemIP = Self.exitIPAddress(from: await systemRaw)
        let proxyIP = Self.exitIPAddress(from: await proxyRaw)
        let verdict: String
        if let systemIP, let proxyIP {
            verdict = systemIP == proxyIP ? "MATCHED" : "MISMATCHED"
        } else {
            verdict = "INCONCLUSIVE"
        }
        LocalTrafficAudit.shared.recordEvent(
            "claude_exit_identity_probe",
            details: [
                "verdict": verdict,
                "system_exit_ip": systemIP ?? "unknown",
                "proxy_exit_ip": proxyIP ?? "unknown",
            ]
        )
        return verdict
    }

    private func probePhysicalInterfaceBypass() async -> String {
        guard isConnected, !isProtectionBlocked, let api = coreController,
              let address = try? await api.resolveIPv4("www.gstatic.com").first,
              await testSystemTUNDataPlane(
                timeout: 6,
                resolvedAddress: address
              ) else {
            return "INCONCLUSIVE"
        }
        let detectedInterface = await PrivilegedRuntimeCoordinator.shared
            .primaryNetworkInterface()
        let currentPhysicalInterface = detectedInterface.flatMap {
            $0 != "lo0" && !$0.hasPrefix("utun") ? $0 : nil
        }
        let interface = currentPhysicalInterface
            ?? activeDirectPolicy?.physicalInterface
        guard let interface, interface != "lo0",
              !interface.hasPrefix("utun") else {
            return "INCONCLUSIVE"
        }
        let result = await Self.probePhysicalTCP(
            address: address,
            interface: interface,
            timeoutMilliseconds: 4_000
        )
        let verdict = switch result {
        case .blocked: "BLOCKED"
        case .reachable: "REACHABLE"
        case .inconclusive: "INCONCLUSIVE"
        }
        LocalTrafficAudit.shared.recordEvent(
            "claude_physical_bypass_probe",
            details: ["verdict": verdict, "interface": interface]
        )
        return verdict
    }

    nonisolated private static func probePhysicalTCP(
        address: String,
        interface: String,
        timeoutMilliseconds: Int32
    ) async -> PhysicalBypassSocketResult {
        await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                continuation.resume(
                    returning: physicalTCPProbe(
                        address: address,
                        interface: interface,
                        timeoutMilliseconds: timeoutMilliseconds
                    )
                )
            }
        }
    }

    nonisolated private static func physicalTCPProbe(
        address: String,
        interface: String,
        timeoutMilliseconds: Int32
    ) -> PhysicalBypassSocketResult {
        var ipv4 = in_addr()
        guard inet_pton(AF_INET, address, &ipv4) == 1 else {
            return .inconclusive
        }
        var interfaceIndex = if_nametoindex(interface)
        guard interfaceIndex != 0 else { return .inconclusive }

        let descriptor = Darwin.socket(AF_INET, SOCK_STREAM, IPPROTO_TCP)
        guard descriptor >= 0 else { return .inconclusive }
        defer { Darwin.close(descriptor) }
        guard setsockopt(
            descriptor,
            IPPROTO_IP,
            IP_BOUND_IF,
            &interfaceIndex,
            socklen_t(MemoryLayout.size(ofValue: interfaceIndex))
        ) == 0,
              fcntl(descriptor, F_SETFL, O_NONBLOCK) == 0 else {
            return .inconclusive
        }

        var destination = sockaddr_in()
        destination.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        destination.sin_family = sa_family_t(AF_INET)
        destination.sin_port = UInt16(443).bigEndian
        destination.sin_addr = ipv4
        let connectResult = withUnsafePointer(to: &destination) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(
                    descriptor,
                    $0,
                    socklen_t(MemoryLayout<sockaddr_in>.size)
                )
            }
        }
        if connectResult == 0 { return .reachable }
        let initialError = errno
        if initialError == ECONNREFUSED || initialError == ECONNRESET {
            return .reachable
        }
        guard initialError == EINPROGRESS else { return .inconclusive }

        var event = pollfd(
            fd: descriptor,
            events: Int16(POLLOUT),
            revents: 0
        )
        let pollResult = Darwin.poll(&event, 1, timeoutMilliseconds)
        if pollResult == 0 { return .blocked }
        guard pollResult > 0 else { return .inconclusive }

        var socketError: Int32 = 0
        var socketErrorLength = socklen_t(MemoryLayout.size(ofValue: socketError))
        guard getsockopt(
            descriptor,
            SOL_SOCKET,
            SO_ERROR,
            &socketError,
            &socketErrorLength
        ) == 0 else {
            return .inconclusive
        }
        if socketError == 0 || socketError == ECONNREFUSED
            || socketError == ECONNRESET {
            return .reachable
        }
        return socketError == ETIMEDOUT ? .blocked : .inconclusive
    }

    private static func exitIPAddress(from raw: String?) -> String? {
        guard let raw, raw.utf8.count <= 64 * 1_024,
              let data = raw.data(using: .utf8),
              let json = try? JSONSerialization.jsonObject(with: data)
                as? [String: Any],
              let ip = json["ip"] as? String,
              !ip.isEmpty, ip.utf8.count <= 64,
              !ip.contains(where: { $0.isWhitespace }) else {
            return nil
        }
        return ip
    }

    /// `interfaceExists` and `sleep` are test seams. Production asks the
    /// kernel and sleeps. A cancel that lands in the last interval must not
    /// report the interface as ready: connect arms PF before it checks
    /// cancellation.
    nonisolated static func waitForOwnedTunnelInterface(
        attempts: Int = 50,
        intervalMs: UInt64 = 100,
        interfaceExists: @escaping @Sendable (String) -> Bool = {
            KillSwitchService.interfaceExists($0)
        },
        sleep: @escaping @Sendable (UInt64) async throws -> Void = { milliseconds in
            try await Task.sleep(for: .milliseconds(milliseconds))
        }
    ) async -> Bool {
        let name = ConfigPipeline.tonoTunInterface
        for _ in 0..<max(1, attempts) {
            if Task.isCancelled { return false }
            if interfaceExists(name) { return true }
            do {
                try await sleep(intervalMs)
            } catch is CancellationError {
                return false
            } catch {
                return false
            }
        }
        if Task.isCancelled { return false }
        return interfaceExists(name)
    }

    /// Query Mihomo's DNS listener directly while macOS is still using its
    /// original resolver. A fake-IP answer proves all of the following before
    /// the system mutation: port 53 is owned by this core, its internal DNS
    /// module is active, and its DoH request can traverse Tono-Exit.
    ///
    /// The listener can lag the controller bind by a few hundred milliseconds.
    /// Keep the same 5 s ceiling, but spend it on short retries instead of one
    /// long `dig` that treats "not bound yet" the same as a dead exit.
    func testLocalProtectedDNS(timeout: Int = 5) async -> Bool {
        let deadline = Date().addingTimeInterval(TimeInterval(max(1, timeout)))
        while Date() < deadline {
            if Task.isCancelled { return false }
            let remaining = max(1, Int(deadline.timeIntervalSinceNow.rounded(.up)))
            if await testProtectedDNS(
                server: ProtectedDNSContract.server,
                port: ProtectedDNSContract.port,
                timeout: min(2, remaining)
            ) {
                return true
            }
            if Date() >= deadline { break }
            try? await Task.sleep(for: .milliseconds(150))
        }
        return false
    }

    func testSystemProtectedDNS() async -> Bool {
        for attempt in 0..<3 {
            let timeout = attempt == 0 ? 1 : 2
            if await testProtectedDNS(server: nil, port: nil, timeout: timeout) {
                return true
            }
            guard attempt < 2, !Task.isCancelled else { return false }
            try? await Task.sleep(for: .milliseconds(200))
        }
        return false
    }

    func recordBrowserDNSPreflight(_ report: BrowserDNSDiagnostics.Report) {
        for (browser, result) in [
            ("chrome", report.chrome), ("edge", report.edge),
        ] {
            ConnectionTelemetryBuffer.shared.record(
                "browserDNSPreflight",
                probe: browser,
                reason: result.failureReason?.rawValue,
                mode: result.source.rawValue,
                counter: result.preferenceStoreCount,
                generation: Int(connectionCoordinator.protectionOperationGeneration),
                outcome: result.outcome.rawValue
            )
        }
    }

    /// Distinguish Encrypted DNS / Private Relay hijacks from a dead listener.
    /// The listener preflight already passed; a public system answer means
    /// macOS is not using 127.0.0.1:53.
    func systemProtectedDNSFailureMessage() async -> String {
        let listener = await ProtectedDNSProbe.queryListener(
            server: ProtectedDNSContract.server,
            port: ProtectedDNSContract.port,
            timeout: 2
        )
        let system = await ProtectedDNSProbe.querySystemResolver(timeout: 2)
        if ProtectedDNSProbe.systemResolverBypassesProtectedListener(
            listenerAnswers: listener,
            systemAnswers: system
        ) {
            return String(
                localized: "This Mac is still using Encrypted DNS or iCloud Private Relay, so apps bypass Tono's protected resolver. Turn Encrypted DNS and Private Relay off, then reconnect."
            )
        }
        return String(
            localized: "The macOS protected DNS path did not pass its end-to-end check."
        )
    }

    private func testProtectedDNS(
        server: String?,
        port: Int?,
        timeout: Int
    ) async -> Bool {
        let budget = TimeInterval(max(1, timeout))
        let answers: [String]
        if let server, let port {
            answers = await ProtectedDNSProbe.queryListener(
                server: server,
                port: port,
                timeout: budget
            )
        } else {
            answers = await ProtectedDNSProbe.querySystemResolver(timeout: budget)
        }
        return ProtectedDNSProbe.containsFakeIP(answers)
    }

    func fetchNetworkInfo() async {
        // This is display-only work. Never close user connections here: the
        // explicit node-switch and config-reload transactions already close
        // stale flows before requesting refreshed exit information.
        await MainActor.run { self.networkInfo = NetworkInfo() }

        // Try immediately, then use short bounded retries while the selected
        // Reality path settles. The old unconditional two-second pause made
        // every successful connection and node switch feel unresponsive.
        for attempt in 0..<7 {
            if attempt > 0 {
                try? await Task.sleep(for: .seconds(1))
            }
            guard isConnected, !Task.isCancelled else { return }

            if let raw = await curlHTTPS(
                "https://api.ipapi.is",
                useExplicitProxy: true
            ),
               let data = raw.data(using: .utf8),
               let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               json["error"] == nil,
               let ip = json["ip"] as? String, !ip.isEmpty {
                // The response is flat: `cc`, `asn_org`, `company_name`, and the
                // `is_*` risk flags. It used to nest `location` and `asn`, and
                // reading those keys is why the exit row showed "--" for both
                // fields on every install. Nested forms are still accepted so a
                // provider that restores them does not break this again.
                let nestedLocation = json["location"] as? [String: Any]
                let nestedASN = json["asn"] as? [String: Any]
                let country = (json["cc"] as? String)
                    ?? (nestedLocation?["country_code"] as? String)
                    ?? ""
                let city = nestedLocation?["city"] as? String ?? ""
                let organisation = (json["asn_org"] as? String)
                    ?? (json["company_name"] as? String)
                    ?? (nestedASN?["org"] as? String)
                    ?? ""
                let located = [city, country]
                    .filter { !$0.isEmpty }
                    .joined(separator: ", ")
                let info = NetworkInfo(
                    ip: ip,
                    org: organisation.isEmpty ? "--" : organisation,
                    location: located.isEmpty ? "--" : located
                )
                networkInfo = info
                // The risk flags go to the audit trail, not to the exit row. They
                // are one vendor's ASN-ownership heuristic, and the residential
                // hops this product sells are flagged `is_datacenter` by it while
                // working perfectly against the service that matters. Showing a
                // verdict that contradicts the product would alarm a user over a
                // disagreement between two vendors; recording it lets support see
                // the same disagreement when it is relevant.
                let flag = { (key: String) in
                    (json[key] as? Bool).map { $0 ? "true" : "false" } ?? "--"
                }
                LocalTrafficAudit.shared.recordEvent(
                    "exit_identity_observed",
                    details: [
                        "exit_ip": info.ip,
                        "location": info.location,
                        "asn_org": info.org,
                        "vendor_datacenter": flag("is_datacenter"),
                        "vendor_vpn": flag("is_vpn"),
                        "vendor_proxy": flag("is_proxy"),
                    ]
                )
                return
            }
        }
    }

    // MARK: - Update Connections from WebSocket

    /// Returns the number of connections the list is willing to show, which is
    /// what the "active connections" headline must report.
    @discardableResult
    func updateConnections(from response: APIConnectionsResponse) -> Int {
        guard let apiConnections = response.connections else {
            connections = []
            connectionsDisplayLimited = false
            return 0
        }
        let timestamp = Date.now.formatted(
            .dateTime.hour(.twoDigits(amPM: .omitted))
                .minute(.twoDigits)
                .second(.twoDigits)
        )
        let cap = ConnectionActivityPresentation.maxDisplayed
        // /connections comes back in no guaranteed order, so capping it raw
        // could drop the newest flows while claiming to show them, and rows
        // reshuffled on every frame. `start` is RFC3339, so descending string
        // order is descending time order.
        let visible = apiConnections
            .filter { !ConnectionActivityPresentation.isLoopback($0) }
            .sorted { $0.start > $1.start }
        let visibleCount = visible.count
        let mapped = visible.prefix(cap).map {
            connectionEntry(from: $0, timestamp: timestamp)
        }
        connections = Array(mapped)
        connectionsDisplayLimited = visibleCount > cap
        return visibleCount
    }

    private func connectionEntry(
        from conn: APIConnection,
        timestamp: String
    ) -> ConnectionEntry {
        let type = ConnectionActivityPresentation.type(for: conn)
        let chainNode = conn.chains.first ?? "Direct"
        let flag = ConfigParser.guessFlag(from: chainNode)
        let destinationHost = conn.metadata.destinationIP ?? "unknown"
        let destination = conn.metadata.destinationPort.map {
            "\(destinationHost):\($0)"
        } ?? destinationHost
        let host = conn.metadata.host.isEmpty
            ? (conn.metadata.destinationIP ?? "unknown")
            : conn.metadata.host
        let process = appTrafficLedger.resolvedProcessName(for: conn)
        return ConnectionEntry(
            id: conn.id,
            domain: host,
            protocolName: conn.metadata.type,
            rule: "\(conn.rule)\(conn.rulePayload.map { " (\($0))" } ?? "")",
            nodeFlag: flag,
            nodeName: chainNode,
            latency: nil,
            dataSize: formatBytes(conn.download + conn.upload),
            dataLabel: "Traffic",
            timestamp: timestamp,
            type: type,
            network: conn.metadata.network.uppercased(),
            destination: destination,
            processName: process == AppTrafficLedger.unattributed ? nil : process,
            route: conn.chains.isEmpty
                ? "Direct"
                : conn.chains.joined(separator: " → "),
            uploadText: formatBytes(conn.upload),
            downloadText: formatBytes(conn.download),
            routingExplanation: ActivityRouteExplanation(
                connection: conn, catalog: managedCatalogNodes,
                residentialTerminal: residentialRouteAuditContext?.admittedTerminal
            )
        )
    }

    /// Resolves the control-plane host through the protected resolver and stores
    /// the answer for the helper's next arm.
    ///
    /// Runs only while connected, which is the whole point: the resolver reached
    /// here is Mihomo's, over the tunnel, so this never queries the physical
    /// network's DNS — the exact thing `allowSystemResolution: false` exists to
    /// prevent during protected recovery.
    func refreshControlPlanePinCache(api: CoreControllerClient) async {
        guard let host = TonoAPIClient.configuredBaseURL().host?.lowercased(),
              !host.isEmpty else { return }
        guard let answers = try? await api.resolveIPv4(host), !answers.isEmpty else {
            return
        }
        KillSwitchService.rememberControlPlaneAddresses(answers, for: host)
    }

    func trafficAuditProtectionSnapshot()
        -> TrafficAuditProtectionSnapshot {
        TrafficAuditProtectionSnapshot(
            connected: isConnected,
            connecting: isConnecting,
            protectionBlocked: isProtectionBlocked,
            killSwitchArmed: KillSwitchService.isArmed,
            tunPresent: KillSwitchService.interfaceExists(
                ConfigPipeline.tonoTunInterface
            ),
            protectedDNSConfigured: protectedDNSService != nil,
            selectedExit: proxyService.activeNodeName
                ?? activeNode?.name
                ?? selectedNodeId
                ?? "unknown"
        )
    }

    func currentOwnedRuntimeOverlay() -> ConfigPipeline.OverlayConfig {
        let localNetwork = LocalNetworkDevicesSync.desired
        return ConfigPipeline.OverlayConfig(
            mixedPort: config.mixedPort,
            externalController: config.externalController,
            secret: config.secret,
            mode: "rule",
            logLevel: "warning",
            allowLan: false,
            tunEnabled: true,
            selectedNodeName: selectedExitNode()?.name ?? ConfigPipeline.homeNodeName,
            tonoTransport: tonoTransport,
            claudeHomeNodeName: managedCatalogRouting?.homeProxy,
            defaultNodeName: managedCatalogRouting?.defaultProxy,
            claudeHomeSocks5: managedCatalogRouting?.homeSocks5,
            claudeHomeTunnel: managedCatalogRouting?.homeTunnel,
            allowLocalNetworkDevices: localNetwork.allow,
            localNetworkDevicesGeneration: localNetwork.generation
        )
    }

    func commitResidentialRouteAuditContext(
        overlay: ConfigPipeline.OverlayConfig,
        nodes: [ProxyNode],
        digest: String
    ) {
        // A native start/reload can finish after disconnect cancelled its
        // caller. Never resurrect that runtime's admission in a later session.
        guard !Task.isCancelled, isConnected || isConnecting else { return }
        let terminal: String?
        do {
            terminal = try ConfigPipeline.admittedResidentialTerminal(
                overlay: overlay,
                customNodes: nodes
            )
        } catch {
            // Generation already succeeded with the same validation, so this
            // can only indicate programmer drift. Keep the prior evidence
            // rather than publishing a context that did not describe runtime.
            return
        }
        residentialRouteAuditGeneration &+= 1
        let context = ResidentialRouteAuditContext(
            generation: residentialRouteAuditGeneration,
            runtimeConfigDigest: digest,
            admittedTerminal: terminal
        )
        residentialRouteAuditContext = context
        LocalTrafficAudit.shared.setResidentialRouteContext(context)
        LocalTrafficAudit.setAssistantDirectFirstMember(terminal)
        // Callback-time lookup alone would stamp a buffered old WebSocket
        // frame with the new context. Invalidate its receive task at commit;
        // recordCoreLogs has no generation guard, so the logs stream's
        // coalescing buffer must be dropped for the same reason.
        webSocket?.restartConnectionsStreamAfterRuntimeChange()
        webSocket?.restartLogsStreamAfterRuntimeChange()
    }

    func compactRemoteDiagnosticSnapshot() -> TonoDiagnosticSnapshot {
        let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "unknown"
        let build = Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "unknown"
        let selected = proxyService.activeNodeName ?? activeNode?.name ?? "unknown"
        let stageLabel: String
        if isConnecting {
            stageLabel = connectionStage.rawValue
        } else if isDisconnecting {
            stageLabel = disconnectionStage.rawValue
        } else if isProtectionBlocked {
            stageLabel = "Protected Offline"
        } else if isConnected {
            stageLabel = "Protected"
        } else {
            stageLabel = "Standby"
        }
        let lastErrorCategory: String? = errorMessage.map { _ in
            switch lastConnectionFailure?.stage {
            case .preparing: "preparation"
            case .preparingHelper: "helper"
            case .startingKillSwitch, .lockingTraffic: "kill_switch"
            case .startingTunnel: "tunnel"
            case .applyingCloudPolicy: "policy"
            case .securingDNS: "dns"
            case .checkingExit: "exit_check"
            case .verifyingTraffic: "data_plane"
            case nil: "other"
            }
        }
        return TonoDiagnosticSnapshot(
            appVersion: String(version.prefix(100)), build: String(build.prefix(100)),
            connected: isConnected, connecting: isConnecting, disconnecting: isDisconnecting,
            protectionBlocked: isProtectionBlocked, killSwitchArmed: KillSwitchService.isArmed,
            utunPresent: KillSwitchService.interfaceExists(ConfigPipeline.tonoTunInterface),
            protectedDNSConfigured: protectedDNSService != nil,
            selectedExit: String(selected.prefix(100)), connectionStage: String(stageLabel.prefix(100)),
            reconnectAttempt: min(max(protectedReconnectAttempt, 0), 1000),
            lastErrorCategory: lastErrorCategory,
            lastCrashLabel: nil,
            catalogRevision: managedCatalogVersion
        )
    }

    func auditProtectionDetails() -> [String: String] {
        let snapshot = trafficAuditProtectionSnapshot()
        return [
            "connected": String(snapshot.connected),
            "connecting": String(snapshot.connecting),
            "protection_blocked": String(snapshot.protectionBlocked),
            "kill_switch_armed": String(snapshot.killSwitchArmed),
            "tun_present": String(snapshot.tunPresent),
            "protected_dns_configured": String(
                snapshot.protectedDNSConfigured
            ),
            "selected_exit": snapshot.selectedExit,
        ]
    }
}

// MARK: - Helpers

private func formatBytes(_ bytes: Int64) -> String {
    ConnectionByteFormat.string(bytes)
}

private enum ConnectionByteFormat {
    static func string(_ bytes: Int64) -> String {
        formatter.string(fromByteCount: bytes)
    }

    private static let formatter: ByteCountFormatter = {
        let formatter = ByteCountFormatter()
        formatter.allowedUnits = [.useBytes, .useKB, .useMB, .useGB]
        formatter.countStyle = .binary
        formatter.allowsNonnumericFormatting = false
        return formatter
    }()
}
