import SwiftUI

extension AppState {
    // MARK: - Connection Control

    func connect() {
        connect(preservingUnarmedBackoff: false)
    }

    /// Connect from the user's own click: the only connect that may protect
    /// a Mac again after Restore internet released it.
    func userConnect() {
        if nativeUpdatePending || RuntimeCleanup.nativeUpdateBlocksConnect {
            errorMessage = NativeUpdateDownload.Copy.pendingUnfinished
            return
        }
        if isDisconnecting || (!isConnected && !isConnecting) {
            autoConnectRequested = false
        }
        connect(preservingUnarmedBackoff: false, userInitiated: true)
    }

    func connect(preservingUnarmedBackoff: Bool, userInitiated: Bool = false) {
        guard !nativeUpdatePending, !RuntimeCleanup.nativeUpdateBlocksConnect else { return }
        var capturedRoutingMode = "stable"
        if !preservingUnarmedBackoff { unarmedReconnectAttempt = 0 }
        connectionCoordinator.executeConnect(
            isDisconnecting: isDisconnecting,
            deferredFallback: { [weak self] in
                guard let self,
                      !self.isConnected,
                      !self.isConnecting,
                      !self.isDisconnecting else { return }
                self.connect(
                    preservingUnarmedBackoff: preservingUnarmedBackoff,
                    userInitiated: userInitiated
                )
            },
            prepare: { [weak self] in
                guard let self else { return (false, UUID()) }
                guard !self.isConnected && !self.isConnecting else { return (false, UUID()) }
                // A17: every attempt is judged from the user's own block, not
                // from the previous attempt's automatic hy2 dial.
                self.restoreSelectionAfterHy2AutoDial()
                guard !self.catalogSelectionRequiresChoice else {
                    self.errorMessage = String(localized: "Choose an available cloud server before reconnecting.")
                    return (false, UUID())
                }
                guard self.isTonoReady else {
                    self.errorMessage = String(localized: "No protected Tono cloud exit is ready.")
                    return (false, UUID())
                }
                // #582: a server refusal blocks Connect before the UI catches
                // up, and an offline session must still hold exactly the
                // catalog its grant verified.
                if let refusal = self.accountConnectRefusal(
                    self.managedCatalogDigest,
                    self.managedCatalogRoutingToken
                ) {
                    self.errorMessage = refusal
                    return (false, UUID())
                }
                if let selected = self.selectedExitNode(), let reason = ConfigPipeline.singBoxUnavailableReason(selected) {
                    self.errorMessage = reason + ": this sing-box build cannot authenticate the catalog's HY2 certificate pin. Choose Reality."
                    // #585: while protection holds (Protected Offline, or an
                    // unconfirmed barrier after a failed wake reassert, which
                    // the same loop retries) this refusal is a failed attempt,
                    // so the third one stops the loop. Holding PF there was
                    // never real: the Core is down, so the helper's watchdog
                    // released PF about 30 s later under a UI that still said
                    // Protected Offline. Take the automatic release (AI hold
                    // kept) at once instead (decision 031, decision 044,
                    // MAC-PAUSE-WATCHDOG-STALE-BLOCK).
                    if self.isProtectionBlocked || self.isProtectionUnconfirmed {
                        let signature = "\(ConnectionStage.preparing.rawValue)|\(reason)"
                        if signature == self.lastProtectedFailureSignature {
                            self.consecutiveProtectedFailureCount += 1
                        } else {
                            self.lastProtectedFailureSignature = signature
                            self.consecutiveProtectedFailureCount = 1
                        }
                        if self.consecutiveProtectedFailureCount >= 3 {
                            // The release cancels the reconnect loop and
                            // clears the strike count; "Choose Reality" above
                            // stays the action to take.
                            let refusal = self.errorMessage ?? reason
                            self.releaseAfterPausedFailure(
                                pending: refusal + " "
                                    + String(localized: "Tono is restoring this Mac's normal internet; AI services stay blocked."),
                                released: refusal + " "
                                    + String(localized: "This Mac is back on its normal internet and AI services stay blocked. Connect again when you are ready."),
                                strictMessage: refusal + " "
                                    + String(localized: "Strict mode is still blocking traffic. Click Restore internet to resume normal internet access.")
                            )
                        }
                    }
                    return (false, UUID())
                }
                do {
                    // Recovery belongs to the admitted session, not the next
                    // preference saved in Settings. A fresh boot without held
                    // strict intent still uses the saved mode as before.
                    // The Home-line fallback applies to a new session only: a
                    // held session keeps its mode even before the catalog loads.
                    capturedRoutingMode = try DesktopRoutingModeAdmission.admit(
                        held: self.connectionCoordinator.capturedRoutingMode,
                        saved: AppProfile.defaults.object(forKey: SettingsKey.desktopRoutingMode),
                        homeAvailable: self.managedCatalogRouting?.homeSocks5 != nil
                    )
                } catch {
                    self.errorMessage = error.localizedDescription
                    return (false, UUID())
                }
                if capturedRoutingMode == "three-tier",
                   let selected = self.selectedExitNode(),
                   selected.type != .vless {
                    self.errorMessage = String(localized: "Strict mode requires a VLESS Reality (TCP) server. Choose a primary server before connecting.")
                    return (false, UUID())
                }
                do {
                    // A session must not reach PF/Core while its restart-loop
                    // guard exists only in asynchronously flushed preferences.
                    try self.recordConnectBootSession()
                } catch {
                    self.automaticResumeHeldAfterRestart = true
                    self.errorMessage = String(localized: "Tono could not save its restart safety record, so the connection was not started. Check available disk space and retry. \(error.localizedDescription)")
                    return (false, UUID())
                }
                // Capture before the first asynchronous operation can fail;
                // do not mutate the live runtime writer during admission.
                self.connectionCoordinator.capturedRoutingMode = capturedRoutingMode
                self.isProtectionBlocked = false
                self.connectionStage = .preparing
                self.completedConnectionStages = []
                self.lastConnectionStageDurations = []
                self.lastConnectionFailure = nil
                self.connectionStartedAt = Date()
                self.connectionStageStartedAt = self.connectionStartedAt
                self.connectedSessionStartedAt = nil
                if !self.isProtectedReconnectScheduled {
                    self.protectedReconnectAttempt = 0
                    self.protectedReconnectNextAttemptAt = nil
                    self.clearCatalogFailoverSweep()
                }
                self.lastClassifiedFailure = nil
                self.isConnecting = true
                self.errorMessage = nil
                // Any fresh connect attempt is user-visible intent to try again; the
                // reconnect loop re-pauses if the same user-action failure repeats.
                self.protectedReconnectPausedForUserAction = false
                // A29: every automatic caller refuses while a protected fault
                // holds, so a connect admitted here is the user's Reconnect.
                self.clearProtectedFaultForUserAction()
                // This boot now has a session: a launch in a later boot that
                // finds this record restarted without a clean release, and
                // does not reconnect by itself. Every automatic caller refuses
                // while that hold is set, so a connect admitted here is the
                // user's, and it lifts the hold.
                self.automaticResumeHeldAfterRestart = false

                // Session-dynamic mixed/controller ports avoid collisions with leftover
                // 7890/9090 listeners from other proxies or a previous core. A strict
                // session binds its runtime digest at connect, so protected reconnects
                // reuse its bound ports instead of rotating them and breaking bindRuntime.
                let sessionPorts: (mixed: Int, controller: Int)
                let strictReconnectActive = AppProfile.defaults.bool(forKey: "strictRoutingSessionIntent")
                    && capturedRoutingMode == "three-tier"
                    && (self.isProtectedReconnectScheduled
                        || self.isProtectionBlocked
                        || self.isProtectionUnconfirmed
                        || KillSwitchService.isArmed)
                let persistedStrict = strictReconnectActive ? StrictSessionPersistence.load() : nil
                if let persistedStrict {
                    sessionPorts = (persistedStrict.mixedPort, persistedStrict.controllerPort)
                    self.config.mixedPort = persistedStrict.mixedPort
                    self.config.externalController = "127.0.0.1:\(persistedStrict.controllerPort)"
                    self.config.secret = persistedStrict.secret
                } else if strictReconnectActive,
                          !(self.config.mixedPort == 28_990 && self.config.externalController == "127.0.0.1:9090"),
                          self.config.mixedPort > 0,
                          !self.config.externalController.isEmpty,
                          let controllerPort = self.config.externalController
                              .split(separator: ":").last
                              .flatMap({ Int($0) }),
                          controllerPort > 0 {
                    sessionPorts = (self.config.mixedPort, controllerPort)
                } else {
                    sessionPorts = SessionRuntimePorts.allocatePair()
                    self.config.mixedPort = sessionPorts.mixed
                    self.config.externalController = "127.0.0.1:\(sessionPorts.controller)"
                }
                let port = sessionPorts.mixed
                // Tono always requires TUN; LAN exposure is never allowed.
                self.config.tunEnabled = true
                self.config.allowLan = false
                self.config.mode = ProxyMode.rule.rawValue.lowercased()
                self.proxyMode = .rule

                // A17: the admitted attempt may dial the same node's hy2 block
                // (in memory only; PF follows the dialed node like a manual pick).
                self.applyHy2AutoSwitchForConnect()
                let selectedExit = self.preferManagedCatalogExitForConnect()
                let selectedExitName = selectedExit?.name ?? ConfigPipeline.homeNodeName
                LocalTrafficAudit.shared.recordEvent(
                    "connect_requested",
                    details: [
                        "selected_exit": selectedExitName,
                        "claude_home_route": self.managedCatalogRouting?.homeSocks5 != nil
                            ? "homeSocks5"
                            : self.managedCatalogRouting?.homeProxy != nil
                                ? "homeProxy"
                                : "absent",
                        "mixed_port": String(port),
                        "controller_port": String(sessionPorts.controller),
                    ]
                )
                ConnectionTelemetryBuffer.shared.record(
                    "connectBegin",
                    stage: ConnectionStage.preparing.rawValue,
                    node: selectedExit?.name,
                    // executeConnect bumps right after this admission.
                    generation: Int(self.connectionCoordinator.protectionOperationGeneration &+ 1),
                    transport: selectedExit?.catalogTransport
                )
                if userInitiated {
                    self.connectionCoordinator.beginUserConnect()
                }
                return (true, UUID())
            },
            onWatchdog: { [weak self] attemptID in
                guard let self else { return }
                // A first-run attempt can legitimately sit on the administrator
                // prompt past the deadline; the prompt itself is already bounded
                // (180s in HelperManager), so grant that stage one extension
                // instead of tearing down under the user's credential dialog.
                if self.isConnecting,
                   self.connectionCoordinator.connectAttemptID == attemptID,
                   self.connectionStage == .preparingHelper
                    || self.connectionStage == .preparing {
                    try? await Task.sleep(for: .seconds(200))
                }
                guard !Task.isCancelled,
                      self.isConnecting, self.connectionCoordinator.connectAttemptID == attemptID else {
                    return
                }
                LocalTrafficAudit.shared.recordEvent(
                    "connect_watchdog_fired",
                    details: ["stage": String(describing: self.connectionStage)]
                )
                self.restoreSelectionAfterHy2AutoDial()
                let stalledMessage = String(
                    localized: "The connection attempt stalled and was stopped."
                )
                if KillSwitchService.isArmed {
                    await self.applyExhaustedArmedFailure(
                        message: stalledMessage,
                        resumeWhenReachable: true
                    )
                } else {
                    // PF never armed, so this cleanup does not take the network.
                    self.errorMessage = stalledMessage
                    self.disconnect(
                        releaseKillSwitch: true,
                        afterUnarmedConnectFailure: true
                    )
                }
            },
            perform: { [weak self, coreRuntime] attemptID, generation in
                guard let self else { return }
                // Kept locally: a Disconnect that cancels this attempt resets
                // connectionStartedAt before the cancel reaches the catch below.
                let attemptStartedAt = self.connectionStartedAt ?? Date()
                let routeOwner = ManagedExitCatalogOwnership.currentAccount
                let routeCatalogDigest = self.managedCatalogDigest
                let port = self.config.mixedPort
                let selectedExit = self.preferManagedCatalogExitForConnect()
                let selectedExitName = selectedExit?.name ?? ConfigPipeline.homeNodeName
                let localNetwork = LocalNetworkDevicesSync.desired
                let overlay = ConfigPipeline.OverlayConfig(
                    mixedPort: port,
                    externalController: self.config.externalController,
                    secret: self.config.secret,
                    mode: "rule",
                    logLevel: "warning",
                    allowLan: false,
                    tunEnabled: true,
                    selectedNodeName: selectedExitName,
                    tonoTransport: self.tonoTransport,
                    claudeHomeNodeName: self.managedCatalogRouting?.homeProxy,
                    defaultNodeName: self.managedCatalogRouting?.defaultProxy,
                    claudeHomeSocks5: self.managedCatalogRouting?.homeSocks5,
                    allowLocalNetworkDevices: capturedRoutingMode != "stable" || localNetwork.allow,
                    localNetworkDevicesGeneration: localNetwork.generation
                )
                let apiHost = (Bundle.main.object(forInfoDictionaryKey: "TonoAPIBaseURL") as? String)
                    .flatMap { URL(string: $0)?.host }

                // Health-check: poll /version until mihomo is ready
                let apiPort = self.config.externalController.split(separator: ":").last.flatMap { Int($0) } ?? 9090
                let api = CoreControllerClient(port: apiPort, secret: self.config.secret)
                let runtimeNodes = self.importedExitNodes
                let usesHomeBootstrap = AppProfile.homeExitEnabled && self.tonoTransport != nil
                let trafficPolicy = self.managedTrafficPolicy

                do {
                    guard let networkService =
                        await PrivilegedRuntimeCoordinator.shared.primaryNetworkService()
                    else {
                        throw SystemProxyError.noNetworkService
                    }
                self.protectedDNSService = networkService
                var physicalInterface = await PrivilegedRuntimeCoordinator.shared
                    .primaryNetworkInterface()
                // A mid-transition network handoff can briefly report no
                // primary interface. Giving up here silently drops the whole
                // managed-direct feature for the session, so retry first.
                for _ in 0..<3 where physicalInterface == nil {
                    try await Task.sleep(for: .milliseconds(300))
                    physicalInterface = await PrivilegedRuntimeCoordinator.shared
                        .primaryNetworkInterface()
                }
                // A Disconnect during the queries above retired this session's
                // record; a cancelled attempt must not write it back.
                try Task.checkCancellation()
                try coreRuntime.captureRoutingMode(capturedRoutingMode, physicalInterface: physicalInterface)
                let policyIsEmpty = trafficPolicy.domains.isEmpty
                    && trafficPolicy.webDomains.isEmpty
                    && trafficPolicy.directSuffixes.isEmpty
                    && trafficPolicy.mediaEndpoints.isEmpty
                    && trafficPolicy.tcpEndpoints.isEmpty
                    && trafficPolicy.tcpDirectAddresses.isEmpty
                var committedDirectPolicy: ConfigPipeline.ManagedDirectRuntimePolicy?
                if let physicalInterface {
                    do {
                        committedDirectPolicy = try self.initialDirectPolicy(
                            physicalInterface: physicalInterface,
                            policy: trafficPolicy
                        )
                    } catch {
                        committedDirectPolicy = nil
                        LocalTrafficAudit.shared.recordEvent(
                            "managed_direct_policy_invalid",
                            details: [
                                "error": String(describing: error),
                                "interface": physicalInterface,
                                "suffixes": String(trafficPolicy.directSuffixes.count),
                                "web_domains": String(trafficPolicy.webDomains.count),
                                "domains": String(trafficPolicy.domains.count),
                                "trusted": trafficPolicy.trusted ? "true" : "false",
                            ]
                        )
                    }
                } else {
                    committedDirectPolicy = nil
                    if !policyIsEmpty {
                        LocalTrafficAudit.shared.recordEvent(
                            "managed_direct_no_primary_interface"
                        )
                    }
                }
                let proxyEndpoints = try ConfigPipeline.dialEndpoints(for: selectedExit)
                    + self.claudeHomeDialEndpoints(excluding: selectedExit)
                let activeDirectPolicy = committedDirectPolicy
                // YAML generation only touches the app-support directory. Overlap
                // it with helper install and the first PF arm — those go through
                // the privileged actor and cannot run beside each other.
                let isStrictMode = capturedRoutingMode == "three-tier"
                let strictInstalledDigest = isStrictMode
                    ? (self.loadedRuntimeConfigDigest ?? StrictSessionPersistence.load()?.runtimeDigest)
                    : nil
                async let runtimeDigest = coreRuntime.writeRuntimeConfig(
                    overlay: overlay,
                    customNodes: runtimeNodes,
                    directPolicy: activeDirectPolicy,
                    installed: strictInstalledDigest,
                    keepsInstalled: isStrictMode
                )
                // Always arm before TUN comes up so a crash mid-connect cannot
                // leak the real IP. The actor keeps this blocking PF/helper work
                // off SwiftUI and ordered with a possible cancel/disconnect.
                self.connectionStage = .preparingHelper
                do {
                    try await PrivilegedRuntimeCoordinator.shared.prepareHelper()
                } catch {
                    // Install, authorization and identity rejection all arrive
                    // here as an opaque error. Classifying the stage is what
                    // makes the copyable diagnostic and the failure telemetry
                    // say something other than "none".
                    self.lastClassifiedFailure = Self.helperPreparationFailure(
                        error,
                        generation: self.connectionCoordinator.protectionOperationGeneration
                    )
                    throw error
                }
                try Task.checkCancellation()
                let digest = try await runtimeDigest
                try await PrivilegedRuntimeCoordinator.shared.bindRuntime(
                    configDirectory: coreRuntime.configDirectory.path,
                    digest: digest, mode: capturedRoutingMode
                )
                AppProfile.defaults.set(isStrictMode, forKey: "strictRoutingSessionIntent")
                if isStrictMode {
                    StrictSessionPersistence.save(
                        secret: overlay.secret,
                        mixedPort: overlay.mixedPort,
                        controllerPort: apiPort,
                        runtimeDigest: digest
                    )
                } else {
                    StrictSessionPersistence.clear()
                }
                let protectedDNSState =
                    await PrivilegedRuntimeCoordinator.shared.protectedDNSStatus()
                // System resolution is allowed only on a clean, unprotected
                // first connection. Protected recovery, wake, and hotspot
                // transitions must use the helper's validated pin cache and
                // never query a possibly local/dead or ISP-provided resolver.
                let allowSystemResolution =
                    !KillSwitchService.isArmed
                        && protectedDNSState.available
                        && !protectedDNSState.configured
                        && !protectedDNSState.snapshotPresent
                self.connectionStage = .startingKillSwitch
                try await PrivilegedRuntimeCoordinator.shared.armKillSwitch(
                    // Retain only Tono's exact control-plane HTTPS addresses as
                    // a bounded crash-recovery path. Background applications
                    // still cannot use direct Internet or system DNS while PF
                    // is armed.
                    apiHosts: [apiHost].compactMap { $0 },
                    tunnelInterfaces: [],
                    proxyEndpoints: proxyEndpoints,
                    // Mihomo starts below with the committed policy's UDP
                    // media direct rules already in its config. Granting the
                    // matching PF exceptions in this same arm closes the
                    // multi-second window where those direct dials were
                    // silently dropped; the endpoints are already validated
                    // and harmless before Mihomo exists (root-only pass).
                    sessionDirectEndpoints:
                        activeDirectPolicy?.sessionEndpoints ?? [],
                    sessionDirectTCPAddresses:
                        activeDirectPolicy?.tcpDirectAddresses ?? [],
                    tailscaleBootstrapEnabled: usesHomeBootstrap,
                    allowSystemResolution: allowSystemResolution,
                    helperPrepared: true,
                    // Unlike the exact root-only endpoints above, the bundle
                    // permit is address-free: before the TUN exists it is root
                    // web-port egress on the physical interface. It is sent
                    // only by the lock arm below, once the tunnel is live.
                    reviewedBundleDirect: false
                )
                try Task.checkCancellation()
                self.connectionStage = .startingTunnel
                do {
                    try await CoreStartupReadiness.wait(
                        start: {
                            try await self.coreRuntime.start(
                                overlay: overlay,
                                customNodes: runtimeNodes,
                                directPolicy: self.activeDirectPolicy,
                                helperPrepared: true,
                                precomputedDigest: digest
                            )
                        },
                        controller: { try await api.waitUntilReady() }
                    )
                } catch let error where CorePortConflict.matches(error) {
                    self.lastClassifiedFailure = Self.corePortConflictFailure(
                        error,
                        generation: self.connectionCoordinator.protectionOperationGeneration
                    )
                    throw error
                }
                // Confirmed start and controller readiness mean the process exists. Start the
                // utun poll and loopback DNS now — not before spawn, or the
                // 2 s interface budget can expire while /core/start is still
                // snapshotting.
                async let tunReady = Self.waitForOwnedTunnelInterface()
                async let localDNSReady = self.testLocalProtectedDNS()
                self.loadedRuntimeConfigDigest = digest
                self.commitResidentialRouteAuditContext(
                    overlay: overlay,
                    nodes: runtimeNodes,
                    digest: digest
                )
                RuntimeCleanup.markCoreStarted(tunEnabled: self.config.tunEnabled)
                try Task.checkCancellation()
                guard await tunReady else {
                    let diagnostic = await PrivilegedRuntimeCoordinator.shared
                        .coreStatus()
                        .lastError
                    let suffix = diagnostic.flatMap { $0.isEmpty ? nil : " (\($0))" } ?? ""
                    throw KillSwitchService.Error.commandFailed(
                        "Mihomo did not create the owned \(ConfigPipeline.tonoTunInterface) interface.\(suffix)"
                    )
                }
                // The helper refuses arbitrary/nonexistent interfaces. Only after
                // Mihomo is healthy may traffic leave through its owned TUN.
                self.connectionStage = .lockingTraffic
                try await PrivilegedRuntimeCoordinator.shared.armKillSwitch(
                    // The control plane is needed as a bounded direct recovery
                    // path before the tunnel exists. Once utun199 is live, clear
                    // that physical-interface exception so API traffic must use
                    // the protected exit as well.
                    apiHosts: [],
                    tunnelInterfaces: [ConfigPipeline.tonoTunInterface],
                    proxyEndpoints: proxyEndpoints,
                    sessionDirectEndpoints:
                        committedDirectPolicy?.sessionEndpoints ?? [],
                    sessionDirectTCPAddresses:
                        committedDirectPolicy?.tcpDirectAddresses ?? [],
                    tailscaleBootstrapEnabled: usesHomeBootstrap,
                    helperPrepared: true,
                    reviewedBundleDirect:
                        committedDirectPolicy?.requiresAddressFreeDirectPermit == true
                )
                try Task.checkCancellation()
                // Optional WeChat/Web DIRECT resolution is no longer on the
                // Connected critical path. Start with the last suffix/process
                // policy (or full tunnel) and apply resolved pins only after
                // the real TUN data plane has been proven.
                // Prove the root-owned loopback DNS listener can resolve through
                // the selected protected exit before changing any system DNS
                // setting. This makes the transition transactional: a port
                // conflict, broken DoH route, or node failure still leaves the
                // user's original Internet untouched.
                self.connectionStage = .securingDNS
                guard await localDNSReady else {
                    self.lastClassifiedFailure = ProtectedConnectivity.failure(
                        .protectedDnsNotReady,
                        stage: "securingDNS",
                        attempt: 1,
                        generation: self.connectionCoordinator.protectionOperationGeneration,
                        detail: "loopback DNS listener preflight failed"
                    )
                    throw CoreControllerError.protectionFailed(
                        "Mihomo's protected local DNS listener did not pass its preflight check."
                    )
                }
                LocalTrafficAudit.shared.recordEvent(
                    "local_dns_verified",
                    details: self.auditProtectionDetails()
                )
                try Task.checkCancellation()
                // macOS cannot hijack DNS queries addressed to a directly
                // reachable LAN resolver (commonly the DHCP router). Point the
                // active service at Mihomo's verified loopback listener only
                // after utun199 and its PF allowance are live. The root helper
                // snapshots and restores the original DHCP/custom setting.
                try await PrivilegedRuntimeCoordinator.shared.enableProtectedDNS(
                    service: networkService
                )
                try Task.checkCancellation()
                // `networksetup` echoing 127.0.0.1 proves only that the setting
                // was written. Require an ordinary unqualified DNS client to
                // receive Mihomo's fake IP through macOS's active resolver
                // before the UI can ever report Connected.
                guard await self.testSystemProtectedDNS() else {
                    let diagnostic = await self.systemProtectedDNSFailureMessage()
                    self.lastClassifiedFailure = ProtectedConnectivity.failure(
                        .protectedDnsNotReady,
                        stage: "securingDNS",
                        attempt: 2,
                        generation: self.connectionCoordinator.protectionOperationGeneration,
                        detail: "system resolver did not reach the protected listener"
                    )
                    throw CoreControllerError.protectionFailed(diagnostic)
                }
                LocalTrafficAudit.shared.recordEvent(
                    "system_dns_verified",
                    details: self.auditProtectionDetails()
                )
                try Task.checkCancellation()
                // Chromium can bypass system fake-IP DNS without changing the
                // macOS resolver. A residential Claude route therefore cannot
                // be claimed until every supported browser profile is clear.
                if self.isClaudeHomeConfigured {
                    let browserDNS = await self.scanBrowserProtectedDNS()
                    self.recordBrowserDNSPreflight(browserDNS)
                    guard browserDNS.outcome == .clear else {
                        self.lastClassifiedFailure = Self.browserDNSFailure(
                            browserDNS,
                            stage: "securingDNS",
                            attempt: 3,
                            generation: self.connectionCoordinator.protectionOperationGeneration
                        )
                        throw BrowserDNSDiagnostics.ConflictError(
                            message: browserDNS.failureMessage
                        )
                    }
                }
                try Task.checkCancellation()
                // Controller /delay is advisory. Two in-place TUN rounds keep
                // the core and PF live; only an exhausted real data plane can
                // refuse Connected.
                self.connectionStage = .checkingExit
                self.connectionStage = .verifyingTraffic
                let verdict = await self.verifyProtectedConnection(
                    advisoryProbe: {
                        Task {
                            await self.advisoryControllerExitProbe(
                                api: api,
                                selectedExit: selectedExit
                            )
                        }
                    },
                    mixedPort: self.config.mixedPort,
                    generation: self.connectionCoordinator.protectionOperationGeneration,
                    rounds: ProtectedConnectivity.postLockVerifyRounds
                )
                try Task.checkCancellation()
                var domesticOnly = false
                switch verdict {
                case .connected(let advisory):
                    SingBoxDelayGate.prove()
                    if let advisory {
                        LocalTrafficAudit.shared.recordEvent(
                            "controller_exit_advisory",
                            details: ["warning": String(advisory.prefix(200))]
                        )
                        ConnectionTelemetryBuffer.shared.record(
                            "controllerExitAdvisory",
                            stage: ConnectionStage.checkingExit.rawValue,
                            error: advisory,
                            node: selectedExit?.name,
                            generation: Int(self.connectionCoordinator.protectionOperationGeneration)
                        )
                    }
                case .failed(let failure):
                    self.lastClassifiedFailure = failure
                    domesticOnly = await self.proveIndependentDomesticPath(
                        enabled: capturedRoutingMode == "three-tier" || capturedRoutingMode == "ai-home"
                    )
                    try Task.checkCancellation()
                    guard generation == self.connectionCoordinator.protectionOperationGeneration else { return }
                    guard domesticOnly else {
                        throw CoreControllerError.protectionFailed(failure.userMessage)
                    }
                }
                LocalTrafficAudit.shared.recordEvent(
                    domesticOnly ? "domestic_data_plane_verified" : "system_data_plane_verified",
                    details: self.auditProtectionDetails()
                )
                self.activeDirectPolicy = committedDirectPolicy
                // /core/start already snapshots the exact digested config into
                // the root-owned runtime directory before launching Mihomo.
                // Reloading that identical file here added another helper/API
                // round trip and could interrupt a healthy first connection.
                let committed = await self.onCoreStarted(api: api, domesticOnly: domesticOnly)
                guard committed else { return }
                // Only past the same readiness checks as any attempt.
                if !domesticOnly {
                    self.hy2AutoSwitch.noteConnected(dialed: selectedExitName, now: Date())
                    self.recordVerifiedRouteSuccess(selectedExitName, owner: routeOwner, generation: generation,
                                                    catalogDigest: routeCatalogDigest)
                }
                // Pins are for the *next* fail-closed window, not this
                // Connected commit. Resolving them here used to hold the UI
                // on Connecting after the real TUN path was already proven.
                let pinAPI = api
                Task { await self.refreshControlPlanePinCache(api: pinAPI) }
                if let started = self.connectionStageStartedAt {
                    let elapsedMs = max(
                        0,
                        Int(Date().timeIntervalSince(started) * 1_000)
                    )
                    if self.lastConnectionStageDurations.count < 32 {
                        self.lastConnectionStageDurations.append(
                            StageDuration(
                                stage: self.connectionStage,
                                milliseconds: elapsedMs
                            )
                        )
                    }
                    let cumulative = self.connectionStartedAt.map {
                        max(0, Int(Date().timeIntervalSince($0) * 1_000))
                    }
                    ConnectionTelemetryBuffer.shared.record(
                        "stage",
                        stage: self.connectionStage.telemetryKey,
                        elapsedMs: cumulative,
                        delayMs: elapsedMs
                    )
                }
                self.completedConnectionStages.insert(self.connectionStage)
                self.isConnecting = false
                self.connectionStartedAt = nil
                self.connectionStageStartedAt = nil
                self.connectedSessionStartedAt = Date()
                self.protectedReconnectNextAttemptAt = nil
                self.connectionStage = .preparing
                self.lastProtectedFailureSignature = nil
                self.consecutiveProtectedFailureCount = 0
                self.consecutiveNoNetworkServiceFailures = 0
                self.connectionCoordinator.connectWatchdogTask?.cancel()
                self.connectionCoordinator.connectWatchdogTask = nil
                self.connectionCoordinator.connectTask = nil
            } catch {
                // A second click while connecting is an intentional cancel.
                // The serialized disconnect sequence runs after any in-flight
                // helper operation, so a late arm/start cannot win the race.
                // It still leaves a typed event: a connectBegin with no outcome
                // row is indistinguishable from a crash in connection_events.
                if Task.isCancelled {
                    self.restoreSelectionAfterHy2AutoDial()
                    ConnectionTelemetryBuffer.shared.recordConnectCancel(
                        stage: self.connectionStage.rawValue,
                        elapsedMs: max(0, Int(Date().timeIntervalSince(attemptStartedAt) * 1_000)),
                        node: selectedExit?.name,
                        generation: Int(clamping: generation)
                    )
                    return
                }
                self.retireFailedRouteSuccess(selectedExitName, owner: routeOwner, generation: generation)
                let failedStage = self.connectionStage
                // Helper refusals would otherwise land as
                // UNKNOWN_CLASSIFIED_FAILURE. Only fills a gap: a failure the
                // connect path already classified keeps its own code.
                if self.lastClassifiedFailure == nil,
                   let classified = Self.helperRefusalFailure(
                       error,
                       stage: failedStage.rawValue,
                       generation: self.connectionCoordinator.protectionOperationGeneration
                   ) {
                    self.lastClassifiedFailure = classified
                }
                let failedAt = Date()
                let totalDuration = self.connectionStartedAt.map {
                    max(0, Int(failedAt.timeIntervalSince($0) * 1_000))
                }
                let stageDuration = self.connectionStageStartedAt.map {
                    max(0, Int(failedAt.timeIntervalSince($0) * 1_000))
                }
                let status = await PrivilegedRuntimeCoordinator.shared.coreStatus()
                var failureDetails = [
                    "error": Hy2IdleSupport.annotate(error.localizedDescription),
                    "stage": failedStage.rawValue,
                ]
                if let totalDuration {
                    failureDetails["duration_ms"] = String(totalDuration)
                }
                if let stageDuration {
                    failureDetails["stage_duration_ms"] = String(stageDuration)
                }
                LocalTrafficAudit.shared.recordEvent(
                    "connect_failed",
                    details: failureDetails
                )
                // The audit already carries the raw evidence, but only as text
                // on disk. The same failure as a typed event is what lets a
                // success rate be split by stage and code instead of parsing
                // uploaded audit prose.
                let coreErrors = [status.lastError]
                    .compactMap { $0 }
                    .map(Hy2IdleSupport.annotate)
                ConnectionTelemetryBuffer.shared.recordConnectFailure(
                    stage: failedStage.rawValue,
                    code: self.lastClassifiedFailure?.code ?? .unknownClassifiedFailure,
                    elapsedMs: totalDuration,
                    node: selectedExit?.name,
                    generation: Int(self.connectionCoordinator.protectionOperationGeneration),
                    error: Hy2IdleSupport.annotate(error.localizedDescription),
                    // The core's own last words are what turn "handshake failed"
                    // into a dial error an operator can act on.
                    coreErrors: coreErrors
                )
                // An explicit Disconnect/Quit can cancel while the status
                // request is in flight. Never let this stale failure path
                // re-arm protection after the user released it. This closure
                // is already on the main actor; `MainActor.run` only accepts
                // a synchronous body, and the release below awaits.
                guard !Task.isCancelled else { return }
                    // Keep Core lastError / localizedDescription on the audit
                    // and the copyable classified detail. The dashboard must
                    // not interpolate them — handshake eof used to land as
                    // English debug on the main card.
                    // H21-O-F7: a tunnel/exit-class failure while another VPN's
                    // interface is up names that VPN. Read-only getifaddrs; only
                    // the sentence (and the repeat signature built from it) changes.
                    let strictImmutable = Self.isStrictRuntimeImmutableError(error)
                    let failureMessage: String
                    if strictImmutable {
                        failureMessage = String(
                            localized: "Strict mode locked the previous network route (for example, your network interface or server changed). Click Restore internet before reconnecting."
                        )
                    } else if coreErrors.contains(where: Hy2IdleSupport.isQuicIdle) {
                        failureMessage = Hy2IdleSupport.userMessage
                    } else {
                        failureMessage = OtherVPNDetection.attributedMessage(
                            for: self.lastClassifiedFailure,
                            interfaces: OtherVPNDetection.currentInterfaces()
                        ) ?? ConnectionFailurePresentation.userFacingMessage(
                            classified: self.lastClassifiedFailure
                        )
                    }
                    // Deterministic failures repeat verbatim; a fourth try of
                    // three identical same-stage outcomes will not differ.
                    // Environmental failures (no network service while Wi-Fi
                    // is off) are excluded: they repeat identically too, but
                    // resolve themselves — pausing on them would strand a
                    // fail-closed host that used to self-heal.
                    let environmentalFailure: Bool
                    if case SystemProxyError.noNetworkService = error {
                        environmentalFailure = true
                    } else {
                        environmentalFailure = false
                    }
                    if CatalogCityFailover.shouldRotate(
                        after: self.lastClassifiedFailure?.code
                    ) {
                        _ = self.rotateCatalogExitAfterConnectFailure()
                    }
                    self.noteHy2AutoSwitchConnectFailure(dialed: selectedExitName)
                    if environmentalFailure {
                        // Leave the counter untouched either way.
                        self.consecutiveNoNetworkServiceFailures += 1
                    } else {
                        self.consecutiveNoNetworkServiceFailures = 0
                        let failureSignature =
                            "\(failedStage.rawValue)|\(failureMessage.prefix(120))"
                        if failureSignature == self.lastProtectedFailureSignature {
                            self.consecutiveProtectedFailureCount += 1
                        } else {
                            self.lastProtectedFailureSignature = failureSignature
                            self.consecutiveProtectedFailureCount = 1
                        }
                    }
                    self.lastConnectionFailure = ConnectionFailure(
                        stage: failedStage,
                        message: failureMessage,
                        occurredAt: failedAt
                    )
                    self.connectionStageStartedAt = nil
                    self.connectionCoordinator.connectWatchdogTask?.cancel()
                    if KillSwitchService.isArmed || (strictImmutable && self.strictRoutingSessionActive) {
                        if strictImmutable {
                            KillSwitchService.isArmed = true
                        }
                        let needsUser = Self.failureRequiresUserAction(error)
                        let detail: String
                        if strictImmutable {
                            detail = failureMessage
                        } else if needsUser {
                            detail = self.strictRoutingSessionActive
                                ? failureMessage + " "
                                    + String(localized: "Strict mode is still blocking traffic. Click Restore internet to resume normal internet access.")
                                : failureMessage + " "
                                    + String(localized: "This needs your action, so Tono will not reconnect by itself. The original network is back.")
                        } else {
                            detail = failureMessage
                        }
                        await self.applyExhaustedArmedFailure(
                            message: detail,
                            resumeWhenReachable: !needsUser
                        )
                    } else {
                        // Installation/authorization can fail before PF exists.
                        // Do not claim the unrestricted host is protected or
                        // repeatedly trigger an administrator prompt. Releasing
                        // clears the failure card, but exactly these first-run
                        // failures need the copyable diagnostics — restore it.
                        self.errorMessage = failureMessage
                        let preservedFailure = self.lastConnectionFailure
                        let preservedStages = self.completedConnectionStages
                        self.disconnect(
                            releaseKillSwitch: true,
                            afterUnarmedConnectFailure: true
                        )
                        self.lastConnectionFailure = preservedFailure
                        self.completedConnectionStages = preservedStages
                        // The unarmed loop ended when it started this connect
                        // after a TCP proof. A failure before PF armed (the
                        // network service gone mid-handoff, a catalog exit it
                        // cannot dial) would leave nothing to try again: no
                        // loop, and a network change restarts only a loop that
                        // still owns the generation. Hand recovery back to the
                        // loop at its preserved rung, after this release
                        // (it waits for the teardown). Never for a failure that
                        // needs the user, nor at helper preparation, which may
                        // raise an administrator prompt.
                        if Self.unarmedLoopResumesAfterPreArmFailure(
                            startedByUnarmedLoop: preservingUnarmedBackoff,
                            stage: failedStage,
                            error: error
                        ) {
                            self.scheduleUnarmedReconnect()
                        }
                    }
            }
        }
    )
}

