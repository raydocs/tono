import SwiftUI
import ServiceManagement
import AppKit
import Observation

/// Login Items is a process-wide OS setting, not a view-local optimistic choice.
@MainActor @Observable
final class LoginItemPreference {
    static let shared = LoginItemPreference()
    private(set) var status: SMAppService.Status
    private(set) var isUpdating = false
    private(set) var error: String?
    private(set) var saved = false
    private let readStatus: () -> SMAppService.Status
    private let register: () throws -> Void
    private let unregister: () async throws -> Void
    private let defaults: UserDefaults

    init(
        readStatus: @escaping () -> SMAppService.Status = { SMAppService.mainApp.status },
        register: @escaping () throws -> Void = { try SMAppService.mainApp.register() },
        unregister: @escaping () async throws -> Void = { try await SMAppService.mainApp.unregister() },
        defaults: UserDefaults = AppProfile.defaults
    ) {
        self.readStatus = readStatus
        self.register = register
        self.unregister = unregister
        self.defaults = defaults
        status = readStatus()
    }

    var enabled: Bool { status == .enabled }
    var canChange: Bool { !isUpdating && error == nil && (status == .enabled || status == .notRegistered) }

    func refresh() {
        guard !isUpdating else { return }
        let current = readStatus()
        if current != status { saved = false }
        status = current
        if current == .enabled || current == .notRegistered || current == .requiresApproval {
            error = nil
        }
    }

