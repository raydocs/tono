import CryptoKit
import Foundation
import XCTest
@testable import Tono

@MainActor
final class AppUpdaterPanelTests: XCTestCase {
    private enum TestFailure: LocalizedError {
        case networkDown
        case retireRejected

        var errorDescription: String? {
            switch self {
            case .networkDown: "The update could not be downloaded.\nPaths: direct:timeout"
            case .retireRejected: "Ordinary internet could not be confirmed."
            }
        }
    }

    private func sampleOffer(version: String = "0.0.89", size: UInt64 = 1_048_576) throws -> NativeUpdateDownload.Offer {
        let components = UpdateContractV1.Components(
            appSha256: String(repeating: "1", count: 64),
            coreSha256: String(repeating: "2", count: 64),
            privilegedSha256: String(repeating: "3", count: 64)
        )
        let manifest = UpdateContractV1.ReleaseManifest(
            appVersion: version,
            buildCommit: String(repeating: "a", count: 40),
            kind: "tonoUpdateManifest",
            protocolVersion: 1,
            releaseId: "macos-\(version)",
            releaseSequence: 90,
            targets: [
                UpdateContractV1.Target(
                    artifactSha256: String(repeating: "4", count: 64),
                    artifactSizeBytes: size,
                    components: components,
                    id: .macosArm64
                ),
                UpdateContractV1.Target(
                    artifactSha256: String(repeating: "5", count: 64),
                    artifactSizeBytes: size,
                    components: components,
                    id: .windowsX86_64
                ),
            ]
        )
        let bytes = try UpdateContractV1.canonical(manifest)
        let hash = SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()
        return NativeUpdateDownload.Offer(
            bytes: bytes,
            signature: Data("sig".utf8),
            manifest: manifest,
            directory: URL(string: "https://releases.afk.ccwu.cc/desktop/v1/\(hash)/")!
        )
    }

    func testIdleAndDisabledStatesKeepBannerHidden() {
        let disabled = AppUpdater(enabled: false)
        XCTAssertEqual(disabled.phase, .idle)
        XCTAssertFalse(disabled.canCheckForUpdates)
        XCTAssertFalse(disabled.isPanelPresented)
        XCTAssertFalse(disabled.showsBanner)
        XCTAssertNil(disabled.downloadFraction)

        disabled.presentPanel()
        disabled.openOrCheckForUpdates()
        XCTAssertFalse(disabled.isPanelPresented)
        XCTAssertFalse(disabled.showsBanner)

        let enabled = AppUpdater(enabled: true)
        XCTAssertEqual(enabled.phase, .idle)
        XCTAssertTrue(enabled.canCheckForUpdates)
        XCTAssertFalse(enabled.isPanelPresented)
        XCTAssertFalse(enabled.showsBanner)
        XCTAssertNil(enabled.downloadFraction)
    }

    func testDismissingPanelAfterOfferKeepsShowsBannerTrueAndCachesOffer() async throws {
        let offer = try sampleOffer(version: "0.0.89", size: 2_097_152)
        var discoverCalls = 0
        var ops = AppUpdater.Operations.live
        ops.pendingUpdate = { nil }
        ops.discover = {
            discoverCalls += 1
            return offer
        }
        ops.verifyOffer = { _, _ in true }

        let updater = AppUpdater(enabled: true, currentVersionProvider: { "0.0.88" }, operations: ops)
        let app = AppState()
        updater.attach(appState: app)
        defer { updater.cancelAutomaticCheck() }

        updater.openOrCheckForUpdates()
        XCTAssertTrue(updater.isPanelPresented)
        XCTAssertEqual(updater.phase, .checking)

        await updater.currentCheckTask?.value

        XCTAssertEqual(discoverCalls, 1)
        XCTAssertEqual(updater.phase, .available(version: "0.0.89", packageSize: 2_097_152))
        XCTAssertTrue(updater.showsBanner)

        updater.dismissPanel()
        XCTAssertFalse(updater.isPanelPresented)
        XCTAssertTrue(updater.showsBanner)
        XCTAssertEqual(updater.phase, .available(version: "0.0.89", packageSize: 2_097_152))

        // Re-opening displays the cached offer without hitting discovery again.
        updater.openOrCheckForUpdates()
        XCTAssertTrue(updater.isPanelPresented)
        XCTAssertEqual(discoverCalls, 1)
    }