    /// Whether a connect that failed before PF armed goes back to the
    /// unarmed reconnect loop: only one that loop started, and only for a
    /// failure that neither needs the user nor came from helper preparation.
    static func unarmedLoopResumesAfterPreArmFailure(
        startedByUnarmedLoop: Bool,
        stage: ConnectionStage,
        error: any Error
    ) -> Bool {
        startedByUnarmedLoop && stage != .preparingHelper && !failureRequiresUserAction(error)
    }

    /// A released host starts a genuinely new story; stale failure history
    /// must not let a single failure in a future session trip the "repeated
    /// three times" pause. Shared by every path that releases the barrier.
    func resetReleasedSessionHistory(clearStrictMaterial: Bool = true) {
        if clearStrictMaterial {
            coreRuntime.clearRememberedInstalledFakeIP()
            StrictSessionPersistence.clear()
        }
        lastProtectedFailureSignature = nil
        consecutiveProtectedFailureCount = 0
        consecutiveProtectionRepairCount = 0
        consecutiveProtectedDNSBrokenAudits = 0
        consecutiveNoNetworkServiceFailures = 0
        protectedReconnectPausedForUserAction = false
        protectedReconnectPauseLiftsOnNetworkChange = false
        isProtectedReconnectScheduled = false
        protectedReconnectAttempt = 0
        protectedReconnectNextAttemptAt = nil
        resumeProtectionAfterWake = false
        autoConnectRequested = false
        connectionStartedAt = nil
        connectionStageStartedAt = nil
        completedConnectionStages = []
        lastConnectionFailure = nil
    }