    func setEnabled(_ enabled: Bool) {
        guard !isUpdating, error == nil else { return }
        isUpdating = true
        saved = false
        Task {
            defer { isUpdating = false }
            do {
                if enabled {
                    if readStatus() != .enabled { try register() }
                } else if readStatus() == .enabled || readStatus() == .requiresApproval {
                    try await unregister()
                }
                status = readStatus()
                defaults.set(status == .enabled, forKey: SettingsKey.launchAtStartup)
                if status == (enabled ? .enabled : .notRegistered) {
                    saved = true
                } else if !(enabled && status == .requiresApproval) {
                    error = String(localized: "macOS did not confirm the requested Login Items setting.")
                }
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}

struct SettingsView: View {
    @Environment(AppState.self) private var appState
    @Environment(AccountSession.self) private var accountSession
    @EnvironmentObject private var updater: AppUpdater
    @Environment(\.appUpdater) private var appUpdater: AppUpdater?
    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.seaAccent) private var seaAccent
    @SeaAppearancePreference private var seaEnabled
    @SeaDisplayPreferences private var displayPreferences

    @State private var loginItems: LoginItemPreference
    @Environment(\.scenePhase) private var scenePhase
    @AppStorage(SettingsKey.interfaceLanguage, store: AppProfile.defaults)
    private var selectedLanguage = InterfaceLanguagePreference.simplifiedChinese
    @AppStorage(SettingsKey.desktopRoutingMode, store: AppProfile.defaults)
    private var desktopRoutingMode = "ai-home"
    @AppStorage(SettingsKey.logsEnabled, store: AppProfile.defaults) private var logsEnabled = true
    @AppStorage(SettingsKey.localTrafficAuditEnabled, store: AppProfile.defaults)
    private var localTrafficAuditEnabled = true
    @AppStorage(SettingsKey.remoteDiagnosticsEnabled, store: AppProfile.defaults)
    private var remoteDiagnosticsEnabled = false
    @AppStorage(SettingsKey.crashReportingEnabled, store: AppProfile.defaults)
    private var crashReportingEnabled = true
    @AppStorage(SettingsKey.claudeTrafficResearchEnabled, store: AppProfile.defaults)
    private var claudeTrafficResearchEnabled = false
    @AppStorage(
        SettingsKey.aggregatedAppRoutingResearchEnabled,
        store: AppProfile.defaults
    ) private var aggregatedAppRoutingResearchEnabled = false
    @AppStorage(
        SettingsKey.networkLogUploadEnabled,
        store: AppProfile.defaults
    ) private var networkLogUploadEnabled = SettingsKey.networkLogUploadDefault
    @AppStorage(
        SettingsKey.periodicTelemetryEnabled,
        store: AppProfile.defaults
    ) private var periodicTelemetryEnabled = true
    @AppStorage(
        SettingsKey.internalFailureReportsOptedOut,
        store: AppProfile.defaults
    ) private var internalFailureReportsOptedOut = false
    @AppStorage(
        SettingsKey.allowLocalNetworkDevices,
        store: AppProfile.defaults
    ) private var allowLocalNetworkDevices = SettingsKey.allowLocalNetworkDevicesDefault
    @AppStorage(SettingsKey.themeMode, store: AppProfile.defaults) private var themeMode = "Adaptive"
    @AppStorage(SeaAppearance.motionKey, store: AppProfile.defaults)
    private var seaMotionMode = "Auto"
    @State private var researchProgramsExpanded = false
    @State private var auditPathCopied = false

    private let languages = InterfaceLanguagePreference.options
    private let themes = ["Light", "Dark", "Adaptive"]

    init(loginItems: LoginItemPreference = .shared) {
        _loginItems = State(initialValue: loginItems)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if seaEnabled {
                SeaPageHeading(title: "Settings")
                    .padding(.bottom, 20)
            } else {
                Text("Settings")
                    .font(.system(size: 24, weight: .semibold))
                    .foregroundStyle(.primary)
                    .padding(.bottom, 20)
            }

            ScrollView {
                VStack(alignment: .leading, spacing: 20) {
                    AccountSettingsCard(session: accountSession)
                    if seaEnabled {
                        SettingsCard(icon: "gearshape", title: "General") {
                            generalRows
                        }
                        routingCard
                        SettingsCard(icon: "paintbrush", title: "Appearance") {
                            appearanceRows
                        }
                        privacyCard
                        SettingsCard(icon: "wrench.and.screwdriver", title: "Advanced") {
                            logsPageRow
                        }
                        aboutCard
                    } else {
                        routingCard
                        Grid(horizontalSpacing: 20, verticalSpacing: 20) {
                            GridRow {
                                preferencesCard
                                aboutCard
                            }
                        }
                        privacyCard
                    }
                }
                .frame(maxWidth: seaEnabled ? 760 : .infinity, alignment: .leading)
            }
            .scrollIndicators(.hidden)
        }
        .padding(.horizontal, 32)
        .padding(.vertical, 16)
        .padding(.bottom, 16)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .modifier(SeaDisclosureTreatment())
        .onAppear { refreshLoginItemsIfConfirmed() }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active { refreshLoginItemsIfConfirmed() }
        }
    }

    // MARK: - Preferences