    func testDownloadFractionClamping() {
        XCTAssertNil(AppUpdater.downloadFraction(for: .idle))
        XCTAssertNil(AppUpdater.downloadFraction(for: .checking))
        XCTAssertNil(AppUpdater.downloadFraction(for: .upToDate))
        XCTAssertNil(AppUpdater.downloadFraction(for: .available(version: "0.0.89", packageSize: 100)))
        XCTAssertNil(AppUpdater.downloadFraction(for: .preparing(version: "0.0.89")))
        XCTAssertNil(AppUpdater.downloadFraction(for: .installing(version: "0.0.89")))
        XCTAssertNil(AppUpdater.downloadFraction(for: .failed(version: nil, message: "err", detail: nil, retryable: false)))
        XCTAssertNil(AppUpdater.downloadFraction(for: .downloading(version: "0.0.89", received: 50, total: 0)))
        XCTAssertNil(AppUpdater.downloadFraction(for: .downloading(version: "0.0.89", received: 50, total: -10)))

        XCTAssertEqual(AppUpdater.downloadFraction(for: .downloading(version: "0.0.89", received: -25, total: 100)), 0.0)
        XCTAssertEqual(AppUpdater.downloadFraction(for: .downloading(version: "0.0.89", received: 50, total: 100)), 0.5)
        XCTAssertEqual(AppUpdater.downloadFraction(for: .downloading(version: "0.0.89", received: 100, total: 100)), 1.0)
        XCTAssertEqual(AppUpdater.downloadFraction(for: .downloading(version: "0.0.89", received: 250, total: 100)), 1.0)
    }