    /// Records a P0 diagnostics bundle. The body waits on disk until the next
    /// signed-in upload, which is how it leaves after the network returns.
    func noteProtectionLoss(_ code: String) {
        NetworkLossReport.enqueue(code: code, node: selectedExitNode()?.name ?? "")
    }

    /// Retries stopped while the barrier is still up. The user has no network
    /// until they press Restore internet or a later retry succeeds.
    func holdKillSwitchForUser(liftsOnNetworkChange: Bool) {
        protectedReconnectPausedForUserAction = true
        protectedReconnectPauseLiftsOnNetworkChange = liftsOnNetworkChange
        if isProtectionBlocked || isProtectionUnconfirmed || KillSwitchService.isArmed {
            noteProtectionLoss(NetworkLossReport.killSwitchStuck)
        }
    }

    /// Restore internet, including Cancel while a connect already holds the
    /// network. A disconnect of a working tunnel is not this path.
    func restoreInternet() {
        if !isConnected && (isProtectionBlocked || isProtectionUnconfirmed || KillSwitchService.isArmed) {
            noteProtectionLoss(NetworkLossReport.restoreNetwork)
        }
        if HelperManager.releaseServiceInstalled {
            restoreInternetPreemptively()
            return
        }
        disconnect(releaseKillSwitch: true)
    }

    /// Restore internet through the separate release service (helper
    /// 4.52.50+). Nothing here waits for the old session's tasks or for the
    /// runtime actor: the service ends the old writers itself, and the old
    /// session's late requests carry its retired generation. The result is
    /// shown as the service read it back: restored only when every component
    /// is clean and nothing that could change the network is left.
    func restoreInternetPreemptively() {
        if LocalNetworkDevicesSync.holdsProtectedFault { clearProtectedFaultForUserAction() }
        let expectedGeneration = connectionCoordinator.helperSession.value
        let updateWasPending = nativeUpdatePending || RuntimeCleanup.nativeUpdatePending
        connectionCoordinator.beginPreemptiveRelease()
        prepareTeardownState(releaseKillSwitch: true)
        resetReleasedSessionHistory(clearStrictMaterial: false)
        isDisconnecting = true
        disconnectionStartedAt = Date()
        disconnectionStage = .restoringNetwork
        let requestID = UUID().uuidString
        let generation = connectionCoordinator.protectionOperationGeneration
        LocalTrafficAudit.shared.recordEvent("preemptive_release_requested", details: [:])
        let sessionPorts: Set<Int> = config.mixedPort > 0 ? [config.mixedPort] : []
        let preemptiveOverride = preemptiveReleaseOperation
        connectionCoordinator.trackPreemptiveRelease { [weak self] in
            let result: Result<HelperManager.ReleaseOutcome, Error>
            var tonoProxyRemains: Bool? = false
            if let preemptiveOverride {
                let outcome = await preemptiveOverride(requestID, expectedGeneration, sessionPorts)
                guard let self else { return }
                // A newer Connect or Restore owns the UI now.
                guard self.connectionCoordinator.protectionOperationGeneration == generation else { return }
                result = outcome.result
                tonoProxyRemains = outcome.tonoProxyRemains
            } else {
                // R-F4: the Restore names the session it is for. With no admitted
                // session it names the generation current now, read from the
                // release service, so a Connect admitted in between supersedes it.
                result = await Task.detached(priority: .userInitiated) {
                    Result {
                        try HelperManager.requestRelease(
                            requestID: requestID,
                            expectedGeneration: expectedGeneration ?? HelperManager.releaseStatusGeneration()
                        )
                    }
                }.value
                guard let self else { return }
                // A newer Connect or Restore owns the UI now.
                guard self.connectionCoordinator.protectionOperationGeneration == generation else { return }
                // R-M1: a system proxy Tono set points at a listener that is gone.
                // It is cleared and read back before anything is reported; the
                // release service cannot reach it. Not when a newer session won.
                if case .success(let answer) = result, answer.outcome != "superseded", answer.outcome != "busy" {
                    // Bounded: a clear that outlasts it is reported unknown.
                    tonoProxyRemains = await SystemProxy.clearTonoOwnedProxy(sessionPorts: sessionPorts, within: 10)
                    guard self.connectionCoordinator.protectionOperationGeneration == generation else { return }
                }
            }
            self?.finishPreemptiveRelease(result, updateWasPending: updateWasPending, tonoProxyRemains: tonoProxyRemains)
        }
    }

    func finishPreemptiveRelease(
        _ result: Result<HelperManager.ReleaseOutcome, Error>,
        updateWasPending: Bool,
        tonoProxyRemains: Bool?
    ) {
        isDisconnecting = false
        disconnectionStartedAt = nil
        consumePendingNetworkChange()
        let outcome: HelperManager.ReleaseOutcome
        switch result {
        case .success(let answer):
            outcome = answer.includingSystemProxy(tonoProxyRemains: tonoProxyRemains)
        case .failure(let error):
            // The service did not answer. The queued release is the only
            // other path; it reports its own result.
            LocalTrafficAudit.shared.recordEvent(
                "preemptive_release_unavailable",
                details: ["error": error.localizedDescription]
            )
            if AppProfile.defaults.bool(forKey: "strictRoutingSessionIntent") {
                isProtectionBlocked = true
                errorMessage = String(localized: "Strict protection remains active. Restore internet could not be confirmed; retry Restore internet.")
                return
            }
            disconnect(releaseKillSwitch: true)
            return
        }
        LocalTrafficAudit.shared.recordEvent(
            "preemptive_release_answered",
            details: [
                "outcome": outcome.outcome,
                "finished": String(outcome.finished),
                "components": outcome.components.map { "\($0.name)=\($0.readback)/\($0.risk)" }.joined(separator: ","),
            ]
        )
        let pfClean = outcome.components.contains { $0.name == "pf" && $0.readback == "restored" }
        let aiClean = outcome.components.contains { $0.name == "ai" && $0.readback == "restored" }
        let aiResidual = outcome.components.contains { $0.name == "ai" && $0.readback == "residual" }
        let coreClean = outcome.components.contains { $0.name == "core" && $0.readback == "restored" }
        if pfClean { KillSwitchService.isArmed = false }
        if aiClean {
            selectiveAIRecoveryPending = false
        } else if aiResidual {
            selectiveAIRecoveryPending = true
        }
        if coreClean { RuntimeCleanup.clearCoreStarted() }
        if updateWasPending { RuntimeCleanup.nativeUpdateBlocksConnect = true }
        switch outcome.outcome {
        case "restored":
            AppProfile.defaults.removeObject(forKey: "strictRoutingSessionIntent")
            coreRuntime.retireRoutingMode()
            coreRuntime.clearRememberedInstalledFakeIP()
            StrictSessionPersistence.clear()
            isProtectionBlocked = false
            isProtectionUnconfirmed = false
            selectiveAIRecoveryPending = false
            protectedDNSService = nil
            recoveryCause = nil
            RuntimeCleanup.clearConnectBootSession()
            automaticResumeHeldAfterRestart = false
            errorMessage = HelperManager.takeProtectedDNSRestoreNotice()
        case "superseded":
            // A newer connection owns the network; nothing was changed.
            break
        case "busy":
            connectionCoordinator.notePreemptiveReleaseUnconfirmed()
            isProtectionBlocked = true
            errorMessage = String(localized: "Another Restore internet is still running. Wait a moment, then choose Restore internet again.")
        case "partial":
            connectionCoordinator.notePreemptiveReleaseUnconfirmed()
            isProtectionBlocked = true
            let items = Self.releaseComponentNames(outcome.components.filter { $0.readback != "restored" })
            errorMessage = String(localized: "Restore internet finished, but these are still in place: \(items). Choose Restore internet again.")
        default:
            connectionCoordinator.notePreemptiveReleaseUnconfirmed()
            isProtectionBlocked = true
            let items = Self.releaseComponentNames(outcome.components.filter { $0.readback != "restored" || $0.risk != "settled" })
            errorMessage = items.isEmpty
                ? String(localized: "Tono could not confirm that the internet is restored. Choose Restore internet again. If it keeps failing, the Support page has a recovery command.")
                : String(localized: "Tono could not confirm that the internet is restored (\(items)). Choose Restore internet again. If it keeps failing, the Support page has a recovery command.")
        }
    }

    /// Plain names for the components a release reports.
    static func releaseComponentNames(_ components: [HelperManager.ReleaseOutcome.Component]) -> String {
        ListFormatter.localizedString(byJoining: components.map { component -> String in
            switch component.name {
            case "pf": String(localized: "network protection rules")
            case "ai": String(localized: "AI service protection")
            case "dns": String(localized: "DNS settings")
            case "core": String(localized: "Tono's network core")
            case "proxy": String(localized: "system proxy settings")
            default: component.name
            }
        })
    }

    /// The UI and connection state a teardown resets before any privileged
    /// work, shared by the queued teardown and the preemptive Restore.
    func prepareTeardownState(releaseKillSwitch: Bool) {
        LocalTrafficAudit.shared.recordEvent(
            "disconnect_requested",
            details: [
                "release_kill_switch": String(releaseKillSwitch),
                "was_connected": String(self.isConnected),
            ]
        )
        // Recorded here, at the top, because everything it reports is gone by
        // the time the teardown below returns: `trafficStats` is replaced with
        // a fresh one and `isConnected` goes false further down, and the
        // release branch resets session history. The session start is
        // consumed here so a health-driven disconnect followed by the user's
        // own "Restore internet" cannot bank a second, empty session.
        let sessionStartedAt = self.connectedSessionStartedAt
        self.connectedSessionStartedAt = nil
        if self.isConnected, let sessionStartedAt {
            ConnectionTelemetryBuffer.shared.record(
                "disconnectOk",
                elapsedMs: max(0, Int(Date().timeIntervalSince(sessionStartedAt) * 1_000)),
                node: self.selectedExitNode()?.name,
                // Mihomo's top-level counters are cumulative, not the sum of live flows.
                bytesUp: self.trafficStats.totalUpload,
                bytesDown: self.trafficStats.totalDownload
            )
        }
        let protectionMayBeActive = self.isProtectionBlocked
            || self.isConnected
            || self.isConnecting
            || KillSwitchService.isArmed
        self.restoreSelectionAfterHy2AutoDial()
        // An explicit release can spend up to 180 seconds on the administrator
        // repair prompt. Keep the UI protected/offline until core stop, DNS
        // restoration, and PF disarm have all committed.
        self.isProtectionBlocked = !releaseKillSwitch || protectionMayBeActive
        if releaseKillSwitch {
            self.resetReleasedSessionHistory(clearStrictMaterial: false)
        }
        // Connection-scoped observations. `/connections` stops arriving once the
        // core is gone, so leaving these set would have the next session judge a
        // phantom stream from the previous one — old enough to look in-flight —
        // and needlessly defer its first pin refreshes.
        self.oldestProxiedConnectionStart = nil
        self.lastManagedDirectActivity = nil
        self.pinRefreshDeferralCount = 0
        self.catalogApplyDeferralCount = 0
        self.connectionCoordinator.networkEnvironmentTask?.cancel()
        self.connectionCoordinator.networkEnvironmentTask = nil
        self.networkInfoTask?.cancel()
        self.networkInfoTask = nil
        self.pendingFullConfigReload = false
        self.pendingOptionalPolicyReload = false
        if self.pendingRemovedCatalogExit {
            self.applyDefaultProxySelection(persist: true)
        }
        self.pendingRemovedCatalogExit = false
        self.pendingDirectPolicyReload = nil
        self.loadedRuntimeConfigDigest = nil
        self.residentialRouteAuditGeneration &+= 1
        self.residentialRouteAuditContext = nil
        LocalTrafficAudit.shared.flushActiveConnections()
        LocalTrafficAudit.shared.setResidentialRouteContext(nil)
        LocalTrafficAudit.setAssistantDirectFirstMember(nil)

        self.isConnecting = false
        self.connectionStage = .preparing
        self.isDisconnecting = true
        self.disconnectionStartedAt = Date()
        self.disconnectionStage = .finishingOperation
        self.switchingNodeId = nil

        // Stop WebSocket streams
        self.webSocket?.stopAll()
        self.webSocket = nil
        self.coreController = nil
        self.proxyService.setAPI(nil)

        // Stop UI-side streams/timers immediately; blocking system operations
        // continue on the serialized runtime actor.
        self.stopProxyGuard()
        self.stopLatencyTestTimer()

        // Reset state
        self.isConnected = false
        self.lastUplinkSnapshot = nil
        self.isProxyDegraded = false
        // In-place recovery belongs to the session being torn down.
        // Left set, it outranked Protected Offline and Not Connected on
        // the dashboard until the next successful connect.
        self.isRecoveringProtectedConnection = false
        self.networkInfo = NetworkInfo()
        self.trafficStats = TrafficStats()
        self.trafficFeedLive = false
        self.connectionsFeedLive = false
        self.connections = []
        self.connectionsDisplayLimited = false
        self.appTrafficLedger.reset()
        self.logEntries = []
        self.activeRules = []
        self.ruleProviders = [:]
        self.providerRulesCache = []
        self.providerRulesLoaded = false
        self.isLoadingProviderRules = false
        self.activeDirectPolicy = nil
    }

