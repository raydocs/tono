import AppKit
import SwiftUI

struct DashboardView: View {
    @Environment(AppState.self) private var appState
    @Environment(\.colorScheme) private var colorScheme
    @SeaDisplayPreferences private var displayPreferences
    private var reduceMotion: Bool { displayPreferences.reduceMotion }
    @Environment(\.seaSceneInWindow) private var sceneInWindow
    @SeaAppearancePreference private var showsSeaAppearance
    @AppStorage(SeaAppearance.motionKey, store: AppProfile.defaults)
    private var seaMotionMode = "Auto"
    @Namespace private var dashboardNS
    @State private var trafficHistory = TrafficHistory()
    @State private var showsDataUsagePopover = false
    @State private var showsSeaDetails = false
    @State private var showsSeaSteps = false
    @State private var isTrafficCardHovered = false
    @State private var lastAnnouncedStateKey: String?
    /// When the pill last flipped into connecting. A click that lands within
    /// `cancelGraceInterval` of that moment is ignored: the pill is now the
    /// Cancel control while connecting, so without this a double-click on
    /// Connect would cancel the attempt and release fail-closed protection.
    @State private var connectingSince: Date?
    private static let cancelGraceInterval: TimeInterval = 1.2

    var body: some View {
        Group {
            if showsSeaAppearance { seaDashboard } else { legacyDashboard }
        }
        .task { await appState.refreshSelectiveAIRecovery() }
        .background {
            if showsSeaAppearance && !sceneInWindow {
                SeaScene(phase: seaPhase, motionEnabled: SeaAppearance.animates(
                    seaMotionMode, reduceMotion: reduceMotion
                ), progress: appState.isConnecting ? SeaSceneParameters.progress(for: appState.connectionStage) : nil,
                   traffic: { [appState] in appState.seaTrafficSample })
            }
        }
        .contentShape(Rectangle())
        // Surfaces swap with the critically damped contract spring; the one
        // overshoot in the app belongs to the connected glow, not the layout.
        .animation(showsSeaAppearance ? nil : TonoMotion.surfaceIn(reduceMotion: reduceMotion), value: appState.isConnected)
        .animation(showsSeaAppearance ? nil : TonoMotion.surfaceIn(reduceMotion: reduceMotion), value: showsConnectionDetails)
        .onChange(of: appState.isConnecting) { _, connecting in
            connectingSince = connecting ? Date() : nil
        }
        .onChange(of: appState.isConnected) { _, connected in
            if !connected {
                appState.networkInfo = NetworkInfo()
            }
        }
        .onChange(of: voiceOverAnnouncementKey) { _, newKey in
            guard let previous = lastAnnouncedStateKey, previous != newKey else { return }
            lastAnnouncedStateKey = newKey
            let headline = String(localized: String.LocalizationValue(seaStatusKey))
            let announcement = seaSummary.isEmpty ? headline : "\(headline). \(seaSummary)"
            AccessibilityNotification.Announcement(announcement).post()
        }
        .onAppear {
            if appState.isConnecting, connectingSince == nil {
                connectingSince = Date()
            }
            if lastAnnouncedStateKey == nil {
                lastAnnouncedStateKey = voiceOverAnnouncementKey
            }
            appState.updateIncomplete = UpdateHandoffStore.showsIncompleteUpdate()
        }
    }

    private var voiceOverAnnouncementKey: String {
        "\(seaStatusKey)|\(appState.isRecoveringProtectedConnection)|\(appState.lastConnectionFailure != nil)"
    }

