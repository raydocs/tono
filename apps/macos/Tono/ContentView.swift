import SwiftUI

struct ContentView: View {
    @Environment(AppState.self) private var appState
    @SeaDisplayPreferences private var displayPreferences
    private var reduceMotion: Bool { displayPreferences.reduceMotion }
    @SeaAppearancePreference private var seaAppearance
    @State private var columnVisibility: NavigationSplitViewVisibility = .doubleColumn

    private var backdrop: SeaBackdropDim {
        SeaBackdropDim.resolve(home: appState.selectedPage == .dashboard,
                               reduceTransparency: displayPreferences.reduceTransparency)
    }

    var body: some View {
        @Bindable var appState = appState

        ZStack {
            if seaAppearance {
                // Stable identity across navigation: returning Home resumes, never replays a rise.
                SeaScene(phase: SeaPresentationPhase.resolve(
                    status: MenuBarProtectionStatus(appState).kind,
                    disconnecting: appState.isDisconnecting,
                    failed: appState.lastConnectionFailure != nil),
                    motionEnabled: true,
                    progress: appState.isConnecting ? SeaSceneParameters.progress(for: appState.connectionStage) : nil,
                    // Keeps moving behind inner pages too, where it shows dimmed;
                    // pauses only while the opaque ground hides it entirely.
                    active: backdrop.showsScene,
                    traffic: { [appState] in appState.seaTrafficSample })
                    .ignoresSafeArea()
                    .opacity(backdrop.sceneOpacity)
                    .blur(radius: backdrop.sceneBlur)
                SeaSecondaryScene()
                    .ignoresSafeArea()
                    .opacity(backdrop.groundOpacity)
            } else {
                MeshGradientBackground()
            }

            NavigationSplitView(columnVisibility: $columnVisibility) {
                SidebarView(selectedPage: $appState.selectedPage)
                    .navigationSplitViewColumnWidth(min: 200, ideal: 220, max: 280)
            } detail: {
                VStack(spacing: 0) {
                    if appState.isProtectionBlocked && (!seaAppearance || appState.selectedPage != .dashboard) {
                        ProtectedOfflineBanner()
                            .transition(.move(edge: .top).combined(with: .opacity))
                    }
                    ZStack(alignment: .topTrailing) {
                        Group {
                            switch appState.selectedPage {
                            case .dashboard:
                                DashboardView()
                            case .proxies:
                                ProxiesView()
                            case .rules:
                                RulesView()
                            case .activity:
                                ActivityView()
                            case .logs:
                                LogsView()
                            case .support:
                                SupportView()
                            case .settings:
                                SettingsView()
                            }
                        }
                        // Pages crossfade with a 4 pt rise; the old page
                        // leaves along the same path.
                        .id(appState.selectedPage)
                        .transition(TonoMotion.pageTransition)

                        if let error = appState.errorMessage {
                            ErrorBanner(message: error) {
                                appState.errorMessage = nil
                            }
                            .padding(16)
                            .transition(reduceMotion ? .opacity : .move(edge: .top).combined(with: .opacity))
                        }
                    }
                    .frame(minWidth: 620, maxWidth: .infinity, maxHeight: .infinity)
                    .animation(
                        TonoMotion.easeOut(0.18, reduceMotion: reduceMotion),
                        value: appState.errorMessage != nil
                    )
                    .animation(
                        TonoMotion.pageSwitch(reduceMotion: reduceMotion),
                        value: appState.selectedPage
                    )
                }
                .frame(minWidth: 620, minHeight: 500)
                .animation(
                    TonoMotion.banner(reduceMotion: reduceMotion),
                    value: appState.isProtectionBlocked
                )
            }
            .navigationSplitViewStyle(.balanced)
            .toolbarBackground(.hidden, for: .windowToolbar)
            .environment(\.seaSceneInWindow, seaAppearance)
        }
        .environment(\.seaAccent, seaAccent)
        // The one accent also drives system-drawn details inside sea pages
        // (text caret, progress, focus), instead of the macOS blue.
        .tint(seaAppearance ? seaAccent : nil)
    }

    private var seaAccent: Color {
        SeaPresentationPhase.resolve(
            status: MenuBarProtectionStatus(appState).kind,
            disconnecting: appState.isDisconnecting,
            failed: appState.lastConnectionFailure != nil) == .day ? SeaTheme.warm : SeaTheme.cool
    }
}