    /// Stops Mihomo/TUN. The default leaves the kill switch armed. An exhausted
    /// failure passes `releaseKillSwitch: true` unless the user explicitly
    /// enabled a strict kill switch, so the original network comes back.
    /// A crash mid-attempt still does not disarm by itself.
    ///
    /// `afterUnarmedConnectFailure` marks the automatic cleanup of a connect
    /// attempt that failed before its first arm. It is a release, but not the
    /// user's explicit one: see the operation below.
    ///
    /// `automaticFailureRelease` uses the helper's selective release so an
    /// exhausted recovery does not remove the secondary AI hold.
    ///
    /// `exhaustedTunnelLoss` is only the core monitor's missing-TUN verdict.
    /// That path must not run the pending-update disconnect: doing so releases
    /// PF and sets `nativeUpdateBlocksConnect`, so assistant traffic goes
    /// direct and a later connect will not restore protection. Restore
    /// internet leaves this flag false and still releases.
    func disconnect(
        releaseKillSwitch: Bool = false,
        afterUnarmedConnectFailure: Bool = false,
        exhaustedTunnelLoss: Bool = false,
        automaticFailureRelease: Bool = false,
        ordinaryQuit: Bool = false
    ) {
        // Internal failure and Quit are not the user's explicit release.
        // Persisted session intent (not the mutable mode preference) covers
        // relaunches before the helper has answered its first status read.
        let releaseKillSwitch = releaseKillSwitch && !(
            AppProfile.defaults.bool(forKey: "strictRoutingSessionIntent")
                && (ordinaryQuit || automaticFailureRelease || afterUnarmedConnectFailure)
        )
        if releaseKillSwitch, !ordinaryQuit, !automaticFailureRelease, !afterUnarmedConnectFailure,
           AppProfile.defaults.bool(forKey: "strictRoutingSessionIntent"), HelperManager.releaseServiceInstalled {
            restoreInternetPreemptively()
            return
        }
        // A29: while a protected fault holds, no automatic release runs; the
        // user's own Disconnect (or Restore internet, or Quit) proceeds and
        // ends the fault.
        if LocalNetworkDevicesSync.holdsProtectedFault {
            if automaticFailureRelease {
                holdProtectedFault()
                return
            }
            if releaseKillSwitch || ordinaryQuit { clearProtectedFaultForUserAction() }
        }
        if nativeUpdatePending || RuntimeCleanup.nativeUpdateBlocksConnect
            || (releaseKillSwitch && RuntimeCleanup.nativeUpdatePending) {
            if ordinaryQuit { return } // The native executor owns teardown.
            if releaseKillSwitch, !exhaustedTunnelLoss {
                disconnectPendingNativeUpdate(preserveAIHold: automaticFailureRelease)
            }
            return
        }
        let pendingConnect = self.connectionCoordinator.connectTask
        let pendingNodeSwitch = self.connectionCoordinator.nodeSwitchTask
        pendingNodeSwitch?.cancel()
        self.connectionCoordinator.nodeSwitchTask = nil
        let pendingConfigReload = self.connectionCoordinator.configReloadTask
        pendingConfigReload?.cancel()
        self.connectionCoordinator.configReloadTask = nil
        let pendingCoreMonitor = self.connectionCoordinator.coreMonitorTask
        pendingCoreMonitor?.cancel()
        self.connectionCoordinator.coreMonitorTask = nil

        let pendingTasks = [pendingConnect, pendingNodeSwitch, pendingConfigReload, pendingCoreMonitor]
            .compactMap { $0 }

        let shouldStopCore = isConnected
            || isConnecting
            || coreRuntime.isRunning
            || AppProfile.defaults.bool(forKey: SettingsKey.didStartCore)

        let runtimeMayOwnNetwork =
            KillSwitchService.isArmed
                || AppProfile.defaults.bool(forKey: SettingsKey.didStartCore)
                || HelperManager.hasInstalledHelperArtifact
        let networkProtection = self.networkProtection
        let releaseDisposition: ConnectionCoordinator.ReleaseDisposition = !releaseKillSwitch ? .preserve
            : ordinaryQuit ? .ordinaryQuit
            : (automaticFailureRelease || afterUnarmedConnectFailure) ? .automatic : .explicit

        connectionCoordinator.executeDisconnect(
            releaseKillSwitch: releaseKillSwitch,
            releaseDisposition: releaseDisposition,
            pendingTasks: pendingTasks,
            prepare: { [weak self] in
                self?.prepareTeardownState(releaseKillSwitch: releaseKillSwitch)
            },
            operation: { [weak self, coreRuntime] requestID in
            var transitionError: String?
            var helperReadyForRelease = true
            // A connect attempt that failed before its first arm owes no
            // release: Core start and protected DNS both follow that arm. Its
            // helper usually just failed preparation, so the explicit-release
            // repair would raise an administrator prompt nobody asked for, and
            // a failed repair would publish "traffic stays protected" over a
            // host PF never held. This runs after the queue drained the
            // cancelled attempt, so an arm that completed while it was being
            // cancelled still gets the full release.
            let unarmedFailureCleanup = afterUnarmedConnectFailure
                && !KillSwitchService.isArmed
            if releaseKillSwitch, !unarmedFailureCleanup {
                do {
                    // A helper that rejects this GUI will also reject core stop,
                    // DNS restoration, and disarm; one on an older protocol
                    // answers, but its "restored" does not mean this build's
                    // DNS contract. Repair either once, while PF remains
                    // fail-closed, before attempting any release operation.
                    try await networkProtection.repairForRelease()
                } catch {
                    helperReadyForRelease = false
                    if case HelperIPCError.boundToAnotherUser(_) = error {
                        // Keep the message that names the owning account; an
                        // administrator prompt here would be refused.
                        transitionError = error.localizedDescription
                    } else {
                        transitionError = String(
                            localized: "Tono's network helper needs repair before protection can be released, so your traffic stays protected. Choose Restore internet again and approve the administrator prompt. If repair keeps failing, the Support page has a recovery command. \(error.localizedDescription)"
                        )
                    }
                    LocalTrafficAudit.shared.recordEvent(
                        "helper_release_repair_failed",
                        details: ["error": error.localizedDescription]
                    )
                    await MainActor.run {
                        self?.noteProtectionLoss(NetworkLossReport.killSwitchStuck)
                    }
                }
            }

            await MainActor.run {
                self?.disconnectionStage = .stoppingTunnel
            }
            let stopped = helperReadyForRelease
                ? (shouldStopCore ? await networkProtection.stopCore(coreRuntime) : true)
                : false
            let coreStillRunning: Bool
            var coreVerifiedStillRunning = false
            if helperReadyForRelease && shouldStopCore {
                let status = await networkProtection.coreStatus()
                coreStillRunning = status.running || !status.verified
                coreVerifiedStillRunning = status.verified && status.running
            } else {
                coreStillRunning = false
            }
            // A failed identity repair aborts the privileged release sequence.
            // Do not infer "stopped" from an unauthorized status endpoint.
            let coreStopped = helperReadyForRelease
                && (stopped || !coreStillRunning)
            if coreStopped {
                RuntimeCleanup.clearCoreStarted()
            }

            var protectedDNSRestored = !releaseKillSwitch
            var dnsRestoreFailure: String?
            if releaseKillSwitch {
                await MainActor.run {
                    self?.disconnectionStage = .restoringDNS
                }
                if helperReadyForRelease {
                    do {
                        _ = try await networkProtection.restoreDNS()
                        protectedDNSRestored = true
                    } catch {
                        // A first-run user may cancel the administrator prompt
                        // before any helper, PF rule, core, or DNS snapshot exists.
                        // Only that provably pristine case can treat an absent
                        // helper as "nothing to restore."
                        protectedDNSRestored = !runtimeMayOwnNetwork
                        if !protectedDNSRestored {
                            dnsRestoreFailure = error.localizedDescription
                            transitionError =
                                "Protected DNS restore failed; Kill Switch remains active. \(error.localizedDescription)"
                        }
                    }
                }
            } else {
                await MainActor.run {
                    self?.disconnectionStage = .preservingProtection
                }
            }
            var transitionLeavesProtectionBlocked =
                !releaseKillSwitch || !coreStopped || !protectedDNSRestored
            if !coreStopped, transitionError == nil {
                // The stop failure only means "Kill Switch remains active"
                // while PF is actually armed. A first connect interrupted
                // before its stage-1 arm holds no PF rule; its teardown must
                // not tell that host the Kill Switch is holding it (R1-F2).
                transitionError = KillSwitchService.isArmed
                    ? "The protected core could not be stopped. Kill Switch remains active; retry disconnecting."
                    : "The protected core could not be stopped; retry disconnecting."
            }
            var systemProxyDisableFailed = false
            do {
                try await networkProtection.disableSystemProxy()
            } catch {
                systemProxyDisableFailed = true
                transitionError = String(
                    localized: "System proxy could not be turned off. Disable the proxy manually in System Settings > Network."
                )
            }

            if releaseKillSwitch {
                await MainActor.run {
                    self?.disconnectionStage = .restoringNetwork
                }
            }
            let disarming = releaseKillSwitch && coreStopped && protectedDNSRestored
            if helperReadyForRelease {
                do {
                    if disarming {
                        // Read the live queue choice after Core/DNS proof;
                        // Restore may have arrived while either IPC awaited.
                        let disposition = self?.connectionCoordinator
                            .resolvedReleaseDisposition(releaseDisposition) ?? releaseDisposition
                        switch disposition {
                        case .ordinaryQuit: try await networkProtection.releaseForQuit()
                        case .automatic: try await networkProtection.releaseAfterFailure()
                        case .explicit, .preserve: try await networkProtection.disarm()
                        }
                        transitionLeavesProtectionBlocked = false
                    } else {
                        try await networkProtection.restrictToBootstrap()
                        // `restrictToBootstrap` deliberately no-ops while PF
                        // is not armed, and that idle success is not held
                        // protection: a preserve teardown of a never-armed
                        // session must not publish Protected Offline over an
                        // open host (R1-F2). Every armed path keeps the
                        // claim, and an incomplete release stays fail-closed.
                        if !releaseKillSwitch, !KillSwitchService.isArmed {
                            if self?.strictRoutingSessionActive == true {
                                switch await networkProtection.refreshKillSwitchStatus() {
                                case .confirmed(requiresProtectionRecovery: false):
                                    transitionLeavesProtectionBlocked = false
                                case .confirmed(requiresProtectionRecovery: true):
                                    KillSwitchService.isArmed = true
                                    transitionLeavesProtectionBlocked = true
                                case .unavailable, .rejected:
                                    transitionLeavesProtectionBlocked = true
                                }
                            } else {
                                transitionLeavesProtectionBlocked = false
                            }
                        } else {
                            transitionLeavesProtectionBlocked = true
                        }
                    }
                } catch {
                    // The helper flushes PF before it deletes its persisted
                    // state, and a reply can be lost after a complete disarm.
                    // A disarm error alone does not prove the Kill Switch still
                    // holds this host, so read the helper back before claiming
                    // it does. Only a confirmed release publishes an open host.
                    if disarming,
                       await networkProtection.refreshKillSwitchStatus()
                        == .confirmed(requiresProtectionRecovery: false) {
                        KillSwitchService.isArmed = false
                        transitionLeavesProtectionBlocked = false
                        LocalTrafficAudit.shared.recordEvent(
                            "killswitch_disarm_error_released",
                            details: ["error": error.localizedDescription]
                        )
                    } else {
                        transitionLeavesProtectionBlocked = true
                        transitionError = String(localized: "Kill switch transition failed: \(error.localizedDescription)")
                    }
                }
            } else {
                transitionLeavesProtectionBlocked = true
            }
            if unarmedFailureCleanup, !KillSwitchService.isArmed {
                let strictSessionHeld: Bool
                if AppProfile.defaults.bool(forKey: "strictRoutingSessionIntent")
                    || self?.strictRoutingSessionActive == true {
                    switch await networkProtection.refreshKillSwitchStatus() {
                    case .confirmed(requiresProtectionRecovery: false):
                        strictSessionHeld = false
                    case .confirmed(requiresProtectionRecovery: true):
                        KillSwitchService.isArmed = true
                        strictSessionHeld = true
                    case .unavailable, .rejected:
                        strictSessionHeld = true
                    }
                } else {
                    strictSessionHeld = false
                }
                if strictSessionHeld {
                    transitionLeavesProtectionBlocked = true
                } else {
                    // The helper steps above are best-effort cleanup here. No Kill
                    // Switch holds this host, so do not publish Protected Offline,
                    // and keep the connect failure the user needs instead of a
                    // teardown message about a runtime this attempt never started.
                    // A failed DNS restore is real, though: an earlier session's
                    // loopback DNS may still be applied with no PF behind it.
                    transitionLeavesProtectionBlocked = false
                    var cleanupErrors: [String] = []
                    if systemProxyDisableFailed {
                        cleanupErrors.append(String(
                            localized: "System proxy could not be turned off. Disable the proxy manually in System Settings > Network."
                        ))
                    }
                    if coreVerifiedStillRunning {
                        cleanupErrors.append("The protected core could not be stopped; retry disconnecting.")
                    }
                    if let dnsRestoreFailure {
                        cleanupErrors.append(
                            "Protected DNS restore failed, so this Mac may be unable to resolve names. The Support page has a recovery command. \(dnsRestoreFailure)"
                        )
                    }
                    transitionError = cleanupErrors.isEmpty ? nil : cleanupErrors.joined(separator: " ")
                }
            }

            var selectiveRecoveryPending: Bool?
            if disarming, !transitionLeavesProtectionBlocked,
               ordinaryQuit || self?.selectiveAIRecoveryPending == true {
                selectiveRecoveryPending = try? await networkProtection.selectiveAIRecoveryPending()
            }
            await MainActor.run {
                guard let self else { return }
                self.connectionCoordinator.completeDisconnect(
                    requestID,
                    releaseUnconfirmed: releaseKillSwitch && transitionLeavesProtectionBlocked
                ) {
                    self.isProtectionBlocked = transitionLeavesProtectionBlocked
                    if let selectiveRecoveryPending {
                        self.selectiveAIRecoveryPending = selectiveRecoveryPending
                    }
                    if releaseKillSwitch, !transitionLeavesProtectionBlocked {
                        AppProfile.defaults.removeObject(forKey: "strictRoutingSessionIntent")
                        if releaseDisposition == .explicit || self.strictRoutingSessionActive == false {
                            self.coreRuntime.retireRoutingMode()
                            self.coreRuntime.clearRememberedInstalledFakeIP()
                            StrictSessionPersistence.clear()
                        }
                        self.protectedDNSService = nil
                        self.recoveryCause = nil
                        RuntimeCleanup.clearConnectBootSession()
                        self.automaticResumeHeldAfterRestart = false
                    }
                    if let transitionError {
                        self.errorMessage = transitionError
                    } else if releaseKillSwitch, !transitionLeavesProtectionBlocked,
                              let notice = HelperManager.takeProtectedDNSRestoreNotice() {
                        // Released, but the user's saved DNS servers had no
                        // service left to go back to (X3-1): say so instead
                        // of a silent success.
                        self.errorMessage = notice
                    }
                    self.isDisconnecting = false
                    self.disconnectionStartedAt = nil
                    // A network change observed mid-disconnect was held
                    // pending (R1-F5); the teardown has settled, so clear
                    // the marker without kicking a reconnect.
                    self.consumePendingNetworkChange()
                }
            }
        }
    )
}

    /// Local update gates can outlive a retired transaction. Only a fresh
    /// authenticated no-pending verdict permits ordinary Quit to retire them;
    /// an unreadable or actually pending update keeps its existing owner.
    func disconnectForOrdinaryQuit() async {
        let generation = connectionCoordinator.protectionOperationGeneration
        guard let pending = try? await networkProtection.pendingNativeUpdate(),
              !Task.isCancelled,
              connectionCoordinator.protectionOperationGeneration == generation,
              !pending else { return }
        nativeUpdatePending = false
        RuntimeCleanup.nativeUpdatePending = false
        RuntimeCleanup.nativeUpdateBlocksConnect = false
        await disconnectAndWait(releaseKillSwitch: true, ordinaryQuit: true)
    }

    func disconnectAndWait(releaseKillSwitch: Bool = false, ordinaryQuit: Bool = false) async {
        disconnect(releaseKillSwitch: releaseKillSwitch, ordinaryQuit: ordinaryQuit)
        // A joined Restore may follow the automatic release as a second task.
        while releaseKillSwitch, let task = nativeUpdateDisconnectTask { await task.value }
        await self.connectionCoordinator.finishPendingDisconnect()
    }

    func finishPendingDisconnect() async {
        await self.connectionCoordinator.finishPendingDisconnect()
    }

    func onCoreStarted(api: CoreControllerClient, domesticOnly: Bool = false) async -> Bool {
        guard isConnecting, !Task.isCancelled else { return false }
        let generation = connectionCoordinator.protectionOperationGeneration
        // Disconnect and the native-update suspend both bump the generation
        // and cancel this task, but neither can interrupt a helper IPC.
        let attemptIsCurrent = {
            !Task.isCancelled && self.isConnecting
                && self.connectionCoordinator.protectionOperationGeneration == generation
        }
        coreController = api
        proxyService.setAPI(api)

        // Auto-enable system proxy (skip for TUN mode — TUN handles routing itself)
        var proxyFailed = false
        if !config.tunEnabled {
            do {
                try await PrivilegedRuntimeCoordinator.shared.enableSystemProxy(
                    httpPort: config.mixedPort,
                    socksPort: config.mixedPort
                )
                startProxyGuard()
            } catch {
                errorMessage = String(localized: "System proxy failed: \(error.localizedDescription). Core is running but traffic is NOT proxied.")
                proxyFailed = true
            }
        }

        // Disconnect waits for this task before disabling the system proxy and
        // stopping Mihomo. If cancellation arrived during proxy setup, do not
        // resurrect the UI as connected while that teardown is queued.
        guard isConnecting, !Task.isCancelled else { return false }
        isConnected = true
        unarmedReconnectAttempt = 0
        let capturedUplink = NetworkUplinkSnapshot.current()
        lastUplinkSnapshot = capturedUplink.isConcrete ? capturedUplink : nil
        isProtectionBlocked = false
        selectiveAIRecoveryPending = false
        isRecoveringProtectedConnection = false
        isProxyDegraded = proxyFailed || domesticOnly
        if domesticOnly { errorMessage = Self.domesticOnlyNotice }
        healthCounters = ProtectedHealthCounters()
        // The exit delay measured on the way in, so the customer timeline can
        // say how far away this node was at the moment it connected.
        let activeName = proxyService.activeNodeName ?? activeNode?.name
        let exitDelayMs = proxyService.lastExitSample.flatMap { sample in
            sample.node == activeName && sample.ms > 0 ? sample.ms : nil
        }
        ConnectionTelemetryBuffer.shared.record(
            "connectOk",
            stage: ConnectionStage.verifyingTraffic.rawValue,
            delayMs: exitDelayMs,
            node: selectedExitNode()?.name,
            generation: Int(self.connectionCoordinator.protectionOperationGeneration),
            transport: selectedExitNode()?.catalogTransport
        )
        do {
            if let pending = try await nativeUpdateResume.pending(), pending.pending {
                // The status query blocks until the helper answers. An attempt
                // retired meanwhile must not commit the update: the user's
                // Disconnect is still waiting for this task, and the helper
                // would then refuse that update Disconnect as committed.
                guard attemptIsCurrent() else { return false }
                try await nativeUpdateResume.commit()
                RuntimeCleanup.nativeUpdatePending = false
                ConnectionTelemetryBuffer.shared.record(
                    "updateResumeOk",
                    generation: Int(self.connectionCoordinator.protectionOperationGeneration),
                    updateResume: true
                )
            }
        } catch {
            guard attemptIsCurrent() else { return false }
            // A healthy App connection is not privileged update commit proof.
            updateIncomplete = true
            errorMessage = error.localizedDescription
            ConnectionTelemetryBuffer.shared.record(
                "updateResumeFailed",
                stage: "nativeUpdateRecovery",
                generation: Int(self.connectionCoordinator.protectionOperationGeneration),
                code: ProtectedFailureCode.updateRecoveryFailed.rawValue,
                updateResume: true
            )
        }
        // Nor may a retired attempt register monitors no teardown waits for.
        guard attemptIsCurrent() else { return false }
        if effectiveRoutingMode != "ai-home", effectiveRoutingMode != "three-tier" {
            scheduleBackgroundOptionalPolicy()
        }
        startCoreMonitor()
        if managedCatalogReloadPending {
            applyManagedCatalogToRuntime()
        }
        let port = config.externalController.split(separator: ":").last.flatMap { Int($0) } ?? 9090

        // Start WebSocket streams
        trafficFeedLive = false
        connectionsFeedLive = false
        let ws = CoreWebSocket(port: port, secret: config.secret)
        webSocket = ws

        ws.onTraffic = { [weak self] traffic in
            guard let self else { return }
            var stats = self.trafficStats
            stats.uploadSpeed = traffic.up
            stats.downloadSpeed = traffic.down
            self.trafficStats = stats
            self.trafficFeedLive = true
        }

        ws.onConnections = { [weak self] response in
            guard let self else { return }
            self.connectionsFeedLive = true
            if let apiConnections = response.connections {
                LocalTrafficAudit.shared.recordConnections(
                    apiConnections,
                    protection: self.trafficAuditProtectionSnapshot(),
                    residentialContext: self.residentialRouteAuditContext
                )
                // Refresh scheduling depends on this, so it must not be gated on
                // a window being visible: the rest of this handler only feeds
                // the Activity list, but pin refreshes have to make the same
                // decision whether or not anyone is looking at that page.
                self.recordLongLivedRouteActivity(apiConnections)
                // Above the visibility guard deliberately: totals that only
                // advance while someone is looking at Activity would depend on
                // where the user navigated, which is worse than showing none.
                self.appTrafficLedger.ingest(apiConnections)
            }
            // Keep the Activity snapshot even when that page is not visible.
            // Gating it made the first paint a lie ("no connections") until the
            // next 2.5s websocket frame. Mapping 2k rows is cheaper than the
            // old 50-card VStack that this used to protect.
            let visibleConnections = self.updateConnections(from: response)
            var stats = self.trafficStats
            stats.totalUpload = response.uploadTotal
            stats.totalDownload = response.downloadTotal
            // Count what the list actually shows. Counting the raw array made
            // the headline include the loopback DNS rows the list hides, so it
            // read "104 active" above a list of forty.
            stats.activeConnections = visibleConnections
            self.trafficStats = stats
        }

        ws.onLogs = { [weak self] entries in
            LocalTrafficAudit.shared.recordCoreLogs(entries)
            let logsEnabled = AppProfile.defaults.object(forKey: SettingsKey.logsEnabled) as? Bool ?? true
            // Buffer regardless of the visible page. Dropping frames while
            // Logs was off-screen meant a user who connected, browsed, then
            // opened Logs was told "0 records" about a session full of traffic.
            guard logsEnabled, let self else { return }

            let now = Date()
            self.logEntries.append(contentsOf: entries.map {
                LogEntry(level: $0.level, message: $0.message, timestamp: now)
            })
            // Keep last 500 logs
            if self.logEntries.count > 500 {
                self.logEntries.removeFirst(self.logEntries.count - 500)
            }
        }

        ws.onStreamStalled = { [weak self] stream in
            LocalTrafficAudit.shared.recordEvent(
                "audit_observer_stream_stalled",
                details: [
                    "stream": stream,
                    "protection_impact": "none",
                ]
            )
            guard let self else { return }
            if stream == "traffic" { self.trafficFeedLive = false }
            if stream == "connections" { self.connectionsFeedLive = false }
        }
        ws.onStreamRecovered = { [weak self] stream in
            LocalTrafficAudit.shared.recordEvent(
                "audit_observer_stream_recovered",
                details: [
                    "stream": stream,
                    "protection_impact": "none",
                ]
            )
            guard let self else { return }
            if stream == "traffic" { self.trafficFeedLive = true }
            if stream == "connections" { self.connectionsFeedLive = true }
        }

        updateLiveStreamSubscriptions()

        // The generated Tono-Exit group's `now` value is authoritative. Avoid a
        // redundant PF reload + health probe immediately after a successful
        // start; that old round trip made the UI appear connected and then hang.
        networkInfoTask?.cancel()
        networkInfoTask = Task { [weak self] in
            guard let self else { return }
            await self.proxyService.refresh()
            await MainActor.run {
                if let selected = self.proxyService.activeNodeName,
                   self.applyProxySelection(selected) {
                    self.proxyService.activeGroupName = ConfigPipeline.exitGroupName
                    self.persistProxySelection(selected)
                } else {
                    self.restoreProxySelection(persistFallback: true)
                }
            }
            try? await Task.sleep(for: .milliseconds(1_500))
            guard !Task.isCancelled, self.isConnected else { return }
            if let selected = self.proxyService.activeNodeName {
                _ = await self.proxyService.testLatency(name: selected)
            }
            guard !Task.isCancelled, self.isConnected else { return }
            await self.fetchNetworkInfo()
        }
        Task { await fetchActiveRules() }
        startLatencyTestTimer()

        // Legacy subscription networking is available only in the explicitly
        // isolated developer profile. Production server state comes solely
        // from the authenticated managed catalog.
        let failedSubs = AppProfile.isDev
            ? subscriptions.filter { $0.nodeCount == 0 && $0.isEnabled }
            : []
        if !failedSubs.isEmpty, isOwnedTonoMode {
            Task {
                try? await Task.sleep(for: .seconds(2))
                try? await updateAllSubscriptions()
            }
        }

        // A network change observed mid-connect was held pending (R1-F5); the
        // baseline captured above is what the reconciliation compares against,
        // so consume it now. The reconciliation's own debounce waits out this
        // connect's epilogue clearing `isConnecting`.
        consumePendingNetworkChange()
        return true
    }