    private var legacyDashboard: some View {
        GlassEffectContainer(spacing: 24) {
            VStack(spacing: 0) {
                dashboardHeader

                if appState.updateIncomplete {
                    Text(UpdateHandoffStore.incompleteUpdateCopy)
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(TonoStatus.blocked)
                        .multilineTextAlignment(.center)
                        .padding(.top, 12)
                        .accessibilityIdentifier("updateIncompleteNotice")
                }

                // Center: ConnectPill + ActiveNodeCard
                Spacer(minLength: 12)

                VStack(alignment: .center, spacing: 24) {
                    RecoveryNotice(appState: appState)
                        .frame(maxWidth: 520, alignment: .leading)
                    ConnectPill(isConnected: Binding(
                        get: { appState.isConnected },
                        set: { newValue in
                            if appState.isConnecting {
                                // Same path as ConnectionProgressCard's
                                // "Cancel and restore internet" — no extra
                                // confirmation; the card does not confirm.
                                // Ignore the first moments so a double-click
                                // on Connect cannot turn into a cancel.
                                guard let since = connectingSince,
                                      Date().timeIntervalSince(since) >= Self.cancelGraceInterval else {
                                    return
                                }
                                appState.restoreInternet()
                            } else if appState.isProtectionBlocked
                                        || appState.isProtectionUnconfirmed {
                                appState.restoreInternet()
                            } else if newValue {
                                appState.userConnect()
                            } else {
                                appState.disconnect(releaseKillSwitch: true)
                            }
                        }
                    ), isConnecting: appState.isConnecting,
                       isDisconnecting: appState.isDisconnecting,
                       isProtectionBlocked: appState.isProtectionBlocked
                           && !appState.isProtectionBlockUnreadable,
                       isProtectionUnconfirmed: appState.isProtectionUnconfirmed
                           || appState.isProtectionBlockUnreadable,
                       isRecovering: appState.isRecoveringProtectedConnection,
                       connectionStage: appState.connectionStage,
                       disconnectionStage: appState.disconnectionStage,
                       nodeName: appState.activeNode?.name ?? appState.proxyService.activeNodeName,
                       nodeLatency: (appState.activeNode?.name ?? appState.proxyService.activeNodeName)
                           .map(appState.proxyService.latency(forNodeNamed:)) ?? 0)
                        .glassEffectID("pill", in: dashboardNS)

                    if showsConnectionDetails {
                        ConnectionProgressCard(appState: appState)
                            .glassEffectID("connection-progress", in: dashboardNS)
                            .glassEffectTransition(.materialize)
                            .transition(TonoMotion.surfaceTransition)
                    } else if let nodeName = appState.activeNode?.name ?? appState.proxyService.activeNodeName {
                        let nodeLatency = appState.proxyService.latency(forNodeNamed: nodeName)
                        ActiveNodeCard(
                            nodeName: nodeName,
                            groupName: appState.isConnected ? appState.proxyService.activeGroupName : String(localized: "Ready to connect"),
                            latency: nodeLatency,
                            eyebrow: appState.isConnected ? "ACTIVE SERVER" : "SELECTED SERVER",
                            isConnected: appState.isConnected,
                            isClaudeHomeActive: appState.isClaudeHomeActive,
                            claudeHomeHost: appState.residentialHomeHost,
                            onSwitch: { appState.selectedPage = .proxies }
                        )
                            .glassEffectID("card", in: dashboardNS)
                            .glassEffectTransition(.materialize)
                            .transition(TonoMotion.surfaceTransition)
                    }

                    if !showsConnectionDetails {
                        RouteChoicesView()
                    }
                }
                .frame(maxWidth: .infinity, alignment: .center)

                Spacer(minLength: 12)

                if !showsConnectionDetails {
                    dashboardOverview
                    if appState.isConnected {
                        networkInfoBar
                    }
                }
            }
            .padding(.horizontal, 32)
            .padding(.vertical, 12)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    private var seaStatusKey: String {
        SeaStatusWords.key(kind: MenuBarProtectionStatus(appState).kind, connected: appState.isConnected, protectionBlocked: appState.isProtectionBlocked,
            unknown: appState.isProtectionUnconfirmed || appState.isProtectionBlockUnreadable,
            disconnecting: appState.isDisconnecting)
    }

    private var seaDashboard: some View {
        GeometryReader { geometry in
            ScrollView(.vertical) {
                VStack(alignment: .leading, spacing: 20) {
                    seaDashboardHeader
                    if appState.updateIncomplete {
                        Text(UpdateHandoffStore.incompleteUpdateCopy)
                            .font(.system(size: 13, weight: .medium)).foregroundStyle(SeaTheme.warm)
                            .fixedSize(horizontal: false, vertical: true)
                            .padding(.horizontal, 12)
                            .padding(.vertical, 9)
                            .background(
                                displayPreferences.reduceTransparency ? SeaTheme.opaqueAttention : SeaTheme.warm.opacity(0.08),
                                in: RoundedRectangle(cornerRadius: 12, style: .continuous)
                            )
                            .overlay {
                                RoundedRectangle(cornerRadius: 12, style: .continuous)
                                    .strokeBorder(SeaTheme.warm.opacity(displayPreferences.contrast == .increased ? 0.55 : 0.24), lineWidth: 0.75)
                            }
                            .accessibilityIdentifier("updateIncompleteNotice")
                    }
                    if appState.selectiveAIRecoveryPending && !appState.isConnected {
                        VStack(alignment: .leading, spacing: 10) {
                            Text("AI recovery rules may still be active. Restore internet to remove them.")
                                .font(.callout).foregroundStyle(SeaTheme.warm)
                                .fixedSize(horizontal: false, vertical: true)
                            if Self.showsInlineSelectiveAIRecoveryButton(
                                seaAttentionActions: seaAttentionActions,
                                isConnecting: appState.isConnecting,
                                isDisconnecting: appState.isDisconnecting,
                                isProtectionBlocked: appState.isProtectionBlocked,
                                isProtectionUnconfirmed: appState.isProtectionUnconfirmed,
                                isProtectionBlockUnreadable: appState.isProtectionBlockUnreadable
                            ) {
                                Button("Restore normal internet") { appState.restoreInternet() }
                                    .buttonStyle(SeaHomePillStyle(primary: false))
                                    .disabled(appState.connectionCoordinator.preemptiveReleaseTask != nil)
                            }
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 12)
                        .background(
                            displayPreferences.reduceTransparency ? SeaTheme.opaqueAttention : SeaTheme.warm.opacity(0.08),
                            in: RoundedRectangle(cornerRadius: 14, style: .continuous)
                        )
                        .overlay {
                            RoundedRectangle(cornerRadius: 14, style: .continuous)
                                .strokeBorder(SeaTheme.warm.opacity(displayPreferences.contrast == .increased ? 0.55 : 0.24), lineWidth: 0.75)
                        }
                        .accessibilityIdentifier("selectiveAIRecoveryNotice")
                    }
                    if appState.isConnecting { seaStageDots }
                    HStack(spacing: 12) {
                        if seaAttentionActions {
                            seaRetryAction
                            Button("Restore normal internet") { appState.restoreInternet() }
                                .buttonStyle(SeaHomePillStyle(primary: false))
                                .disabled(appState.connectionCoordinator.preemptiveReleaseTask != nil)
                                .modifier(SeaHomeActionShortcut(ownsShortcut: appState.isProtectionBlocked
                                    || appState.isProtectionUnconfirmed || appState.isProtectionBlockUnreadable))
                        } else {
                            seaConnectionAction
                            seaLineChip
                        }
                    }
                    if appState.isDisconnecting {
                        Button("Restore normal internet") { appState.restoreInternet() }
                            .buttonStyle(SeaHomePillStyle(primary: false))
                            .disabled(appState.connectionCoordinator.preemptiveReleaseTask != nil)
                            .accessibilityIdentifier("seaDisconnectingRestoreInternet")
                    }
                    RecoveryNotice(appState: appState)
                        .frame(maxWidth: 520, alignment: .leading)
                    if appState.isConnecting {
                        DisclosureGroup("View steps", isExpanded: $showsSeaSteps) {
                            ConnectionProgressCard(appState: appState, primaryActionInHeader: true, homePresentation: true)
                        }
                        .disclosureGroupStyle(SeaDisclosureStyle())
                        .font(.system(size: 13)).frame(maxWidth: 520, alignment: .leading)
                    } else if showsConnectionDetails {
                        ConnectionProgressCard(appState: appState, primaryActionInHeader: true, homePresentation: true)
                            .frame(maxWidth: 520, alignment: .leading)
                    }
                    Spacer(minLength: 24)
                    HStack(alignment: .bottom) {
                        if appState.isConnected {
                            if appState.trafficFeedLive {
                                Text("↓ \(TonoByteFormat.rate(appState.trafficStats.downloadSpeed)) · ↑ \(TonoByteFormat.rate(appState.trafficStats.uploadSpeed)) · \(String(localized: "This connection")) \(TonoByteFormat.bytes(appState.trafficStats.totalUpload + appState.trafficStats.totalDownload))")
                                    .font(.system(size: 13)).monospacedDigit()
                                    .foregroundStyle(SeaTheme.muted)
                            } else {
                                Text("Reading traffic…")
                                    .font(.system(size: 13))
                                    .foregroundStyle(SeaTheme.tertiary)
                            }
                        }
                        Spacer(minLength: 12)
                        SeaDetailsTriggerButton(reduceMotion: reduceMotion) { showsSeaDetails = true }
                            .accessibilityIdentifier("seaDashboardDetails")
                    }
                }
                .foregroundStyle(SeaTheme.text)
                .frame(maxWidth: .infinity, minHeight: max(0, geometry.size.height - 64), alignment: .topLeading)
                .padding(32)
            }
        }
        .environment(\.colorScheme, .dark)
        .preferredColorScheme(.dark)
        .sheet(isPresented: $showsSeaDetails) {
            ScrollView {
                VStack(alignment: .leading, spacing: 20) {
                    HStack {
                        SeaPageHeading(title: "Details")
                        Spacer()
                        Button("Close") { showsSeaDetails = false }
                            .buttonStyle(SeaButtonStyle(variant: .quiet, size: .row))
                            .keyboardShortcut(.cancelAction)
                    }
                    if let name = appState.activeNode?.name ?? appState.proxyService.activeNodeName {
                        ActiveNodeCard(nodeName: name,
                            groupName: appState.isConnected ? appState.proxyService.activeGroupName : String(localized: "Ready to connect"),
                            latency: appState.proxyService.latency(forNodeNamed: name),
                            eyebrow: appState.isConnected ? "ACTIVE SERVER" : "SELECTED SERVER",
                            isConnected: appState.isConnected, isClaudeHomeActive: appState.isClaudeHomeActive,
                            claudeHomeHost: appState.residentialHomeHost,
                            onSwitch: { showsSeaDetails = false; appState.selectedPage = .proxies })
                    }
                    RouteChoicesView()
                    dashboardOverview
                    if appState.isConnected { networkInfoBar }
                }
                .padding(24).frame(minWidth: 560, maxWidth: 760)
            }
            .frame(minWidth: 560, idealWidth: 640, maxWidth: 760,
                   minHeight: 360, idealHeight: 520, maxHeight: 640)
            .background(SeaSecondaryScene())
            .environment(\.colorScheme, .dark).preferredColorScheme(.dark)
        }
    }

    @ViewBuilder
    private var seaConnectionAction: some View {
        let quiet = appState.isConnected || appState.isConnecting || appState.isDisconnecting
            || appState.isProtectionBlocked || appState.isProtectionUnconfirmed || appState.isProtectionBlockUnreadable
        let title = appState.isDisconnecting ? String(localized: "Disconnecting…")
            : appState.isConnecting ? String(localized: "Cancel connection")
            : (appState.isProtectionBlocked || appState.isProtectionUnconfirmed || appState.isProtectionBlockUnreadable) ? String(localized: "Restore internet")
            : appState.isConnected ? String(localized: "Disconnect")
            : appState.lastConnectionFailure != nil ? String(localized: "Retry now") : String(localized: "Connect")
        Button(title, action: seaToggleConnection)
            .buttonStyle(SeaHomePillStyle(primary: !quiet))
            .disabled(
                appState.isDisconnecting
                    || appState.connectionCoordinator.preemptiveReleaseTask != nil
                    || (!quiet && appState.lastConnectionFailure != nil && !appState.isTonoReady)
            )
            .modifier(ConnectPillKeyboardShortcut(isConnecting: appState.isConnecting,
                                                isDisconnecting: appState.isDisconnecting))
    }

    static func showsInlineSelectiveAIRecoveryButton(
        seaAttentionActions: Bool,
        isConnecting: Bool,
        isDisconnecting: Bool,
        isProtectionBlocked: Bool,
        isProtectionUnconfirmed: Bool,
        isProtectionBlockUnreadable: Bool
    ) -> Bool {
        !seaAttentionActions
            && !isConnecting
            && !isDisconnecting
            && !isProtectionBlocked
            && !isProtectionUnconfirmed
            && !isProtectionBlockUnreadable
    }

    private var seaAttentionActions: Bool {
        !appState.isConnecting && !appState.isDisconnecting && (appState.isProtectionBlocked
            || ReleasedConnectFailureActions.shouldOfferRetryAndRoute(
                protectionBlocked: appState.isProtectionBlocked, connecting: appState.isConnecting,
                disconnecting: appState.isDisconnecting, hasFailureRecord: appState.lastConnectionFailure != nil))
    }

    @ViewBuilder private var seaRetryAction: some View {
        if appState.isProtectionBlocked {
            Button(appState.protectedReconnectPausedForUserAction ? "Repair and reconnect" : "Retry now") {
                appState.retryProtectedConnectionNow()
            }
            .buttonStyle(SeaHomePillStyle(primary: true))
            .disabled(!appState.isTonoReady || appState.isDisconnecting)
        } else {
            Button("Retry now") { appState.userConnect() }
                .buttonStyle(SeaHomePillStyle(primary: true))
                .disabled(!appState.isTonoReady || appState.isDisconnecting)
                .modifier(SeaHomeActionShortcut(ownsShortcut: !appState.isProtectionUnconfirmed
                    && !appState.isProtectionBlockUnreadable))
        }
    }

    private var seaStageDots: some View {
        HStack(spacing: 6) {
            ForEach(ConnectionStage.allCases, id: \.self) { stage in
                let isCurrent = stage == appState.connectionStage
                let isDone = appState.completedConnectionStages.contains(stage)
                Capsule()
                    .fill(isCurrent ? Color(hex: "FFF3D4")
                        : isDone ? Color(hex: "FFD9A0") : .white.opacity(0.28))
                    .frame(width: isCurrent ? 14 : 6, height: 6)
                    .shadow(color: isCurrent ? Color(hex: "FFF3D4").opacity(0.45) : .clear, radius: 4)
            }
        }
        .accessibilityLabel(Text(appState.connectionStage.localizedTitle))
        .animation(TonoMotion.stateChange(reduceMotion: reduceMotion), value: appState.connectionStage)
    }

    private func seaToggleConnection() {
        if appState.isConnecting {
            guard let since = connectingSince,
                  Date().timeIntervalSince(since) >= Self.cancelGraceInterval else { return }
            appState.restoreInternet()
        } else if appState.isProtectionBlocked || appState.isProtectionUnconfirmed || appState.isProtectionBlockUnreadable {
            appState.restoreInternet()
        } else if !appState.isConnected {
            appState.userConnect()
        } else {
            appState.disconnect(releaseKillSwitch: true)
        }
    }

    private var seaLineChip: some View {
        Button { appState.selectedPage = .proxies } label: {
            HStack(spacing: 8) {
                if appState.switchingNodeId != nil {
                    ProgressView().controlSize(.mini)
                    Text("Switching server…").lineLimit(1)
                } else {
                    Circle().fill(seaPhase == .day ? SeaTheme.warm : SeaTheme.cool.opacity(0.65))
                        .frame(width: 6, height: 6).accessibilityHidden(true)
                    if let name = appState.activeNode?.name ?? appState.proxyService.activeNodeName {
                        Text(nodeRouteTitle(for: name)).lineLimit(1)
                        let runtime = appState.proxyService.node(named: name)
                        SeaHomeLatencyReading(sample: appState.proxyService.lastExitSample,
                            name: name, failed: runtime?.lastTestFailed == true)
                            .layoutPriority(1)
                    } else { Text("No server selected") }
                }
                SeaChevron(expanded: true)
                    .layoutPriority(1)
            }
            .font(.system(size: 13, weight: .medium)).foregroundStyle(SeaTheme.text)
        }
        .buttonStyle(SeaHomePillStyle(primary: false)).frame(maxWidth: 420, alignment: .leading)
        .pointerStyle(.link)
        .accessibilityHint("Choose another route")
    }

    private var seaPhase: SeaPresentationPhase {
        SeaPresentationPhase.resolve(
            status: MenuBarProtectionStatus(appState).kind,
            disconnecting: appState.isDisconnecting,
            failed: appState.lastConnectionFailure != nil
        )
    }

    private var seaDashboardHeader: some View {
        SeaHomeHeaderWordsView(title: seaStatusKey, summary: seaSummary, reduceMotion: reduceMotion)
            .frame(maxWidth: .infinity, alignment: .leading)
    }

    private var seaSummary: String {
        if appState.isConnecting { return String(localized: "Securing your connection") }
        if appState.isDisconnecting { return String(localized: "Finishing network transition") }
        if appState.isRecoveringProtectedConnection {
            return String(localized: "Recovering protected connection…")
        }
        if MenuBarProtectionStatus(appState).kind == .blocked && !appState.isProtectionBlocked {
            return String(localized: "Connection needs attention")
        }
        if appState.lastConnectionFailure != nil && !appState.isConnected {
            return String(localized: "Connection needs attention")
        }
        return protectionDetail
    }

    private var dashboardHeader: some View {
        HStack(alignment: .top, spacing: 12) {
            VStack(alignment: .leading, spacing: 4) {
                Text("Dashboard")
                    .font(.system(size: 24, weight: .semibold))

                Text("Reality cloud protection")
                    .font(.system(size: 13, weight: .medium))
                    .foregroundStyle(.secondary)
            }

            Spacer(minLength: 8)

            HStack(spacing: 7) {
                Circle()
                    .fill(statusBadgeColor)
                    .frame(width: 7, height: 7)
                    .shadow(color: statusBadgeColor.opacity(0.45), radius: 3)

                Text(statusBadgeTitle)
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(.secondary)
            }
            .padding(.horizontal, 11)
            .padding(.vertical, 7)
            .background(statusBadgeColor.opacity(0.10), in: Capsule())
            .overlay {
                Capsule()
                    .strokeBorder(statusBadgeColor.opacity(0.18), lineWidth: 1)
            }
        }
    }

    private var dashboardOverview: some View {
        HStack(spacing: 10) {
            DashboardStatCard(
                title: "Protection",
                value: protectionValue,
                detail: protectionDetail,
                systemImage: appState.isConnected ? "sun.horizon.fill" : "sun.horizon",
                tint: appState.isConnected ? TonoStatus.positive : TonoStatus.neutral
            )

            DashboardStatCard(
                title: "Server pool",
                value: serverPoolValue,
                detail: serverPoolDetail,
                systemImage: "globe",
                tint: Color(hex: "32ADE6")
            )

            Button {
                showsDataUsagePopover.toggle()
            } label: {
                DashboardStatCard(
                    title: "Live traffic",
                    value: trafficSummaryValue,
                    detail: trafficSummaryDetail,
                    systemImage: "waveform.path.ecg",
                    tint: showsSeaAppearance ? SeaTheme.cool : Color(hex: "5856D6"),
                    hovered: isTrafficCardHovered
                )
            }
            .buttonStyle(.plain)
            .onHover { isTrafficCardHovered = $0 }
            .animation(TonoMotion.hover(reduceMotion: reduceMotion), value: isTrafficCardHovered)
            .popover(isPresented: $showsDataUsagePopover, arrowEdge: .top) {
                DataUsageSummaryView(appState: appState, isCard: false)
                    .padding(16)
                    .frame(width: 320)
            }
            .help("View data usage summary")
        }
    }

    private var statusBadgeTitle: LocalizedStringKey {
        if appState.isConnecting { return "Connecting" }
        if appState.isDisconnecting { return "Disconnecting" }
        if appState.isProtectionBlockUnreadable { return "Protection unknown" }
        if appState.isProtectionBlocked { return "Protected offline" }
        if appState.isProtectionUnconfirmed { return "Protection unknown" }
        if isDegradedWhileConnected { return isListedAIScope ? "Degraded" : "Protected — exit degraded" }
        guard appState.isConnected else { return "Standby" }
        return isListedAIScope ? "AI protected" : "Protected"
    }

    /// The verified session protects listed AI only (decision 130). Read
    /// from the captured session, not the saved Settings choice.
    private var isListedAIScope: Bool {
        appState.sessionProtectionScope == .listedAI
    }

    private var statusBadgeColor: Color {
        if appState.isConnecting || appState.isDisconnecting { return TonoBrand.accent }
        if appState.isProtectionBlocked || appState.isProtectionUnconfirmed {
            return TonoStatus.blocked
        }
        if isDegradedWhileConnected { return TonoStatus.blocked }
        return appState.isConnected ? TonoStatus.positive : TonoStatus.neutral
    }

    /// The health loop marks a degraded exit on its first failed probe, well
    /// before the second failure triggers failover. Only the menu bar used to
    /// show it, so the main window stayed green while traffic was stalling.
    private var isDegradedWhileConnected: Bool {
        appState.isConnected
            && appState.isProxyDegraded
            && !appState.isConnecting
            && !appState.isDisconnecting
    }

    private var protectionValue: String {
        if appState.isConnecting { return String(localized: "Connecting") }
        if appState.isDisconnecting { return String(localized: "Finishing") }
        if appState.isProtectionBlockUnreadable { return String(localized: "Unknown") }
        if appState.isProtectionBlocked { return String(localized: "Offline") }
        if appState.isProtectionUnconfirmed { return String(localized: "Unknown") }
        if isDegradedWhileConnected { return String(localized: "Degraded") }
        guard appState.isConnected else { return String(localized: "Standby") }
        return isListedAIScope
            ? String(localized: "AI protected")
            : String(localized: "Protected")
    }

    private var protectionDetail: String {
        Self.protectionDetail(for: appState)
    }

    @MainActor
    static func protectionDetail(for appState: AppState) -> String {
        if appState.isDisconnecting { return String(localized: "Finishing") }
        if appState.isConnecting { return String(localized: "Connecting") }
        if appState.isProtectedReconnectScheduled { return String(localized: "Waiting to retry…") }
        if appState.isProtectionBlockUnreadable {
            return String(localized: "Direct traffic may be blocked")
        }
        if appState.isProtectionBlocked {
            return String(localized: "Direct traffic blocked")
        }
        if appState.isProtectionUnconfirmed {
            return String(localized: "Direct traffic may be blocked")
        }
        if appState.isConnected && appState.isProxyDegraded && !appState.isConnecting && !appState.isDisconnecting {
            return String(localized: "Exit not responding — checking")
        }
        if appState.isConnected {
            return appState.sessionProtectionScope == .listedAI
                ? String(localized: "Listed AI protected · unmatched traffic direct")
                : String(localized: "Traffic is routed")
        }
        return String(localized: "Ready to connect")
    }

    private var serverPoolValue: String {
        let count = appState.managedCatalogNodeCount
        return count > 0
            ? String(localized: "\(count) exits")
            : String(localized: "Loading")
    }

    private var serverPoolDetail: String {
        appState.managedCatalogNodeCount > 0
            ? String(localized: "Verified catalog")
            : String(localized: "Refreshing catalog")
    }

    private var trafficSummaryValue: String {
        guard appState.isConnected else { return String(localized: "Idle") }
        if !appState.trafficFeedLive {
            return String(localized: "Reading traffic…")
        }
        let speed = max(appState.trafficStats.uploadSpeed, appState.trafficStats.downloadSpeed)
        return speed > 0 ? formatSpeed(speed) : String(localized: "Connected")
    }

    private var trafficSummaryDetail: String {
        guard appState.isConnected else { return String(localized: "No active route") }
        if !appState.trafficFeedLive {
            return String(localized: "Dashboard has not reached the core yet — retrying")
        }
        return String(localized: "\(appState.trafficStats.activeConnections) active")
    }

    private var showsConnectionDetails: Bool {
        appState.isConnecting
            || appState.isDisconnecting
            || appState.isProtectionBlocked
            || appState.lastConnectionFailure != nil
    }


    // MARK: - Network Info Bar

    private var networkInfoBar: some View {
        HStack(spacing: 14) {
            infoItem(label: "IP", value: appState.networkInfo.ip)
            infoItem(label: "Network", value: appState.networkInfo.org)
            infoItem(label: "Location", value: locationDisplayValue)
            infoItem(label: "DNS", value: ProtectedDNSContract.server)
                .help(
                    "System DNS: \(ProtectedDNSContract.server) · "
                        + "Upstream: 1.1.1.1 / 8.8.8.8 DoH via the protected exit"
                )
            // The residential lane carries the assistant traffic (Claude,
            // ChatGPT, Grok). Whenever the cloud has assigned one, keep its
            // address visible — the customer paid for that line to exist.
            if let homeHost = appState.residentialHomeHost {
                HStack(alignment: .top, spacing: 5) {
                    Image(systemName: "wifi")
                        .font(.system(size: 9, weight: .semibold))
                        .foregroundStyle(Color(hex: "BF5AF2"))
                        .padding(.top, 1)
                    infoItem(label: "Home line", value: homeHost)
                }
                .help("Claude, ChatGPT and Grok egress through this residential line.")
            }

            Spacer(minLength: 8)

            // Keep the sparkline and rates at intrinsic width. The four info
            // columns share leftover space; without this priority the rates
            // wrap to one glyph per line in a ~700pt content column.
            HStack(spacing: 10) {
                TrafficSparkline(
                    history: trafficHistory,
                    isLive: appState.isConnected && appState.trafficFeedLive
                )

                VStack(alignment: .trailing, spacing: 2) {
                    speedReadout(
                        systemImage: "arrow.up",
                        speed: appState.trafficStats.uploadSpeed
                    )
                    speedReadout(
                        systemImage: "arrow.down",
                        speed: appState.trafficStats.downloadSpeed
                    )
                }
                .fixedSize()
            }
            .layoutPriority(1)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        // Same width and glass as the stat cards above — the bar is part of
        // the same bottom cluster, not a separate patch.
        .background(
            displayPreferences.reduceTransparency
                ? AnyShapeStyle(colorScheme == .dark ? SeaTheme.opaquePanel : Color(nsColor: .controlBackgroundColor))
                : AnyShapeStyle(.white.opacity(colorScheme == .dark ? 0.055 : 0.5)),
            in: RoundedRectangle(cornerRadius: 14, style: .continuous)
        )
        .overlay {
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .strokeBorder(
                    .white.opacity(displayPreferences.contrast == .increased ? 0.45 : (colorScheme == .dark ? 0.12 : 0.7)),
                    lineWidth: displayPreferences.contrast == .increased ? 1 : 0.65
                )
        }
        .padding(.top, 10)
        .task {
            // AppState publishes only the newest reading, so sample on a fixed
            // cadence: an idle stretch is as meaningful to the series as a spike.
            while !Task.isCancelled {
                // Only plot readings the feed actually delivered. Sampling
                // while it is down drew a flat zero line that looks like a
                // measured idle stretch.
                if appState.trafficFeedLive {
                    trafficHistory.record(
                        up: appState.trafficStats.uploadSpeed,
                        down: appState.trafficStats.downloadSpeed
                    )
                }
                try? await Task.sleep(for: .seconds(1))
            }
        }
    }

    private var locationDisplayValue: String {
        let loc = appState.networkInfo.location
        guard loc != "--" && !loc.isEmpty else { return "--" }
        let candidate = loc.split(separator: ",").last?
            .trimmingCharacters(in: .whitespaces) ?? loc
        if let flag = UnicodeCountryFlag.emoji(for: candidate) {
            return "\(flag) \(loc)"
        }
        return loc
    }

    private func infoItem(label: LocalizedStringKey, value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label)
                .font(.system(size: 11, weight: .semibold))
                .foregroundStyle(.tertiary)
                .textCase(.uppercase)
            Text(value)
                .font(.system(size: 12, weight: .medium)).monospacedDigit()
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .truncationMode(.tail)
        }
        .frame(minWidth: 0, maxWidth: .infinity, alignment: .leading)
    }

    private func speedReadout(systemImage: String, speed: Int64) -> some View {
        HStack(spacing: 4) {
            Image(systemName: systemImage)
                .font(.system(size: 9, weight: .bold))
            Text(formatSpeed(speed))
                .font(.system(size: 11, design: showsSeaAppearance ? .default : .monospaced)).monospacedDigit()
        }
        .foregroundStyle(.secondary)
        .lineLimit(1)
    }

    private func formatSpeed(_ bytesPerSec: Int64) -> String {
        TonoByteFormat.rate(bytesPerSec)
    }
}

private struct ConnectionProgressCard: View {
    @SeaAppearancePreference private var seaAppearance
    @Bindable var appState: AppState
    var primaryActionInHeader = false
    var homePresentation = false
    @SeaDisplayPreferences private var displayPreferences
    @State private var failureDetailsExpanded = false
    private var reduceMotion: Bool { displayPreferences.reduceMotion }