    func testCancelDownloadReturnsToAvailableAndCleansTempFiles() async throws {
        let offer = try sampleOffer(version: "0.0.89", size: 1_048_576)
        let tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-updater-cancel-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let packageFile = tempDir.appendingPathComponent("package.zip")
        try Data("partial".utf8).write(to: packageFile)

        var installCalled = false
        var downloadStarted = false
        var ops = AppUpdater.Operations.live
        ops.pendingUpdate = { nil }
        ops.discover = { offer }
        ops.verifyOffer = { _, _ in true }
        ops.downloadPackage = { _, onProgress in
            downloadStarted = true
            onProgress(262_144, 1_048_576)
            while !Task.isCancelled {
                try await Task.sleep(for: .milliseconds(20))
            }
            throw CancellationError()
        }
        ops.installUpdate = { _, _, _, _ in
            installCalled = true
        }

        let updater = AppUpdater(enabled: true, operations: ops)
        let app = AppState()
        updater.attach(appState: app)
        defer { updater.cancelAutomaticCheck() }

        updater.openOrCheckForUpdates()
        XCTAssertEqual(updater.phase, .checking)
        await updater.currentCheckTask?.value

        updater.installAvailableUpdate()
        let downloadDeadline = Date().addingTimeInterval(2.0)
        while (!downloadStarted || updater.downloadFraction == nil || updater.downloadFraction == 0)
            && Date() < downloadDeadline {
            try? await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertEqual(updater.downloadFraction, 0.25)

        let installTask = updater.currentInstallTask
        updater.cancelDownload()
        await installTask?.value
        XCTAssertEqual(updater.phase, .available(version: "0.0.89", packageSize: 1_048_576))
        XCTAssertTrue(updater.showsBanner)
        XCTAssertFalse(installCalled)
    }

    func testRetryablePendingFailureAndDisconnectRetryFlow() async throws {
        let staged = HelperManager.UpdateStatus(
            pending: true,
            receipt: UpdateContractV1.Receipt(
                attemptId: String(repeating: "a", count: 64),
                blockedReason: nil,
                createdAtUnix: 100,
                expiresAtUnix: 200,
                initiatingGeneration: 1,
                installedLocationSha256: String(repeating: "b", count: 64),
                kind: "tonoUpdateReceipt",
                manifestSha256: String(repeating: "c", count: 64),
                owner: "fixture",
                phase: .preparing,
                protocolVersion: 1,
                requiredRecovery: .protectedOffline,
                successorGeneration: nil,
                targetId: .macosArm64,
                updatedAtUnix: 100
            ),
            execution: "staged",
            disconnectVerified: false,
            diagnostic: "helper-pending-diagnostic"
        )
        var isPending = true
        var retireCalls = 0

        var ops = AppUpdater.Operations.live
        ops.pendingUpdate = { isPending ? staged : nil }
        ops.discover = { nil }
        ops.retireDisconnected = { _ in
            retireCalls += 1
            isPending = false
        }

        let updater = AppUpdater(enabled: true, operations: ops)
        let app = AppState()
        updater.attach(appState: app)
        defer { updater.cancelAutomaticCheck() }

        updater.openOrCheckForUpdates()
        XCTAssertEqual(updater.phase, .checking)
        await updater.currentCheckTask?.value

        XCTAssertEqual(
            updater.phase,
            .failed(
                version: nil,
                message: NativeUpdateDownload.Copy.pendingUnfinished,
                detail: "helper-pending-diagnostic",
                retryable: true
            )
        )
        XCTAssertTrue(updater.showsBanner)

        updater.retryAfterDisconnect()
        XCTAssertEqual(updater.phase, .checking)
        await updater.currentCheckTask?.value

        XCTAssertEqual(retireCalls, 1)
        XCTAssertEqual(updater.phase, .upToDate)
        XCTAssertFalse(updater.showsBanner)
    }

    func testDownloadFailureIsNonRetryableAndInstallHandoffTerminates() async throws {
        let offer = try sampleOffer(version: "0.0.89", size: 512)
        var shouldFailDownload = true
        var terminated = false
        var installedVersionBytes: Data?

        let tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-updater-install-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let packageFile = tempDir.appendingPathComponent("package.zip")
        try Data("zip-bytes".utf8).write(to: packageFile)

        var ops = AppUpdater.Operations.live
        ops.pendingUpdate = { nil }
        ops.discover = { offer }
        ops.verifyOffer = { _, _ in true }
        ops.downloadPackage = { _, onProgress in
            if shouldFailDownload {
                throw TestFailure.networkDown
            }
            onProgress(512, 512)
            return packageFile
        }
        ops.installUpdate = { _, manifest, _, _ in
            installedVersionBytes = manifest
        }
        ops.terminateForUpdate = { _ in
            terminated = true
        }

        let updater = AppUpdater(enabled: true, operations: ops)
        let app = AppState()
        updater.attach(appState: app)
        defer { updater.cancelAutomaticCheck() }

        updater.openOrCheckForUpdates()
        XCTAssertEqual(updater.phase, .checking)
        await updater.currentCheckTask?.value

        updater.installAvailableUpdate()
        await updater.currentInstallTask?.value

        XCTAssertEqual(
            updater.phase,
            .failed(
                version: "0.0.89",
                message: "The update could not be downloaded.",
                detail: "Paths: direct:timeout",
                retryable: false
            )
        )
        XCTAssertTrue(updater.hasCachedOffer)

        shouldFailDownload = false
        updater.installAvailableUpdate()
        await updater.currentInstallTask?.value

        XCTAssertTrue(terminated)
        XCTAssertEqual(installedVersionBytes, offer.bytes)
        XCTAssertEqual(updater.phase, .installing(version: "0.0.89"))
        XCTAssertFalse(FileManager.default.fileExists(atPath: tempDir.path))
    }

    func testWindowCommandSuppressionRespectsTextEditingAndSheets() {
        XCTAssertFalse(
            TonoApp.shouldSuppressWindowCommand(
                updatePanelPresented: false,
                isTextEditing: false,
                hasActiveModalOrSheet: false
            )
        )
        XCTAssertTrue(
            TonoApp.shouldSuppressWindowCommand(
                updatePanelPresented: true,
                isTextEditing: false,
                hasActiveModalOrSheet: false
            )
        )
        XCTAssertTrue(
            TonoApp.shouldSuppressWindowCommand(
                updatePanelPresented: false,
                isTextEditing: true,
                hasActiveModalOrSheet: false
            )
        )
        XCTAssertTrue(
            TonoApp.shouldSuppressWindowCommand(
                updatePanelPresented: false,
                isTextEditing: false,
                hasActiveModalOrSheet: true
            )
        )
    }

    func testPackageResponseSinkThrottlesProgressTo64KBAndFinalByte() throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-sink-progress-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let fileURL = dir.appendingPathComponent("package.zip")
        XCTAssertTrue(FileManager.default.createFile(atPath: fileURL.path, contents: nil))
        let handle = try FileHandle(forWritingTo: fileURL)
        defer { try? handle.close() }

        let totalSize: Int64 = 150_000
        let lock = NSLock()
        var updates: [(Int64, Int64)] = []
        let sink = PackageResponseSink(size: totalSize, file: handle, destination: fileURL) { received, total in
            lock.lock()
            updates.append((received, total))
            lock.unlock()
        }

        let head = Data("HTTP/1.1 200 OK\r\nContent-Length: \(totalSize)\r\n\r\n".utf8)
        XCTAssertFalse(try sink.receive(head))
        XCTAssertFalse(try sink.receive(Data(repeating: 1, count: 32_768)))
        XCTAssertTrue(updates.isEmpty, "sub-64KB increment must be throttled")

        XCTAssertFalse(try sink.receive(Data(repeating: 2, count: 32_768)))
        XCTAssertEqual(updates.count, 1)
        XCTAssertEqual(updates.last?.0, 65_536)
        XCTAssertEqual(updates.last?.1, totalSize)

        XCTAssertFalse(try sink.receive(Data(repeating: 3, count: 40_000)))
        XCTAssertEqual(updates.count, 1, "increment below 64KB must stay throttled")

        XCTAssertTrue(try sink.receive(Data(repeating: 4, count: Int(totalSize - 105_536))))
        XCTAssertEqual(updates.count, 2)
        XCTAssertEqual(updates.last?.0, totalSize)
        XCTAssertEqual(updates.last?.1, totalSize)
    }