    /// Controller streams are observation only, never part of TUN/PF safety.
    /// UI-only streams stop with their page. The optional local audit keeps
    /// only its low-frequency connection and route evidence streams alive.
    func updateLiveStreamSubscriptions() {
        guard isConnected, let webSocket else { return }

        // Module 6: Screen lock powers down foreground UI traffic charts to save energy,
        // without touching connectivity health checks, helper monitoring, or pin refresh.
        if isMainWindowVisible && !isScreenLocked,
           selectedPage == .dashboard || selectedPage == .activity {
            webSocket.startTrafficStream()
        } else {
            webSocket.stopTrafficStream()
            trafficStats.uploadSpeed = 0
            trafficStats.downloadSpeed = 0
            // Leaving the dashboard used to keep `trafficFeedLive` true with
            // zeroed rates, so coming back showed "Connected" next to 0 B/s.
            trafficFeedLive = false
        }

        let localAuditEnabled = LocalTrafficAudit.isEnabled
        let claudeTrafficResearchEnabled =
            LocalTrafficAudit.isClaudeTrafficResearchEnabled
        let appRoutingResearchEnabled = AppRoutingResearch.isCollectionActive
        // Pin-refresh scheduling reads this stream, so it has to run for the
        // whole connected session. Gating it on the audit toggle alone meant a
        // user who turned the audit log off — the obvious choice in a privacy
        // product — silently lost every pin refresh, which is the exact
        // stranding this refresher exists to prevent.
        if isConnected || localAuditEnabled || claudeTrafficResearchEnabled
            || appRoutingResearchEnabled
            || (isMainWindowVisible && selectedPage == .activity) {
            webSocket.startConnectionsStream(intervalMilliseconds: 2_500)
        } else {
            webSocket.stopConnectionsStream()
        }

        let logsEnabled =
            AppProfile.defaults.object(forKey: SettingsKey.logsEnabled) as? Bool
                ?? true
        let uiLogsRequested = isMainWindowVisible && !isScreenLocked && selectedPage == .logs && logsEnabled
        if localAuditEnabled || claudeTrafficResearchEnabled || uiLogsRequested {
            webSocket.startLogsStream(level: logLevel)
        } else {
            webSocket.stopLogsStream()
        }
    }

    /// Consecutive health failures before a dead TUN data plane earns one
    /// in-place PF re-arm, and before the ladder ends in the same restart the
    /// unreachable-core code performs. After a first failure the monitor probes
    /// every two seconds and a failed probe takes up to about six, so these are
    /// at most about 25 and 50 seconds.
    private static let tunRouteRearmAfterFailures = 3
    private static let tunRouteEscalateAfterFailures = 6

    /// How long the exit must stay unreachable before the monitor tears the
    /// session down (decision 143). The teardown stops the core, which cuts
    /// every open connection, DIRECT ones included, so a shorter blip must not
    /// cost that. PF keeps blocking the protected scope meanwhile, which is why
    /// the wait is bounded.
    static let exitUnreachableHoldSeconds: TimeInterval = 30

    /// Consecutive ticks the owned TUN must stay absent before the monitor
    /// fails closed on it. Runtime replacements (node switch, config reload,
    /// post-connect background policy) restart sing-box through helper
    /// /core/sync and rebuild the interface in well under one tick interval,
    /// so a single missing sighting is not proof the data plane died. A
    /// genuinely dead TUN still fails closed — the verdict waits one
    /// confirmation tick, it is never skipped.
    private static let tunMissingVerdictTicks = 2

    /// Forgive earlier repairs after about 30 minutes of healthy one-minute audits.
    private static let protectionRepairForgivenessAudits = 30

    /// Mutable state the core monitor carries across ticks. Production holds
    /// one instance inside the monitor task; tests hold one to drive
    /// `runCoreMonitorTick(state:)` directly.
    struct CoreMonitorState {
        var healthCycle = 0
        var consecutiveHealthFailures = 0 {
            didSet { if consecutiveHealthFailures == 0 { exitUnreachableSince = nil } }
        }
        /// Uptime of the first `CORE_EXIT_UNREACHABLE` in the current streak.
        /// Any other verdict ends the streak: it saw the exit answer, or the
        /// Mac itself was offline.
        var exitUnreachableSince: TimeInterval?
        var consecutiveHealthyProtectionAudits = 0
        var tunRouteRearmAttempts = 0
        /// Re-arms taken since this monitor started (one connect attempt).
        /// Unlike `tunRouteRearmAttempts` a healthy cycle does not reset it.
        var tunRouteRearmsThisAttempt = 0
        /// Consecutive ticks that observed the owned TUN absent. Any tick that
        /// sees the interface resets it.
        var consecutiveMissingTUNTicks = 0
    }

    /// Whether the monitor loop should keep ticking after one iteration.
    /// `.stopMonitoring` mirrors the old in-loop `return`: the session is
    /// gone, or a verdict has torn it down.
    enum CoreMonitorTickOutcome {
        case continueMonitoring
        case stopMonitoring
    }

    /// Keep the root-owned Mihomo/TUN path alive while the signed-in sidecar is
    /// healthy. Loss of Mihomo removes its exact utun; detecting that interface
    /// avoids a synchronous helper IPC call on the UI actor. Recovery fails
    /// closed first, then retries the same selected exit.
    private func startCoreMonitor() {
        self.connectionCoordinator.coreMonitorTask?.cancel()
        self.connectionCoordinator.coreMonitorTask = Task { [weak self] in
            var state = CoreMonitorState()
            while !Task.isCancelled {
                let intervalSeconds = state.consecutiveHealthFailures > 0 ? 2 : 5
                try? await Task.sleep(for: .seconds(intervalSeconds))
                guard let self, !Task.isCancelled, self.isConnected else { return }
                if await self.runCoreMonitorTick(state: &state) == .stopMonitoring {
                    return
                }
            }
        }
    }

    /// True when `message` is the recovery line or the classified failure this
    /// monitor is still showing. Other notices, including a rejected catalog
    /// update, are not owned here.
    private func healthMonitorOwns(_ message: String?) -> Bool {
        guard let message else { return false }
        if message == Self.domesticOnlyNotice { return true }
        if message == String(localized: "Recovering protected connection…") {
            return true
        }
        return message == lastClassifiedFailure?.userMessage
    }