    var body: some View {
        // Only the elapsed and retry counters read the clock; a shown failure or idle card
        // does not rebuild every second. A schedule change can hand back an old entry, so the
        // header reads the later of it and now.
        TimelineView(.periodic(from: .now, by: needsClock ? 1 : 3_600)) { context in
            VStack(alignment: .leading, spacing: 12) {
                header(now: max(context.date, .now))
                if homePresentation && appState.isProtectionBlockUnreadable {
                    Text("Tono's network helper is not answering this copy of Tono, so Tono cannot tell whether direct traffic is still blocked. Repair and reconnect from the dashboard, or restore internet here.")
                        .font(.system(size: 12)).foregroundStyle(SeaTheme.muted)
                        .fixedSize(horizontal: false, vertical: true)
                }

                if appState.isConnecting && !homePresentation {
                    stageDots
                }

                if !highlightedStages.isEmpty {
                    Divider().opacity(0.45)

                    VStack(alignment: .leading, spacing: 8) {
                        ForEach(highlightedStages, id: \.self) { stage in
                            stageRow(stage)
                        }
                    }
                }

                if !appState.isConnecting,
                   !appState.isDisconnecting,
                   let failure = appState.lastConnectionFailure {
                    failureBlock(failure)
                }

                actionRow
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 14)
            .frame(maxWidth: 520, alignment: .leading)
            .background {
                if homePresentation {
                    let opaque = displayPreferences.reduceTransparency || displayPreferences.contrast == .increased
                    RoundedRectangle(cornerRadius: 18, style: .continuous)
                        .fill(opaque
                            ? AnyShapeStyle(SeaTheme.opaquePanel)
                            : AnyShapeStyle(LinearGradient(
                                colors: [Color(hex: "1B1318").opacity(0.84), Color(hex: "130E14").opacity(0.90)],
                                startPoint: .top, endPoint: .bottom
                            )))
                } else if displayPreferences.reduceTransparency {
                    RoundedRectangle(cornerRadius: 18, style: .continuous)
                        .fill(SeaTheme.opaquePanel)
                }
            }
            .overlay {
                if homePresentation {
                    let hasFailure = appState.lastConnectionFailure != nil && !appState.isConnecting
                    let accentBorderColor: Color = hasFailure
                        ? (appState.isProtectionBlocked ? SeaTheme.attention : SeaTheme.danger)
                        : .white
                    RoundedRectangle(cornerRadius: 18, style: .continuous)
                        .strokeBorder(
                            displayPreferences.contrast == .increased
                                ? AnyShapeStyle(accentBorderColor.opacity(0.55))
                                : AnyShapeStyle(LinearGradient(
                                    colors: [accentBorderColor.opacity(hasFailure ? 0.28 : 0.18), .white.opacity(0.05)],
                                    startPoint: .top, endPoint: .bottom
                                )),
                            lineWidth: displayPreferences.contrast == .increased ? 1 : 0.75
                        )
                }
            }
            .modifier(ProgressCardGlassEffect(enabled: !homePresentation && !displayPreferences.reduceTransparency, tint: cardTint))
            .shadow(
                color: homePresentation && !displayPreferences.reduceTransparency ? .black.opacity(0.28) : .clear,
                radius: 16, y: 8
            )
            // A failure shifts the tint over 220 ms; it does not snap or shake.
            .animation(
                TonoMotion.stateChange(reduceMotion: reduceMotion),
                value: appState.lastConnectionFailure != nil
            )
        }
    }