    private var routingCard: some View {
        SettingsCard(icon: "arrow.triangle.branch", title: "Routing mode") {
            SettingRow(label: "Next connection", subtitle: "AI Home is the default. Without a Home line on your account, Tono connects in Stable. A change is saved only for your next explicit disconnect and reconnect. It does not change the current session, disconnect you, or release protection.") {
                settingsPicker(label: "Routing mode", selection: $desktopRoutingMode,
                               options: SettingsKey.desktopRoutingModeOptions)
                    .accessibilityIdentifier("settings.routingMode")
            }
            // Only the selected mode's notes; Stable needs none.
            if desktopRoutingMode == "three-tier" {
                Text("Priority: 21 cloud-video exceptions → 194 AI/named Home entries → explicit cloud list → other supported traffic DIRECT, including unclassified destinations. Failed Home/cloud matches never fall back DIRECT. ECH, cached/raw IP or app DoH can hide AI identity and take default DIRECT; unidentified AI is not guaranteed Home routing.")
                    .font(.system(size: seaEnabled ? 12 : 11))
                    .foregroundStyle(seaEnabled ? SeaTheme.muted : Color.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                Text("Ordinary DIRECT supports public IPv4 TCP ports 80/443 only; public UDP/QUIC and IPv6 remain blocked. LAN/intranet always passes, including while Core is stopped; LAN DNS ports 53/853 stay blocked.")
                    .font(.system(size: seaEnabled ? 12 : 11))
                    .foregroundStyle(seaEnabled ? SeaTheme.muted : Color.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            } else if desktopRoutingMode == "ai-home" {
                Text("AI Home: AI and named Home services use your Home line through the cloud, DNS included. Listed overseas sites and video use the cloud. Everything else goes DIRECT, including UDP and LAN. If the Home line or the cloud fails, AI stays blocked and never falls back to DIRECT.")
                    .font(.system(size: seaEnabled ? 12 : 11))
                    .foregroundStyle(seaEnabled ? SeaTheme.muted : Color.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                Text("Only listed AI domains and Anthropic's IPv4 range are recognized. ECH, cached or raw IP, or app DoH can hide other AI services, which then go DIRECT. After Tono quits or Core stops, only limited AI blocking is attempted; it cannot guarantee that every listed AI service stays blocked. Reconnect before using AI services.")
                    .font(.system(size: seaEnabled ? 12 : 11))
                    .foregroundStyle(seaEnabled ? SeaTheme.muted : Color.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private var threeTierAlwaysAllowsLAN: Bool {
        desktopRoutingMode == "three-tier" || appState.coreRuntime.routingMode == "three-tier"
    }

    /// AI Home routes and passes the LAN whatever the setting says.
    private var aiHomeLANAlwaysOn: Bool {
        (desktopRoutingMode == "ai-home" && appState.managedCatalogRouting?.homeSocks5 != nil)
            || (appState.coreRuntime.routingMode == "ai-home"
                && appState.connectionCoordinator.capturedRoutingMode == "ai-home")
    }

    private var preferencesCard: some View {
        SettingsCard(icon: "gearshape", title: "Preferences") {
            generalRows
            settingDivider
            appearanceRows
            settingDivider
            logsPageRow
        }
    }

    private var generalRows: some View {
        Group {
            SettingToggleRow(
                label: "Open at login",
                subtitle: "Applies at your next macOS login. Changing this does not affect the current connection.",
                isOn: Binding(
                    get: { loginItems.enabled },
                    set: loginItems.setEnabled
                )
            )
            .disabled(!loginItems.canChange)
            .accessibilityIdentifier("settings.loginItems")

            LoginItemFeedback(preference: loginItems)

            settingDivider

            SettingRow(label: "Interface Language", subtitle: "Reopens Tono to apply. Quitting disconnects Tono. Any remaining AI blocking is limited and best effort. Reconnect before using AI services.") {
                settingsPicker(
                    label: "Interface Language",
                    selection: Binding(
                        get: { InterfaceLanguagePreference.resolve(selectedLanguage) },
                        set: changeLanguage
                    ),
                    options: languages
                )
                .disabled(loginItems.isUpdating)
            }

            settingDivider

            SettingToggleRow(
                label: "Allow local network devices",
                subtitle: "On by default. While connected, let this Mac reach printers, file shares, casting and other devices on your local network. When off, they are blocked while connected.",
                seaSummary: "Reach printers and other local devices while connected.",
                isOn: Binding(
                    get: { allowLocalNetworkDevices },
                    set: setAllowLocalNetworkDevices
                )
            )
            .disabled(threeTierAlwaysAllowsLAN || aiHomeLANAlwaysOn)

            if !threeTierAlwaysAllowsLAN, aiHomeLANAlwaysOn {
                Text("AI Home always allows local network devices. Your LAN preference is kept for Stable.")
                    .font(.system(size: seaEnabled ? 12 : 11))
                    .foregroundStyle(seaEnabled ? SeaTheme.muted : Color.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }

            if threeTierAlwaysAllowsLAN {
                Text("Three-tier always allows local network devices, even while fail-closed. Your LAN preference is kept for Stable; LAN DNS ports 53/853 stay blocked.")
                    .font(.system(size: seaEnabled ? 12 : 11))
                    .foregroundStyle(seaEnabled ? SeaTheme.muted : Color.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }

            if let localNetworkFault = appState.localNetworkDevicesFaultMessage,
               !LocalNetworkDevicesSync.faultIsAIHomeProtection {
                Text(localNetworkFault)
                    .font(.system(size: seaEnabled ? 12 : 11))
                    .foregroundStyle(seaEnabled ? SeaTheme.attention : Color.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }

        }
    }

    /// Stores the choice and hands it to AppState, which applies PF and the
    /// Core together (a new generation in `LocalNetworkDevicesSync`).
    private func setAllowLocalNetworkDevices(_ enabled: Bool) {
        allowLocalNetworkDevices = enabled
        appState.localNetworkDevicesSettingChanged(enabled)
    }

    private var logsPageRow: some View {
        SettingToggleRow(
            label: "Show Logs page",
            subtitle: "Show the runtime logs tab in the sidebar.",
            isOn: $logsEnabled
        )
    }

    private var appearanceRows: some View {
        Group {
            if !seaEnabled {
                SettingRow(label: "Theme") {
                    settingsPicker(label: "Theme", selection: $themeMode, options: themes)
                }
                settingDivider
            }

            SettingRow(label: "Sea motion", subtitle: seaEnabled ? "Choose how much of the sea scene moves on this Mac." : nil) {
                if seaEnabled {
                    SeaChoice(label: "Sea motion", selection: Binding(
                        get: { SeaAppearance.displayMotionMode(seaMotionMode) },
                        set: { seaMotionMode = $0 }), options: SeaAppearance.motionOptions)
                    .frame(maxWidth: 330)
                } else {
                    settingsPicker(label: "Sea motion", selection: $seaMotionMode, options: SeaAppearance.motionOptions)
                }
            }
        }
    }

    // MARK: - About

    private var aboutCard: some View {
        Group {
        if seaEnabled {
            SettingsCard(icon: "info.circle", title: "About") {
                aboutContents
                settingDivider
                SettingRow(label: "Cloud protection", subtitle: "See current and uncertain protection details in Support; this is not release attestation.") {
                    Button("Open Support") { appState.selectedPage = .support }
                        .modifier(SeaActionStyle(variant: .text, size: .row, legacy: .borderless))
                }
            }
        } else {
        VStack(alignment: .leading, spacing: 16) {
            aboutContents
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(
            LinearGradient(
                colors: [
                    TonoBrand.accent.opacity(0.1),
                    Color(hex: "FF6E52").opacity(0.1)
                ],
                startPoint: .topLeading,
                endPoint: .bottomTrailing
            ),
            in: RoundedRectangle(cornerRadius: 24)
        )
        .background(.white.opacity(colorScheme == .dark ? 0.08 : 0.4), in: RoundedRectangle(cornerRadius: 24))
        .overlay(
            RoundedRectangle(cornerRadius: 24)
                .strokeBorder(.white.opacity(colorScheme == .dark ? 0.12 : 0.7), lineWidth: 1)
        )
        }
        }
    }

    private var aboutContents: some View {
        Group {
            HStack(spacing: 12) {
                Image(nsImage: NSApp.applicationIconImage)
                    .resizable()
                    .aspectRatio(contentMode: .fit)
                    .frame(width: 48, height: 48)

                VStack(alignment: .leading, spacing: 2) {
                    Text("Tono")
                        .font(.system(size: seaEnabled ? 15 : 14, weight: seaEnabled ? .regular : .semibold))
                    Text(versionLabel)
                        .font(.system(size: seaEnabled ? 12 : 11)).monospacedDigit()
                        .foregroundStyle(seaEnabled ? SeaTheme.muted : Color.secondary)
                }
            }

            settingDivider

            SettingsUpdateRow(
                updater: appUpdater ?? updater,
                seaEnabled: seaEnabled,
                seaAccent: seaAccent
            )
        }
    }

    private var versionLabel: String {
        let version = Bundle.main.object(
            forInfoDictionaryKey: "CFBundleShortVersionString"
        ) as? String ?? "0.0.1"
        let build = Bundle.main.object(
            forInfoDictionaryKey: "CFBundleVersion"
        ) as? String ?? "0"
        return String(localized: "Version \(version) (\(build))")
    }

    // MARK: - Privacy

    private var privacyCard: some View {
        SettingsCard(icon: "hand.raised", title: "Privacy") {
            Text("Help fix problems")
                .font(.system(size: 13, weight: seaEnabled ? .regular : .semibold))
                .foregroundStyle(seaEnabled ? SeaTheme.muted : Color.primary)

            if AccountSession.isInternalBuild() {
                SettingToggleRow(
                    label: "Failed connection reports",
                    subtitle: "Internal test build, on by default: a failed connection is reported to Tono (stage, error code, version and server only). Turn it off here.",
                    seaSummary: "Internal test reports send failed-connection details by default.",
                    isOn: Binding(
                        get: { !internalFailureReportsOptedOut },
                        set: { internalFailureReportsOptedOut = !$0 }
                    )
                )

                settingDivider
            }

            SettingToggleRow(
                label: "Crash reporting",
                subtitle: "Tell Tono support when this app crashed",
                seaSummary: "Tell support when Tono crashed.",
                isOn: $crashReportingEnabled
            )

            settingDivider

            SettingToggleRow(
                label: "Protection snapshot",
                subtitle: "On by default. About every 20 minutes, share protection status, the selected server, per-route byte totals and recent connection events with Tono. No website names or page contents. Turning this off stops the snapshot and the error text in failure reports. Failed connections and lost protection are always reported with their stage, code and server.",
                seaSummary: "Share a periodic protection snapshot; failure reports still go through.",
                isOn: Binding(
                    get: { periodicTelemetryEnabled },
                    set: { newValue in
                        periodicTelemetryEnabled = newValue
                        AccountSession.notePeriodicTelemetryChoice()
                        accountSession.periodicTelemetrySettingChanged()
                    }
                )
            )

            settingDivider

            // The subtitle names the remote actions rather than the protection
            // status: this switch has never governed the periodic snapshot
            // above, and describing it as sharing status told people the
            // snapshot was off when it was uploading regardless.
            SettingToggleRow(
                label: "Remote diagnostics",
                subtitle: "Let Tono support ask this Mac for a snapshot, refresh its server list or retry protection",
                seaSummary: "Allow support-requested snapshots and recovery actions.",
                isOn: $remoteDiagnosticsEnabled
            )
            .onChange(of: remoteDiagnosticsEnabled) { _, enabled in
                accountSession.remoteDiagnosticsSettingChanged()
                if !enabled, claudeTrafficResearchEnabled {
                    claudeTrafficResearchEnabled = false
                    appState.setClaudeTrafficResearchEnabled(false)
                }
            }

            settingDivider

            // The switch writes through the setter rather than the AppStorage
            // binding: the setter is what marks the choice as the user's, and
            // a marker set from an onChange would also fire when the default
            // migration writes the key underneath an open Settings window.
            SettingToggleRow(
                label: "Network log upload",
                subtitle: "On by default for new installations; existing choices are kept. Uploads hostnames you connected to, the process that opened each connection, and the matched rule and route. Never page content, passwords or node secrets. Turn it off here.",
                seaSummary: "Upload connection hostnames, processes, rules, and routes.",
                isOn: Binding(
                    get: { networkLogUploadEnabled },
                    set: {
                        SettingsKey.setNetworkLogUploadEnabled($0)
                        // Revoke synchronously, even if SwiftUI coalesces a
                        // rapid off/on into a single onChange notification.
                        accountSession.networkLogUploadSettingChanged()
                    }
                )
            )
            .onChange(of: networkLogUploadEnabled) { _, _ in
                accountSession.networkLogUploadSettingChanged()
            }

            settingDivider

            // Local-only diagnostic file, on by default — not a research
            // upload. Network log upload above is the consent that sends it.
            SettingToggleRow(
                label: "Local traffic log",
                subtitle: "Save connections on this Mac",
                seaSummary: "Save a local record of connections on this Mac.",
                isOn: $localTrafficAuditEnabled
            )
            .onChange(of: localTrafficAuditEnabled) { _, enabled in
                appState.setLocalTrafficAuditEnabled(enabled)
                accountSession.updateDiagnosticsLogUploading()
            }

            settingDivider

            VStack(alignment: .leading, spacing: 6) {
                SettingRow(label: "Audit Log") {
                    HStack(spacing: 12) {
                        Button(auditPathCopied ? String(localized: "Copied") : String(localized: "Copy path")) {
                            NSPasteboard.general.clearContents()
                            NSPasteboard.general.setString(LocalTrafficAudit.shared.logFileURL.path, forType: .string)
                            auditPathCopied = true
                            ToastCenter.shared.show(String(localized: "Copied"), systemImage: "doc.on.doc.fill")
                            Task {
                                try? await Task.sleep(for: .seconds(2))
                                auditPathCopied = false
                            }
                        }
                        .modifier(SeaActionStyle(variant: .text, size: .row, legacy: .borderless))

                        Button("Show in Finder") {
                            let url = LocalTrafficAudit.shared.prepareForReveal()
                            NSWorkspace.shared.activateFileViewerSelecting([url])
                        }
                        .modifier(SeaActionStyle(variant: .text, size: .row, legacy: .borderless))
                    }
                }
                Text(LocalTrafficAudit.shared.logFileURL.path)
                    .font(.system(size: 11, design: .monospaced))
                    .foregroundStyle(seaEnabled ? SeaTheme.tertiary : Color.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .textSelection(.enabled)
            }

            settingDivider

            DisclosureGroup(isExpanded: $researchProgramsExpanded) {
                VStack(alignment: .leading, spacing: 16) {
                    SettingToggleRow(
                        label: "App routing research",
                        subtitle: "Share anonymized app-route counts",
                        seaSummary: "Share anonymized app-route counts.",
                        isOn: $aggregatedAppRoutingResearchEnabled
                    )
                    .onChange(of: aggregatedAppRoutingResearchEnabled) { _, enabled in
                        appState.setAggregatedAppRoutingResearchEnabled(enabled)
                        accountSession.appRoutingResearchSettingChanged()
                    }

                    settingDivider

                    SettingToggleRow(
                        label: "AI and messaging routing research",
                        subtitle: "Requires diagnostics. Route aggregates only.",
                        seaSummary: "Share route aggregates when diagnostics are enabled.",
                        isOn: $claudeTrafficResearchEnabled
                    )
                    .onChange(of: claudeTrafficResearchEnabled) { _, enabled in
                        appState.setClaudeTrafficResearchEnabled(enabled)
                    }
                    .disabled(!remoteDiagnosticsEnabled)
                }
                .padding(.top, 8)
            } label: {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Research programs")
                        .font(.system(size: seaEnabled ? 15 : 13, weight: seaEnabled ? .regular : .medium))
                    Text("Off by default. These only help Tono improve routing.")
                        .font(.system(size: seaEnabled ? 12 : 11))
                        .foregroundStyle(seaEnabled ? SeaTheme.muted : Color.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
    }

    // MARK: - Helpers

    /// Switching language quits and reopens Tono, which takes the tunnel down
    /// and releases Kill Switch on the way out. Ask first while this Mac is
    /// protected; the preference is written only once the user agrees, so a
    /// declined switch leaves the picker on the language still in use.
    ///
    /// An armed Kill Switch counts as protected even with nothing connected:
    /// that is the fail-closed state after a failed connect or a network
    /// change, and the termination cleanup disarms PF on the way out just the
    /// same. Asking only about a live tunnel would open that Mac to direct
    /// traffic with no warning at all.
    private func changeLanguage(_ language: String) {
        guard !loginItems.isUpdating, language != selectedLanguage else { return }
        if appState.isConnected || appState.isConnecting || KillSwitchService.isArmed {
            guard confirmLanguageRestart() else { return }
        }
        InterfaceLanguagePreference.apply(language)
        InterfaceLanguagePreference.relaunch()
    }

    private func confirmLanguageRestart() -> Bool {
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = String(localized: "Change the language and reopen Tono?")
        alert.informativeText = String(
            localized: "Tono has to quit and reopen to change languages. This ends the current connection and can restore normal internet routing. Any remaining AI blocking is limited and best effort, not full protection. Reconnect before using AI services."
        )
        alert.addButton(withTitle: String(localized: "Reopen Tono"))
        alert.addButton(withTitle: String(localized: "Cancel"))
        return alert.runModal() == .alertFirstButtonReturn
    }

    private func refreshLoginItemsIfConfirmed() {
        // A background/route refresh cannot erase an ambiguous failed write.
        if loginItems.error == nil { loginItems.refresh() }
    }

    private var settingDivider: some View {
        Group {
            if seaEnabled {
                Rectangle()
                    .fill(.white.opacity(displayPreferences.contrast == .increased ? 0.30 : 0.06))
                    .frame(height: 1)
            } else {
                Divider().opacity(0.3).padding(.vertical, 2)
            }
        }
    }

    @ViewBuilder
    private func settingsPicker(label: String, selection: Binding<String>, options: [String]) -> some View {
        if seaEnabled {
            SeaChoice(label: LocalizedStringKey(label), selection: selection, options: options)
                .fixedSize(horizontal: true, vertical: false)
        } else {
        Menu {
            ForEach(options, id: \.self) { option in
                Button {
                    selection.wrappedValue = option
                } label: {
                    if selection.wrappedValue == option {
                        Label(LocalizedStringKey(option), systemImage: "checkmark")
                    } else {
                        Text(LocalizedStringKey(option))
                    }
                }
            }
        } label: {
            HStack(spacing: 8) {
                Text(LocalizedStringKey(selection.wrappedValue))
                    .font(.system(size: 12, weight: .medium))
                    .foregroundStyle(.primary)
                Image(systemName: "chevron.down")
                    .font(.system(size: 9, weight: .semibold))
                    .foregroundStyle(.secondary)
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 6)
            .background(.white.opacity(colorScheme == .dark ? 0.08 : 0.4), in: Capsule())
            .overlay(Capsule().strokeBorder(.white.opacity(colorScheme == .dark ? 0.08 : 0.4), lineWidth: 0.5))
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(LocalizedStringKey(label)))
        }
    }
}

struct LoginItemFeedback: View {
    @SeaAppearancePreference private var seaEnabled
    let preference: LoginItemPreference

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if preference.isUpdating {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Saving…")
                }
            } else if let error = preference.error {
                Text("Could not confirm this change. Refresh status before trying again.")
                    .foregroundStyle(seaEnabled ? SeaTheme.attention : Color.orange)
                DisclosureGroup("Technical details") {
                    Text(error).textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }
                refreshButton
            } else if preference.status == .requiresApproval {
                Text("Approval needed in macOS Login Items. Tono is not enabled to open at login yet.")
                    .foregroundStyle(seaEnabled ? SeaTheme.attention : Color.orange)
                ViewThatFits(in: .horizontal) {
                    HStack(spacing: 12) { approvalActions }
                        .fixedSize(horizontal: true, vertical: false)
                    VStack(alignment: .leading, spacing: 8) { approvalActions }
                }
            } else if preference.status != .enabled && preference.status != .notRegistered {
                Text("Login Items is unavailable. Open Tono from Applications, then refresh status.")
                    .foregroundStyle(seaEnabled ? SeaTheme.attention : Color.orange)
                refreshButton
            } else if preference.saved {
                Text("Saved")
            }
        }
        .font(.system(size: seaEnabled ? 12 : 11))
        .foregroundStyle(seaEnabled ? SeaTheme.muted : Color.secondary)
        .fixedSize(horizontal: false, vertical: true)
        .accessibilityIdentifier("settings.loginItems.feedback")
    }

    @ViewBuilder private var approvalActions: some View {
        Button("Open Login Items") { SMAppService.openSystemSettingsLoginItems() }
            .modifier(SeaActionStyle(variant: .quiet, size: .row, legacy: .bordered))
        refreshButton
        Button("Turn off") { preference.setEnabled(false) }
            .modifier(SeaActionStyle(variant: .text, size: .row, legacy: .borderless))
    }

    private var refreshButton: some View {
        Button("Refresh status") { preference.refresh() }
            .modifier(SeaActionStyle(variant: .text, size: .row, legacy: .borderless))
    }
}

// MARK: - Settings Card Container

private struct SettingsCard<Content: View>: View {
    @Environment(\.colorScheme) private var colorScheme
    @SeaAppearancePreference private var seaEnabled
    let icon: String
    let title: String
    @ViewBuilder let content: Content

    var body: some View {
        if seaEnabled {
            SeaPanel(title, icon: icon) { content }
        } else {
        VStack(alignment: .leading, spacing: 16) {
            HStack(spacing: 12) {
                Image(systemName: icon)
                    .font(.system(size: 14))
                    .foregroundStyle(.primary)
                    .frame(width: 36, height: 36)
                    .background(.white.opacity(colorScheme == .dark ? 0.1 : 0.5), in: RoundedRectangle(cornerRadius: 10))

                Text(LocalizedStringKey(title))
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(.primary)
            }

            content
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(.white.opacity(colorScheme == .dark ? 0.08 : 0.4), in: RoundedRectangle(cornerRadius: 24))
        .overlay(
            RoundedRectangle(cornerRadius: 24)
                .strokeBorder(.white.opacity(colorScheme == .dark ? 0.12 : 0.7), lineWidth: 1)
        )
        }
    }
}

private struct SettingRow<Trailing: View>: View {
    @SeaAppearancePreference private var seaEnabled
    let label: String
    var subtitle: String?
    @ViewBuilder let trailing: Trailing

    var body: some View {
        HStack {
            VStack(alignment: .leading, spacing: 2) {
                Text(LocalizedStringKey(label))
                    .font(.system(size: seaEnabled ? 15 : 13, weight: seaEnabled ? .regular : .medium))
                    .foregroundStyle(seaEnabled ? SeaTheme.text : Color.primary)
                if let subtitle {
                    Text(LocalizedStringKey(subtitle))
                        .font(.system(size: seaEnabled ? 12 : 11))
                        .foregroundStyle(seaEnabled ? SeaTheme.muted : Color.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer(minLength: 12)
            trailing
        }
        .padding(.vertical, 2)
        .frame(minHeight: seaEnabled ? 52 : nil)
    }
}

private struct SettingToggleRow: View {
    @SeaAppearancePreference private var seaEnabled
    let label: String
    var subtitle: String?
    var seaSummary: String?
    @Binding var isOn: Bool
    @State private var showingDetails = false

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            SettingRow(label: label, subtitle: seaEnabled ? (seaSummary ?? subtitle) : subtitle) {
                if seaEnabled {
                    Toggle(LocalizedStringKey(label), isOn: $isOn)
                        .toggleStyle(SeaToggleStyle())
                        .labelsHidden()
                } else {
                    Toggle(LocalizedStringKey(label), isOn: $isOn)
                    .toggleStyle(.switch)
                    .tint(TonoBrand.accent)
                    .labelsHidden()
                }
            }
            if seaEnabled, let subtitle, seaSummary != nil {
                Button("Learn more") { showingDetails = true }
                    .modifier(SeaActionStyle(variant: .text, size: .row))
                    .accessibilityLabel("Learn more about \(String(localized: String.LocalizationValue(label)))")
                    .popover(isPresented: $showingDetails) {
                        Text(LocalizedStringKey(subtitle))
                            .font(.system(size: 12))
                            .fixedSize(horizontal: false, vertical: true)
                            .padding(16)
                            .frame(width: 320, alignment: .leading)
                    }
            }
        }
    }
}

#Preview {
    ZStack {
        MeshGradientBackground()
        SettingsView()
    }
    .frame(width: 800, height: 600)
    .environment(AppState())
    .environmentObject(AppUpdater(enabled: false))
}