private struct ProtectedOfflineBanner: View {
    @Environment(AppState.self) private var appState

    /// Dashboard's ConnectionProgressCard already lists Retry / Choose route
    /// whenever this banner is up (`isProtectionBlocked` is one of its
    /// predicates). Other pages keep the full action set. Restore internet
    /// stays on every page — fail-closed escape hatch.
    private var progressCardOwnsRetryAndRoute: Bool {
        appState.selectedPage == .dashboard
    }

    var body: some View {
        HStack(alignment: .center, spacing: 10) {
            Circle()
                .fill(TonoStatus.blocked)
                .frame(width: 8, height: 8)
            VStack(alignment: .leading, spacing: 2) {
                Text(appState.isProtectionBlockUnreadable ? "Protection unknown" : "Protected Offline")
                    .font(.system(size: 13, weight: .semibold))
                Text(appState.isProtectionBlockUnreadable
                    ? "Tono's network helper is not answering this copy of Tono, so Tono cannot tell whether direct traffic is still blocked. Repair and reconnect from the dashboard, or restore internet here."
                    : "Direct traffic is blocked. Restore internet from here if you need the network.")
                    .font(.system(size: 11))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 8)
            if !progressCardOwnsRetryAndRoute {
                Button("Retry now") {
                    appState.retryProtectedConnectionNow()
                }
                .modifier(SeaActionStyle(variant: .primary, size: .row, legacy: .gatePrimary))
                .controlSize(.small)
                .disabled(!appState.isTonoReady || appState.isDisconnecting)
            }
            Button("Restore internet") {
                appState.restoreInternet()
            }
            .modifier(SeaActionStyle(variant: .quiet, size: .row, legacy: .bordered))
            .controlSize(.small)
            .disabled(appState.connectionCoordinator.preemptiveReleaseTask != nil)
            if !progressCardOwnsRetryAndRoute {
                Button("Choose another route") {
                    appState.selectedPage = .proxies
                }
                .modifier(SeaActionStyle(variant: .quiet, size: .row, legacy: .bordered))
                .controlSize(.small)
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        .background(TonoStatus.blocked.opacity(0.12))
        .overlay(alignment: .bottom) {
            Rectangle()
                .fill(TonoStatus.blocked.opacity(0.28))
                .frame(height: 1)
        }
        .accessibilityAddTraits(.isHeader)
    }
}

private struct ErrorBanner: View {
    @Environment(\.colorScheme) private var colorScheme
    @SeaAppearancePreference private var seaAppearance
    @SeaDisplayPreferences private var displayPreferences
    let message: String
    let dismiss: () -> Void

    var body: some View {
        let opaque = displayPreferences.reduceTransparency || displayPreferences.contrast == .increased
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(.orange)
                .padding(.top, 1)

            Text(message)
                .font(.system(size: 12, weight: .medium))
                .foregroundStyle(.primary)
                .fixedSize(horizontal: false, vertical: true)

            Button(action: dismiss) {
                Image(systemName: "xmark")
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(.secondary)
                    .frame(width: 22, height: 22)
                    .contentShape(Circle())
            }
            .buttonStyle(.plain)
            .pointerStyle(.link)
            .accessibilityLabel("Dismiss")
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 11)
        .frame(maxWidth: 480, alignment: .leading)
        .background {
            if opaque {
                RoundedRectangle(cornerRadius: 14)
                    .fill(seaAppearance || colorScheme == .dark ? SeaTheme.opaquePanel : Color(nsColor: .windowBackgroundColor))
            }
        }
        .overlay {
            if displayPreferences.contrast == .increased {
                RoundedRectangle(cornerRadius: 14)
                    .strokeBorder(TonoStatus.blocked.opacity(0.65), lineWidth: 1)
            }
        }
        .modifier(ErrorBannerGlassEffect(enabled: !opaque))
        .shadow(color: opaque ? .clear : .black.opacity(0.12), radius: 16, y: 7)
    }
}

private struct ErrorBannerGlassEffect: ViewModifier {
    let enabled: Bool

    @ViewBuilder func body(content: Content) -> some View {
        if enabled {
            content.glassEffect(
                .regular.tint(.orange.opacity(0.08)),
                in: RoundedRectangle(cornerRadius: 14)
            )
        } else {
            content
        }
    }
}

#Preview {
    ContentView()
        .environment(AppState())
}