    func testDiscoveryPendingReceiptDoesNotSetNativeUpdatePending() async {
        let pendingStatus = HelperManager.UpdateStatus(
            pending: true,
            receipt: UpdateContractV1.Receipt(
                attemptId: String(repeating: "a", count: 64),
                blockedReason: nil,
                createdAtUnix: 100,
                expiresAtUnix: 200,
                initiatingGeneration: 1,
                installedLocationSha256: String(repeating: "b", count: 64),
                kind: "tonoUpdateReceipt",
                manifestSha256: String(repeating: "c", count: 64),
                owner: "fixture",
                phase: .installedIdentityVerified,
                protocolVersion: 1,
                requiredRecovery: .connected,
                successorGeneration: 2,
                targetId: .macosArm64,
                updatedAtUnix: 100
            ),
            execution: "consumed",
            disconnectVerified: false,
            diagnostic: nil
        )
        var ops = AppUpdater.Operations.live
        ops.pendingUpdate = { pendingStatus }
        ops.discover = { nil }

        let updater = AppUpdater(enabled: true, operations: ops)
        let app = AppState()
        app.nativeUpdatePending = false
        updater.attach(appState: app)
        defer { updater.cancelAutomaticCheck() }

        updater.openOrCheckForUpdates()
        await updater.currentCheckTask?.value

        XCTAssertFalse(app.nativeUpdatePending)
        XCTAssertTrue(app.updateIncomplete)
    }

