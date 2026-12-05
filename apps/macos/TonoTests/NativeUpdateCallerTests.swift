import AppKit
import Darwin
import ScreenCaptureKit
import SwiftUI
import XCTest
@testable import Tono

@MainActor
final class NativeUpdateCallerTests: XCTestCase {
    private enum Failure: Error { case preparation, lostAcknowledgement, retirement }

    private func status(_ phase: UpdateContractV1.Phase, execution: String) -> HelperManager.UpdateStatus {
        let receipt = UpdateContractV1.Receipt(attemptId: String(repeating: "a", count: 64), blockedReason: nil,
            createdAtUnix: 100, expiresAtUnix: 200, initiatingGeneration: 1,
            installedLocationSha256: String(repeating: "b", count: 64), kind: "tonoUpdateReceipt",
            manifestSha256: String(repeating: "c", count: 64), owner: "fixture", phase: phase,
            protocolVersion: 1, requiredRecovery: .protectedOffline, successorGeneration: nil,
            targetId: .macosArm64, updatedAtUnix: 100)
        return .init(pending: true, receipt: receipt, execution: execution, disconnectVerified: false, diagnostic: nil)
    }

    func testPreemptiveRestoreIntentAllowsRetryWithoutClaimingVerifiedRelease() throws {
        let stopped = try JSONDecoder().decode(HelperManager.UpdateStatus.self, from: Data(
            #"{"pending":true,"execution":"consumed","disconnectRequested":true,"disconnectVerified":false}"#.utf8))
        XCTAssertTrue(AppUpdater.disconnectRetriable(stopped), "explicit Restore must not lock an interrupted update until receipt expiry")
        XCTAssertEqual(stopped.disconnectVerified, false, "retry permission is not a protection-release receipt")
        let installing = try JSONDecoder().decode(HelperManager.UpdateStatus.self, from: Data(
            #"{"pending":true,"execution":"consumed","disconnectRequested":false,"disconnectVerified":false}"#.utf8))
        XCTAssertFalse(AppUpdater.disconnectRetriable(installing), "do not interrupt a healthy consumed update")
    }

    func testAbandonedConsumedUpdateBecomesRetriableOnlyAfterTheExecutorWentSilent() {
        let consumed = status(.installationAuthorized, execution: "consumed") // updated at 100, expires at 200
        XCTAssertFalse(AppUpdater.disconnectRetriable(consumed, now: 150), "a fresh consumed update is healthy")
        XCTAssertTrue(AppUpdater.disconnectRetriable(consumed, now: 100 + AppUpdater.executorSilence),
                      "an attempt idle past the silence bound must not hold the customer until expiry")
        XCTAssertTrue(AppUpdater.disconnectRetriable(consumed, now: 200), "an expired attempt is retriable")
        let replaced = status(.installedIdentityVerified, execution: "replaced")
        XCTAssertFalse(AppUpdater.disconnectRetriable(replaced, now: 100 + AppUpdater.executorSilence),
                       "a replaced attempt keeps the successor path, not the silence rule")
    }

    func testNativeCallerNeverExecutesAfterPreparationFailure() async throws {
        var calls = [String]()
        do {
            _ = try await NativeUpdatePreparation.run(
                stage: { calls.append("private-stage"); return self.status(.preparing, execution: "staged") },
                suspend: { calls.append("suspend") },
                prepare: { calls.append("prepare"); throw Failure.preparation },
                execute: { calls.append("execute"); return self.status(.installationAuthorized, execution: "consumed") },
                query: { calls.append("query"); return self.status(.preparing, execution: "staged") }
            )
            XCTFail("Preparation failure must abort the caller")
        } catch Failure.preparation {}
        XCTAssertEqual(calls, ["private-stage", "suspend", "prepare"])
    }

    func testFailedPreparationWithArmedBarrierReadsAsBlocked() async {
        // H16-O-F4: after suspension the session reads offline while PF stays armed.
        let armed = KillSwitchService.isArmed
        defer { KillSwitchService.isArmed = armed }
        KillSwitchService.isArmed = true
        let app = AppState()
        app.isConnected = false
        app.isProtectionBlocked = false
        let missing = FileManager.default.temporaryDirectory.appendingPathComponent("tono-missing-" + UUID().uuidString)
        do {
            try await app.installNativeUpdate(manifest: Data(), signature: Data(), package: missing)
            XCTFail("A missing package must fail before installation")
        } catch {}
        XCTAssertTrue(app.isProtectionBlocked, "an armed barrier must not read as Standby")
    }

    func testLostConsumptionAcknowledgementQueriesWithoutSecondExecution() async throws {
        var executions = 0
        var queries = 0
        let result = try await NativeUpdatePreparation.run(
            stage: { self.status(.preparing, execution: "staged") }, suspend: {},
            prepare: { self.status(.installationAuthorized, execution: "staged") },
            execute: { executions += 1; throw Failure.lostAcknowledgement },
            query: { queries += 1; return self.status(.installationAuthorized, execution: "consumed") }
        )
        XCTAssertEqual(executions, 1)
        XCTAssertEqual(queries, 1)
        XCTAssertEqual(result.execution, "consumed")
    }

    func testProtectedOfflineNativeUpdatePublishesHelperReleaseAfterCommit() async throws {
        let armed = KillSwitchService.isArmed
        let reassertNeeded = KillSwitchService.needsSessionExceptionReassert
        let pending = RuntimeCleanup.nativeUpdatePending
        let blocksConnect = RuntimeCleanup.nativeUpdateBlocksConnect
        let recovery = RuntimeCleanup.nativeUpdateRecovery
        let consumer = RuntimeCleanup.launchProtectionConsumer
        let didStartCore = AppProfile.defaults.object(forKey: SettingsKey.didStartCore)
        let lastTunEnabled = AppProfile.defaults.object(forKey: SettingsKey.lastTunEnabled)
        defer {
            KillSwitchService.isArmed = armed
            KillSwitchService.needsSessionExceptionReassert = reassertNeeded
            RuntimeCleanup.nativeUpdatePending = pending
            RuntimeCleanup.nativeUpdateBlocksConnect = blocksConnect
            RuntimeCleanup.nativeUpdateRecovery = recovery
            RuntimeCleanup.launchProtectionConsumer = consumer
            AppProfile.defaults.set(didStartCore, forKey: SettingsKey.didStartCore)
            AppProfile.defaults.set(lastTunEnabled, forKey: SettingsKey.lastTunEnabled)
        }
        KillSwitchService.isArmed = true
        RuntimeCleanup.nativeUpdatePending = false
        RuntimeCleanup.nativeUpdateBlocksConnect = false
        RuntimeCleanup.nativeUpdateRecovery = nil
        RuntimeCleanup.markCoreStarted(tunEnabled: true)
        let app = AppState()
        var calls = [String]()

        let shouldResume = try await RuntimeCleanup.cleanupStaleRuntime(
            queryNativeUpdate: {
                calls.append("status")
                return self.status(.installedIdentityVerified, execution: "replaced")
            },
            nativeUpdate: { operation in
                calls.append(operation)
                switch operation {
                case "reconcile":
                    return self.status(.installedIdentityVerified, execution: "replaced")
                case "commit":
                    return .init(pending: false,
                                 receipt: self.status(.committed, execution: "replaced").receipt,
                                 execution: "replaced", disconnectVerified: false, diagnostic: nil)
                default:
                    XCTFail("Unexpected update operation: \(operation)")
                    throw Failure.preparation
                }
            },
            observeProtection: {
                calls.append("protection")
                return .confirmed(requiresProtectionRecovery: false)
            }
        )

        XCTAssertEqual(calls, ["status", "reconcile", "commit", "protection"])
        XCTAssertFalse(shouldResume, "Protected Offline must not reconnect automatically")
        XCTAssertFalse(KillSwitchService.isArmed, "the old receipt cannot preserve released intent")
        XCTAssertFalse(app.isProtectionBlocked)
        XCTAssertFalse(app.isProtectionUnconfirmed)
        XCTAssertEqual(MenuBarProtectionStatus(app).kind, .standby)
        XCTAssertFalse(RuntimeCleanup.nativeUpdatePending)
        XCTAssertFalse(RuntimeCleanup.nativeUpdateBlocksConnect, "a committed update must allow Connect")
    }

    func testVerifiedReleaseIsPublishedBeforeFailedRetirementWithoutClearingUpdate() async throws {
        let armed = KillSwitchService.isArmed
        let pending = RuntimeCleanup.nativeUpdatePending
        let blocksConnect = RuntimeCleanup.nativeUpdateBlocksConnect
        let recovery = RuntimeCleanup.nativeUpdateRecovery
        let didStartCore = AppProfile.defaults.object(forKey: SettingsKey.didStartCore)
        let lastTunEnabled = AppProfile.defaults.object(forKey: SettingsKey.lastTunEnabled)
        defer {
            KillSwitchService.isArmed = armed
            RuntimeCleanup.nativeUpdatePending = pending
            RuntimeCleanup.nativeUpdateBlocksConnect = blocksConnect
            RuntimeCleanup.nativeUpdateRecovery = recovery
            AppProfile.defaults.set(didStartCore, forKey: SettingsKey.didStartCore)
            AppProfile.defaults.set(lastTunEnabled, forKey: SettingsKey.lastTunEnabled)
        }
        KillSwitchService.isArmed = true
        RuntimeCleanup.nativeUpdatePending = true
        RuntimeCleanup.nativeUpdateBlocksConnect = true
        RuntimeCleanup.nativeUpdateRecovery = .protectedOffline
        RuntimeCleanup.markCoreStarted(tunEnabled: true)
        let app = AppState()
        app.isConnected = true
        app.isProtectionBlocked = true
        app.isProtectionUnconfirmed = true
        app.protectedReconnectPausedForUserAction = true
        app.consecutiveProtectionRepairCount = 3
        app.updateIncomplete = true
        app.errorMessage = "Update evidence is pending."
        let sequence = app.launchProtectionSequence
        var calls = [String]()

        do {
            try await app.retireDisconnectedNativeUpdate(nativeUpdate: { operation in
                calls.append(operation)
                switch operation {
                case "status":
                    return self.status(.preparing, execution: "staged")
                case "disconnect":
                    return .init(pending: true, receipt: nil, execution: nil,
                                 disconnectVerified: true, diagnostic: nil)
                default:
                    XCTAssertEqual(operation, "retire")
                    XCTAssertFalse(KillSwitchService.isArmed)
                    XCTAssertEqual(MenuBarProtectionStatus(app).kind, .standby)
                    XCTAssertEqual(app.launchProtectionSequence, sequence &+ 1)
                    throw Failure.retirement
                }
            })
            XCTFail("Retirement failure must remain actionable")
        } catch Failure.retirement {}

        XCTAssertEqual(calls, ["status", "disconnect", "retire"])
        XCTAssertFalse(KillSwitchService.isArmed)
        XCTAssertFalse(app.isProtectionBlocked)
        XCTAssertFalse(app.isProtectionUnconfirmed)
        XCTAssertFalse(app.protectedReconnectPausedForUserAction)
        XCTAssertEqual(app.consecutiveProtectionRepairCount, 0)
        XCTAssertTrue(app.nativeUpdatePending)
        XCTAssertTrue(RuntimeCleanup.nativeUpdatePending)
        XCTAssertTrue(RuntimeCleanup.nativeUpdateBlocksConnect)
        XCTAssertEqual(RuntimeCleanup.nativeUpdateRecovery, .protectedOffline)
        XCTAssertTrue(app.updateIncomplete)
        XCTAssertEqual(app.errorMessage, "Update evidence is pending.")
        XCTAssertTrue(AppProfile.defaults.bool(forKey: SettingsKey.didStartCore),
                      "Retirement still owns the independent Core/DNS cleanup proof")
        XCTAssertTrue(AppProfile.defaults.bool(forKey: SettingsKey.lastTunEnabled))
    }

    /// Disconnect already returned verified, and the kill switch is published
    /// released before retire. A still-pending record must not tell the user
    /// that network protection is still on.
    func testVerifiedDisconnectThenFailedRetireDoesNotClaimProtectionIsOn() async throws {
        let armed = KillSwitchService.isArmed
        let pending = RuntimeCleanup.nativeUpdatePending
        let blocksConnect = RuntimeCleanup.nativeUpdateBlocksConnect
        let recovery = RuntimeCleanup.nativeUpdateRecovery
        let didStartCore = AppProfile.defaults.object(forKey: SettingsKey.didStartCore)
        let lastTunEnabled = AppProfile.defaults.object(forKey: SettingsKey.lastTunEnabled)
        defer {
            KillSwitchService.isArmed = armed
            RuntimeCleanup.nativeUpdatePending = pending
            RuntimeCleanup.nativeUpdateBlocksConnect = blocksConnect
            RuntimeCleanup.nativeUpdateRecovery = recovery
            AppProfile.defaults.set(didStartCore, forKey: SettingsKey.didStartCore)
            AppProfile.defaults.set(lastTunEnabled, forKey: SettingsKey.lastTunEnabled)
        }
        KillSwitchService.isArmed = true
        RuntimeCleanup.nativeUpdatePending = true
        RuntimeCleanup.nativeUpdateBlocksConnect = true
        RuntimeCleanup.nativeUpdateRecovery = .protectedOffline
        RuntimeCleanup.markCoreStarted(tunEnabled: true)
        let app = AppState()
        app.isProtectionBlocked = true
        var calls = [String]()

        do {
            try await app.retireDisconnectedNativeUpdate(nativeUpdate: { operation in
                calls.append(operation)
                switch operation {
                case "status":
                    return self.status(.preparing, execution: "staged")
                case "disconnect":
                    return .init(pending: true, receipt: nil, execution: nil,
                                 disconnectVerified: true, diagnostic: nil)
                case "retire":
                    return .init(pending: true, receipt: nil, execution: nil,
                                 disconnectVerified: true, diagnostic: nil)
                default:
                    XCTFail("Unexpected update operation: \(operation)")
                    throw Failure.preparation
                }
            })
            XCTFail("A still-pending retire must surface")
        } catch {
            let shown = error.localizedDescription
            XCTAssertEqual(shown, NativeUpdateDownload.Copy.retirementUnconfirmed)
            XCTAssertTrue(
                shown.localizedCaseInsensitiveContains("is back") || shown.contains("已经恢复"),
                shown)
            XCTAssertFalse(shown.localizedCaseInsensitiveContains("still on"), shown)
            XCTAssertFalse(shown.contains("保护还在"), shown)
        }

        XCTAssertEqual(calls, ["status", "disconnect", "retire"])
        XCTAssertFalse(KillSwitchService.isArmed)
        XCTAssertFalse(app.isProtectionBlocked)
        XCTAssertTrue(app.nativeUpdatePending)
    }

    func testUpdateSuspensionRetiresACancelledReloadBeforeTheNextSession() async {
        let app = AppState()
        app.nativeUpdatePending = true
        app.isConnected = true
        app.pendingFullConfigReload = true
        let requestID = app.connectionCoordinator.configReloadRequestID
        var drained = false
        app.connectionCoordinator.configReloadTask = Task {
            // A reload cancelled before committing pins returns without calling
            // finishConfigReloadRequest, just like the production cancellation path.
            do { try await Task.sleep(for: .seconds(60)) }
            catch {
                XCTAssertNotNil(app.connectionCoordinator.configReloadTask,
                                "retain serialization until the mutation drains")
                drained = true
            }
        }

        await app.suspendForNativeUpdate()
        XCTAssertTrue(drained)
        XCTAssertNil(app.connectionCoordinator.configReloadTask)
        XCTAssertFalse(app.pendingFullConfigReload)
        XCTAssertGreaterThan(app.connectionCoordinator.configReloadRequestID, requestID,
                             "a retired completion cannot start queued reloads")

        // Once the failed update is retired, an idle selection must reach its
        // normal validation rather than being rejected as a still-running reload.
        app.nativeUpdatePending = false
        app.selectNode("missing-fixture-node")
        XCTAssertEqual(app.errorMessage, String(localized: "The selected node is unavailable."))
    }

    func testDownloadedTemporaryPathContainsNoLinkedAncestors() throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent("tono-update-path-" + UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let package = directory.appendingPathComponent("package.zip")
        let bytes = Data("downloaded-package".utf8)
        try bytes.write(to: package)
        let physical = try HelperManager.updatePackagePath(package)
        XCTAssertEqual(try Data(contentsOf: URL(fileURLWithPath: physical)), bytes)
        var ancestor = ""
        for part in physical.split(separator: "/") {
            ancestor += "/" + part
            var metadata = stat()
            XCTAssertEqual(lstat(ancestor, &metadata), 0)
            XCTAssertNotEqual(metadata.st_mode & mode_t(S_IFMT), mode_t(S_IFLNK),
                              "App sent a linked path that the no-follow Helper must refuse")
        }
        XCTAssertThrowsError(try HelperManager.updatePackagePath(package.appendingPathExtension("missing")))
    }

    /// Simulated blocked release host: a background check offered the
    /// update, the user chose Install and Restart, and the package could not
    /// be downloaded on any path. That failure answers the user's click and
    /// is shown; a background check the user never saw stays quiet.
    func testAPackageFailureAfterTheUserAcceptedABackgroundOfferIsShown() {
        XCTAssertTrue(AppUpdater.reportsFailure(userInitiated: false, offerAccepted: true, updatePending: false))
        XCTAssertFalse(AppUpdater.reportsFailure(userInitiated: false, offerAccepted: false, updatePending: false))
    }

    func testAppDelegateResolveFindsRealDelegateBehindSwiftUIWrapper() {
        final class SwiftUIWrapperDelegate: NSObject, NSApplicationDelegate {}
        let wrapper = SwiftUIWrapperDelegate()
        let delegate = AppDelegate()
        XCTAssertNil(wrapper as? AppDelegate, "SwiftUI's NSApp.delegate wrapper is not AppDelegate")
        XCTAssertTrue(
            AppDelegate.resolve(attached: delegate, current: nil, nsAppDelegate: wrapper) === delegate,
            "attached AppDelegate must be found for native update exit"
        )
        XCTAssertTrue(
            AppDelegate.resolve(attached: nil, current: delegate, nsAppDelegate: wrapper) === delegate,
            "live AppDelegate.current must be found when NSApp.delegate is SwiftUI's wrapper"
        )
        XCTAssertTrue(
            AppDelegate.resolve(attached: nil, current: nil, nsAppDelegate: delegate) === delegate
        )
        XCTAssertNil(AppDelegate.resolve(attached: nil, current: nil, nsAppDelegate: wrapper))
    }

    func testNativeUpdateTerminationFenceIsIndependentOfStalePendingHint() {
        let previousPending = RuntimeCleanup.nativeUpdatePending
        let previousRequested = AppDelegate.nativeUpdateTerminationRequested
        defer {
            RuntimeCleanup.nativeUpdatePending = previousPending
            AppDelegate.nativeUpdateTerminationRequested = previousRequested
        }
        // A stale launch-time pending hint must never short-circuit ordinary
        // Quit cleanup, which still needs to query the helper and clear stale gates.
        RuntimeCleanup.nativeUpdatePending = true
        AppDelegate.nativeUpdateTerminationRequested = false
        XCTAssertFalse(AppDelegate.shouldSkipNetworkTerminationCleanup(
            runtimeStopped: false,
            nativeUpdateTerminationRequested: AppDelegate.nativeUpdateTerminationRequested
        ))
        // Once AppUpdater latches handoff termination after consumption,
        // fallback NSApp.terminate(nil) skips ordinary PF teardown even when
        // runtimeStopped was never set via an AppDelegate instance.
        AppDelegate.nativeUpdateTerminationRequested = true
        XCTAssertTrue(AppDelegate.shouldSkipNetworkTerminationCleanup(
            runtimeStopped: false,
            nativeUpdateTerminationRequested: AppDelegate.nativeUpdateTerminationRequested
        ))
    }

    func testPendingUpdateHintLeadsWithRestoreInternetWhenRetryIsUnavailableAndUserConnectSurfacesError() {
        let freshConsumed = status(.installationAuthorized, execution: "consumed") // updated at 100, expires at 200
        let restoreFirst = RuntimeCleanup.pendingUpdateRecoveryMessage(for: freshConsumed, now: 150)
        XCTAssertTrue(
            restoreFirst.contains("Restore internet") || restoreFirst.contains("恢复正常网络"),
            "Non-retriable pending update hint must lead with Restore internet: \(restoreFirst)"
        )
        let expiredConsumed = RuntimeCleanup.pendingUpdateRecoveryMessage(for: freshConsumed, now: 200)
        XCTAssertFalse(
            expiredConsumed.contains("First click Restore internet") || expiredConsumed.contains("请先点击“恢复正常网络”"),
            "Already-retriable pending update hint should go directly to Check for Updates: \(expiredConsumed)"
        )

        let app = AppState()
        app.nativeUpdatePending = true
        app.errorMessage = nil
        app.userConnect()
        XCTAssertEqual(app.errorMessage, NativeUpdateDownload.Copy.pendingUnfinished)
    }

    func testUpdateSentencesHaveSimplifiedChinese() throws {
        let catalog = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("Tono/Localizable.xcstrings")
        let json = try JSONSerialization.jsonObject(with: Data(contentsOf: catalog)) as! [String: Any]
        let strings = try XCTUnwrap(json["strings"] as? [String: Any])
        for key in NativeUpdateDownload.Copy.catalogKeys {
            let entry = try XCTUnwrap(strings[key] as? [String: Any], key)
            let locs = try XCTUnwrap(entry["localizations"] as? [String: Any])
            let zh = try XCTUnwrap(locs["zh-Hans"] as? [String: Any])
            let unit = try XCTUnwrap(zh["stringUnit"] as? [String: Any])
            let value = try XCTUnwrap(unit["value"] as? String)
            XCTAssertFalse(value.isEmpty)
            XCTAssertNotEqual(value, key)
        }
    }

    func testNativeUpdateOfferAndFailureRender() async throws {
        let offer = AppUpdater.offerAlert(version: "0.0.73")
        XCTAssertEqual(offer.buttons.map(\.title), ["Update now", "Later"])
        try await capture(offer, name: "native-update-offer")
        let failure = AppUpdater.failureAlert(detail: "Update consumption is uncertain. Network protection and recovery evidence remain in place.")
        XCTAssertEqual(failure.buttons.map(\.title), ["OK"])
        try await capture(failure, name: "native-update-incomplete")
        let retry = AppUpdater.failureAlert(detail: "Private package bytes do not match the signed target.", retryable: true)
        XCTAssertEqual(retry.buttons.map(\.title), ["Keep Protection", "Disconnect and Retry"])
        try await capture(retry, name: "native-update-retry")
    }

    private func capture(_ alert: NSAlert, name: String) async throws {
        alert.layout()
        let window = alert.window
        window.appearance = NSAppearance(named: .aqua)
        window.center()
        window.makeKeyAndOrderFront(nil)
        defer { window.orderOut(nil) }
        let view = try XCTUnwrap(window.contentView)
        view.layoutSubtreeIfNeeded()
        window.displayIfNeeded()
        try await Task.sleep(for: .milliseconds(200))
        // cacheDisplay produced only the icon: macOS 26 alerts use compositor
        // layers. Capture this process's actual window, never the desktop or
        // another application's content, and do not request capture privileges.
        let content = try await SCShareableContent.currentProcess
        let target = try XCTUnwrap(content.windows.first { $0.windowID == CGWindowID(window.windowNumber) })
        let filter = SCContentFilter(desktopIndependentWindow: target)
        let configuration = SCStreamConfiguration()
        configuration.width = Int(window.frame.width * 2)
        configuration.height = Int(window.frame.height * 2)
        configuration.scalesToFit = true
        configuration.showsCursor = false
        let image = try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: configuration)
        let bitmap = NSBitmapImageRep(cgImage: image)
        let center = try XCTUnwrap(bitmap.colorAt(x: bitmap.pixelsWide / 2, y: bitmap.pixelsHigh / 2))
        XCTAssertGreaterThan(center.alphaComponent, 0, "Icon-only capture is not visual evidence")
        let bytes = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
        XCTAssertGreaterThan(bytes.count, 5_000)
        let directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("test-results/renders")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        try bytes.write(to: directory.appendingPathComponent(name + ".png"))
        let attachment = XCTAttachment(data: bytes, uniformTypeIdentifier: "public.png")
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
    }

    func testNativeUpdateFailureConformsToLocalizedErrorAndLoginUnavailableCopy() {
        let detail = "Update execution already ran, but the update is still marked pending."
        let error: Error = NativeUpdateDownload.failure(detail)
        let localized = error as? LocalizedError
        XCTAssertEqual(localized?.errorDescription, detail)
        let nsError = error as NSError
        XCTAssertEqual(nsError.domain, "Tono.NativeUpdate")
        XCTAssertEqual(nsError.code, 1)

        let userFacingError: Error = NativeUpdateDownload.userFacing(detail, diagnostic: "raw-diagnostic")
        XCTAssertEqual((userFacingError as? LocalizedError)?.errorDescription, detail)

        XCTAssertEqual(
            LoginView.unavailableStatus(updatePending: true),
            String(localized: "Update not completed")
        )
        XCTAssertEqual(
            LoginView.unavailableStatus(updatePending: false),
            String(localized: "Secure sign-in service is unavailable")
        )
        XCTAssertTrue(
            LoginView.shouldLoadAuthMethods(
                state: .signedOut,
                authMethods: nil,
                user: nil,
                updatePending: false
            )
        )
        XCTAssertFalse(
            LoginView.shouldLoadAuthMethods(
                state: .error("pending update"),
                authMethods: nil,
                user: nil,
                updatePending: false
            )
        )
        XCTAssertFalse(
            LoginView.shouldLoadAuthMethods(
                state: .signedOut,
                authMethods: nil,
                user: nil,
                updatePending: true
            )
        )
    }

    func testRetiringNativeUpdateClearsStuckPendingUpdateLoginError() async throws {
        let armed = KillSwitchService.isArmed
        let pending = RuntimeCleanup.nativeUpdatePending
        let blocksConnect = RuntimeCleanup.nativeUpdateBlocksConnect
        let recovery = RuntimeCleanup.nativeUpdateRecovery
        let didStartCore = AppProfile.defaults.object(forKey: SettingsKey.didStartCore)
        let lastTunEnabled = AppProfile.defaults.object(forKey: SettingsKey.lastTunEnabled)
        let savedRestoreOverride = LoginView.updateRetirementRestoreOverride
        defer {
            KillSwitchService.isArmed = armed
            RuntimeCleanup.nativeUpdatePending = pending
            RuntimeCleanup.nativeUpdateBlocksConnect = blocksConnect
            RuntimeCleanup.nativeUpdateRecovery = recovery
            AppProfile.defaults.set(didStartCore, forKey: SettingsKey.didStartCore)
            AppProfile.defaults.set(lastTunEnabled, forKey: SettingsKey.lastTunEnabled)
            LoginView.updateRetirementRestoreOverride = savedRestoreOverride
        }

        let stagedStatus = self.status(.preparing, execution: "staged")
        let pendingMessage = RuntimeCleanup.pendingUpdateRecoveryMessage(for: stagedStatus)
        XCTAssertTrue(NativeUpdateDownload.isPendingUpdateRecoveryMessage(pendingMessage))
        XCTAssertTrue(NativeUpdateDownload.isPendingUpdateRecoveryMessage(RuntimeCleanup.pendingUpdateRecoveryMessage(for: nil)))
        XCTAssertFalse(NativeUpdateDownload.isPendingUpdateRecoveryMessage("Tono could not reach any of its relays."))

        XCTAssertTrue(
            LoginView.shouldRetryRestoreAfterUpdateRetirement(
                state: .error(pendingMessage),
                authMethods: nil,
                user: nil,
                updatePending: false
            )
        )
        XCTAssertFalse(
            LoginView.shouldRetryRestoreAfterUpdateRetirement(
                state: .error(pendingMessage),
                authMethods: nil,
                user: nil,
                updatePending: true
            )
        )
        XCTAssertFalse(
            LoginView.shouldRetryStalePendingUpdateOnAppear(
                state: .error("Tono could not reach any of its relays."),
                user: nil,
                updatePending: false
            )
        )
        XCTAssertTrue(
            LoginView.shouldRetryStalePendingUpdateOnAppear(
                state: .error(pendingMessage),
                user: nil,
                updatePending: false
            )
        )

        KillSwitchService.isArmed = true
        RuntimeCleanup.nativeUpdatePending = true
        RuntimeCleanup.nativeUpdateBlocksConnect = true
        RuntimeCleanup.nativeUpdateRecovery = .protectedOffline
        RuntimeCleanup.markCoreStarted(tunEnabled: true)

        let app = AppState()
        let session = AccountSession(
            sidecar: TonoSidecarService(),
            descriptorConsumer: { _ in },
            killSwitchDisarmConsumer: {}
        )
        session.state = .error(pendingMessage)

        var restoreCalls = 0
        LoginView.updateRetirementRestoreOverride = {
            restoreCalls += 1
            session.authMethods = TonoAuthMethodsResponse(
                email: TonoAuthMethod(enabled: true, clientId: nil),
                apple: TonoAuthMethod(enabled: false, clientId: nil),
                google: TonoAuthMethod(enabled: false, clientId: nil)
            )
            session.state = .signedOut
        }

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 760, height: 720),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.contentView = NSHostingView(rootView: LoginView(session: session).environment(app))
        window.orderFront(nil)
        defer { window.orderOut(nil) }
        window.contentView?.layoutSubtreeIfNeeded()
        window.displayIfNeeded()
        RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.05))

        var retiredPosted = false
        let token = NotificationCenter.default.addObserver(
            forName: .nativeUpdateRetired,
            object: app,
            queue: .main
        ) { _ in
            retiredPosted = true
        }
        defer { NotificationCenter.default.removeObserver(token) }

        try await app.retireDisconnectedNativeUpdate(nativeUpdate: { operation in
            switch operation {
            case "status":
                return stagedStatus
            case "disconnect":
                return .init(pending: true, receipt: nil, execution: nil, disconnectVerified: true, diagnostic: nil)
            case "retire":
                return .init(pending: false, receipt: nil, execution: nil, disconnectVerified: true, diagnostic: nil)
            default:
                XCTFail("Unexpected update operation: \(operation)")
                throw Failure.preparation
            }
        })

        XCTAssertTrue(retiredPosted)
        XCTAssertFalse(app.nativeUpdatePending)
        XCTAssertFalse(RuntimeCleanup.nativeUpdatePending)
        XCTAssertFalse(RuntimeCleanup.nativeUpdateBlocksConnect)

        let deadline = Date().addingTimeInterval(1.0)
        while (restoreCalls == 0 || session.state != .signedOut) && Date() < deadline {
            RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.02))
            await Task.yield()
        }

        XCTAssertEqual(restoreCalls, 1)
        XCTAssertEqual(session.state, .signedOut)
        XCTAssertNotNil(session.authMethods)
    }

    func testDisconnectPendingNativeUpdateDelaysRetiredNotificationUntilDisconnectSequenceCompletes() async throws {
        let armed = KillSwitchService.isArmed
        let pending = RuntimeCleanup.nativeUpdatePending
        let blocksConnect = RuntimeCleanup.nativeUpdateBlocksConnect
        let strictIntent = AppProfile.defaults.object(forKey: "strictRoutingSessionIntent")
        let didStartCore = AppProfile.defaults.object(forKey: SettingsKey.didStartCore)
        let lastTunEnabled = AppProfile.defaults.object(forKey: SettingsKey.lastTunEnabled)
        defer {
            KillSwitchService.isArmed = armed
            RuntimeCleanup.nativeUpdatePending = pending
            RuntimeCleanup.nativeUpdateBlocksConnect = blocksConnect
            AppProfile.defaults.set(strictIntent, forKey: "strictRoutingSessionIntent")
            AppProfile.defaults.set(didStartCore, forKey: SettingsKey.didStartCore)
            AppProfile.defaults.set(lastTunEnabled, forKey: SettingsKey.lastTunEnabled)
        }
        AppProfile.defaults.removeObject(forKey: "strictRoutingSessionIntent")
        KillSwitchService.isArmed = true
        RuntimeCleanup.nativeUpdatePending = true
        RuntimeCleanup.nativeUpdateBlocksConnect = true

        let app = AppState()
        app.nativeUpdateDisconnect = { throw Failure.lostAcknowledgement }
        app.nativeUpdateStatus = {
            .init(pending: false, receipt: nil, execution: nil, disconnectVerified: false, diagnostic: nil)
        }

        let (disarmsStarted, disarmStarted) = AsyncStream<Void>.makeStream()
        let (disarmReplies, replyDisarm) = AsyncStream<Void>.makeStream()
        defer {
            disarmStarted.finish()
            replyDisarm.finish()
        }
        var runtime = NetworkProtectionOperations()
        runtime.repairForRelease = {}
        runtime.stopCore = { _ in true }
        runtime.coreStatus = { (false, true) }
        runtime.restoreDNS = { true }
        runtime.disableSystemProxy = {}
        runtime.restrictToBootstrap = {}
        runtime.disarm = {
            disarmStarted.yield(())
            for await _ in disarmReplies { break }
            KillSwitchService.isArmed = false
        }
        app.networkProtection = runtime

        var retiredPosted = false
        let token = NotificationCenter.default.addObserver(
            forName: .nativeUpdateRetired,
            object: app,
            queue: .main
        ) { _ in
            retiredPosted = true
        }
        defer { NotificationCenter.default.removeObserver(token) }

        app.disconnectPendingNativeUpdate()
        for await _ in disarmsStarted { break }

        XCTAssertNotNil(app.connectionCoordinator.disconnectSequence)
        XCTAssertFalse(app.nativeUpdatePending)
        XCTAssertFalse(RuntimeCleanup.nativeUpdatePending)
        XCTAssertFalse(RuntimeCleanup.nativeUpdateBlocksConnect)
        XCTAssertFalse(
            retiredPosted,
            ".nativeUpdateRetired must not post before disconnectSequence finishes releasing protection"
        )

        replyDisarm.yield(())
        await app.nativeUpdateDisconnectTask?.value

        XCTAssertTrue(retiredPosted)
        XCTAssertFalse(KillSwitchService.isArmed)
    }

    func testStrictRetireDisconnectedNativeUpdateRunsStrictReleaseBeforeDisconnectAndRetire() async throws {
        let armed = KillSwitchService.isArmed
        let pending = RuntimeCleanup.nativeUpdatePending
        let blocksConnect = RuntimeCleanup.nativeUpdateBlocksConnect
        let recovery = RuntimeCleanup.nativeUpdateRecovery
        let strictIntent = AppProfile.defaults.object(forKey: "strictRoutingSessionIntent")
        let routingSession = AppProfile.defaults.object(forKey: SettingsKey.routingSession)
        let didStartCore = AppProfile.defaults.object(forKey: SettingsKey.didStartCore)
        let lastTunEnabled = AppProfile.defaults.object(forKey: SettingsKey.lastTunEnabled)
        defer {
            KillSwitchService.isArmed = armed
            RuntimeCleanup.nativeUpdatePending = pending
            RuntimeCleanup.nativeUpdateBlocksConnect = blocksConnect
            RuntimeCleanup.nativeUpdateRecovery = recovery
            AppProfile.defaults.set(strictIntent, forKey: "strictRoutingSessionIntent")
            AppProfile.defaults.set(routingSession, forKey: SettingsKey.routingSession)
            AppProfile.defaults.set(didStartCore, forKey: SettingsKey.didStartCore)
            AppProfile.defaults.set(lastTunEnabled, forKey: SettingsKey.lastTunEnabled)
        }
        AppProfile.defaults.set(true, forKey: "strictRoutingSessionIntent")
        AppProfile.defaults.set("three-tier", forKey: SettingsKey.routingSession)
        KillSwitchService.isArmed = true
        RuntimeCleanup.nativeUpdatePending = true
        RuntimeCleanup.nativeUpdateBlocksConnect = true
        RuntimeCleanup.nativeUpdateRecovery = .protectedOffline
        RuntimeCleanup.markCoreStarted(tunEnabled: true)

        let app = AppState()
        app.isProtectionBlocked = true
        var calls: [String] = []
        try await app.retireDisconnectedNativeUpdate(
            nativeUpdate: { operation in
                calls.append(operation)
                switch operation {
                case "status":
                    return self.status(.preparing, execution: "staged")
                case "disconnect":
                    return .init(pending: true, receipt: nil, execution: nil, disconnectVerified: true, diagnostic: nil)
                case "retire":
                    return .init(pending: false, receipt: nil, execution: nil, disconnectVerified: true, diagnostic: nil)
                default:
                    XCTFail("Unexpected update operation: \(operation)")
                    throw Failure.preparation
                }
            },
            strictRelease: {
                calls.append("strictRelease")
            }
        )

        XCTAssertEqual(calls, ["status", "strictRelease", "disconnect", "retire"])
        XCTAssertFalse(app.strictRoutingSessionActive)
        XCTAssertFalse(app.isProtectionBlocked)
        XCTAssertFalse(KillSwitchService.isArmed)
        XCTAssertFalse(app.nativeUpdatePending)
    }

    func testStrictReleasePublishesRestoredNetworkEvenIfDisconnectThrows() async {
        let armed = KillSwitchService.isArmed
        let pending = RuntimeCleanup.nativeUpdatePending
        let blocksConnect = RuntimeCleanup.nativeUpdateBlocksConnect
        let recovery = RuntimeCleanup.nativeUpdateRecovery
        let strictIntent = AppProfile.defaults.object(forKey: "strictRoutingSessionIntent")
        let routingSession = AppProfile.defaults.object(forKey: SettingsKey.routingSession)
        defer {
            KillSwitchService.isArmed = armed
            RuntimeCleanup.nativeUpdatePending = pending
            RuntimeCleanup.nativeUpdateBlocksConnect = blocksConnect
            RuntimeCleanup.nativeUpdateRecovery = recovery
            AppProfile.defaults.set(strictIntent, forKey: "strictRoutingSessionIntent")
            AppProfile.defaults.set(routingSession, forKey: SettingsKey.routingSession)
        }
        AppProfile.defaults.set(true, forKey: "strictRoutingSessionIntent")
        AppProfile.defaults.set("three-tier", forKey: SettingsKey.routingSession)
        KillSwitchService.isArmed = true
        RuntimeCleanup.nativeUpdatePending = true
        RuntimeCleanup.nativeUpdateBlocksConnect = true
        RuntimeCleanup.nativeUpdateRecovery = .protectedOffline

        let app = AppState()
        app.isProtectionBlocked = true
        var calls: [String] = []
        do {
            try await app.retireDisconnectedNativeUpdate(
                nativeUpdate: { operation in
                    calls.append(operation)
                    switch operation {
                    case "status":
                        return self.status(.preparing, execution: "staged")
                    case "disconnect":
                        throw Failure.preparation
                    default:
                        throw Failure.preparation
                    }
                },
                strictRelease: {
                    calls.append("strictRelease")
                }
            )
            XCTFail("Expected disconnect failure to propagate")
        } catch {
            // Expected after ReleaseWorker restored the network.
        }

        XCTAssertEqual(calls, ["status", "strictRelease", "disconnect"])
        XCTAssertFalse(app.isProtectionBlocked)
        XCTAssertFalse(KillSwitchService.isArmed)
        XCTAssertFalse(app.strictRoutingSessionActive)
    }
}