    /// One dot per known stage, in order. Discrete on purpose: the stages
    /// take wildly different times, so a time-based bar would leap and stall.
    private var stageDots: some View {
        HStack(spacing: 6) {
            ForEach(ConnectionStage.allCases, id: \.self) { stage in
                let isCurrent = stage == appState.connectionStage
                Capsule()
                    .fill(dotColor(stage))
                    .frame(width: isCurrent ? 14 : 6, height: 6)
            }
        }
        .padding(.leading, 43)
        .accessibilityHidden(true)
        .animation(
            TonoMotion.stateChange(reduceMotion: reduceMotion),
            value: appState.connectionStage
        )
    }

    private func dotColor(_ stage: ConnectionStage) -> Color {
        if appState.completedConnectionStages.contains(stage) { return seaAppearance ? SeaTheme.cool : TonoBrand.accent }
        if stage == appState.connectionStage { return (seaAppearance ? SeaTheme.cool : TonoBrand.accent).opacity(0.55) }
        if appState.lastConnectionFailure?.stage == stage { return TonoStatus.blocked }
        return Color.secondary.opacity(0.35)
    }

    /// Current and failed steps only — listing every pending stage pushes
    /// Restore internet below the fold on the one screen that needs it.
    private var highlightedStages: [ConnectionStage] {
        ConnectionStage.allCases.filter { stage in
            (appState.isConnecting && stage == appState.connectionStage)
                || appState.lastConnectionFailure?.stage == stage
        }
    }