    /// One iteration of the core monitor. Extracted from the loop above so the
    /// owned-TUN verdict is drivable in tests through the `tunInterfaceExists`
    /// seam; the loop itself only owns sleeping and exit. Every `continue` the
    /// loop used to execute is a `.continueMonitoring` return here, and every
    /// `return` a `.stopMonitoring`.
    func runCoreMonitorTick(
        state: inout CoreMonitorState,
        // Does not advance while the Mac sleeps, so a sleep is not an outage.
        uptime: @MainActor () -> TimeInterval = { ProcessInfo.processInfo.systemUptime },
        domesticProbe: @escaping @MainActor () async -> Bool = {
            let result = await ProtectedConnectivityVerifier.probe(
                origin: ProtectedProbeOrigin(
                    label: "Domestic", url: "https://www.12306.cn/", expectedStatus: 200
                ),
                timeoutSeconds: 6, proxyPort: nil
            )
            return result.succeeded
        }
    ) async -> CoreMonitorTickOutcome {
        if self.config.tunEnabled {
            let tunExists = self.tunInterfaceExists(ConfigPipeline.tonoTunInterface)
            if tunExists {
                state.consecutiveMissingTUNTicks = 0
            } else {
                state.consecutiveMissingTUNTicks += 1
                // Node switches, config reloads and the post-connect background
                // policy replacement all restart sing-box through helper
                // /core/sync: the old process is terminated, a new one starts
                // and recreates the owned utun, and PF stays armed across the
                // whole window. The reassert and probe branches below already
                // refuse to race those same tasks; the verdict must hold too,
                // or every replacement landing on a tick is misread as a dead
                // TUN and tears down a healthy session.
                guard self.switchingNodeId == nil,
                      self.connectionCoordinator.configReloadTask == nil else {
                    // Replacement ticks must not count toward a later missing-TUN verdict.
                    state.consecutiveMissingTUNTicks = 0
                    return .continueMonitoring
                }
                // A replacement that just finished can still leave the new
                // process a fraction of a second from recreating the
                // interface, so one missing sighting without a task in flight
                // is not a verdict either. Require the absence to persist
                // across consecutive ticks; a real TUN death disconnects on
                // the next one.
                guard state.consecutiveMissingTUNTicks >= Self.tunMissingVerdictTicks else {
                    return .continueMonitoring
                }
                // Exhausted tunnel loss. Fail open unless a strict kill switch
                // was explicitly enabled. ExitHeal only picks the next dial.
                // A pending native update keeps its barrier: this monitor must
                // not take the Restore-internet release.
                await self.applyExhaustedArmedFailure(
                    message: String(localized: "The connection didn't complete. Support code TONO_CONNECT_TUN."),
                    resumeWhenReachable: true,
                    exhaustedTunnelLoss: true
                )
                return .stopMonitoring
            }
            state.healthCycle += 1
            // Network and DNS changes arrive through SCDynamicStore.
            // Keep a roughly once-per-minute command-based audit only as a
            // fallback for missed notifications (12 cycles * 5s = 60s).
            if state.healthCycle.isMultiple(of: 12),
               let service = self.protectedDNSService {
                // Both probes queue behind the release sequence on the
                // one privileged actor, so a user who taps Restore
                // internet inside this window has their DNS restored
                // *before* these resume. Without re-checking, the stale
                // verdict then re-armed protection and blamed "Protected
                // DNS stopped" — an explicit release silently undone.
                // Cancelling self.connectionCoordinator.coreMonitorTask cannot help: a task
                // suspended on an actor call still resumes.
                let observedGeneration = self.connectionCoordinator.protectionOperationGeneration
                let uplink = await self.protectionAudits.uplinkSnapshot()
                guard !Task.isCancelled, self.isConnected,
                  self.connectionCoordinator.protectionOperationGeneration == observedGeneration
                else { return .stopMonitoring }
                switch NetworkUplinkSnapshot.classify(
                    from: self.lastUplinkSnapshot,
                    to: uplink,
                    protectedService: service
                ) {
                case .moved:
                    self.noteProtectionLoss(NetworkLossReport.networkLoss)
                    self.recoveryCause = .networkChange
                    self.disconnect(releaseKillSwitch: false)
                    self.errorMessage = String(
                        localized: "The active network changed; Kill Switch is blocking traffic while Tono protects the new connection."
                    )
                    self.scheduleProtectedReconnect()
                    return .stopMonitoring
                case .stay, .adopt:
                    if self.lastUplinkSnapshot != uplink {
                        self.lastUplinkSnapshot = uplink
                    }
                case .inconclusive:
                    break
                }
                let dnsIntegrity =
                    await self.protectedDNSIntegrityConfirmingBroken(service: service)
                guard !Task.isCancelled, self.isConnected,
                  self.connectionCoordinator.protectionOperationGeneration == observedGeneration
                else { return .stopMonitoring }
                switch dnsIntegrity {
                case .unverifiable:
                    // Withholds only the DNS verdict. The PF health check
                    // below runs on this same cadence and must not be skipped
                    // with it, or a supervisor repair that dropped this
                    // session's direct permits goes unnoticed while the UI
                    // shows Connected.
                    break
                case .supplementalConflict(let resolvers):
                    self.holdProtectedDNSSupplementalConflict(resolvers)
                    return .stopMonitoring
                case .broken:
                    if self.pauseIfProtectedDNSKeepsFailing() { return .stopMonitoring }
                    await self.applyExhaustedArmedFailure(
                        message: String(localized: "Protected DNS stopped. Tono released the filter and will reconnect only after a proof."),
                        resumeWhenReachable: true
                    )
                    return .stopMonitoring
                case .intact:
                    self.consecutiveProtectedDNSBrokenAudits = 0
                }
            }
        }

        guard self.isOwnedTonoMode else { return .continueMonitoring }
        if !self.config.tunEnabled { state.healthCycle += 1 }
        // The helper supervises PF and reinstalls it when another program
        // stops PF or reloads the main ruleset without the Tono anchor. PF was
        // not filtering until then, and the reinstall comes from persisted
        // state without this session's direct exceptions. Release the
        // original network and count the repair. The third one pauses
        // automatic retries. The endpoint is read-only;
        // /killswitch/status would heal instead.
        // Skipped while a node switch or reload re-arms, which clears it.
        if state.healthCycle.isMultiple(of: 12), KillSwitchService.isArmed,
           self.switchingNodeId == nil,
           self.connectionCoordinator.configReloadTask == nil {
            let observedGeneration = self.connectionCoordinator.protectionOperationGeneration
            let health = await self.protectionAudits.killSwitchHealth()
            guard !Task.isCancelled, self.isConnected,
                  self.connectionCoordinator.protectionOperationGeneration == observedGeneration
            else { return .stopMonitoring }
            if let health, health.wanted, health.live, !health.repairedSinceArm {
                state.consecutiveHealthyProtectionAudits += 1
                if state.consecutiveHealthyProtectionAudits >= Self.protectionRepairForgivenessAudits {
                    self.consecutiveProtectionRepairCount = 0
                }
            } else {
                state.consecutiveHealthyProtectionAudits = 0
            }
            if let health, health.wanted, health.repairedSinceArm || !health.live {
                LocalTrafficAudit.shared.recordEvent(
                    "killswitch_supervisor_repaired",
                    details: [
                        "live": String(health.live),
                        "repaired": String(health.repairedSinceArm),
                    ]
                )
                self.consecutiveProtectionRepairCount += 1
                let repairs = self.consecutiveProtectionRepairCount
                let paused = repairs >= 3
                await self.applyExhaustedArmedFailure(
                    message: paused
                        ? String(localized: "Another program keeps replacing Tono's network protection. The original network is back. Quit the other VPN or firewall, then connect again.")
                        : String(localized: "Network protection was interrupted by another program. The original network is back while Tono looks for a reachable exit."),
                    resumeWhenReachable: !paused
                )
                // The release clears session history, including this counter.
                // The streak is what stops the third automatic attempt, so
                // put it back. A later, different release may still clear it.
                self.consecutiveProtectionRepairCount = repairs
                if paused {
                    self.protectedReconnectPausedForUserAction = true
                    self.protectedReconnectPauseLiftsOnNetworkChange = false
                    self.connectionCoordinator.unarmedReconnectTask?.cancel()
                    self.connectionCoordinator.unarmedReconnectTask = nil
                    self.connectionCoordinator.unarmedReconnectOwner = nil
                }
                return .stopMonitoring
            } else if let health, !health.wanted, !health.live, KillSwitchService.isArmed {
                // The helper failed open under this session: a re-arm it
                // could not commit released the block and deleted its
                // intent, so PF is gone while the tunnel still carries the
                // session. Do not tear that session down over a barrier that
                // no longer exists. Drop the stale armed latch — the UI and
                // every failure path read it as "PF holds this host" — and
                // let the reassert below re-arm in place. A nil health is a
                // helper that did not answer; that says nothing and keeps
                // today's behaviour.
                LocalTrafficAudit.shared.recordEvent("killswitch_released_under_session")
                KillSwitchService.isArmed = false
                KillSwitchService.needsSessionExceptionReassert = true
            }
        }
        // Browser preferences can change after connect. Recheck on the
        // same one-minute cadence as protected system DNS so a newly
        // enabled explicit DoH mode cannot leave a residential claim
        // active for the rest of a long-running session.
        if state.healthCycle.isMultiple(of: 6), self.isClaudeHomeConfigured {
            let observedGeneration = self.connectionCoordinator.protectionOperationGeneration
            let browserDNS = await self.scanBrowserProtectedDNS()
            guard !Task.isCancelled, self.isConnected,
                  self.connectionCoordinator.protectionOperationGeneration == observedGeneration
            else { return .stopMonitoring }
            self.recordBrowserDNSPreflight(browserDNS)
            guard browserDNS.outcome == .clear else {
                self.lastClassifiedFailure = ProtectedConnectivity.failure(
                    .protectedDnsNotReady,
                    stage: "health",
                    attempt: state.healthCycle,
                    generation: observedGeneration,
                    detail: browserDNS.diagnosticDetail
                )
                if self.strictRoutingSessionActive {
                    self.protectedReconnectPausedForUserAction = true
                    self.protectedReconnectPauseLiftsOnNetworkChange = false
                    self.connectionCoordinator.cancelReconnectTasks()
                    self.isProtectedReconnectScheduled = false
                    self.protectedReconnectNextAttemptAt = nil
                    self.disconnect(releaseKillSwitch: false)
                    self.isProtectionBlocked = true
                    self.errorMessage = browserDNS.failureMessage + " "
                        + String(localized: "Strict mode is still blocking traffic. Click Restore internet to resume normal internet access.")
                } else {
                    // No reconnect is scheduled here — only the user can change
                    // the browser setting — so a preserve teardown left the host
                    // offline: core stopped, PF held bootstrap-only, system DNS
                    // still pointed at the dead resolver, until the helper's
                    // core-down watchdog released PF about 30 s later. macOS has
                    // no strict kill switch to hold; take that same open end
                    // state without the offline window.
                    self.disconnect(releaseKillSwitch: true, automaticFailureRelease: true)
                    self.errorMessage = browserDNS.failureMessage
                }
                return .stopMonitoring
            }
        }
        // A catalog held back for an in-flight stream has to be
        // retried from somewhere, or the deferral becomes a discard.
        if self.managedCatalogReloadPending {
            self.applyManagedCatalogToRuntime()
        }
        // A helper self-heal reinstalls PF from persisted state, which
        // deliberately omits this session's direct exceptions — Mihomo
        // keeps routing WeChat direct while PF silently drops it.
        // Re-arm with the live session's endpoints as soon as the
        // helper reports a heal.
        // Never race a node switch or config reload: both arm PF with
        // transaction-specific endpoint unions this reassert would
        // clobber. The flag stays set and retries next cycle.
        if KillSwitchService.needsSessionExceptionReassert,
           self.switchingNodeId == nil,
           self.connectionCoordinator.configReloadTask == nil {
            LocalTrafficAudit.shared.recordEvent(
                "killswitch_heal_reassert",
                details: [
                    "session_endpoints": String(
                        self.activeDirectPolicy?.sessionEndpoints.count ?? 0
                    ),
                ]
            )
            do {
                try await PrivilegedRuntimeCoordinator.shared.armKillSwitch(
                    apiHosts: [],
                    tunnelInterfaces: [ConfigPipeline.tonoTunInterface],
                    proxyEndpoints: self.currentProxyEndpoints(),
                    sessionDirectEndpoints:
                        self.activeDirectPolicy?.sessionEndpoints ?? [],
                    sessionDirectTCPAddresses:
                        self.activeDirectPolicy?.tcpDirectAddresses ?? [],
                    tailscaleBootstrapEnabled:
                        AppProfile.homeExitEnabled && self.tonoTransport != nil,
                    helperPrepared: true,
                    reviewedBundleDirect:
                        self.activeDirectPolicy?.requiresAddressFreeDirectPermit == true
                )
                // Only a successful re-arm may consume the intent: a
                // busy helper or a generation-guard rejection must
                // leave the flag set so the next tick retries instead
                // of silently black-holing session direct traffic.
                KillSwitchService.needsSessionExceptionReassert = false
            } catch {
                LocalTrafficAudit.shared.recordEvent(
                    "killswitch_heal_reassert_failed",
                    details: ["error": error.localizedDescription]
                )
            }
        }
        self.convergeLocalNetworkDevices()
        // This refresh existed because pins were the only thing routing
        // these hosts direct, so a rotated CDN answer stranded the flow
        // on a stale /32. Pins are no longer that load-bearing: the
        // reviewed bundle routes direct by process path, and the web
        // hosts route direct by domain suffix with China DoH behind
        // them.
        //
        // What the refresh does still cost is exact and measured. It
        // rewrites the runtime config, and `api.reloadConfig` tears
        // down every connection in the session — timed here at 21m26s
        // after connect, with all 20 health probes then timing out and
        // zero targets reachable directly. That is the customer-facing
        // "Connection closed mid-response" in AI tools and long
        // downloads, and it recurred for as long as a session stayed
        // up. So a pin that a policy suffix covers on the same ports is
        // not in the runtime at all (`staticWebDomainPins`): the suffix
        // rule dials the current address and nothing needs refreshing.
        //
        // A pin no suffix covers still decides its dial, with a stale one
        // stranding the host until reconnect (MAC-WEB-PINS-SUFFIX-STALE),
        // so the refresh stays for it, through the same deferral policy
        // that spares in-flight streams. The same predicate the decision
        // uses, so the schedule and the decision cannot drift apart into a
        // refresh that is scheduled and then always declined, or worse the
        // reverse.
        let pinsAreLoadBearing =
            self.activeDirectPolicy?.pinsAreLoadBearing ?? false
        if pinsAreLoadBearing, state.healthCycle.isMultiple(of: 30),
           self.effectiveRoutingMode != "ai-home",
           self.effectiveRoutingMode != "three-tier" {
            await self.refreshManagedDirectPins()
            guard !Task.isCancelled, self.isConnected else { return .stopMonitoring }
        }
        // Full external probes are recovery/liveness checks, not the
        // leak barrier. In healthy state, probe every 2 cycles (10s)
        // to maintain low overhead. In degraded state (consecutiveHealthFailures > 0),
        // probe immediately on every 2-second cycle for rapid 3-4s self-healing.
        let shouldProbeTraffic = state.consecutiveHealthFailures > 0 || state.healthCycle.isMultiple(of: 2)
        guard shouldProbeTraffic,
              self.switchingNodeId == nil,
              self.connectionCoordinator.configReloadTask == nil,
              let api = self.coreController
        else { return .continueMonitoring }

        let observedProtectionGeneration = connectionCoordinator.protectionOperationGeneration
        let observedRouteGeneration = connectionCoordinator.routeOperationGeneration
        let observedExit = self.selectedExitNode()
        let controllerTask = Task {
            await self.advisoryControllerExitProbe(
                api: api,
                selectedExit: observedExit
            )
        }
        let tun = await self.raceHealthTrafficProbes(
            6,
            self.lastSuccessfulProbeOrigin
        )
        let controller: ProbeCheck
        if case .won = tun {
            controllerTask.cancel()
            controller = .ok
        } else {
            controller = await controllerTask.value
        }
        guard !Task.isCancelled, self.isConnected else { return .stopMonitoring }
        guard self.connectionCoordinator.protectionOperationGeneration == observedProtectionGeneration,
              self.connectionCoordinator.routeOperationGeneration == observedRouteGeneration,
              self.switchingNodeId == nil,
              self.connectionCoordinator.configReloadTask == nil else {
            state.consecutiveHealthFailures = 0
            return .continueMonitoring
        }
        if case .won(let label) = tun {
            self.lastSuccessfulProbeOrigin = label
        }
        let decision = ProtectedConnectivity.classifyPostLock(
            controller: controller,
            tun: tun.tunCheck,
            networkOffline: PhysicalNetworkReachability.shared
                .isPhysicallyOffline,
            stage: "health",
            attempt: state.healthCycle,
            generation: observedProtectionGeneration
        )
        switch decision {
        case .connected(let advisory):
            state.consecutiveHealthFailures = 0
            state.tunRouteRearmAttempts = 0
            self.healthCounters.recordSuccess(
                controller: advisory == nil,
                dns: true,
                tun: true,
                core: true
            )
            if let advisory {
                self.healthCounters.recordFailure(
                    controller: true, dns: false, tun: false, core: false
                )
                ConnectionTelemetryBuffer.shared.record(
                    "controllerExitAdvisory",
                    reason: ProtectedFailureCode.probeOriginDegraded.rawValue,
                    error: advisory,
                    generation: Int(self.connectionCoordinator.protectionOperationGeneration)
                )
            }
            self.isProxyDegraded = advisory != nil
            self.isRecoveringProtectedConnection = false
            // The connection healed on its own. Clear the retry-loop message
            // this monitor posted. A catalog rejection or any other notice
            // shares errorMessage and must stay up.
            if advisory == nil, self.healthMonitorOwns(self.errorMessage) {
                self.errorMessage = nil
            }
            return .continueMonitoring
        case .retry(let failure):
            // A cloud failure is not evidence that the independent DIRECT leg
            // died. Require protected fake-IP DNS and certificate-checked TLS,
            // never controller/IPC success, before sparing this live Core.
            let domesticAlive = await self.proveIndependentDomesticPath(
                enabled: AppProfile.defaults.bool(forKey: "strictRoutingSessionIntent")
                    || self.coreRuntime.routingMode == "ai-home",
                probe: domesticProbe
            )
            guard !Task.isCancelled, self.isConnected else { return .stopMonitoring }
            guard self.connectionCoordinator.protectionOperationGeneration == observedProtectionGeneration,
                  self.connectionCoordinator.routeOperationGeneration == observedRouteGeneration,
                  self.switchingNodeId == nil,
                  self.connectionCoordinator.configReloadTask == nil else { return .continueMonitoring }
            if domesticAlive {
                self.lastClassifiedFailure = failure
                state.consecutiveHealthFailures = 0
                state.tunRouteRearmAttempts = 0
                self.isProxyDegraded = true
                self.isRecoveringProtectedConnection = false
                if self.errorMessage == nil || self.healthMonitorOwns(self.errorMessage) {
                    self.errorMessage = Self.domesticOnlyNotice
                }
                return .continueMonitoring
            }
            self.lastClassifiedFailure = failure
            let controllerFailed: Bool
            if case .failed = controller {
                controllerFailed = true
            } else {
                controllerFailed = false
            }
            self.healthCounters.recordFailure(
                controller: controllerFailed,
                dns: failure.code == .protectedDnsNotReady,
                tun: true,
                core: failure.code == .coreExitUnreachable
            )
            state.consecutiveHealthFailures += 1
            if failure.code == .coreExitUnreachable {
                state.exitUnreachableSince = state.exitUnreachableSince ?? uptime()
            } else {
                state.exitUnreachableSince = nil
            }
            self.isProxyDegraded = true
            ConnectionTelemetryBuffer.shared.record(
                "probeResult",
                reason: failure.code.rawValue,
                error: failure.detail,
                counter: state.consecutiveHealthFailures,
                generation: Int(self.connectionCoordinator.protectionOperationGeneration)
            )
            guard self.healthCounters.shouldEnterRecovering
                || state.consecutiveHealthFailures >= 2 else {
                return .continueMonitoring
            }
            self.isRecoveringProtectedConnection = true
            ConnectionTelemetryBuffer.shared.record(
                "recoveryBegin",
                reason: failure.code.rawValue,
                generation: Int(self.connectionCoordinator.protectionOperationGeneration)
            )
            // Recover in place first. Restart or switch the core when the
            // node/core path or the real TUN data path is proven dead. The
            // city hop takes the same gate as the connect path (G2.8 off).
            if (failure.code == .coreExitUnreachable || failure.code == .tunRouteUnavailable),
               CatalogCityFailover.shouldRotate(after: failure.code),
               await self.attemptAutomaticCloudFailover() {
                state.consecutiveHealthFailures = 0
                self.healthCounters = ProtectedHealthCounters()
                self.isProxyDegraded = false
                self.isRecoveringProtectedConnection = false
                return .continueMonitoring
            }
            if failure.code == .networkEnvironmentOffline {
                self.errorMessage = failure.userMessage
                return .continueMonitoring
            }
            if failure.code == .tunRouteUnavailable {
                // The ten-second check above only proves utun199
                // exists; a data plane that has stopped carrying
                // packets keeps that check green forever, so this code
                // used to park the session in Recovering for the rest
                // of its life with no counter and no remedy.
                //
                // One in-place remedy is worth trying first: a helper
                // self-heal reinstalls PF from persisted state without
                // this session's exact endpoints, which drops the
                // exit's dial tuples while Mihomo keeps routing to
                // them. Re-arm with the live session, let the next
                // cycle re-verify, and if the route is still dead take
                // the same restart the unreachable-core code takes.
                if state.consecutiveHealthFailures < Self.tunRouteRearmAfterFailures {
                    self.errorMessage = String(localized: "Recovering protected connection…")
                    return .continueMonitoring
                }
                if state.tunRouteRearmAttempts == 0,
                   !TunRouteRearmBound.allows(priorRearms: state.tunRouteRearmsThisAttempt) {
                    // Bound reached for this connect attempt: no further
                    // re-arm, the failure stands and the escalation below
                    // decides. Marking the streak spent keeps this one line.
                    state.tunRouteRearmAttempts += 1
                    LocalTrafficAudit.shared.recordEvent(
                        "tun_route_rearm_bound_reached",
                        details: [
                            "max": String(TunRouteRearmBound.maxRearmsPerAttempt),
                            "failures": String(state.consecutiveHealthFailures),
                        ]
                    )
                }
                if state.tunRouteRearmAttempts == 0 {
                    // A restatement of the guard taken before the
                    // classification above — nothing between the two
                    // suspends — so that the arm below carries its own
                    // precondition instead of inheriting one from far
                    // up the loop. Both a node switch and a config
                    // reload hold PF with transaction-specific endpoint
                    // unions this re-arm would clobber, so a cycle that
                    // finds either simply retries at the next one.
                    guard self.switchingNodeId == nil,
                          self.connectionCoordinator.configReloadTask == nil else {
                        self.errorMessage = String(localized: "Recovering protected connection…")
                        return .continueMonitoring
                    }
                    state.tunRouteRearmAttempts += 1
                    state.tunRouteRearmsThisAttempt += 1
                    LocalTrafficAudit.shared.recordEvent(
                        "tun_route_rearm",
                        details: [
                            "failures": String(state.consecutiveHealthFailures),
                            "session_endpoints": String(
                                self.activeDirectPolicy?.sessionEndpoints.count ?? 0
                            ),
                        ]
                    )
                    do {
                        try await PrivilegedRuntimeCoordinator.shared.armKillSwitch(
                            apiHosts: [],
                            tunnelInterfaces: [ConfigPipeline.tonoTunInterface],
                            proxyEndpoints: self.currentProxyEndpoints(),
                            sessionDirectEndpoints:
                                self.activeDirectPolicy?.sessionEndpoints ?? [],
                            sessionDirectTCPAddresses:
                                self.activeDirectPolicy?.tcpDirectAddresses ?? [],
                            tailscaleBootstrapEnabled:
                                AppProfile.homeExitEnabled && self.tonoTransport != nil,
                            helperPrepared: true,
                            reviewedBundleDirect:
                                self.activeDirectPolicy?.requiresAddressFreeDirectPermit == true
                        )
                    } catch {
                        LocalTrafficAudit.shared.recordEvent(
                            "tun_route_rearm_failed",
                            details: ["error": error.localizedDescription]
                        )
                    }
                    guard !Task.isCancelled, self.isConnected else { return .stopMonitoring }
                    self.errorMessage = String(localized: "Recovering protected connection…")
                    return .continueMonitoring
                }
                if state.consecutiveHealthFailures < Self.tunRouteEscalateAfterFailures {
                    self.errorMessage = String(localized: "Recovering protected connection…")
                    return .continueMonitoring
                }
            } else if failure.code != .coreExitUnreachable {
                self.errorMessage = String(localized: "Recovering protected connection…")
                return .continueMonitoring
            } else if let since = state.exitUnreachableSince,
                      uptime() - since < Self.exitUnreachableHoldSeconds {
                // The core keeps dialling the same exit, so the session
                // resumes by itself if the exit answers again in time.
                self.errorMessage = String(localized: "Recovering protected connection…")
                return .continueMonitoring
            }
            guard self.isConnected, !self.isDisconnecting else { return .stopMonitoring }
            // H21-O-F7: the same other-VPN sentence the connect path shows.
            await self.applyExhaustedArmedFailure(
                message: OtherVPNDetection.attributedMessage(
                    for: failure,
                    interfaces: OtherVPNDetection.currentInterfaces()
                ) ?? failure.userMessage,
                resumeWhenReachable: true
            )
            return .stopMonitoring
        }
    }

    private static let domesticOnlyNotice = String(localized: "Domestic routing is available. Cloud/Home connectivity is not verified; unavailable routes remain blocked.")

    /// This exact host is already in domestic10. The ordinary client socket
    /// reaches its fake IP through Core; no mixed proxy or real-IP bypass.
    private func proveIndependentDomesticPath(
        enabled: Bool,
        probe: @MainActor () async -> Bool = {
            let result = await ProtectedConnectivityVerifier.probe(
                origin: ProtectedProbeOrigin(
                    label: "Domestic", url: "https://www.12306.cn/", expectedStatus: 200
                ),
                timeoutSeconds: 6, proxyPort: nil
            )
            return result.succeeded
        }
    ) async -> Bool {
        guard enabled, config.tunEnabled, !Task.isCancelled else { return false }
        return await probe()
    }

    /// Switch to one alternate validated managed cloud exit without releasing
    /// the protected TUN/PF transaction. Home-US as the selected exit can also
    /// fail over onto a catalog cloud node; Claude's residential hop is unchanged
    /// when a cloud node was already selected and only the dialer moves.
    private func attemptAutomaticCloudFailover() async -> Bool {
        guard isConnected,
              !isDisconnecting,
              switchingNodeId == nil,
              self.connectionCoordinator.configReloadTask == nil else {
            return false
        }
        let current = selectedExitNode()
        let catalog = managedCatalogNodes
        guard catalog.count > (current == nil ? 0 : 1) else {
            LocalTrafficAudit.shared.recordEvent(
                "automatic_cloud_failover_unavailable",
                details: ["reason": current == nil
                    ? "no_validated_cloud_node"
                    : "single_validated_node"]
            )
            return false
        }

        guard let candidate = nextCatalogExit(after: current, in: catalog) else {
            return false
        }

        LocalTrafficAudit.shared.recordEvent(
            "automatic_cloud_failover_requested",
            details: [
                "from": current?.name ?? ConfigPipeline.homeNodeName,
                "to": candidate.name,
            ]
        )
        selectNode(candidate.name)
        guard let switchTask = self.connectionCoordinator.nodeSwitchTask else { return false }
        _ = await switchTask.value
        guard !Task.isCancelled,
              isConnected,
              !isDisconnecting,
              switchingNodeId == nil,
              let active = selectedExitNode(),
              active.id == candidate.id else {
            return false
        }
        errorMessage = nil
        LocalTrafficAudit.shared.recordEvent(
            "automatic_cloud_failover_succeeded",
            details: ["selected_exit": candidate.name]
        )
        return true
    }

    /// A restore at launch, on Quit or in update preparation had no window
    /// to tell that the original DNS servers were not put back (X3-1). Show
    /// that notice on activation once no other message is on screen.
    func showPendingProtectedDNSRestoreNotice() {
        guard errorMessage == nil, !isDisconnecting,
              let notice = HelperManager.takeProtectedDNSRestoreNotice() else { return }
        errorMessage = notice
    }

    /// Non-prompting foreground reconciliation for the documented root
    /// emergency recovery path. Only an authenticated helper response that
    /// confirms both armed=false and wanted=false may clear Protected Offline.
    func reconcileExternalProtectionState() {
        Task { [weak self] in await self?.refreshSelectiveAIRecovery() }
        if isProtectionUnconfirmed {
            // Launch could not confirm the barrier; a helper that answers
            // now resolves it to Protected Offline or released.
            Task { [weak self] in await self?.resolveUnconfirmedProtection() }
            return
        }
        guard isProtectionBlocked, !isConnected, !isConnecting,
              !isDisconnecting else { return }
        Task { [weak self] in
            // Never-armed teardown also leaves Protected Offline set; only an
            // armed intent can be released externally (as the reconnect loop does).
            _ = await self?.reconcileConfirmedExternalProtectionRelease(
                protectionWasArmed: KillSwitchService.isArmed
            )
        }
    }

    /// Returns true only when a confirmed external release was accepted. Every
    /// unavailable, malformed, or rejecting response remains fail-closed. The
    /// unknown state a wake's failed reassert publishes counts as blocked.
    /// `protectionWasArmed` carries the app's armed intent from when the caller
    /// scheduled its recovery: a session this app itself tore down before the
    /// first arm (mid-connect policy update, the wake handoff after the sleep
    /// path already disarmed) also leaves `isProtectionBlocked` set, and a
    /// helper that was never asked to arm answers with no persisted state —
    /// reading that as an external release silently drops the connect intent
    /// the recovery exists to fulfill. `repairRequested` marks the first
    /// attempt of a loop the user started with Repair and reconnect: a
    /// rejection then continues into connect(), whose helper preparation is
    /// the administrator reinstall that answers it.
    @discardableResult
    private func reconcileConfirmedExternalProtectionRelease(
        protectionWasArmed: Bool = true,
        repairRequested: Bool = false
    ) async -> Bool {
        guard protectionWasArmed, isProtectionBlocked || isProtectionUnconfirmed,
              !isConnected, !isConnecting, !isDisconnecting else { return false }
        let observedGeneration = self.connectionCoordinator.protectionOperationGeneration
        let networkProtection = self.networkProtection
        let observation = await networkProtection.refreshKillSwitchStatus()
        guard !Task.isCancelled,
              self.connectionCoordinator.protectionOperationGeneration == observedGeneration,
              isProtectionBlocked || isProtectionUnconfirmed, !isConnected, !isConnecting,
              !isDisconnecting else { return false }

        switch observation {
        case .unavailable:
            return false
        case .rejected:
            // No automatic retry can make an identity/UID rejection succeed.
            // Do not prompt on activation; the explicit Protected Offline
            // action owns the one administrator repair attempt. Pausing that
            // explicit attempt here as well ended it before connect() could
            // reach the reinstall, so the repair was unreachable.
            if repairRequested {
                LocalTrafficAudit.shared.recordEvent(
                    "helper_rejected_repair_requested"
                )
                return false
            }
            holdKillSwitchForUser(liftsOnNetworkChange: false)
            helperRejectedStatusRead = true
            self.connectionCoordinator.protectedReconnectTask?.cancel()
            self.connectionCoordinator.protectedReconnectTask = nil
            self.connectionCoordinator.protectedReconnectID = nil
            isProtectedReconnectScheduled = false
            protectedReconnectNextAttemptAt = nil
            errorMessage =
                String(
                    localized: "Tono's network helper rejected this copy of Tono, so automatic retries are paused. Choose Repair and reconnect to reinstall the helper, or Restore internet to turn protection off. If repair keeps failing, the Support page has a recovery command."
                )
            return false
        case .confirmed(let requiresProtectionRecovery):
            helperRejectedStatusRead = false
            KillSwitchService.isArmed = requiresProtectionRecovery
            guard !requiresProtectionRecovery else { return false }
            acceptConfirmedExternalProtectionRelease()
            return true
        }
    }