    func testCancelledDownloadDoesNotOverwriteNewerDownloadPhase() async throws {
        let offer = try sampleOffer(version: "0.0.89", size: 512)
        let tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-updater-race-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let packageFile = tempDir.appendingPathComponent("package.zip")
        try Data("zip-bytes".utf8).write(to: packageFile)

        var call = 0
        var firstContinuation: CheckedContinuation<URL, Error>?
        var secondContinuation: CheckedContinuation<URL, Error>?
        let firstEntered = expectation(description: "first download entered")
        let secondEntered = expectation(description: "second download entered")

        var ops = AppUpdater.Operations.live
        ops.pendingUpdate = { nil }
        ops.discover = { offer }
        ops.verifyOffer = { _, _ in true }
        ops.downloadPackage = { _, onProgress in
            call += 1
            let current = call
            return try await withCheckedThrowingContinuation { cont in
                if current == 1 {
                    firstContinuation = cont
                    firstEntered.fulfill()
                } else {
                    onProgress(128, 512)
                    secondContinuation = cont
                    secondEntered.fulfill()
                }
            }
        }
        ops.installUpdate = { _, _, _, _ in }
        ops.terminateForUpdate = { _ in }

        let updater = AppUpdater(enabled: true, operations: ops)
        let app = AppState()
        updater.attach(appState: app)
        defer { updater.cancelAutomaticCheck() }

        updater.openOrCheckForUpdates()
        await updater.currentCheckTask?.value

        updater.installAvailableUpdate()
        let firstTask = updater.currentInstallTask
        await fulfillment(of: [firstEntered], timeout: 2)

        updater.cancelDownload()
        updater.installAvailableUpdate()
        let secondTask = updater.currentInstallTask
        await fulfillment(of: [secondEntered], timeout: 2)

        firstContinuation?.resume(throwing: CancellationError())
        firstContinuation = nil
        await firstTask?.value

        XCTAssertEqual(updater.phase, .downloading(version: "0.0.89", received: 128, total: 512))

        secondContinuation?.resume(returning: packageFile)
        secondContinuation = nil
        await secondTask?.value
    }

    func testBackgroundCheckPreservesOpenUpToDateSheetAndActiveDownload() async throws {
        var failDiscover = true
        var backgroundEntered = false
        var backgroundContinuation: CheckedContinuation<NativeUpdateDownload.Offer?, Error>?
        var ops = AppUpdater.Operations.live
        ops.pendingUpdate = { nil }
        ops.discover = {
            if failDiscover {
                throw TestFailure.networkDown
            }
            backgroundEntered = true
            return try await withCheckedThrowingContinuation { cont in
                backgroundContinuation = cont
            }
        }
        ops.verifyOffer = { _, _ in true }

        let updater = AppUpdater(enabled: true, operations: ops)
        let app = AppState()
        updater.attach(appState: app)
        defer { updater.cancelAutomaticCheck() }

        // User checked once -> panel open on .failed (non-retryable); failing background check must not stick on .idle spinner.
        updater.openOrCheckForUpdates()
        await updater.currentCheckTask?.value
        if case .failed = updater.phase { } else {
            XCTFail("Expected .failed phase after failed user check, got \(updater.phase)")
        }

        await updater.runBackgroundCheckIfIdle()
        if case .failed = updater.phase { } else {
            XCTFail("Background check failure must not reset open sheet to .idle spinner, got \(updater.phase)")
        }

        // Now cached offer enters .downloading; an overlapping background check must not overwrite .downloading.
        let offer = try sampleOffer(version: "0.0.89", size: 512)
        failDiscover = false
        var dlContinuation: CheckedContinuation<URL, Error>?
        let dlEntered = expectation(description: "download started")
        var ops2 = AppUpdater.Operations.live
        ops2.pendingUpdate = { nil }
        ops2.discover = { offer }
        ops2.verifyOffer = { _, _ in true }
        ops2.downloadPackage = { _, _ in
            try await withCheckedThrowingContinuation { cont in
                dlContinuation = cont
                dlEntered.fulfill()
            }
        }
        let updater2 = AppUpdater(enabled: true, operations: ops2)
        updater2.attach(appState: app)
        defer { updater2.cancelAutomaticCheck() }
        updater2.openOrCheckForUpdates()
        await updater2.currentCheckTask?.value
        updater2.installAvailableUpdate()
        await fulfillment(of: [dlEntered], timeout: 2)
        await updater2.runBackgroundCheckIfIdle()
        XCTAssertFalse(backgroundEntered)
        XCTAssertEqual(updater2.phase, .downloading(version: "0.0.89", received: 0, total: 512))
        dlContinuation?.resume(throwing: CancellationError())
        await updater2.currentInstallTask?.value
        backgroundContinuation?.resume(returning: nil)
    }
}