    private var cardTint: Color {
        if appState.lastConnectionFailure != nil, !appState.isConnecting {
            return .orange.opacity(0.08)
        }
        return (seaAppearance ? SeaTheme.cool : TonoBrand.accent).opacity(0.06)
    }

    @ViewBuilder
    private func header(now: Date) -> some View {
        HStack(alignment: .top, spacing: 11) {
            ZStack {
                Circle()
                    .fill(headerColor.opacity(0.14))
                    .frame(width: 32, height: 32)

                if appState.isConnecting || appState.isDisconnecting {
                    ProgressView()
                        .controlSize(.small)
                        .tint(headerColor)
                } else {
                    Image(systemName: "exclamationmark.circle.fill")
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(headerColor)
                }
            }

            VStack(alignment: .leading, spacing: 3) {
                Text(headerTitle)
                    .font(.system(size: 13, weight: .semibold))

                if appState.isConnecting {
                    ZStack(alignment: .leading) {
                        Text(LocalizedStringKey(appState.connectionStage.rawValue))
                            .font(.system(size: 12))
                            .foregroundStyle(.secondary)
                            .id(appState.connectionStage)
                            .transition(TonoMotion.textSwapTransition)
                    }
                    .animation(
                        TonoMotion.textSwap(reduceMotion: reduceMotion),
                        value: appState.connectionStage
                    )
                } else if appState.isDisconnecting {
                    Text(LocalizedStringKey(appState.disconnectionStage.rawValue))
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                } else if let nextAttempt = appState.protectedReconnectNextAttemptAt {
                    Text("Retry \(appState.protectedReconnectAttempt) in \(seconds(until: nextAttempt, now: now))s")
                        .font(.system(size: 12)).monospacedDigit()
                        .foregroundStyle(.secondary)
                } else if let failure = appState.lastConnectionFailure {
                    VStack(alignment: .leading, spacing: 3) {
                        if seaAppearance {
                            // A noun, not the progressive step label: the step
                            // has stopped (Windows `progress.failedAt`).
                            Text("Stopped while \(failure.stage.stepName)")
                                .font(.system(size: 12))
                                .foregroundStyle(.secondary)
                        } else {
                            HStack(spacing: 4) {
                                Text("Failed at")
                                Text(LocalizedStringKey(failure.stage.rawValue))
                            }
                            .font(.system(size: 12))
                            .foregroundStyle(.secondary)
                        }
                        if !appState.isProtectionBlocked {
                            // Customer copy is localized; the support code
                            // lives under Technical details below.
                            Group {
                                if seaAppearance {
                                    Text("Direct internet is available.")
                                } else {
                                    Text("Direct internet is available. Support code TONO_CONNECT_RELEASED.")
                                }
                            }
                            .font(.system(size: 12))
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                } else {
                    Text("Direct traffic remains blocked while Tono waits to retry.")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                }
            }

            Spacer(minLength: 8)

            if let startedAt = activeStartedAt {
                VStack(alignment: .trailing, spacing: 3) {
                    Text("TOTAL \(elapsedSeconds(since: startedAt, now: now))s")
                    if appState.isConnecting,
                       let stageStartedAt = appState.connectionStageStartedAt {
                        Text("STEP \(elapsedSeconds(since: stageStartedAt, now: now))s")
                    }
                }
                .font(.system(size: 11, weight: .semibold, design: seaAppearance ? .default : .monospaced)).monospacedDigit()
                .foregroundStyle(.secondary)
                .padding(.horizontal, 8)
                .padding(.vertical, 5)
                .background(.primary.opacity(0.06), in: RoundedRectangle(cornerRadius: 8))
                .overlay {
                    RoundedRectangle(cornerRadius: 8)
                        .strokeBorder(.white.opacity(0.10), lineWidth: 0.5)
                }
            } else if appState.protectedReconnectAttempt > 0 {
                // Sea: a neutral count, not an orange alarm badge.
                Text("TRY \(appState.protectedReconnectAttempt)")
                    .font(seaAppearance ? .system(size: 11, weight: .medium).monospacedDigit() : .system(size: 10, weight: .bold, design: .rounded).monospacedDigit())
                    .foregroundStyle(seaAppearance ? SeaTheme.muted : headerColor)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .background(seaAppearance ? Color.white.opacity(0.06) : headerColor.opacity(0.10), in: Capsule())
                    .overlay {
                        Capsule()
                            .strokeBorder((seaAppearance ? Color.white : headerColor).opacity(0.14), lineWidth: 0.6)
                    }
            }
        }
    }

    private var headerTitle: LocalizedStringKey {
        if appState.isConnecting {
            return appState.protectedReconnectAttempt > 0
                ? "Reconnecting securely"
                : "Securing your connection"
        }
        if appState.isDisconnecting { return "Finishing network transition" }
        if appState.isProtectedReconnectScheduled { return "Connection interrupted — retrying" }
        return "Connection needs attention"
    }

    private var headerColor: Color {
        if appState.lastConnectionFailure != nil && !appState.isConnecting {
            if seaAppearance {
                return appState.isProtectionBlocked ? SeaTheme.attention : SeaTheme.danger
            }
            return appState.isProtectionBlocked ? .orange : TonoStatus.error
        }
        return seaAppearance ? SeaTheme.cool : TonoBrand.accent
    }

    private var activeStartedAt: Date? {
        if appState.isConnecting { return appState.connectionStartedAt }
        if appState.isDisconnecting { return appState.disconnectionStartedAt }
        return nil
    }

    private var needsClock: Bool {
        activeStartedAt != nil || appState.protectedReconnectNextAttemptAt != nil
    }

    private func stageRow(_ stage: ConnectionStage) -> some View {
        HStack(spacing: 7) {
            stageIcon(stage)
                .frame(width: 14, height: 14)

            Group {
                if seaAppearance, !appState.isConnecting, appState.lastConnectionFailure?.stage == stage {
                    // The failed row names the step; it is no longer "…" in progress.
                    Text(verbatim: stage.stepName.prefix(1).uppercased() + stage.stepName.dropFirst())
                } else {
                    Text(LocalizedStringKey(stage.rawValue))
                }
            }
                .font(.system(size: seaAppearance ? 12 : 10.5, weight: !seaAppearance && stage == appState.connectionStage && appState.isConnecting ? .semibold : .regular))
                .foregroundStyle(stageTextColor(stage))
                .lineLimit(1)
                .minimumScaleFactor(0.76)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    @ViewBuilder
    private func stageIcon(_ stage: ConnectionStage) -> some View {
        if appState.isConnecting, stage == appState.connectionStage {
            ProgressView()
                .controlSize(.mini)
                .scaleEffect(0.72)
        } else if appState.completedConnectionStages.contains(stage) {
            Image(systemName: "checkmark.circle.fill")
                .font(.system(size: 12))
                .foregroundStyle(TonoStatus.connected)
        } else if !appState.isConnecting,
                  appState.lastConnectionFailure?.stage == stage {
            Image(systemName: "xmark.circle.fill")
                .font(.system(size: 12))
                .foregroundStyle(seaAppearance ? SeaTheme.attention : .orange)
        } else {
            Image(systemName: "circle")
                .font(.system(size: 9))
                .foregroundStyle(.tertiary)
        }
    }

    private func stageTextColor(_ stage: ConnectionStage) -> Color {
        if appState.isConnecting, stage == appState.connectionStage { return .primary }
        if appState.completedConnectionStages.contains(stage) { return .secondary }
        if appState.lastConnectionFailure?.stage == stage { return seaAppearance ? SeaTheme.attention : .orange }
        return .secondary.opacity(0.65)
    }

    @ViewBuilder
    private func failureBlock(_ failure: ConnectionFailure) -> some View {
        if seaAppearance {
            let tone = appState.isProtectionBlocked ? SeaTheme.attention : SeaTheme.danger
            // Sea: a quiet smoked box in the system font with clear status border.
            // The support code stays copyable under Technical details.
            VStack(alignment: .leading, spacing: 8) {
                VStack(alignment: .leading, spacing: 5) {
                    HStack(spacing: 6) {
                        Image(systemName: "exclamationmark.circle.fill")
                            .font(.system(size: 11.5, weight: .semibold))
                            .foregroundStyle(tone)
                        Text("What failed")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(SeaTheme.text)
                    }
                    Text(failure.message)
                        .font(.system(size: 12))
                        .foregroundStyle(SeaTheme.text.opacity(0.86))
                        .lineSpacing(2)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
                if !appState.isProtectionBlocked {
                    DisclosureGroup(isExpanded: $failureDetailsExpanded) {
                        Text("Support code \("TONO_CONNECT_RELEASED")")
                            .font(.system(size: 12)).monospacedDigit()
                            .foregroundStyle(SeaTheme.muted)
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(.top, 6)
                    } label: {
                        Text("Technical details")
                            .font(.system(size: 12, weight: .medium))
                            .foregroundStyle(SeaTheme.muted)
                    }
                    .modifier(SeaDisclosureTreatment())
                }
            }
            .padding(12)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                displayPreferences.reduceTransparency ? SeaTheme.opaqueQuiet : .white.opacity(0.055),
                in: RoundedRectangle(cornerRadius: 12, style: .continuous)
            )
            .overlay {
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .strokeBorder(
                        tone.opacity(displayPreferences.contrast == .increased ? 0.55 : 0.24),
                        lineWidth: displayPreferences.contrast == .increased ? 1 : 0.75
                    )
            }
        } else {
            legacyFailureBlock(failure)
        }
    }

    private func legacyFailureBlock(_ failure: ConnectionFailure) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(spacing: 6) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange)
                Text("What failed")
                    .font(.system(size: 11, weight: .semibold))
            }

            Text(failure.message)
                .font(.system(size: 11))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.orange.opacity(0.07), in: RoundedRectangle(cornerRadius: 10))
    }