    /// A launch 401 signs out with PF, the armed intent and the resume intent
    /// kept, and nothing on that path sets `isProtectionBlocked`, so the
    /// activation reconcile above never runs. The root emergency disarm cannot
    /// clear this user's defaults: a stale `isArmed` would re-arm PF at the
    /// next sleep. Before a sign-in (or Check again's re-acceptance) consumes
    /// those intents, accept an authenticated helper release the same way.
    /// Returns the helper's answer. A release is returned only when accepted;
    /// an answer that a protection operation overtook, or one not asked for
    /// because an operation is in flight, is `.unavailable`. Only an accepted
    /// release clears anything: every other answer keeps every intent. The
    /// one operation that may overtake a release answer is the same release,
    /// accepted first by the activation reconcile: while nothing has followed
    /// it, the answer agrees and is returned, so the caller's resume intent
    /// retires with it instead of re-arming PF (INT610-F2).
    func acceptConfirmedProtectionReleaseBeforeSignIn(
        retireOrphanAIHome: Bool = false,
        authenticationIsCurrent: @MainActor () -> Bool = { true }
    ) async -> KillSwitchService.StatusObservation {
        func canAccept() -> Bool {
            !Task.isCancelled && !isConnected && !isConnecting && !isDisconnecting
                && (!retireOrphanAIHome || (
                    authenticationIsCurrent() && !coreRuntime.isRunning
                        && !nativeUpdatePending && !RuntimeCleanup.nativeUpdatePending
                        && !RuntimeCleanup.nativeUpdateBlocksConnect
                ))
        }
        guard canAccept() else { return .unavailable }
        let observedGeneration = self.connectionCoordinator.protectionOperationGeneration
        let capturedMode = self.connectionCoordinator.capturedRoutingMode
        let networkProtection = self.networkProtection
        let observation = await networkProtection.refreshKillSwitchStatus()
        guard canAccept() else { return .unavailable }
        let generation = self.connectionCoordinator.protectionOperationGeneration
        let alreadyAccepted = generation != observedGeneration
        if alreadyAccepted {
            guard case .confirmed(requiresProtectionRecovery: false) = observation,
                  confirmedReleaseGeneration == generation,
                  !KillSwitchService.isArmed, !isProtectionBlocked else { return .unavailable }
        }
        guard case .confirmed(requiresProtectionRecovery: false) = observation else {
            return observation
        }
        var orphanProven = false
        if retireOrphanAIHome, capturedMode == "ai-home",
           self.connectionCoordinator.capturedRoutingMode == capturedMode,
           !AppProfile.defaults.bool(forKey: "strictRoutingSessionIntent") {
            // Broad status says only !(armed || wanted), not that the retained
            // selective AI hold ended. A failed read is never absence proof.
            do {
                let selectiveHeld = try await networkProtection.selectiveAIRecoveryPending()
                orphanProven = !selectiveHeld
            } catch {
                orphanProven = false
            }
            guard canAccept(),
                  self.connectionCoordinator.protectionOperationGeneration == generation
            else { return .unavailable }
        }
        if !alreadyAccepted { acceptConfirmedExternalProtectionRelease() }
        // No suspension between accepting this release and retiring its
        // orphan. Ordinary reconciliation/Check again never gets this purpose.
        if orphanProven, self.connectionCoordinator.capturedRoutingMode == capturedMode,
           !AppProfile.defaults.bool(forKey: "strictRoutingSessionIntent") {
            self.connectionCoordinator.retireCapturedRoutingMode()
        }
        return observation
    }

    func acceptConfirmedExternalProtectionRelease() {
        self.connectionCoordinator.bumpGeneration()
        self.connectionCoordinator.resetHelperSession()
        confirmedReleaseGeneration = self.connectionCoordinator.protectionOperationGeneration
        recoveryCause = nil
        KillSwitchService.isArmed = false
        KillSwitchService.needsSessionExceptionReassert = false
        self.connectionCoordinator.protectedReconnectTask?.cancel()
        self.connectionCoordinator.protectedReconnectTask = nil
        self.connectionCoordinator.protectedReconnectID = nil
        self.connectionCoordinator.lastProtectedReconnectKick = nil
        isProtectedReconnectScheduled = false
        protectedReconnectAttempt = 0
        protectedReconnectNextAttemptAt = nil
        protectedReconnectPausedForUserAction = false
        protectedReconnectPauseLiftsOnNetworkChange = false
        lastProtectedFailureSignature = nil
        consecutiveProtectedFailureCount = 0
        consecutiveProtectionRepairCount = 0
        consecutiveProtectedDNSBrokenAudits = 0
        consecutiveNoNetworkServiceFailures = 0
        self.connectionCoordinator.wakeRecoveryTask?.cancel()
        self.connectionCoordinator.wakeRecoveryTask = nil
        self.connectionCoordinator.sleepRestrictTask?.cancel()
        self.connectionCoordinator.sleepRestrictTask = nil
        resumeProtectionAfterWake = false
        autoConnectRequested = false
        connectionStartedAt = nil
        connectionStageStartedAt = nil
        completedConnectionStages = []
        lastConnectionFailure = nil
        protectedDNSService = nil
        isProtectionBlocked = false
        errorMessage = nil
        LocalTrafficAudit.shared.recordEvent(
            "external_protection_release_confirmed"
        )
    }

    /// A `prepareHelper` failure. Another account's helper is its own code and
    /// shows the error's text, which names that account; it is not a helper to
    /// repair. A declined administrator prompt asks for the approval instead.
    /// Every other install or identity failure stays a mismatch.
    static func helperPreparationFailure(_ error: Error, generation: UInt64) -> ProtectedFailure {
        let anotherAccount: Bool
        if case HelperIPCError.boundToAnotherUser(_) = error {
            anotherAccount = true
        } else {
            anotherAccount = false
        }
        let code: ProtectedFailureCode
        if anotherAccount {
            code = .helperBoundToAnotherAccount
        } else if case HelperInstallError.userDenied = error {
            code = .helperAuthorizationDenied
        } else {
            code = .helperProtocolMismatch
        }
        var failure = ProtectedConnectivity.failure(
            code,
            stage: "preparingHelper",
            attempt: 1,
            generation: generation,
            detail: String(describing: error)
        )
        if anotherAccount { failure.userMessage = error.localizedDescription }
        return failure
    }

    /// A core start the helper refused because another program holds one of
    /// its loopback ports. The card shows the helper error's text, which names
    /// the port and the program, not the generic failure sentence.
    static func corePortConflictFailure(_ error: Error, generation: UInt64) -> ProtectedFailure {
        var failure = ProtectedConnectivity.failure(
            .localPortInUse,
            stage: "startingTunnel",
            attempt: 1,
            generation: generation,
            detail: String(describing: error)
        )
        failure.userMessage = error.localizedDescription
        return failure
    }

    /// The sentence the helper's `/dns/enable` refuses with when macOS cannot
    /// name the network service to point at the protected resolver.
    private static let dnsServiceUnidentifiedSentence = "the selected dns service cannot be identified"

    /// Helper refusals the app can name. Four carry a typed code the helper
    /// sends (`RELEASE_IN_PROGRESS`, `RELEASE_UNFINISHED`,
    /// `RELEASE_RECORD_CORRUPT`, `STALE_GENERATION`); the card keeps the
    /// sentence the user already sees for them. Two have no code and are
    /// named from their text: the DNS service that cannot be identified (the
    /// protected-DNS step could not finish) and the engine exiting right after
    /// it started. Returns nil for every other error.
    /// The helper's exit reply carries only the status, no engine log tail, so
    /// the detail holds what the helper sent and nothing more.
    static func helperRefusalFailure(
        _ error: Error,
        stage: String,
        generation: UInt64
    ) -> ProtectedFailure? {
        var texts = [error.localizedDescription]
        if case HelperIPCError.commandFailed(let message, _) = error {
            texts.append(message)
        }
        let detail = String(describing: error)
        if case HelperIPCError.commandFailed(_, let helperCode?) = error {
            let typed: ProtectedFailureCode? = switch helperCode {
            case "RELEASE_IN_PROGRESS": .releaseInProgress
            case "RELEASE_UNFINISHED", "RELEASE_RECORD_CORRUPT": .releaseUnfinished
            case "STALE_GENERATION": .staleGeneration
            default: nil
            }
            if let typed {
                var failure = ProtectedConnectivity.failure(
                    typed,
                    stage: stage,
                    attempt: 1,
                    generation: generation,
                    detail: "helper refused \(helperCode): \(detail)"
                )
                failure.userMessage = error.localizedDescription
                return failure
            }
        }
        if texts.contains(where: { $0.lowercased().contains(dnsServiceUnidentifiedSentence) }) {
            return ProtectedConnectivity.failure(
                .protectedDnsNotReady,
                stage: stage,
                attempt: 1,
                generation: generation,
                detail: "helper could not identify the DNS service: \(detail)"
            )
        }
        for text in texts {
            guard let range = text.range(
                of: #"sing-box exited \(status (-?\d+)\)"#,
                options: .regularExpression
            ) else { continue }
            let status = text[range].dropFirst("sing-box exited (status ".count).dropLast()
            return ProtectedConnectivity.failure(
                .coreExited,
                stage: stage,
                attempt: 1,
                generation: generation,
                detail: "engine exit status \(status); helper sent no engine log tail: \(detail)"
            )
        }
        return nil
    }

    /// A browser Secure DNS scan that is not clear. The card shows the scan's
    /// own steps (turn off Secure DNS, or quit the browsers), not the generic
    /// "wait and reconnect" text of a system resolver that is still settling.
    static func browserDNSFailure(
        _ report: BrowserDNSDiagnostics.Report,
        stage: String,
        attempt: Int,
        generation: UInt64
    ) -> ProtectedFailure {
        var failure = ProtectedConnectivity.failure(
            .protectedDnsNotReady,
            stage: stage,
            attempt: attempt,
            generation: generation,
            detail: report.diagnosticDetail
        )
        failure.userMessage = report.failureMessage
        return failure
    }

    /// Failures the automatic reconnect loop can never resolve: repeating the
    /// identical transaction would re-raise the same administrator prompt or
    /// fail installation the same way. Weak-network and transient helper
    /// errors deliberately stay retryable. Another account's helper stays
    /// refused until that account or an administrator acts, and a browser
    /// Secure DNS conflict until the user changes the browser.
    static func isStrictRuntimeImmutableError(_ error: Error) -> Bool {
        let text: String
        if case HelperIPCError.commandFailed(let message, _) = error {
            text = message
        } else {
            text = error.localizedDescription
        }
        let lowered = text.lowercased()
        return lowered.contains("strict runtime is immutable")
            || lowered.contains("strict session downgrade")
            || lowered.contains("runtime does not match the admitted strict session")
    }

    static func failureRequiresUserAction(_ error: Error) -> Bool {
        switch error {
        case KillSwitchService.Error.userDenied,
             KillSwitchService.Error.installFailed,
             KillSwitchService.Error.helperRejected,
             HelperInstallError.userDenied,
             HelperInstallError.resourceNotFound,
             HelperInstallError.installFailed,
             HelperIPCError.forbidden,
             HelperIPCError.boundToAnotherUser(_):
            true
        case is BrowserDNSDiagnostics.ConflictError:
            true
        // Another program's resolver or proxy keeps the port until the user
        // quits it; every retry would fail the same way.
        case _ where CorePortConflict.matches(error):
            true
        case _ where isStrictRuntimeImmutableError(error):
            true
        default:
            false
        }
    }

    /// Armed connect or health failure. The release bit is the shared
    /// `ExhaustedFailureNetwork` disposition. ExitHeal only chooses the next
    /// dial, and only a later unarmed proof may connect. A helper that
    /// rejects this app still pauses the automatic follow-up: the repair
    /// attempt already reached connect, and another automatic connect would
    /// raise the same rejection.
    func applyExhaustedArmedFailure(
        message: String,
        resumeWhenReachable: Bool,
        exhaustedTunnelLoss: Bool = false
    ) async {
        // A29: a protected fault is not an exhausted failure. Hold it: no
        // release, no teardown, no reconnect.
        if LocalNetworkDevicesSync.holdsProtectedFault {
            holdProtectedFault()
            return
        }
        let releases = ExhaustedFailureNetwork.afterFailure(
            strictKillSwitchExplicit: strictRoutingSessionActive
        )
            .releasesSystemNetwork
        let preferred = selectedExitNode()?.name ?? ConfigPipeline.homeNodeName
        var session = ExitHeal.Session.forPreferred(preferred, residentialId: "catalog")
        session.protectionArmed = true
        let effect = ExitHeal.observe(
            &session,
            failure: .tcp,
            candidates: exitHealCandidates(),
            stance: releases ? .ordinary : .strict,
            nowMs: 0
        )
        if case .failOpen(let remember, _) = effect {
            unarmedDialName = remember ?? preferred
        }
        let preservedFailure = lastConnectionFailure
        let preservedStages = completedConnectionStages
        errorMessage = message
        if releases {
            let holdsUpdateBarrier = nativeUpdatePending
                || RuntimeCleanup.nativeUpdateBlocksConnect
                || RuntimeCleanup.nativeUpdatePending
            // The queue is written before the release so the selected node is
            // still known. A pending update keeps the barrier on exhausted
            // tunnel loss, so that case is a stuck filter, not a deliberate release.
            if exhaustedTunnelLoss, holdsUpdateBarrier {
                noteProtectionLoss(NetworkLossReport.killSwitchStuck)
            } else {
                noteProtectionLoss(NetworkLossReport.connectReleased)
            }
            disconnect(
                releaseKillSwitch: true,
                exhaustedTunnelLoss: exhaustedTunnelLoss,
                automaticFailureRelease: true
            )
            if exhaustedTunnelLoss, holdsUpdateBarrier { return }
            let releaseGeneration = connectionCoordinator.protectionOperationGeneration
            lastConnectionFailure = preservedFailure
            completedConnectionStages = preservedStages
            // Release clears the pause. Put it back when the helper rejects
            // this app, and do not start an unarmed connect that would clear
            // it again.
            let observation = await networkProtection.refreshKillSwitchStatus()
            // The release may cancel this failure's own monitor/connect task.
            // Its generation, rather than that task's cancellation, distinguishes
            // a newer user Restore/Connect from this automatic release.
            guard connectionCoordinator.protectionOperationGeneration == releaseGeneration,
                  !nativeUpdatePending, !RuntimeCleanup.nativeUpdateBlocksConnect else { return }
            if observation == .rejected {
                protectedReconnectPausedForUserAction = true
                protectedReconnectPauseLiftsOnNetworkChange = false
            } else if resumeWhenReachable {
                scheduleUnarmedReconnect()
            }
        } else {
            noteProtectionLoss(NetworkLossReport.killSwitchStuck)
            disconnect(releaseKillSwitch: false)
            // Strict keeps the barrier either way. A failure that needs the
            // user (a port another program holds) would only repeat, so the
            // loop waits for Retry now instead of dialling by itself.
            if !resumeWhenReachable {
                protectedReconnectPausedForUserAction = true
                protectedReconnectPauseLiftsOnNetworkChange = false
            } else {
                scheduleProtectedReconnect()
            }
        }
    }

    /// Whether a network change may restart the unarmed loop: only a loop
    /// that still owns the current generation and would still probe.
    var unarmedReconnectAwaitsNetwork: Bool {
        guard let owner = connectionCoordinator.unarmedReconnectOwner,
              owner.generation == connectionCoordinator.protectionOperationGeneration
        else { return false }
        return !KillSwitchService.isArmed && !isProtectionBlocked
            && !protectedReconnectPausedForUserAction
            && !automaticResumeHeldAfterRestart
            && !nativeUpdatePending && !RuntimeCleanup.nativeUpdateBlocksConnect
    }

    func scheduleUnarmedReconnect(
        afterNetworkChange: Bool = false,
        sleep: @escaping @MainActor (TimeInterval) async throws -> Void = { delay in
            try await Task.sleep(for: .seconds(delay))
        }
    ) {
        if LocalNetworkDevicesSync.holdsProtectedFault {
            holdProtectedFault()
            return
        }
        if protectedReconnectPausedForUserAction { return }
        connectionCoordinator.protectedReconnectTask?.cancel()
        connectionCoordinator.protectedReconnectTask = nil
        isProtectedReconnectScheduled = false
        connectionCoordinator.unarmedReconnectTask?.cancel()
        let generation = connectionCoordinator.protectionOperationGeneration
        let initialAttempt = unarmedReconnectAttempt
        let id = UUID()
        connectionCoordinator.unarmedReconnectOwner = (id, generation, afterNetworkChange)
        connectionCoordinator.unarmedReconnectTask = Task { [weak self] in
            defer {
                if let self, self.connectionCoordinator.unarmedReconnectOwner?.id == id {
                    self.connectionCoordinator.unarmedReconnectOwner = nil
                }
            }
            // This distinct owner may wait for the automatic release. The failed connect or
            // monitor caller cannot: the teardown queue drains that caller before releasing.
            await self?.finishPendingDisconnect()
            var attempt = initialAttempt
            while !Task.isCancelled {
                let delay = UnarmedReconnect.delaySeconds(attempt: attempt)
                try? await sleep(delay)
                guard let self, !Task.isCancelled,
                      self.connectionCoordinator.protectionOperationGeneration == generation,
                      !self.nativeUpdatePending, !RuntimeCleanup.nativeUpdateBlocksConnect else { return }
                if self.isConnected || self.isConnecting || self.isDisconnecting { return }
                if self.protectedReconnectPausedForUserAction { return }
                // After an unexpected restart only the user reconnects.
                if self.automaticResumeHeldAfterRestart { return }
                if KillSwitchService.isArmed || self.isProtectionBlocked { return }
                // The first wait is over; the next network change restarts the loop again.
                self.connectionCoordinator.unarmedReconnectOwner?.restarted = false
                let preferred = self.selectedExitNode()?.name ?? ""
                let candidates = UnarmedReconnect.tcpCandidateNames(
                    preferred: preferred, remembered: self.unarmedDialName,
                    candidates: self.exitHealCandidates()
                )
                guard !Task.isCancelled,
                      self.connectionCoordinator.protectionOperationGeneration == generation else { return }
                let nodes = self.proxyRegions.flatMap(\.nodes)
                let override = self.unarmedTcpProof
                let provenName = await UnarmedReconnect.firstProvenName(among: candidates) { name in
                    await TcpEndpointProof.prove(name: name, nodes: nodes, override: override)
                }
                // Socket completion is a continuation and can arrive after
                // cancellation or a newer lifecycle owner has taken over.
                guard !Task.isCancelled,
                      self.connectionCoordinator.protectionOperationGeneration == generation,
                      !self.isConnected, !self.isConnecting, !self.isDisconnecting,
                      !self.protectedReconnectPausedForUserAction,
                      !self.automaticResumeHeldAfterRestart,
                      !self.nativeUpdatePending, !RuntimeCleanup.nativeUpdateBlocksConnect else { return }
                guard UnarmedReconnect.shouldConnect(
                    tcpReachable: provenName != nil,
                    protectionArmed: KillSwitchService.isArmed || self.isProtectionBlocked
                ) else {
                    attempt += 1
                    continue
                }
                // Selection can change without a protection-generation bump while idle. A proof
                // captured before that choice cannot replace the user's newer target.
                guard self.selectedExitNode()?.name == preferred else {
                    attempt = 0
                    continue
                }
                guard let provenName, self.applyProxySelection(provenName) else {
                    attempt += 1
                    continue
                }
                self.persistProxySelection(provenName)
                // A TCP proof is not a completed connection. Carry the next rung through a
                // failed TLS/traffic transaction; only verified success or fresh intent resets it.
                self.unarmedReconnectAttempt = min(attempt + 1, UnarmedReconnect.delays.count - 1)
                self.connect(preservingUnarmedBackoff: true)
                return
            }
        }
    }

