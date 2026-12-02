import AuthenticationServices
import SwiftUI
import AppKit
import Foundation

struct LoginView: View {
    /// The real idle button and deterministic localization evidence share one source key.
    static let sendCodeTitleKey = "Send a sign-in code"
    /// Test seam replacing `AccountSession.restore()` during update-retirement
    /// recovery so view tests never contact the privileged helper socket.
    static var updateRetirementRestoreOverride: (@MainActor () async -> Void)?
    @Bindable var session: AccountSession
    @Environment(AppState.self) private var appState
    @SeaAppearancePreference private var seaAppearance
    @AppStorage(SeaAppearance.motionKey, store: AppProfile.defaults) private var seaMotionMode = "Auto"
    @Environment(\.colorScheme) private var colorScheme
    @SeaDisplayPreferences private var displayPreferences
    private var reduceMotion: Bool { displayPreferences.reduceMotion }
    @State private var email = ""
    @State private var emailCode = ""
    @State private var deviceName = Host.current().localizedName ?? "Mac"
    @State private var isDeviceNameExpanded = false
    /// Guards the six-digit auto-submit against firing twice for the same code
    /// (error state flips, focus loss, re-entrant onChange from filtering).
    @State private var autoSubmittedCode: String?
    @State private var resendCountdown = 0
    @State private var resendTimer: Task<Void, Never>?
    @State private var showErrorDetails = false
    @State private var showPrivacyDetails = false
    @State private var showEmailForm = false
    /// After a successful send, hold the "sent" pill for 1.5 s before the code step.
    @State private var revealCodeStep = false
    @State private var sentHoldTask: Task<Void, Never>?
    /// A code that has not arrived a minute after it was sent (#596).
    @State private var showNoEmailHint = false
    @FocusState private var focusedField: Field?
    private enum Field { case email, code }

    /// Email is the first screen. A live challenge keeps the code field open.
    private var showsEmailForm: Bool {
        (methods?.email.enabled == true)
            || showEmailForm
            || session.emailChallenge != nil
    }

    /// Code step is deferred 1.5 s after a successful send so the pill can say
    /// "sent". A view that appears already holding a challenge skips the hold.
    private var showsCodeStep: Bool {
        session.emailChallenge != nil && revealCodeStep
    }

    private var sendPillPhase: ProgressPillPhase {
        if session.emailChallenge != nil && !revealCodeStep { return .sent }
        if busy && session.emailChallenge == nil { return .sending }
        return .idle
    }

    private var stepSpring: Animation? {
        reduceMotion ? nil : .spring(response: 0.4, dampingFraction: 0.86)
    }

    private var stepTransition: AnyTransition {
        reduceMotion
            ? .opacity
            : .asymmetric(
                insertion: .opacity.combined(with: .move(edge: .trailing)),
                removal: .opacity.combined(with: .move(edge: .leading))
            )
    }

    private var busy: Bool { session.state == .authenticating || session.signInRecovery?.phase == .automatic }
    /// Sign-out or Restore internet cleanup drops any sign-in submitted
    /// before it finishes, so the controls stay disabled until then (#1256).
    private var locked: Bool { busy || session.accountLifecycle.isCleaningUp }
    private var error: String? {
        if session.signInRecovery?.phase == .automatic { return nil }
        if session.state == .signedOut, let signInError = session.signInError { return signInError }
        if case let .error(message) = session.state { return message }
        return nil
    }
    private var methods: TonoAuthMethodsResponse? { session.authMethods }
    /// Global registration state, preferring the answer to this request.
    private var openRegistration: Bool {
        session.emailChallenge?.publicSignup ?? methods?.email.publicSignup ?? false
    }
    private var signupPaused: Bool {
        session.emailChallenge?.signupPaused ?? methods?.email.signupPaused ?? false
    }
    private var mailDeliveryDegraded: Bool { methods?.email.deliveryDegraded == true }