    @ViewBuilder
    private var actionRow: some View {
        HStack(spacing: 10) {
            if appState.isConnecting {
                if !primaryActionInHeader {
                    Button("Cancel and restore internet") {
                        appState.restoreInternet()
                    }
                    .modifier(SeaActionStyle(variant: .quiet, size: .row, legacy: .bordered))
                    .controlSize(.small)
                    .disabled(appState.connectionCoordinator.preemptiveReleaseTask != nil)
                }
            } else if appState.isProtectionBlocked {
                if !primaryActionInHeader {
                    Button(appState.protectedReconnectPausedForUserAction
                        ? "Repair and reconnect"
                        : "Retry now") {
                        appState.retryProtectedConnectionNow()
                    }
                    .modifier(SeaActionStyle(variant: .primary, size: .row, legacy: .gatePrimary))
                    .controlSize(.small)
                    .disabled(!appState.isTonoReady || appState.isDisconnecting)
                }

                if !primaryActionInHeader {
                    Button("Restore internet") {
                        appState.restoreInternet()
                    }
                    .modifier(SeaActionStyle(variant: .quiet, size: .row, legacy: .bordered))
                    .controlSize(.small)
                    .disabled(appState.connectionCoordinator.preemptiveReleaseTask != nil)
                }

                if ReleasedConnectFailureActions.shouldOfferRouteWhileBlocked(
                    protectionBlocked: appState.isProtectionBlocked,
                    connecting: appState.isConnecting,
                    disconnecting: appState.isDisconnecting,
                    code: appState.lastClassifiedFailure?.code
                ) {
                    Button("Choose another route") {
                        appState.selectedPage = .proxies
                    }
                    .modifier(SeaActionStyle(variant: .quiet, size: .row, legacy: .bordered))
                    .controlSize(.small)
                }

                if appState.shouldOfferManualBackupChannel() {
                    Button("Try backup channel") {
                        appState.tryBackupChannelManually()
                    }
                    .modifier(SeaActionStyle(variant: .quiet, size: .row, legacy: .bordered))
                    .controlSize(.small)
                }
            } else if ReleasedConnectFailureActions.shouldOfferRetryAndRoute(
                protectionBlocked: appState.isProtectionBlocked,
                connecting: appState.isConnecting,
                disconnecting: appState.isDisconnecting,
                hasFailureRecord: appState.lastConnectionFailure != nil
            ) {
                if !primaryActionInHeader {
                    Button("Retry now") {
                        appState.userConnect()
                    }
                    .modifier(SeaActionStyle(variant: .primary, size: .row, legacy: .gatePrimary))
                    .controlSize(.small)
                    .disabled(!appState.isTonoReady || appState.isDisconnecting)
                }

                Button("Choose another route") {
                    appState.selectedPage = .proxies
                }
                .modifier(SeaActionStyle(variant: .quiet, size: .row, legacy: .bordered))
                .controlSize(.small)

                if appState.shouldOfferManualBackupChannel() {
                    Button("Try backup channel") {
                        appState.tryBackupChannelManually()
                    }
                    .modifier(SeaActionStyle(variant: .quiet, size: .row, legacy: .bordered))
                    .controlSize(.small)
                }
            } else if appState.shouldOfferManualBackupChannel() {
                Button("Try backup channel") {
                    appState.tryBackupChannelManually()
                }
                .modifier(SeaActionStyle(variant: .quiet, size: .row, legacy: .bordered))
                .controlSize(.small)
            }

            Spacer()

            if let failure = appState.lastConnectionFailure {
                SeaCardCopyButton(reduceMotion: reduceMotion) {
                    copyFailure(failure)
                }
            }
        }
    }