    func exitHealCandidates() -> [ExitHeal.Candidate] {
        proxyRegions.flatMap(\.nodes).map { node in
            ExitHeal.Candidate(
                name: node.name,
                region: ExitHeal.regionKey(node.name),
                server: node.server,
                port: UInt16(clamping: node.port),
                sni: node.sni ?? node.server,
                transport: node.name.hasSuffix(ExitHeal.hy2Suffix) ? .hy2 : .tcp,
                udpVendorBlocked: ExitHeal.udpVendorBlocked(node.name),
                rttMs: nil
            )
        }
    }

    func scheduleProtectedReconnect(
        immediate: Bool = false,
        repairRequested: Bool = false
    ) {
        guard !nativeUpdatePending, !RuntimeCleanup.nativeUpdateBlocksConnect else { return }
        if LocalNetworkDevicesSync.holdsProtectedFault {
            holdProtectedFault()
            return
        }
        // A network-change kick carries new information: a repeated-failure
        // pause may be lifted (the environment changed, the outcome can
        // differ). A user-action pause stays — only Retry Now lifts it, or
        // the admin prompt would re-appear on every route flap.
        if immediate, protectedReconnectPausedForUserAction,
           protectedReconnectPauseLiftsOnNetworkChange {
            protectedReconnectPausedForUserAction = false
            protectedReconnectPauseLiftsOnNetworkChange = false
            lastProtectedFailureSignature = nil
            consecutiveProtectedFailureCount = 0
        }

        // Snapshot before scheduling: this is the armed intent the pending
        // teardown inherited. An internal transition that tears the session
        // down before the first arm (mid-connect policy update, the wake
        // handoff after the sleep path already disarmed) schedules this loop
        // with `isArmed == false`, and its own teardown is what left
        // `isProtectionBlocked` set — the loop must not later read the
        // never-armed helper's "no persisted state" answer as an external
        // release and abandon the connect intent it exists to fulfill.
        let protectionWasArmedWhenScheduled = KillSwitchService.isArmed

        self.connectionCoordinator.scheduleProtectedReconnectLoop(
            immediate: immediate,
            onAttemptScheduled: { [weak self] attempt, delay in
                guard let self else { return false }
                if self.protectedReconnectPausedForUserAction { return false }
                // After an unexpected restart only the user reconnects;
                // Retry now lifts this hold before it schedules the loop.
                if self.automaticResumeHeldAfterRestart { return false }
                self.isProtectedReconnectScheduled = true
                self.protectedReconnectAttempt = attempt + 1
                self.protectedReconnectNextAttemptAt = delay > 0
                    ? Date().addingTimeInterval(delay)
                    : nil
                return true
            },
            onCleanup: { [weak self] in
                guard let self else { return }
                self.isProtectedReconnectScheduled = false
                self.protectedReconnectNextAttemptAt = nil
                if self.isConnected || !self.isProtectionBlocked {
                    self.protectedReconnectAttempt = 0
                }
            },
            performAttempt: { [weak self] in
                guard let self else { return true }
                if !self.isTonoReady {
                    return false
                }
                self.protectedReconnectNextAttemptAt = nil

                await self.finishPendingDisconnect()
                guard !Task.isCancelled, !self.isConnected else { return true }
                // Root emergency recovery may have released helper-owned PF
                // state while this loop was sleeping. Accept only an
                // authenticated unarmed status and exit before connect can
                // re-arm it; rejection pauses for explicit helper repair. A
                // loop scheduled without armed protection skips the check
                // only while PF is still unarmed now: its own never-armed
                // teardown produced the blocked claim, and that is not an
                // external release. Once an earlier attempt in this loop has
                // armed PF (and then failed), the scheduling snapshot is
                // stale — read the live armed state so a root emergency
                // release during the backoff is still honored.
                if await self.reconcileConfirmedExternalProtectionRelease(
                    protectionWasArmed: protectionWasArmedWhenScheduled
                        || KillSwitchService.isArmed,
                    repairRequested: repairRequested
                        && self.protectedReconnectAttempt == 1
                ) {
                    return true
                }
                guard !Task.isCancelled,
                      !self.protectedReconnectPausedForUserAction,
                      !self.automaticResumeHeldAfterRestart else { return true }
                if self.catalogSelectionRequiresChoice {
                    return true
                }
                if self.isConnecting {
                    let pending = self.connectionCoordinator.connectTask
                    _ = await pending?.value
                } else if !self.isDisconnecting {
                    LocalTrafficAudit.shared.recordEvent(
                        "protected_reconnect_attempt",
                        details: [
                            "selected_exit": self.selectedExitNode()?.name ?? "unknown",
                        ]
                    )
                    self.connect()
                    let pending = self.connectionCoordinator.connectTask
                    _ = await pending?.value
                }
                await self.finishPendingDisconnect()
                return self.isConnected
            }
        )
    }

    /// Three `.broken` audits with no `.intact` between them: each reconnect
    /// passed its own preflight yet macOS still did not resolve through the
    /// protected listener, so a fourth will not differ.
    static let protectedDNSBrokenAuditLimit = 3
    /// About a minute of the reconnect schedule (2+5+10+20+30 s).
    static let noNetworkServiceRetryLimit = 5

    /// A DHCP renewal or service reconfiguration can drop the Global DNS
    /// key for a moment, so one `.broken` read is not a verdict.
    static let protectedDNSBrokenRecheckDelay: Duration = .seconds(2)

    /// Reads Protected DNS integrity and, when the first read is `.broken`,
    /// reads it once more after a short delay. The second read is the
    /// verdict, so a momentary bad read does not tear the session down.
    /// PF stays armed throughout; this only delays a teardown.
    func protectedDNSIntegrityConfirmingBroken(
        service: String
    ) async -> PrivilegedRuntimeCoordinator.ProtectedDNSIntegrity {
        let first = await protectionAudits.protectedDNSIntegrity(service)
        guard first == .broken else { return first }
        try? await Task.sleep(for: Self.protectedDNSBrokenRecheckDelay)
        guard !Task.isCancelled else { return first }
        return await protectionAudits.protectedDNSIntegrity(service)
    }

    /// Called for a `.broken` audit on an unchanged network. At the limit it
    /// ends the session and returns true so the caller does not reconnect.
    ///
    /// The limit is an exhausted failure, so it takes the automatic release
    /// (ordinary traffic back, AI hold kept). A preserve teardown here stopped
    /// the Core with nothing scheduled: the host sat offline on a dead
    /// loopback resolver until the helper's core-down watchdog released PF
    /// about 30 s later, and the UI kept saying Kill Switch was blocking
    /// traffic over that open host (decision 031, MAC-DNS-PAUSE-HOLDS-PF).
    func pauseIfProtectedDNSKeepsFailing() -> Bool {
        consecutiveProtectedDNSBrokenAudits += 1
        guard consecutiveProtectedDNSBrokenAudits >= Self.protectedDNSBrokenAuditLimit else {
            return false
        }
        LocalTrafficAudit.shared.recordEvent(
            "protected_dns_broken_retries_exhausted",
            details: ["audits": String(consecutiveProtectedDNSBrokenAudits)]
        )
        releaseAfterPausedFailure(
            pending: String(localized: "Protected DNS did not take effect after repeated reconnects: macOS is still resolving through another DNS server. Tono is restoring this Mac's normal internet; AI services stay blocked."),
            released: String(localized: "Protected DNS did not take effect after repeated reconnects: macOS is still resolving through another DNS server. This Mac is back on its normal internet and AI services stay blocked. Connect again when you are ready."),
            strictMessage: String(localized: "Protected DNS did not take effect after repeated reconnects: macOS is still resolving through another DNS server. Strict mode is still blocking traffic. Click Restore internet to resume normal internet access.")
        )
        return true
    }

    /// The automatic release only queues behind the teardown, which may still
    /// be repairing the helper or waiting on an administrator prompt with PF
    /// in place. Show `pending` until then; publish `released` only when the
    /// teardown settled on an open host. A failed release keeps its own
    /// "Kill Switch remains active" text, and a newer operation wins.
    func releaseAfterPausedFailure(
        pending: String,
        released: String,
        strictMessage: String? = nil
    ) {
        failureReleaseNoticeTask?.cancel()
        failureReleaseNoticeTask = nil
        if strictRoutingSessionActive {
            protectedReconnectPausedForUserAction = true
            protectedReconnectPauseLiftsOnNetworkChange = false
            connectionCoordinator.cancelReconnectTasks()
            isProtectedReconnectScheduled = false
            protectedReconnectNextAttemptAt = nil
            if isConnected || isConnecting || coreRuntime.isRunning {
                disconnect(releaseKillSwitch: false)
            }
            isProtectionBlocked = true
            errorMessage = strictMessage
                ?? String(localized: "Strict mode is still blocking traffic. Click Restore internet to resume normal internet access.")
            return
        }
        noteProtectionLoss(NetworkLossReport.connectReleased)
        disconnect(releaseKillSwitch: true, automaticFailureRelease: true)
        errorMessage = pending
        let generation = connectionCoordinator.protectionOperationGeneration
        let teardown = connectionCoordinator.disconnectSequence
        failureReleaseNoticeTask = Task { [weak self] in
            await teardown?.value
            guard let self, !Task.isCancelled,
                  self.connectionCoordinator.protectionOperationGeneration == generation,
                  !self.isProtectionBlocked, !self.isProtectionUnconfirmed,
                  !self.isConnected, !self.isConnecting, !self.isDisconnecting,
                  self.errorMessage == pending else { return }
            self.errorMessage = released
        }
    }

    /// Split-DNS rules send some domains to a server off this Mac, past the
    /// protected listener. A reconnect rewrites the same default resolver
    /// and cannot change that, and PF is not loosened to make those domains
    /// work inside a session: stop the session and do not reconnect until
    /// the user removes the rule.
    ///
    /// This includes a corporate VPN's split DNS on its own utun. The helper's
    /// LAN DNS block is scoped to physical interfaces so PF itself lets that
    /// DNS through, but this audit still ends the session on it. Ending it
    /// over a "stay connected and warn" mode remains a provisional product
    /// decision pending the owner. Holding PF afterwards was never real: the
    /// stopped Core let the helper's watchdog release PF about 30 s later
    /// while the UI still claimed a block. Without a strict kill switch the
    /// end state is the automatic release (AI hold kept), taken at once
    /// (decision 031, MAC-DNS-PAUSE-HOLDS-PF).
    func holdProtectedDNSSupplementalConflict(
        _ resolvers: [SystemNetworkObservation.SupplementalResolver]
    ) {
        let summary = resolvers.map {
            "\($0.domains.joined(separator: ", ")) → \($0.servers.joined(separator: ", "))"
        }.joined(separator: "; ")
        LocalTrafficAudit.shared.recordEvent(
            "protected_dns_supplemental_conflict",
            details: [
                "sources": resolvers.map(\.source).joined(separator: "; "),
                "resolvers": summary,
            ]
        )
        let detail = " (" + summary + ")"
        releaseAfterPausedFailure(
            pending: String(localized: "DNS conflict: a corporate VPN, profile or /etc/resolver rule sends some domains to a DNS server outside Tono's protection. Tono is restoring this Mac's normal internet; AI services stay blocked. Turn that rule off, then connect again.")
                + detail,
            released: String(localized: "DNS conflict: a corporate VPN, profile or /etc/resolver rule sends some domains to a DNS server outside Tono's protection. This Mac is back on its normal internet and AI services stay blocked. Turn that rule off, then connect again.")
                + detail,
            strictMessage: String(localized: "DNS conflict: a corporate VPN, profile or /etc/resolver rule sends some domains to a DNS server outside Tono's protection. Strict mode is still blocking traffic. Click Restore internet to resume normal internet access, or turn that rule off and retry.")
                + detail
        )
    }

    /// Let the user bypass the weak-network backoff without weakening PF. The
    /// previous recovery loop is cancelled by ID before a new immediate loop
    /// waits for any in-flight teardown and starts the same full transaction.
    /// `repairHelper` is false only for the Support remote retry: a helper
    /// rejection must not put an administrator prompt in front of a user who
    /// did not ask for it.
    func retryProtectedConnectionNow(repairHelper: Bool = true) {
        guard isProtectionBlocked, !isConnected, !isConnecting else { return }
        protectedReconnectPausedForUserAction = false
        protectedReconnectPauseLiftsOnNetworkChange = false
        // An explicit retry is the user's connect after an unexpected restart.
        automaticResumeHeldAfterRestart = false
        // Explicit user intent earns a fresh cycle of three attempts, not a
        // single shot against a counter already sitting at the threshold.
        lastProtectedFailureSignature = nil
        consecutiveProtectedFailureCount = 0
        consecutiveProtectionRepairCount = 0
        consecutiveProtectedDNSBrokenAudits = 0
        consecutiveNoNetworkServiceFailures = 0
        clearCatalogFailoverSweep()
        self.connectionCoordinator.protectedReconnectTask?.cancel()
        self.connectionCoordinator.protectedReconnectTask = nil
        self.connectionCoordinator.protectedReconnectID = nil
        self.connectionCoordinator.lastProtectedReconnectKick = nil
        isProtectedReconnectScheduled = false
        protectedReconnectNextAttemptAt = nil
        scheduleProtectedReconnect(immediate: true, repairRequested: repairHelper)
    }

    /// Catalog hy2 the user can pick by hand. Prefer same-city; otherwise
    /// another city (Tokyo UDP is blocked, so China may need Dedirock).
    /// Offered while protected-offline unless the classified failure is
    /// something hy2 cannot answer (DNS, helper, TUN). Restart may have
    /// dropped the classified record; still name the row. A first-connect
    /// handshake eof fully releases protection, so the dashboard must still
    /// offer this next hand while disconnected.
    func backupHy2SiblingName() -> String? {
        if let code = lastClassifiedFailure?.code {
            switch code {
            case .coreExitUnreachable, .coreExited, .unknownClassifiedFailure:
                break
            default:
                return nil
            }
        }
        let selected = currentProxySelectionTarget() ?? activeNode?.name
        guard let selected else { return nil }
        // #585: only blocks the bundled sing-box core can use.
        let names = Set(importedExitNodes.filter {
            ConfigPipeline.singBoxUnavailableReason($0) == nil
        }.map(\.name))
        return ProxyNode.backupChannelName(selected: selected, catalogNames: names)
    }

    func shouldOfferManualBackupChannel() -> Bool {
        guard !strictRoutingSessionActive else { return false }
        return ManualBackupChannelOffer.shouldShow(
            hasSibling: backupHy2SiblingName() != nil,
            protectionBlocked: isProtectionBlocked,
            connecting: isConnecting,
            connected: isConnected,
            disconnecting: isDisconnecting,
            hasFailureRecord: lastConnectionFailure != nil || lastClassifiedFailure != nil
        )
    }

    /// User-tapped next hand. The automatic same-node move is A17
    /// (`Hy2AutoSwitch`), gated by the catalog's `hy2AutoSwitch`.
    func tryBackupChannelManually() {
        guard !strictRoutingSessionActive else { return }
        guard let backup = backupHy2SiblingName() else { return }
        hy2AutoSwitch.noteManualSelection(backup)
        guard applyProxySelection(backup) else { return }
        persistProxySelection(backup)
        if isProtectionBlocked {
            retryProtectedConnectionNow()
        } else {
            connect()
        }
    }

}

enum CatalogCityFailover {
    /// Live connect used to hop cities on `CORE_EXIT_UNREACHABLE`. From China
    /// that is the same TLS close on every city, so the picker jumped and the
    /// backup-channel button never sat on a stable city. Windows already left
    /// `rotate_catalog_exit_after_failure` off the live path. Keep this off
    /// until G2.8 has home-broadband proof.
    static func shouldRotate(after _: ProtectedFailureCode?) -> Bool {
        false
    }
}

enum IdleCatalogSelect {
    /// Idle disconnected: picking a city (including hy2) is Connect.
    static func shouldConnect(
        connected: Bool,
        protectionBlocked: Bool,
        connecting: Bool = false
    ) -> Bool {
        !connected && !protectionBlocked && !connecting
    }

    /// Protected Offline: picking a city retries in place, same as Retry now.
    static func shouldRetryProtected(connected: Bool, protectionBlocked: Bool) -> Bool {
        !connected && protectionBlocked
    }
}

enum ManualBackupChannelOffer {
    /// Protected Offline (including restart), or a released first-connect
    /// handshake failure. Idle disconnected must not show the button.
    static func shouldShow(
        hasSibling: Bool,
        protectionBlocked: Bool,
        connecting: Bool,
        connected: Bool,
        disconnecting: Bool,
        hasFailureRecord: Bool
    ) -> Bool {
        guard hasSibling, !connecting, !connected, !disconnecting else { return false }
        return protectionBlocked || hasFailureRecord
    }
}

enum ReleasedConnectFailureActions {
    /// First-connect handshake eof fully releases protection. Retry must call
    /// Connect (not protected retry) and still offer another route, even when
    /// the catalog has no hy2 sibling.
    static func shouldOfferRetryAndRoute(
        protectionBlocked: Bool,
        connecting: Bool,
        disconnecting: Bool,
        hasFailureRecord: Bool
    ) -> Bool {
        hasFailureRecord && !protectionBlocked && !connecting && !disconnecting
    }

    /// While protection stays blocked the retry row has no route picker. When
    /// the selected exit did not answer, retrying the same server repeats the
    /// failure, so the pick-another-server action is offered there too.
    static func shouldOfferRouteWhileBlocked(
        protectionBlocked: Bool,
        connecting: Bool,
        disconnecting: Bool,
        code: ProtectedFailureCode?
    ) -> Bool {
        protectionBlocked && !connecting && !disconnecting && code == .coreExitUnreachable
    }
}