    /// Open registration mails every address; invite-only, or open but paused
    /// for today, mails only accounts and invitations, and the copy must not
    /// say which this one is. Its own property: inline, it pushed `body` past
    /// the type checker. One `Text` per branch: the modifiers and the hint
    /// timer at the call site must apply once.
    @ViewBuilder private var codeRequestNotice: some View {
        if openRegistration && !signupPaused {
            Text("A sign-in code was requested for \(email). It usually arrives within a minute from Tono <login@lecvia.com>; check spam too. A code is valid for 10 minutes.")
        } else if openRegistration {
            Text("If \(email) can already sign in to Tono, a code is on its way from Tono <login@lecvia.com>; check spam too. New sign-ups are full for today, so new users should try again tomorrow. A code is valid for 10 minutes.")
        } else {
            Text("If \(email) can sign in to Tono, a code is on its way from Tono <login@lecvia.com>; check spam too. A code is valid for 10 minutes.")
        }
    }
    private func revealNoEmailHint() async {
        showNoEmailHint = false
        try? await Task.sleep(for: SignInCodeNotReceivedHint.delay)
        guard !Task.isCancelled else { return }
        // Fresh global mail state for the hint; a failed read keeps the form.
        await session.refreshMailState()
        guard !Task.isCancelled else { return }
        withAnimation(TonoMotion.easeOut(0.25, reduceMotion: reduceMotion)) {
            showNoEmailHint = true
        }
    }
    private var nativeAppleSignInEnabled: Bool {
        methods?.apple.enabled == true && AppleSignInAvailability.entitled
    }
    /// Decision 141: nothing links without this explicit answer, and the
    /// ticket only rides along with a code for the address shown here.
    @ViewBuilder
    private func identityLinkPrompt(_ link: PendingIdentityLink) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            if link.consented {
                Text("After you sign in with a code sent to \(link.maskedEmail), this Apple ID will be linked to that Tono account.")
            } else {
                Text("Link the Apple ID for \(link.maskedEmail) to the Tono account you sign in to with an email code? Only do this on your own Mac.")
                HStack {
                    Button("Link Apple ID") {
                        session.pendingIdentityLink?.consented = true
                        if TonoAccountRules.normalizedEmail(email) != link.email {
                            email = link.email
                        }
                    }
                    .modifier(SeaActionStyle(variant: .quiet, size: .row, legacy: .gateSecondary))
                    Button("Not now") { session.discardIdentityLink() }
                        .modifier(SeaActionStyle(variant: .text, size: .row, legacy: .link))
                }
            }
        }
        .font(.caption)
        .frame(maxWidth: .infinity, alignment: .leading)
        .fixedSize(horizontal: false, vertical: true)
    }
    private var nativeGoogleSignInEnabled: Bool {
        #if DEBUG
        methods?.google.enabled == true
        #else
        false
        #endif
    }

    var body: some View {
        if seaAppearance {
            seaSignIn
        } else {
            originalSignIn
        }
    }

    private var seaSignIn: some View {
        GeometryReader { proxy in
            let compactHeight = proxy.size.height < 640
            ZStack {
                SeaScene(phase: appState.gateProtectionNotice == nil ? .night : .blocked,
                         motionEnabled: SeaAppearance.animates(seaMotionMode, reduceMotion: reduceMotion))
                    .ignoresSafeArea()
                ScrollView(.vertical) {
                    // One open column on the scene, as the welcome pages:
                    // brand line, one large title, one supporting line, the
                    // form, then the protection row. No card over the sea.
                    VStack(alignment: .leading, spacing: 0) {
                        HStack(spacing: 10) {
                            Image("TonoMark").resizable().scaledToFit()
                                .frame(width: 30, height: 30).accessibilityHidden(true)
                            Text("Tono").font(.title3.weight(.semibold))
                        }
                        .foregroundStyle(SeaTheme.text)
                        .padding(.bottom, compactHeight ? 24 : 40)
                        signInHeading
                            .padding(.bottom, compactHeight ? 24 : 40)
                        signInForm
                        GateProtectionSection(session: session, disabled: locked, seaStandalone: true)
                            .padding(.top, 24)
                    }
                    .frame(maxWidth: 400, alignment: .leading)
                    .padding(.horizontal, 40)
                    .padding(.vertical, compactHeight ? 28 : 64)
                    .frame(maxWidth: .infinity)
                    .frame(minHeight: proxy.size.height, alignment: .center)
                }
            }
        }
    }

    private var originalSignIn: some View {
        GeometryReader { proxy in
            ScrollView(.vertical) {
                ViewThatFits(in: .horizontal) {
                    HStack(alignment: .center, spacing: 40) {
                        welcomeStory(compact: false)
                            .frame(width: 320, height: 480)
                        signInForm.frame(width: 380)
                    }
                    VStack(alignment: .leading, spacing: 24) {
                        welcomeStory(compact: true)
                            .frame(maxWidth: 420, minHeight: 240)
                        signInForm.frame(maxWidth: 420)
                    }
                }
                .padding(40)
                .frame(maxWidth: .infinity)
                .frame(minHeight: proxy.size.height, alignment: .center)
            }
        }
    }

    private func welcomeStory(compact: Bool) -> some View {
        GeometryReader { geo in
            let tileSide = min(geo.size.width * 0.22, 180)
            ZStack(alignment: .topLeading) {
                WelcomeGround()
                VStack(alignment: .leading, spacing: 14) {
                    if compact {
                        WelcomeHeroTile()
                            .frame(width: tileSide, height: tileSide)
                    }
                    HStack(spacing: 12) {
                        Image("TonoMark").resizable().scaledToFit()
                            .frame(width: 32, height: 32).accessibilityHidden(true)
                        Text("Tono").font(.title2.weight(.semibold))
                    }
                    if !compact {
                        Spacer(minLength: 8)
                    }
                    Text("YOUR EVERYDAY CONNECTION")
                        .font(.caption.weight(.semibold)).tracking(1)
                        .foregroundStyle(.secondary)
                    Text("A little closer.\nA world more open.")
                        .font(.system(size: 34, weight: .semibold))
                        .tracking(-1)
                }
                .padding(32)
                .frame(
                    width: geo.size.width,
                    height: compact ? geo.size.height : geo.size.height * 0.55,
                    alignment: .topLeading
                )
                if !compact {
                    WelcomeHeroTile()
                        .frame(width: tileSide, height: tileSide)
                        .padding(32)
                        .frame(
                            width: geo.size.width,
                            height: geo.size.height,
                            alignment: .bottomLeading
                        )
                }
            }
        }
        .clipShape(RoundedRectangle(cornerRadius: 20, style: .continuous))
    }

    /// Title and one supporting line. Sea places it above the form in the
    /// page column at the welcome pages' scale; legacy keeps it in the card.
    private var signInHeading: some View {
        VStack(alignment: .leading, spacing: seaAppearance ? 16 : 20) {
            Text(LocalizedStringKey(showsCodeStep ? "Open your inbox" : "Sign in to Tono"))
                .font(.system(size: seaAppearance ? 40 : 28, weight: seaAppearance ? .regular : .semibold))
                .tracking(seaAppearance ? -0.4 : 0)
                .accessibilityAddTraits(.isHeader)
            Text(LocalizedStringKey(showsCodeStep
                 ? "Find the latest email from Tono, then return here and paste the six-digit code. Tono verifies it automatically."
                 : "Start with your email. We’ll send a sign-in code — no password to remember."))
                .font(seaAppearance ? .system(size: 15) : .body)
                .foregroundStyle(seaAppearance ? AnyShapeStyle(SeaTheme.muted) : AnyShapeStyle(.secondary))
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private var signInForm: some View {
        VStack(alignment: .leading, spacing: seaAppearance ? 16 : 20) {
            if !seaAppearance {
                Text(LocalizedStringKey(showsCodeStep ? "02 / CHECK YOUR EMAIL" : "01 / SIGN IN"))
                    .font(.caption.weight(.semibold)).tracking(1)
                    .foregroundStyle(.secondary)
                signInHeading
            }

            if session.isAtDeviceLimit {
                Label("Your \(session.deviceLimit)-device allowance is full. Sign in and revoke another device if needed.", systemImage: "desktopcomputer.trianglebadge.exclamationmark")
                    .font(.callout).foregroundStyle(TonoStatus.blocked)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 9)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(TonoStatus.blocked.opacity(0.10), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .overlay {
                        RoundedRectangle(cornerRadius: 12, style: .continuous)
                            .strokeBorder(TonoStatus.blocked.opacity(0.18), lineWidth: 0.7)
                    }
            }
            if let error {
                Group {
                    LoginErrorBlock(
                        message: error,
                        isExpanded: $showErrorDetails,
                        reduceMotion: reduceMotion,
                        recovery: session.signInRecovery
                    )

                    // methods != nil is the signed-in-form branch: the only Retry
                    // used to live on the methods == nil path, so a helper launch
                    // failure after methods loaded had no recovery button at all.
                    if session.user == nil && methods != nil && session.signInError == nil {
                        Button {
                            Task { await session.retryRestore() }
                        } label: {
                            HStack(spacing: 8) {
                                if busy { ProgressView().controlSize(.small) }
                                Text("Retry")
                            }
                        }
                        .modifier(SeaActionStyle(variant: .primary, legacy: .gatePrimary))
                        .disabled(locked)
                    }
                }
                .transition(
                    reduceMotion
                        ? .opacity
                        : .opacity.combined(with: .move(edge: .top))
                )
            }

            if session.user != nil {
                // At the device limit the gate itself must offer removal —
                // Settings is unreachable from here, so telling the user to
                // "sign in and revoke" would lock them out of their own fix.
                if session.isAtDeviceLimit && !session.devices.isEmpty {
                    VStack(spacing: 6) {
                        ForEach(session.devices) { device in
                            HStack(spacing: 10) {
                                Image(systemName: "desktopcomputer")
                                    .font(.system(size: 12))
                                    .foregroundStyle(.secondary)
                                VStack(alignment: .leading, spacing: 1) {
                                    Text(device.name)
                                        .font(.system(size: 12, weight: .semibold))
                                        .lineLimit(1)
                                    if let seen = device.lastSeenAt {
                                        Text(seen.formatted(.relative(presentation: .named)))
                                            .font(.system(size: 10))
                                            .foregroundStyle(.secondary)
                                    }
                                }
                                Spacer(minLength: 8)
                                if device.current == true {
                                    Text("This device")
                                        .font(.system(size: 10, weight: .medium))
                                        .foregroundStyle(.secondary)
                                } else {
                                    Button("Remove") {
                                        Task {
                                            await session.revoke(device)
                                            // A freed slot lets enrollment
                                            // finish without another launch.
                                            if !session.isAtDeviceLimit {
                                                await session.retryRuntime()
                                            }
                                        }
                                    }
                                    .modifier(SeaActionStyle(variant: .quiet, legacy: .gateSecondary))
                                    .frame(minWidth: 74)
                                    .fixedSize()
                                    .disabled(locked)
                                }
                            }
                            .padding(.horizontal, 12)
                            .padding(.vertical, 8)
                            .background(
                                .white.opacity(colorScheme == .dark ? 0.05 : 0.5),
                                in: RoundedRectangle(cornerRadius: 12, style: .continuous)
                            )
                        }
                        if let deviceActionError = session.deviceActionError {
                            // A failed removal is reported in place; it is not
                            // an account failure and must not restart the gate.
                            Label(deviceActionError, systemImage: "exclamationmark.circle")
                                .font(.caption)
                                .foregroundStyle(TonoStatus.error)
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                }

                Button("Retry Tono connection") { Task { await session.retryRuntime() } }
                    .modifier(SeaActionStyle(variant: .primary, legacy: .gatePrimary))
                Button("Sign Out", role: .destructive) { Task { await session.logout() } }
                    .modifier(SeaActionStyle(variant: .danger, legacy: .automatic))
            } else {
                if let methods {
                    // Email is the primary task. Alternate providers remain
                    // debug-only and do not add a decision to the shipping flow.
                    if showsEmailForm {
                        VStack(spacing: seaAppearance ? 16 : 10) {
                            gateField("Email", text: $email, focused: focusedField == .email)
                                .focused($focusedField, equals: .email)
                                .disabled(locked || session.emailChallenge != nil)
                            if !showsCodeStep {
                                DisclosureGroup(isExpanded: $isDeviceNameExpanded) {
                                    gateField("Device name", text: $deviceName)
                                        .padding(.top, 2)
                                } label: {
                                    HStack {
                                        Text("Device name")
                                        Spacer()
                                    }
                                    .contentShape(Rectangle())
                                }
                                .font(.caption)
                                .modifier(SeaDisclosureTreatment())
                                .disabled(locked)
                                Label {
                                    Text("Email is for sign-in. Traffic logs upload by default; turn this off in Settings.")
                                } icon: {
                                    Image(systemName: "lock.fill")
                                }
                                .font(.system(size: 12))
                                .foregroundStyle(seaAppearance ? AnyShapeStyle(SeaTheme.tertiary) : AnyShapeStyle(.secondary))
                                .fixedSize(horizontal: false, vertical: true)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                DisclosureGroup("Privacy details", isExpanded: $showPrivacyDetails) {
                                    Text("Your email is only used to sign in. Traffic log upload is on by default: the hostnames you connect to, the apps that open each connection, and the matched rules and routes, used to diagnose problems. Turn it off in Settings.")
                                        .fixedSize(horizontal: false, vertical: true)
                                }
                                .font(.caption)
                                .modifier(SeaDisclosureTreatment())
                            }
                            if let link = session.pendingIdentityLink, session.user == nil {
                                identityLinkPrompt(link)
                            }
                            if showsCodeStep {
                                gateField("Six-digit email code", text: $emailCode, focused: focusedField == .code)
                                    .focused($focusedField, equals: .code)
                                    .disabled(locked)
                                    .textContentType(.oneTimeCode)
                                    .onChange(of: emailCode) { _, newValue in
                                        handleCodeChange(newValue)
                                    }
                                Button {
                                    Task { await session.verifyEmailCode(emailCode) }
                                } label: {
                                    busyLabel("Verify email code")
                                }
                                .modifier(SeaActionStyle(variant: .primary, legacy: .gatePrimary))
                                .disabled(locked || emailCode.count != 6)
                            }
                            sendCodeButton
                                .padding(.top, seaAppearance ? 8 : 0)
                            if showsCodeStep {
                                codeRequestNotice
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                    .multilineTextAlignment(.center)
                                    .textSelection(.enabled)
                                    // `auth/email/start` answers 202 for every
                                    // address and a failed delivery shows only as
                                    // the global `deliveryDegraded`, so each
                                    // challenge gets its own one-minute clock.
                                    .task(id: session.emailChallenge?.challengeId) {
                                        await revealNoEmailHint()
                                    }
                                if showNoEmailHint && error == nil && !busy {
                                    SignInCodeNotReceivedHint(deliveryDegraded: mailDeliveryDegraded)
                                }
                                Button("Use another email") {
                                    showNoEmailHint = false
                                    session.resetEmailSignIn()
                                    emailCode = ""
                                    autoSubmittedCode = nil
                                    resendTimer?.cancel()
                                    resendCountdown = 0
                                    focusedField = .email
                                }
                                .modifier(SeaActionStyle(variant: .text, size: .row, legacy: .link))
                                .disabled(locked)
                            }

                            if nativeAppleSignInEnabled {
                                TonoAppleSignInButton {
                                    Task {
                                        await session.signInWithApple(
                                            deviceName: deviceName
                                        )
                                    }
                                }
                                .frame(height: 44)
                                .frame(maxWidth: .infinity)
                                .disabled(locked)
                            }
                        }
                        .transition(stepTransition)
                    } else {
                        VStack(spacing: 10) {
                            HStack(spacing: 10) {
                                if nativeAppleSignInEnabled {
                                    TonoAppleSignInButton {
                                        Task {
                                            await session.signInWithApple(
                                                deviceName: deviceName
                                            )
                                        }
                                    }
                                    .frame(height: 44)
                                    .frame(maxWidth: .infinity)
                                    .disabled(locked)
                                }
                            }

                            #if DEBUG
                            if nativeGoogleSignInEnabled {
                                Button {
                                    Task {
                                        await session.signInWithGoogle(
                                            deviceName: deviceName
                                        )
                                    }
                                } label: {
                                    HStack {
                                        Image(systemName: "globe")
                                        busyLabel("Sign in with Google")
                                    }
                                    .frame(maxWidth: .infinity)
                                }
                                .modifier(SeaActionStyle(variant: .quiet, legacy: .gateSecondary))
                                .disabled(locked)
                            }
                            #endif
                        }
                        .transition(stepTransition)
                    }

                    if !methods.email.enabled && !nativeAppleSignInEnabled && !nativeGoogleSignInEnabled {
                        ContentUnavailableView(
                            "No sign-in method configured",
                            systemImage: "person.crop.circle.badge.exclamationmark",
                            description: Text("Configure email sign-in in the Tono control plane.")
                        )
                    }
                } else {
                    if error == nil {
                        ProgressView("Loading secure sign-in options…")
                    } else {
                        let updatePending = RuntimeCleanup.nativeUpdatePending || appState.nativeUpdatePending
                        Label(
                            Self.unavailableStatus(updatePending: updatePending),
                            systemImage: updatePending ? "arrow.down.circle" : "network.slash"
                        )
                        .font(.callout.weight(.medium))
                        .foregroundStyle(.secondary)
                    }
                    Button("Retry") { Task { await session.retryRestore() } }
                        .modifier(SeaActionStyle(variant: .quiet, legacy: .automatic))
                        .disabled(locked || error == nil)
                    if error != nil && showErrorDetails {
                        // A launch failure at the gate is exactly when runtime
                        // logs don't exist yet; the local audit log is the only
                        // record of what went wrong and needs no network or
                        // signed-in session to share with support.
                        Button("Show Diagnostics Log in Finder") {
                            let url = LocalTrafficAudit.shared.prepareForReveal()
                            NSWorkspace.shared.activateFileViewerSelecting([url])
                        }
                        .modifier(SeaActionStyle(variant: .text, size: .row, legacy: .link))
                        .font(.caption)
                    }
                }
                // The dashboard needs .ready, so this is the explicit escape
                // hatch for a fail-closed host stuck at sign-in. Sea draws it
                // as its own row under the card.
                if !seaAppearance {
                    GateProtectionSection(session: session, disabled: locked)
                }
            }
        }
        .padding(seaAppearance ? 0 : 28)
        .background {
            if !seaAppearance {
                RoundedRectangle(cornerRadius: 20, style: .continuous)
                    .fill(colorScheme == .dark ? Color(hex: "1B1C36") : .white)
            }
        }
        .overlay {
            if !seaAppearance {
                RoundedRectangle(cornerRadius: 20, style: .continuous)
                    .strokeBorder(Color.secondary.opacity(0.3), lineWidth: 1)
            }
        }
        .foregroundStyle(seaAppearance ? SeaTheme.text : Color.primary)
        .onAppear {
            if session.emailChallenge != nil {
                revealCodeStep = true
                focusedField = .code
            } else {
                focusedField = .email
            }
        }
        .onChange(of: session.emailChallenge != nil) { _, hasCode in
            sentHoldTask?.cancel()
            if hasCode {
                sentHoldTask = Task { @MainActor in
                    try? await Task.sleep(for: .seconds(1.5))
                    guard !Task.isCancelled, session.emailChallenge != nil else { return }
                    withAnimation(TonoMotion.easeOut(0.2, reduceMotion: reduceMotion)) {
                        revealCodeStep = true
                    }
                    focusedField = .code
                }
            } else {
                revealCodeStep = false
                focusedField = .email
            }
        }
        .onChange(of: busy) { _, isBusy in
            if !isBusy && showsCodeStep { focusedField = .code }
        }
        .onSubmit {
            guard !locked else { return }
            Task {
                if !showsCodeStep && session.emailChallenge == nil {
                    await sendEmailCode()
                } else if showsCodeStep && emailCode.count == 6 {
                    await session.verifyEmailCode(emailCode)
                }
            }
        }
        .task {
            let updatePending = RuntimeCleanup.nativeUpdatePending || appState.nativeUpdatePending
            if Self.shouldLoadAuthMethods(
                state: session.state,
                authMethods: session.authMethods,
                user: session.user,
                updatePending: updatePending
            ) {
                await session.loadAuthMethods()
            } else if Self.shouldRetryStalePendingUpdateOnAppear(
                state: session.state,
                user: session.user,
                updatePending: updatePending
            ) {
                triggerUpdateRetiredRecovery()
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: .nativeUpdateRetired)) { notification in
            guard notification.object == nil || (notification.object as? AppState) === appState else { return }
            handleNativeUpdatePendingCleared(allowAnySignedOutError: true)
        }
        .onChange(of: appState.nativeUpdatePending) { wasPending, isPending in
            guard wasPending && !isPending else { return }
            handleNativeUpdatePendingCleared(allowAnySignedOutError: true)
        }
        .onChange(of: session.accountLifecycle.isCleaningUp) { _, isCleaningUp in
            guard !isCleaningUp else { return }
            handleNativeUpdatePendingCleared(allowAnySignedOutError: false)
        }
        .animation(
            reduceMotion ? nil : .spring(response: 0.4, dampingFraction: 0.85),
            value: error
        )
        .onChange(of: error) { _, _ in
            showErrorDetails = false
        }
        .onDisappear {
            resendTimer?.cancel()
            sentHoldTask?.cancel()
        }
    }

    private func handleNativeUpdatePendingCleared(allowAnySignedOutError: Bool) {
        let updatePending = RuntimeCleanup.nativeUpdatePending || appState.nativeUpdatePending
        let shouldRetry = allowAnySignedOutError
            ? Self.shouldRetryRestoreAfterUpdateRetirement(
                state: session.state,
                authMethods: session.authMethods,
                user: session.user,
                updatePending: updatePending
            )
            : Self.shouldRetryStalePendingUpdateOnAppear(
                state: session.state,
                user: session.user,
                updatePending: updatePending
            )
        if shouldRetry {
            triggerUpdateRetiredRecovery()
        } else if Self.shouldLoadAuthMethods(
            state: session.state,
            authMethods: session.authMethods,
            user: session.user,
            updatePending: updatePending
        ) {
            Task { await session.loadAuthMethods() }
        }
    }

    private func triggerUpdateRetiredRecovery() {
        session.recoverAfterNativeUpdateRetirement(
            using: Self.updateRetirementRestoreOverride
        )
    }

    static func shouldRetryRestoreAfterUpdateRetirement(
        state: AccountSession.State,
        authMethods: TonoAuthMethodsResponse?,
        user: TonoUser?,
        updatePending: Bool
    ) -> Bool {
        guard !updatePending, case let .error(message) = state else { return false }
        if user == nil && authMethods == nil { return true }
        return NativeUpdateDownload.isPendingUpdateRecoveryMessage(message)
    }

    static func shouldRetryStalePendingUpdateOnAppear(
        state: AccountSession.State,
        user: TonoUser?,
        updatePending: Bool
    ) -> Bool {
        guard !updatePending, user == nil, case let .error(message) = state else { return false }
        return NativeUpdateDownload.isPendingUpdateRecoveryMessage(message)
    }

    nonisolated static func shouldLoadAuthMethods(
        state: AccountSession.State,
        authMethods: TonoAuthMethodsResponse?,
        user: TonoUser?,
        updatePending: Bool
    ) -> Bool {
        state == .signedOut && authMethods == nil && user == nil && !updatePending
    }

    nonisolated static func unavailableStatus(updatePending: Bool) -> String {
        if updatePending {
            return String(localized: "Update not completed")
        }
        return String(localized: "Secure sign-in service is unavailable")
    }

    @ViewBuilder
    private var sendCodeButton: some View {
        if showsCodeStep {
            Button {
                Task { await sendEmailCode() }
            } label: {
                busyLabel(verbatim: resendButtonTitle)
            }
            .buttonStyle(GateAdaptiveButtonStyle(
                prominent: error == nil && session.emailChallenge == nil
            ))
            .disabled(locked || resendCountdown > 0)
        } else {
            Button {
                Task { await sendEmailCode() }
            } label: {
                Group {
                    if sendPillPhase == .sent {
                        Text("Request sent")
                    } else if sendPillPhase == .sending {
                        Text(LocalizedStringKey(session.signInRecovery?.step == .verifyCode ? "Verifying…" : "Sending…"))
                    } else {
                        Text(LocalizedStringKey(Self.sendCodeTitleKey))
                    }
                }
                .frame(maxWidth: .infinity)
            }
            .buttonStyle(ProgressPillButtonStyle(phase: sendPillPhase, seaPrimary: error == nil))
            .disabled(locked || sendPillPhase == .sent)
        }
    }

    private var resendButtonTitle: String {
        if resendCountdown > 0 {
            return String(localized: "Send a new code (\(resendCountdown)s)")
        }
        return String(localized: "Send a new code")
    }

    private func sendEmailCode() async {
        await session.requestEmailCode(email: email, deviceName: deviceName)
        if session.emailChallenge != nil {
            startResendCountdown()
        }
    }

    /// Digits-only, capped at six; a complete code submits itself once.
    private func handleCodeChange(_ newValue: String) {
        let digits = String(newValue.filter { $0.isASCII && $0.isNumber }.prefix(6))
        if digits != newValue {
            emailCode = digits
            return
        }
        if digits.count < 6 {
            autoSubmittedCode = nil
            return
        }
        guard !locked, autoSubmittedCode != digits else { return }
        autoSubmittedCode = digits
        Task { await session.verifyEmailCode(digits) }
    }

    private func startResendCountdown() {
        resendTimer?.cancel()
        resendCountdown = 60
        resendTimer = Task { @MainActor in
            while !Task.isCancelled && resendCountdown > 0 {
                try? await Task.sleep(for: .seconds(1))
                guard !Task.isCancelled else { return }
                resendCountdown -= 1
            }
        }
    }

    /// A visible boundary even without vibrancy or a focused window.
    @ViewBuilder
    private func gateField(_ title: LocalizedStringKey, text: Binding<String>, focused: Bool? = nil) -> some View {
        if seaAppearance {
            if let focused {
                TextField(title, text: text).textFieldStyle(.plain).modifier(SeaFieldSurface(focused: focused))
            } else {
                TextField(title, text: text).textFieldStyle(SeaFieldStyle())
            }
        } else {
        TextField(title, text: text)
            .textFieldStyle(.plain)
            .font(.system(size: 13))
            .padding(.horizontal, 14)
            .padding(.vertical, 12)
            .background(
                .white.opacity(seaAppearance ? 0.10 : (colorScheme == .dark ? 0.07 : 0.85)),
                in: RoundedRectangle(cornerRadius: 12, style: .continuous)
            )
            .overlay {
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .strokeBorder(
                        seaAppearance || colorScheme == .dark
                            ? .white.opacity(0.45)
                            : .black.opacity(0.45),
                        lineWidth: 1
                    )
            }
        }
    }

    @ViewBuilder
    private func busyLabel(_ title: LocalizedStringKey) -> some View {
        HStack {
            if busy { ProgressView().controlSize(.small) }
            Text(title)
        }
        .frame(maxWidth: .infinity)
    }

    @ViewBuilder
    private func busyLabel(verbatim title: String) -> some View {
        HStack {
            if busy { ProgressView().controlSize(.small) }
            Text(verbatim: title)
                .monospacedDigit()
        }
        .frame(maxWidth: .infinity)
    }
}

@MainActor
struct TonoAppleSignInButton: NSViewRepresentable {
    typealias Action = @MainActor @Sendable () -> Void
    let action: Action

    func makeCoordinator() -> Coordinator {
        Coordinator(action: action)
    }

    func makeNSView(context: Context) -> ASAuthorizationAppleIDButton {
        let button = ASAuthorizationAppleIDButton(type: .signIn, style: .black)
        // Match the gate's 12pt continuous corners so the paired email button
        // and this one read as one row of equals.
        button.cornerRadius = 12
        button.target = context.coordinator
        button.action = #selector(Coordinator.performAction)
        return button
    }

    func updateNSView(_ nsView: ASAuthorizationAppleIDButton, context: Context) {
        context.coordinator.action = action
    }

    @MainActor
    final class Coordinator: NSObject {
        var action: Action

        init(action: @escaping Action) {
            self.action = action
        }

        @objc func performAction() {
            action()
        }
    }
}

#if DEBUG
let previewHelperFailureMessage = """
Core failed to start: The installed network helper no longer accepts this copy of Tono. Click Retry and approve the administrator prompt to repair it, or run the documented sudo emergency-disarm command and reopen Tono. Helper installation failed: The authenticated helper did not start.
"""

/// Mirrors LoginView chrome so light/dark error recovery can be inspected
/// without mutating AccountSession (state is service-owned).
struct LoginErrorPreviewCard: View {
    @Environment(\.colorScheme) private var colorScheme
    @SeaDisplayPreferences private var displayPreferences
    private var reduceMotion: Bool { displayPreferences.reduceMotion }
    @State private var showErrorDetails = true
    let message: String

    var body: some View {
        VStack(spacing: 18) {
            TonoLogo(compact: true)
                .frame(width: 56, height: 56)
            Text("Welcome to Tono").font(.title.bold())
            Text("Sign in with a verified email to continue. No password is required.")
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)

            LoginErrorBlock(
                message: message,
                isExpanded: $showErrorDetails,
                reduceMotion: reduceMotion
            )

            Button {} label: {
                Text("Retry")
            }
            .modifier(SeaActionStyle(variant: .primary, legacy: .gatePrimary))
        }
        .padding(28)
        .frame(width: 470)
        .background(
            .white.opacity(colorScheme == .dark ? 0.05 : 0.07),
            in: RoundedRectangle(cornerRadius: 24, style: .continuous)
        )
        .overlay {
            RoundedRectangle(cornerRadius: 24, style: .continuous)
                .strokeBorder(
                    LinearGradient(
                        colors: [
                            .white.opacity(colorScheme == .dark ? 0.22 : 0.85),
                            .white.opacity(colorScheme == .dark ? 0.06 : 0.25),
                        ],
                        startPoint: .topLeading,
                        endPoint: .bottomTrailing
                    ),
                    lineWidth: 1
                )
        }
        .glassEffect(
            .regular.tint(.white.opacity(colorScheme == .dark ? 0.03 : 0.04)),
            in: RoundedRectangle(cornerRadius: 24, style: .continuous)
        )
        .shadow(color: .black.opacity(colorScheme == .dark ? 0.35 : 0.14), radius: 28, y: 12)
    }
}

#Preview("LoginView · Light · helper error") {
    ZStack {
        MeshGradientBackground(emphasis: true)
        LoginErrorPreviewCard(message: previewHelperFailureMessage)
    }
    .frame(width: 720, height: 700)
    .preferredColorScheme(.light)
}

#Preview("LoginView · Dark · helper error") {
    ZStack {
        MeshGradientBackground(emphasis: true)
        LoginErrorPreviewCard(message: previewHelperFailureMessage)
    }
    .frame(width: 720, height: 700)
    .preferredColorScheme(.dark)
}

#Preview("LoginView · Light") {
    ZStack {
        MeshGradientBackground(emphasis: true)
        LoginView(
            session: AccountSession(
                sidecar: TonoSidecarService(),
                descriptorConsumer: { _ in },
                killSwitchDisarmConsumer: {}
            )
        )
        .environment(AppState())
    }
    .frame(width: 720, height: 640)
    .preferredColorScheme(.light)
}

#Preview("LoginView · Dark") {
    ZStack {
        MeshGradientBackground(emphasis: true)
        LoginView(
            session: AccountSession(
                sidecar: TonoSidecarService(),
                descriptorConsumer: { _ in },
                killSwitchDisarmConsumer: {}
            )
        )
        .environment(AppState())
    }
    .frame(width: 720, height: 640)
    .preferredColorScheme(.dark)
}
#endif