    private func elapsedSeconds(since date: Date, now: Date) -> Int {
        max(0, Int(now.timeIntervalSince(date)))
    }

    private func seconds(until date: Date, now: Date) -> Int {
        max(0, Int(ceil(date.timeIntervalSince(now))))
    }

    private func copyFailure(_ failure: ConnectionFailure) {
        let build = Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String
            ?? "unknown"
        let server = appState.activeNode?.name
            ?? appState.proxyService.activeNodeName
            ?? "unknown"
        let classified = appState.lastClassifiedFailure
        let code = classified?.code.rawValue ?? "none"
        let stage = classified?.stage ?? failure.stage.rawValue
        let classifiedDetail = classified?.copyableDetail ?? "none"
        let summary = """
        Tono connection report
        Build: \(build)
        Server: \(server)
        Code: \(code)
        Stage: \(stage)
        Failed step: \(failure.stage.rawValue)
        Error: \(failure.message)
        Classified: \(classifiedDetail)
        Retry attempt: \(appState.protectedReconnectAttempt)
        Kill Switch: \(KillSwitchService.isArmed ? "active" : "inactive")
        Recovery command (last resort, restores normal internet):
        sudo /Library/PrivilegedHelperTools/tono-core-helper --emergency-reset
        """
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(summary, forType: .string)
        NSHapticFeedbackManager.defaultPerformer.perform(.generic, performanceTime: .default)
        ToastCenter.shared.show(String(localized: "Copied"), systemImage: "doc.on.doc.fill")
    }
}

private struct ProgressCardGlassEffect: ViewModifier {
    let enabled: Bool
    let tint: Color

    @ViewBuilder func body(content: Content) -> some View {
        if enabled {
            content.glassEffect(.regular.tint(tint), in: RoundedRectangle(cornerRadius: 18, style: .continuous))
        } else {
            content
        }
    }
}

private struct SeaDetailsTriggerButton: View {
    let reduceMotion: Bool
    let action: () -> Void
    @State private var hovered = false

    var body: some View {
        Button(action: action) {
            HStack(spacing: 6) {
                Text("Details")
                SeaChevron(expanded: true)
            }
            .font(.system(size: 13, weight: .medium))
            .foregroundStyle(hovered ? SeaTheme.text : SeaTheme.text.opacity(0.82))
            .padding(.horizontal, 10)
            .padding(.vertical, 5)
            .background(.white.opacity(hovered ? 0.08 : 0), in: Capsule())
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .pointerStyle(.link)
        .onHover { hovered = $0 }
        .animation(TonoMotion.hover(reduceMotion: reduceMotion), value: hovered)
    }
}

private struct SeaCardCopyButton: View {
    let reduceMotion: Bool
    let action: () -> Void
    @State private var hovered = false

    var body: some View {
        Button(action: action) {
            Label("Copy details", systemImage: "doc.on.doc")
                .font(.system(size: 11.5, weight: .medium))
                .foregroundStyle(hovered ? SeaTheme.text : .secondary)
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
                .background(.white.opacity(hovered ? 0.07 : 0), in: Capsule())
                .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .pointerStyle(.link)
        .onHover { hovered = $0 }
        .animation(TonoMotion.hover(reduceMotion: reduceMotion), value: hovered)
    }
}

private struct DashboardStatCard: View {
    @Environment(\.colorScheme) private var colorScheme
    @SeaDisplayPreferences private var displayPreferences
    let title: LocalizedStringKey
    let value: String
    let detail: String
    let systemImage: String
    let tint: Color
    var hovered: Bool = false

    var body: some View {
        HStack(alignment: .top, spacing: 9) {
            Image(systemName: systemImage)
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(tint)
                .frame(width: 28, height: 28)
                .background(tint.opacity(0.14), in: RoundedRectangle(cornerRadius: 9, style: .continuous))

            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(.secondary)
                    .textCase(.uppercase)

                Text(value)
                    .font(.system(size: 13, weight: .semibold)).monospacedDigit()
                    .lineLimit(1)
                    .minimumScaleFactor(0.78)

                Text(detail)
                    .font(.system(size: 10)).monospacedDigit()
                    .foregroundStyle(.tertiary)
                    .lineLimit(1)
                    .minimumScaleFactor(0.72)
            }

            Spacer(minLength: 0)
        }
        .padding(11)
        .frame(maxWidth: .infinity, minHeight: 70, alignment: .leading)
        // One neutral glass for all three cards: the status color lives only
        // in the icon chip. Tinted glass side by side read as mismatched
        // patches, and adjacent Liquid Glass shapes render merge bridges.
        .background(
            displayPreferences.reduceTransparency
                ? AnyShapeStyle(colorScheme == .dark ? (hovered ? SeaTheme.opaqueQuiet : SeaTheme.opaquePanel) : Color(nsColor: .controlBackgroundColor))
                : AnyShapeStyle(.white.opacity(colorScheme == .dark ? (hovered ? 0.085 : 0.055) : (hovered ? 0.62 : 0.50))),
            in: RoundedRectangle(cornerRadius: 14, style: .continuous)
        )
        .overlay {
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .strokeBorder(
                    .white.opacity(displayPreferences.contrast == .increased ? 0.45 : (colorScheme == .dark ? (hovered ? 0.18 : 0.11) : 0.7)),
                    lineWidth: displayPreferences.contrast == .increased ? 1 : 0.65
                )
        }
    }
}

private struct SeaHomeHeaderWordsView: View {
    let title: String
    let summary: String
    let reduceMotion: Bool
    @State private var shownTitle: String
    @State private var shownSummary: String
    @State private var progress = 1.0

    init(title: String, summary: String, reduceMotion: Bool) {
        self.title = title
        self.summary = summary
        self.reduceMotion = reduceMotion
        _shownTitle = State(initialValue: title)
        _shownSummary = State(initialValue: summary)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(LocalizedStringKey(shownTitle))
                .font(.system(size: 52, weight: .light)).tracking(-0.4)
                .lineLimit(1).minimumScaleFactor(0.65)
                .shadow(color: Color(hex: "0C060A").opacity(0.45), radius: 18, y: 2)
                .foregroundStyle(SeaTheme.text)
                .fixedSize(horizontal: false, vertical: true)
                .accessibilityAddTraits(.isHeader)
            Text(shownSummary)
                .font(.system(size: 15)).foregroundStyle(SeaTheme.text.opacity(0.86))
                .frame(maxWidth: 400, alignment: .leading)
                .fixedSize(horizontal: false, vertical: true)
        }
        .modifier(SeaHomeHeaderTransition(progress: progress))
        .task(id: title + "\n" + summary + "\n\(reduceMotion)") {
            if shownTitle == title && shownSummary == summary && !reduceMotion {
                // A quick cancellation can return to the old words while
                // their outgoing fade is still in flight.
                withAnimation(.easeOut(duration: 0.13)) { progress = 1 }
                return
            }
            if !reduceMotion {
                withAnimation(.linear(duration: 0.09)) { progress = 0 }
                do { try await Task.sleep(for: .milliseconds(90)) }
                catch { return }
                guard !Task.isCancelled else { return }
            }
            // One text group, replaced while invisible, never an outgoing
            // and incoming string retained by two different ancestor curves.
            var transaction = Transaction(animation: nil)
            transaction.disablesAnimations = true
            withTransaction(transaction) {
                shownTitle = title
                shownSummary = summary
                progress = reduceMotion ? 1 : 0
            }
            if !reduceMotion {
                withAnimation(.easeOut(duration: 0.13)) { progress = 1 }
            }
        }
    }
}

/// Each half of the sequential swap is invisible below its midpoint.
struct SeaHomeHeaderTransition: AnimatableModifier {
    var progress: Double

    var animatableData: Double {
        get { progress }
        set { progress = newValue }
    }

    static func opacity(at progress: Double) -> Double {
        min(1, max(0, progress * 2 - 1))
    }

    func body(content: Content) -> some View {
        content.opacity(Self.opacity(at: progress))
    }
}

// MARK: - Previews

#Preview("Disconnected") {
    ZStack {
        MeshGradientBackground()
        DashboardView()
    }
    .frame(width: 680, height: 600)
    .environment(AppState())
}

#Preview("Connected") {
    ZStack {
        MeshGradientBackground()
        DashboardView()
    }
    .frame(width: 680, height: 600)
    .environment({
        let state = AppState()
        state.isConnected = true
        state.networkInfo = NetworkInfo(
            ip: "192.0.2.1",
            org: "NTT America, Inc.",
            location: "US"
        )
        return state
    }())
}
