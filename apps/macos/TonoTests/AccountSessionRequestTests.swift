import XCTest
import Network
import Security
@testable import Tono

nonisolated private final class RefuseOneTokenWrite: @unchecked Sendable {
    private let lock = NSLock()
    private let token: Data
    private var refused = false

    init(_ token: String) { self.token = Data(token.utf8) }

    func update(_ query: CFDictionary, _ attributes: CFDictionary) -> OSStatus {
        lock.lock()
        let value = (attributes as NSDictionary)[kSecValueData as String] as? Data
        if value == token, !refused {
            refused = true
            lock.unlock()
            return errSecInteractionNotAllowed
        }
        lock.unlock()
        return SecItemUpdate(query, attributes)
    }
}

/// No sockets: responses are released explicitly by the test.
nonisolated private final class HeldAccountProtocol: URLProtocol, @unchecked Sendable {
    final class Registry: @unchecked Sendable {
        let lock = NSLock()
        var handlers: [String: @Sendable (HeldAccountProtocol) -> Void] = [:]
    }
    static let registry = Registry()
    static func install(_ host: String, handler: @escaping @Sendable (HeldAccountProtocol) -> Void) {
        registry.lock.lock(); defer { registry.lock.unlock() }
        registry.handlers[host] = handler
    }
    static func remove(_ host: String) {
        registry.lock.lock(); defer { registry.lock.unlock() }
        registry.handlers[host] = nil
    }
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() {
        Self.registry.lock.lock()
        let handler = Self.registry.handlers[request.url?.host ?? ""]
        Self.registry.lock.unlock()
        guard let handler else {
            client?.urlProtocol(self, didFailWithError: URLError(.unsupportedURL))
            return
        }
        handler(self)
    }
    override func stopLoading() {}
    func respond(status: Int, body: String, headers: [String: String] = [:]) {
        let fields = ["Content-Type": "application/json"].merging(headers) { _, new in new }
        let response = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: "HTTP/1.1", headerFields: fields)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }
}

/// Lets a fixture's recovery-record writer fail only after the account is set up.
private final class RecordSwitch: @unchecked Sendable {
    private let lock = NSLock()
    private var on = false
    var isOn: Bool { lock.lock(); defer { lock.unlock() }; return on }
    func turnOn() { lock.lock(); on = true; lock.unlock() }
}

/// A TLS-ready transport that sends the request but holds the response. All
/// deadlines and callbacks run on the transport queue under explicit test control.
nonisolated private final class ManualPinnedTransport: @unchecked Sendable {
    private let lock = NSLock()
    private var instant: TimeInterval = 0
    private var timers: [(TimeInterval, DispatchQueue, @Sendable () -> Void)] = []
    private var queue: DispatchQueue?
    private var receivers: [(DispatchQueue, @Sendable (Data?, Bool, NWError?) -> Void)] = []
    private var state: (@Sendable (NWConnection.State) -> Void)?
    private var cancellations = 0
    private var sends = 0
    private var starts = 0
    private let connectsOnAttempt: Int
    let attempts: AsyncStream<Void>
    private let attemptSignal: AsyncStream<Void>.Continuation
    let waiting = XCTestExpectation(description: "TLS ready, request sent, response held")
    let scheduled = XCTestExpectation(description: "whole-exchange deadline installed")

    init(connectsOnAttempt: Int = 1) {
        self.connectsOnAttempt = connectsOnAttempt
        let stream = AsyncStream<Void>.makeStream()
        attempts = stream.stream
        attemptSignal = stream.continuation
        waiting.assertForOverFulfill = false
        scheduled.assertForOverFulfill = false
    }

    var cancelCount: Int { lock.lock(); defer { lock.unlock() }; return cancellations }
    var sendCount: Int { lock.lock(); defer { lock.unlock() }; return sends }
    var runtime: PinnedExchangeRuntime {
        PinnedExchangeRuntime(
            now: { [self] in lock.lock(); defer { lock.unlock() }; return instant },
            schedule: { [self] queue, delay, action in
                lock.lock()
                timers.append((instant + delay, queue, action))
                lock.unlock()
                if delay == PinnedControlPlaneExchange.exchangeBudget {
                    scheduled.fulfill()
                    attemptSignal.yield(())
                }
            },
            transport: { [self] _, _ in
                PinnedExchangeTransport(
                    start: { [self] queue, state in
                        lock.lock()
                        self.queue = queue; self.state = state; starts += 1
                        let connects = starts >= connectsOnAttempt
                        lock.unlock()
                        if connects { queue.async { state(.ready) } }
                    },
                    send: { [self] _, completion in
                        lock.lock(); sends += 1; lock.unlock()
                        completion(nil)
                    },
                    receive: { [self] receiver in
                        lock.lock()
                        if let queue { receivers.append((queue, receiver)) }
                        lock.unlock()
                        waiting.fulfill()
                    },
                    cancel: { [self] in lock.lock(); cancellations += 1; lock.unlock() }
                )
            }
        )
    }

    func advance(to instant: TimeInterval) {
        lock.lock()
        self.instant = instant
        let due = timers.filter { $0.0 <= instant }.sorted { $0.0 < $1.0 }
        timers.removeAll { $0.0 <= instant }
        lock.unlock()
        for (_, queue, action) in due { queue.sync(execute: action) }
    }

    func flush() {
        lock.lock(); let queue = queue; lock.unlock()
        queue?.sync {}
    }

    func respond(_ response: String, end: Bool, read: Int? = nil) {
        lock.lock()
        let receiver = read.map { receivers[$0] } ?? receivers.last
        lock.unlock()
        if let (queue, receive) = receiver { queue.sync { receive(Data(response.utf8), end, nil) } }
    }

    func lateReady() {
        lock.lock(); let queue = queue; let state = state; lock.unlock()
        queue?.sync { state?(.ready) }
    }
}

@MainActor
final class AccountSessionRequestTests: XCTestCase {
    private func fixture(
        descriptorConsumer: @escaping @MainActor (TonoTransportDescriptor?) async -> Void = { _ in },
        catalogConsumer: @escaping @MainActor (TonoExitCatalogResponse) async throws -> Void = { _ in },
        trafficPolicyConsumer: @escaping @MainActor (TonoTrafficPolicyResponse) async throws -> Int = { $0.revision },
        cloudFallbackConsumer: @escaping @MainActor (Bool) throws -> Void = { _ in },
        killSwitchDisarmConsumer: @escaping @MainActor () async -> Void = {},
        protectionBlockedConsumer: @escaping @MainActor () -> Bool = { false },
        routeSplitConsumer: @escaping @MainActor () -> AppTrafficLedger.RouteSplit = { .init() },
        offlineGate: OfflineGrantGate? = nil,
        installedCatalogConsumer: @escaping @MainActor () -> InstalledCatalogDigests? = { nil },
        keychainUpdate: @escaping @Sendable (CFDictionary, CFDictionary) -> OSStatus = { SecItemUpdate($0, $1) },
        keychainDelete: @escaping @Sendable (CFDictionary) -> OSStatus = { SecItemDelete($0) },
        recoveryRecord: @escaping @Sendable (String, URL) throws -> Void = { try RuntimeCleanup.writeSynced($0, to: $1) }
    ) -> (AccountSession, URLSession, String, AsyncStream<HeldAccountProtocol>) {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        let (requests, continuation) = AsyncStream<HeldAccountProtocol>.makeStream()
        HeldAccountProtocol.install(host) { continuation.yield($0) }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        let keychain = KeychainStore(
            service: "app.tono.tests.account-requests.\(host)",
            suppressionDirectory: testSuppressionDirectory(host),
            updateItem: keychainUpdate, deleteItem: keychainDelete,
            writeRecoveryRecord: recoveryRecord
        )
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: keychain, session: transport,
            offlineGate: offlineGate ?? OfflineGrantGate(directory: Self.fixtureGrantDirectory)
        )
        let account = AccountSession(api: api, keychain: keychain, sidecar: TonoSidecarService(), descriptorConsumer: descriptorConsumer, catalogConsumer: catalogConsumer, trafficPolicyConsumer: trafficPolicyConsumer, cloudFallbackConsumer: cloudFallbackConsumer, killSwitchDisarmConsumer: killSwitchDisarmConsumer, protectionBlockedConsumer: protectionBlockedConsumer, routeSplitConsumer: routeSplitConsumer, installedCatalogConsumer: installedCatalogConsumer)
        account.state = .signedOut
        return (account, transport, host, requests)
    }

    /// A refused fixture session revokes its offline grant here, never in this
    /// Mac's own Tono directory.
    private static let fixtureGrantDirectory: URL = AccountSessionRequestTests.offlineGrantDirectory("fixtures")

    private static func offlineGrantDirectory(_ tag: String) -> URL {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-offline-\(tag)-\(UUID().uuidString)", isDirectory: true)
        try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory
    }

    /// What a verified online session for the adopted test account leaves behind.
    private static let adoptedSessionGrant = OfflineGrant(
        accountId: "original",
        tokenSha256: OfflineGrantGate.tokenDigest("test-only-refresh"),
        catalogSha256: "catalog-a",
        routingSha256: "routing-a",
        verifiedAt: 1_000
    )

    /// #587: another app's system proxy / PAC must not carry account calls.
    /// PF blocks that proxy's upstream in Protected Offline, and Windows
    /// already uses no_proxy for the control plane.
    func testControlPlaneSessionIgnoresTheSystemProxy() throws {
        let proxies = try XCTUnwrap(
            TonoAPIClient.controlPlaneSessionConfiguration().connectionProxyDictionary,
            "nil inherits the system proxy settings"
        )
        XCTAssertTrue(proxies.isEmpty)
    }

    /// #584: the system resolver goes first, and a failure there at connect
    /// hands the request to the pinned addresses, which receive it exactly
    /// once. A sign-in POST: it may move on only because nothing was sent.
    func testASystemResolverThatFailsAtConnectHandsTheRequestToThePinnedAddressesOnce() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        let systemRequests = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            systemRequests.record()
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        let pinnedAttempts = PathCallCounter()
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                pinnedAttempts.record()
                return ControlPlaneAnswer(
                    status: 202,
                    body: Data(#"{"challengeId":"c-584","expiresIn":600,"message":"sent"}"#.utf8),
                    bodyFailure: nil
                )
            }
        )

        var challengeId: String?
        do {
            challengeId = try await api.startEmailSignIn(TonoEmailStartRequest(
                email: "fallback@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
            )).challengeId
        } catch {
            challengeId = nil
        }

        XCTAssertEqual(challengeId, "c-584", "the pinned addresses answer the sign-in")
        XCTAssertEqual(systemRequests.count, 1, "the system resolver is tried first, once")
        XCTAssertEqual(pinnedAttempts.count, 1, "the pinned addresses receive the request exactly once")
    }

    /// A19: a system resolver that fails before the pinned addresses answer
    /// queues one `controlPlanePathFail` for the customer timeline, as the
    /// Windows client does: the two path labels, the failure class and the
    /// time, and nothing that names the host, the account or an address.
    func testAFailedPathFollowedByTheNextQueuesOneTimelineEventWithNothingIdentifying() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        HeldAccountProtocol.install(host) { request in
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotFindHost))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        let buffer = ConnectionTelemetryBuffer()
        let timeline = ControlPlanePathTimeline(buffer: buffer)
        timeline.admit(true)
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                ControlPlaneAnswer(
                    status: 202,
                    body: Data(#"{"challengeId":"c-a19","expiresIn":600,"message":"sent"}"#.utf8),
                    bodyFailure: nil
                )
            },
            controlPlanePathTimeline: timeline
        )

        let challengeId = try await api.startEmailSignIn(TonoEmailStartRequest(
            email: "timeline@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
        )).challengeId

        XCTAssertEqual(challengeId, "c-a19", "the pinned addresses answer")
        let events = buffer.drain().events
        XCTAssertEqual(events.count, 1, "one failed path, followed by one more")
        let event = try XCTUnwrap(events.first)
        XCTAssertEqual(event.kind, "controlPlanePathFail")
        XCTAssertEqual(event.from, "system_dns")
        XCTAssertEqual(event.to, "pinned")
        XCTAssertEqual(event.reason, "dns")
        let elapsedMs = try XCTUnwrap(event.elapsedMs)
        XCTAssertGreaterThanOrEqual(elapsedMs, 0)
        let encoded = try JSONEncoder().encode(event)
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: encoded) as? [String: Any])
        XCTAssertEqual(Set(object.keys), ["ts", "kind", "from", "to", "reason", "elapsedMs"])
        let text = String(decoding: encoded, as: UTF8.self)
        XCTAssertFalse(text.contains(host), text)
        XCTAssertFalse(text.contains("timeline@example.test"), text)
    }

    /// Decision 086 (H1-F5, Option A): armed without a tunnel, PF admits the
    /// control plane only through the Tono relays, so a request goes to the
    /// relay first and only there: the system resolver and the pinned
    /// Cloudflare addresses are not tried, and no path preference is written.
    func testArmedWithoutATunnelTheRequestGoesToTheRelayOnly() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        let systemRequests = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            systemRequests.record()
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        let key = TonoAPIClient.preferredPathKey(forHost: host)
        defer {
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            AppProfile.defaults.removeObject(forKey: key)
        }
        let pinnedAttempts = PathCallCounter()
        let relayAttempts = PathCallCounter()
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                pinnedAttempts.record()
                throw URLError(.timedOut)
            },
            relayPath: ControlPlanePath(label: "relay") { request, _ in
                relayAttempts.record()
                XCTAssertEqual(request.value(forHTTPHeaderField: TonoAPIClient.pathHeader), "relay")
                return ControlPlaneAnswer(
                    status: 202,
                    body: Data(#"{"challengeId":"c-086","expiresIn":600,"message":"sent"}"#.utf8),
                    bodyFailure: nil
                )
            },
            relayOnly: { true }
        )

        let challengeId = try await api.startEmailSignIn(TonoEmailStartRequest(
            email: "relay-only@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
        )).challengeId

        XCTAssertEqual(challengeId, "c-086")
        XCTAssertEqual(relayAttempts.count, 1, "the relay carries the request")
        XCTAssertEqual(systemRequests.count, 0, "the system resolver path is not tried")
        XCTAssertEqual(pinnedAttempts.count, 0, "the pinned Cloudflare addresses are not tried")
        XCTAssertNil(AppProfile.defaults.object(forKey: key), "no path preference is written")
    }

    /// Decision 091: signed out and disconnected (first sign-in), no tunnel
    /// carries the control plane, so the sign-in goes to the relays only,
    /// read from the production state rather than an injected flag.
    func testUnarmedFirstSignInGoesToTheRelayOnly() async throws {
        let armed = KillSwitchService.isArmed
        defer { KillSwitchService.isArmed = armed }
        KillSwitchService.isArmed = false
        XCTAssertFalse(KillSwitchService.tunnelCarriesControlPlane)

        let host = "\(UUID().uuidString.lowercased()).invalid"
        let systemRequests = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            systemRequests.record()
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer {
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            AppProfile.defaults.removeObject(forKey: TonoAPIClient.preferredPathKey(forHost: host))
        }
        let pinnedAttempts = PathCallCounter()
        let relayAttempts = PathCallCounter()
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                pinnedAttempts.record()
                throw URLError(.timedOut)
            },
            relayPath: ControlPlanePath(label: "relay") { _, _ in
                relayAttempts.record()
                return ControlPlaneAnswer(
                    status: 202,
                    body: Data(#"{"challengeId":"c-091","expiresIn":600,"message":"sent"}"#.utf8),
                    bodyFailure: nil
                )
            },
            relayOnly: { !KillSwitchService.tunnelCarriesControlPlane }
        )

        let challengeId = try await api.startEmailSignIn(TonoEmailStartRequest(
            email: "first-sign-in@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
        )).challengeId

        XCTAssertEqual(challengeId, "c-091")
        XCTAssertEqual(relayAttempts.count, 1, "the relay carries the first sign-in")
        XCTAssertEqual(systemRequests.count, 0, "no Cloudflare attempt through the system resolver")
        XCTAssertEqual(pinnedAttempts.count, 0, "no Cloudflare attempt to the pinned addresses")
    }

    /// Decision 091: the tunnel goes away while a read is on its first path
    /// (a drop, then teardown to bootstrap). The pinned step still ahead would
    /// go out with no tunnel, so it is skipped and the relay answers.
    func testATunnelLostDuringTheWalkSkipsTheDirectStepsStillAhead() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        let tunnelLost = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            tunnelLost.record()
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer {
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            AppProfile.defaults.removeObject(forKey: TonoAPIClient.preferredPathKey(forHost: host))
        }
        let pinnedAttempts = PathCallCounter()
        let relayAttempts = PathCallCounter()
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                pinnedAttempts.record()
                throw URLError(.timedOut)
            },
            relayPath: ControlPlanePath(label: "relay") { _, _ in
                relayAttempts.record()
                return ControlPlaneAnswer(
                    status: 202,
                    body: Data(#"{"challengeId":"c-drop","expiresIn":600,"message":"sent"}"#.utf8),
                    bodyFailure: nil
                )
            },
            // Connected when the walk starts; the system attempt sees the drop.
            relayOnly: { tunnelLost.count > 0 }
        )

        let challengeId = try await api.startEmailSignIn(TonoEmailStartRequest(
            email: "tunnel-drop@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
        )).challengeId

        XCTAssertEqual(challengeId, "c-drop")
        XCTAssertEqual(tunnelLost.count, 1, "the walk started on the tunnel's path")
        XCTAssertEqual(pinnedAttempts.count, 0, "no direct step after the tunnel went away")
        XCTAssertEqual(relayAttempts.count, 1, "the relay carries the request")
    }

    /// Decision 091, Sol review M1: the tunnel goes away after the system
    /// attempt's failure was classified but before the next step starts. The
    /// pinned step is dropped there too, and the relay carries the request.
    func testATunnelLostBetweenStepsSkipsTheNextDirectStep() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        HeldAccountProtocol.install(host) { request in
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer {
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            AppProfile.defaults.removeObject(forKey: TonoAPIClient.preferredPathKey(forHost: host))
        }
        // Read at the walk's start and in the system step's failure handling
        // (tunnel still up), then the tunnel is gone.
        let reads = PathCallCounter()
        let pinnedAttempts = PathCallCounter()
        let relayAttempts = PathCallCounter()
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                pinnedAttempts.record()
                throw URLError(.timedOut)
            },
            relayPath: ControlPlanePath(label: "relay") { _, _ in
                relayAttempts.record()
                return ControlPlaneAnswer(
                    status: 202,
                    body: Data(#"{"challengeId":"c-between","expiresIn":600,"message":"sent"}"#.utf8),
                    bodyFailure: nil
                )
            },
            relayOnly: {
                reads.record()
                return reads.count > 2
            }
        )

        let challengeId = try await api.startEmailSignIn(TonoEmailStartRequest(
            email: "between-steps@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
        )).challengeId

        XCTAssertEqual(challengeId, "c-between")
        XCTAssertEqual(pinnedAttempts.count, 0, "the direct step after the flip does not run")
        XCTAssertEqual(relayAttempts.count, 1)
    }

    /// Decision 091, Sol review F1: a walk that starts on a remembered relay
    /// with the tunnel up, whose relay fails before anything was sent just as
    /// the tunnel goes away, ends with that relay's own error. The direct
    /// steps are dropped, and the retry rule still sees a failure that proves
    /// nothing was sent, so the second walk (relays only) carries the sign-in.
    func testATunnelLostAfterAFailedRememberedRelayRetriesOnTheRelaysAlone() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        let key = TonoAPIClient.preferredPathKey(forHost: host)
        AppProfile.defaults.set(["label": "relay", "at": Date().timeIntervalSince1970], forKey: key)
        let systemRequests = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            systemRequests.record()
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer {
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            AppProfile.defaults.removeObject(forKey: key)
        }
        let tunnelLost = PathCallCounter()
        let pinnedAttempts = PathCallCounter()
        let relayAttempts = PathCallCounter()
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                pinnedAttempts.record()
                throw URLError(.timedOut)
            },
            relayPath: ControlPlanePath(label: "relay") { _, _ in
                relayAttempts.record()
                if relayAttempts.count == 1 {
                    // No relay reached TLS; the tunnel drops at the same time.
                    tunnelLost.record()
                    throw URLError(.cannotConnectToHost)
                }
                return ControlPlaneAnswer(
                    status: 202,
                    body: Data(#"{"challengeId":"c-relay-retry","expiresIn":600,"message":"sent"}"#.utf8),
                    bodyFailure: nil
                )
            },
            relayOnly: { tunnelLost.count > 0 }
        )

        let challengeId = try await api.startEmailSignIn(TonoEmailStartRequest(
            email: "relay-retry@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
        )).challengeId

        XCTAssertEqual(challengeId, "c-relay-retry")
        XCTAssertEqual(relayAttempts.count, 2, "the second walk goes to the relays again")
        XCTAssertEqual(systemRequests.count, 0, "no direct step after the tunnel went away")
        XCTAssertEqual(pinnedAttempts.count, 0, "no direct step after the tunnel went away")
    }

    /// Decision 086, review M1: native update preparation arms without a
    /// tunnel inside the helper, so the app's own record (connected before the
    /// update) is stale. When the update then fails, the app follows the
    /// helper's reported state and the next request goes to the relay only.
    func testAFailedUpdateAfterPreparationSendsTheNextRequestToTheRelayOnly() async throws {
        let armed = KillSwitchService.isArmed
        let tunnelRecord = AppProfile.defaults.object(forKey: "Tono_killSwitchArmedWithTunnel")
        let report = KillSwitchService.statusReport
        defer {
            KillSwitchService.isArmed = armed
            KillSwitchService.statusReport = report
            if let tunnelRecord {
                AppProfile.defaults.set(tunnelRecord, forKey: "Tono_killSwitchArmedWithTunnel")
            } else {
                AppProfile.defaults.removeObject(forKey: "Tono_killSwitchArmedWithTunnel")
            }
        }
        KillSwitchService.isArmed = true
        KillSwitchService.armedWithTunnel = true // connected before the update
        // The helper after Prepare: armed, its saved arm without a tunnel.
        KillSwitchService.statusReport = {
            (armed: true, wanted: true, live: true, healed: false, tunnelArmed: false)
        }
        let app = AppState()
        let missing = FileManager.default.temporaryDirectory.appendingPathComponent("tono-missing-" + UUID().uuidString)
        do {
            try await app.installNativeUpdate(manifest: Data(), signature: Data(), package: missing)
            XCTFail("a missing package must fail the update")
        } catch {}
        XCTAssertTrue(KillSwitchService.isArmedWithoutTunnel, "the helper's state replaces the stale record")

        let host = "\(UUID().uuidString.lowercased()).invalid"
        let systemRequests = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            systemRequests.record()
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer {
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            AppProfile.defaults.removeObject(forKey: TonoAPIClient.preferredPathKey(forHost: host))
        }
        let pinnedAttempts = PathCallCounter()
        let relayAttempts = PathCallCounter()
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                pinnedAttempts.record()
                throw URLError(.timedOut)
            },
            relayPath: ControlPlanePath(label: "relay") { _, _ in
                relayAttempts.record()
                return ControlPlaneAnswer(
                    status: 202,
                    body: Data(#"{"challengeId":"c-update","expiresIn":600,"message":"sent"}"#.utf8),
                    bodyFailure: nil
                )
            },
            relayOnly: { !KillSwitchService.tunnelCarriesControlPlane }
        )
        let challengeId = try await api.startEmailSignIn(TonoEmailStartRequest(
            email: "after-update@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
        )).challengeId

        XCTAssertEqual(challengeId, "c-update")
        XCTAssertEqual(relayAttempts.count, 1)
        XCTAssertEqual(systemRequests.count, 0, "no wait on the system resolver PF blocks")
        XCTAssertEqual(pinnedAttempts.count, 0, "no wait on the pinned Cloudflare addresses PF blocks")
    }

    /// Decision 086: armed without a tunnel with both relays down, there is no
    /// fallback to the system resolver or the pinned Cloudflare addresses, and
    /// the failure names the relays.
    func testArmedWithoutATunnelBothRelaysDownFailsWithoutAnyOtherPath() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        let systemRequests = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            systemRequests.record()
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer {
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            AppProfile.defaults.removeObject(forKey: TonoAPIClient.preferredPathKey(forHost: host))
        }
        let pinnedAttempts = PathCallCounter()
        let relayAttempts = PathCallCounter()
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                pinnedAttempts.record()
                throw URLError(.timedOut)
            },
            relayPath: ControlPlanePath(label: "relay") { _, _ in
                relayAttempts.record()
                // What the relay client reports when neither relay connects.
                throw URLError(.cannotConnectToHost, userInfo: [
                    NSLocalizedDescriptionKey: "relay: 179.253.244.3:2053 refused; 179.255.154.17:2053 refused",
                ])
            },
            relayOnly: { true }
        )

        var message: String?
        do {
            _ = try await api.startEmailSignIn(TonoEmailStartRequest(
                email: "relays-down@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
            ))
            XCTFail("with both relays down the request must fail")
        } catch TonoAPIClient.APIError.unreachable(let unreachable) {
            // MAC-CN-UNREACHABLE-NO-WHERE (#1528): every path failing is `.unreachable`.
            XCTAssertEqual(unreachable.attempts.map(\.path), ["relay"], "only the relays were tried")
            message = unreachable.detail
        } catch {
            XCTFail("unexpected error \(error)")
        }

        XCTAssertGreaterThanOrEqual(relayAttempts.count, 1)
        XCTAssertEqual(systemRequests.count, 0, "no fallback to the system resolver")
        XCTAssertEqual(pinnedAttempts.count, 0, "no fallback to the pinned Cloudflare addresses")
        XCTAssertTrue(message?.contains("relay") == true, "the error names the relays: \(message ?? "nil")")
    }

    /// 2026-11-18: a carrier reset every TLS handshake naming `api.afk.ccwu.cc`.
    /// Only the relay path dials with the entry host; the release host and
    /// every non-production host keep their own name.
    func testTheRelayPathDialsWithTheEntryHostNotTheBlockedAPIHost() throws {
        let api = try XCTUnwrap(URL(string: "https://api.afk.ccwu.cc/api/v1/auth/methods"))
        XCTAssertEqual(ControlPlanePath.relayEndpoints(for: api)?.host, "static.bicon.dev")
        let releases = try XCTUnwrap(URL(string: "https://releases.afk.ccwu.cc/x.zip"))
        XCTAssertEqual(ControlPlanePath.relayEndpoints(for: releases)?.host, "releases.afk.ccwu.cc")
        let debug = try XCTUnwrap(URL(string: "https://example.test/"))
        XCTAssertNil(ControlPlanePath.relayEndpoints(for: debug))
        let message = try XCTUnwrap(PinnedControlPlaneExchange.requestBytes(
            URLRequest(url: api), host: "static.bicon.dev", userAgent: "Tono/0"
        ))
        XCTAssertTrue(String(decoding: message, as: UTF8.self).contains("Host: static.bicon.dev"))
    }

    /// Decision 089: the third relay (Los Angeles, another provider) comes after
    /// the two DMIT relays, and a walk whose first two relays fail still
    /// dials it inside the walk's bounded connect budget. The two closed
    /// loopback ports stand in for the dead DMIT relays; the listener stands
    /// in for the third and only has to see the connection arrive.
    func testTheThirdRelayIsDialedAfterTheFirstTwoFail() async throws {
        let production = try XCTUnwrap(URL(string: "https://api.afk.ccwu.cc"))
        XCTAssertEqual(
            ControlPlanePath.relayEndpoints(for: production)?.endpoints.map(\.description),
            ["179.253.244.3:2053", "179.255.154.17:2053"]
        )
        XCTAssertEqual(PinnedControlPlaneExchange.relayWalkBudget(3), 15, "5 s per relay, 15 s for the walk")

        let parameters = NWParameters.tcp
        parameters.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: .any)
        let listener = try NWListener(using: parameters)
        let queue = DispatchQueue(label: "net.tono.tests.third-relay")
        let ready = expectation(description: "third relay listens")
        let dialed = expectation(description: "third relay is dialed")
        dialed.assertForOverFulfill = false
        listener.stateUpdateHandler = { state in
            if case .ready = state { ready.fulfill() }
        }
        listener.newConnectionHandler = { connection in
            dialed.fulfill()
            connection.cancel()
        }
        defer {
            listener.stateUpdateHandler = nil
            listener.newConnectionHandler = nil
            listener.cancel()
        }
        listener.start(queue: queue)
        await fulfillment(of: [ready], timeout: 3)
        let port = try XCTUnwrap(listener.port?.rawValue)

        let started = Date()
        var detail = ""
        do {
            _ = try await PinnedControlPlaneExchange.send(
                URLRequest(url: production.appendingPathComponent("api/v1/health")),
                label: "relay",
                host: "api.afk.ccwu.cc",
                endpoints: [
                    ControlPlaneEndpoint(address: "127.0.0.1", port: 1),
                    ControlPlaneEndpoint(address: "127.0.0.1", port: 2),
                    ControlPlaneEndpoint(address: "127.0.0.1", port: port),
                ],
                connectBudget: 3,
                userAgent: "Tono/test",
                maximumResponseBytes: 1024
            )
            XCTFail("a listener that closes before TLS cannot answer")
        } catch let error as URLError {
            detail = error.localizedDescription
        }
        await fulfillment(of: [dialed], timeout: 1)
        XCTAssertLessThan(Date().timeIntervalSince(started), 4.5, "the walk stays inside its connect budget")
        let first = try XCTUnwrap(detail.range(of: "127.0.0.1:1 "), detail)
        let second = try XCTUnwrap(detail.range(of: "127.0.0.1:2 "), detail)
        let third = try XCTUnwrap(detail.range(of: "127.0.0.1:\(port) "), detail)
        XCTAssertTrue(first.lowerBound < second.lowerBound && second.lowerBound < third.lowerBound, detail)
    }

    /// Decision 077: when the system resolver and the pinned addresses both
    /// fail before any request byte is sent, the request goes to the Tono
    /// relay outside Cloudflare, exactly once (a sign-in POST), and the relay
    /// that answered goes in front for the next request, so the dead direct
    /// paths are not paid again.
    func testDeadSystemAndPinnedPathsHandTheRequestToTheRelayOnceAndKeepIt() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        let systemRequests = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            systemRequests.record()
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        let pinnedAttempts = PathCallCounter()
        let relayAttempts = PathCallCounter()
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                pinnedAttempts.record()
                // No pin reached TLS: nothing was sent.
                throw URLError(.cannotConnectToHost)
            },
            relayPath: ControlPlanePath(label: "relay") { request, _ in
                relayAttempts.record()
                // Decision 077: the attempt names its path for the control plane.
                XCTAssertEqual(request.value(forHTTPHeaderField: TonoAPIClient.pathHeader), "relay")
                return ControlPlaneAnswer(
                    status: 202,
                    body: Data(#"{"challengeId":"c-077","expiresIn":600,"message":"sent"}"#.utf8),
                    bodyFailure: nil
                )
            }
        )

        var challengeIds: [String] = []
        for _ in 0..<2 {
            do {
                challengeIds.append(try await api.startEmailSignIn(TonoEmailStartRequest(
                    email: "relay@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
                )).challengeId)
            } catch {
                challengeIds.append("error: \(error)")
            }
        }

        XCTAssertEqual(challengeIds, ["c-077", "c-077"], "the relay answers both sign-ins")
        XCTAssertEqual(relayAttempts.count, 2, "the relay receives each request exactly once")
        XCTAssertEqual(systemRequests.count, 1, "the second request goes to the relay first")
        XCTAssertEqual(pinnedAttempts.count, 1, "the dead pins are not paid again once the relay answered")
        AppProfile.defaults.removeObject(forKey: TonoAPIClient.preferredPathKey(forHost: host))
    }

    /// Decision 080: an attempt names the paths its request already lost, so
    /// the control plane can count failures per path; a request that lost
    /// none sends the header empty, which marks this client as reporting. The
    /// first-try request crosses a real URLSession to a loopback listener, so
    /// the empty header is proven on the wire, not only on the URLRequest.
    func testEachAttemptNamesThePathsItsRequestAlreadyLost() async throws {
        let key = TonoAPIClient.preferredPathKey(forHost: "localhost")
        AppProfile.defaults.removeObject(forKey: key)
        defer { AppProfile.defaults.removeObject(forKey: key) }
        let heads = PathHeaderLog()
        let parameters = NWParameters.tcp
        parameters.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: .any)
        let listener = try NWListener(using: parameters)
        let queue = DispatchQueue(label: "net.tono.tests.path-failed")
        let ready = expectation(description: "loopback control plane is ready")
        listener.stateUpdateHandler = { state in
            if case .ready = state { ready.fulfill() }
        }
        listener.newConnectionHandler = { connection in
            connection.start(queue: queue)
            Self.answerSignInStart(on: connection, log: heads)
        }
        defer {
            listener.stateUpdateHandler = nil
            listener.newConnectionHandler = nil
            listener.cancel()
        }
        listener.start(queue: queue)
        await fulfillment(of: [ready], timeout: 3)
        let port = try XCTUnwrap(listener.port)
        let transport = URLSession(configuration: .ephemeral)
        defer { transport.invalidateAndCancel() }
        let pinnedHeaders = PathHeaderLog()
        func client(port: UInt16) -> TonoAPIClient {
            TonoAPIClient(
                // The unqualified localhost name permits this HTTP-only
                // loopback fixture (DEBUG only), as in NativeUpdateDownloadTests.
                baseURL: URL(string: "http://localhost:\(port)")!,
                keychain: testKeychain("localhost-080-\(port)"), session: transport,
                offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
                pinnedPath: ControlPlanePath(label: "pinned") { request, _ in
                    pinnedHeaders.record(
                        "\(request.value(forHTTPHeaderField: TonoAPIClient.pathHeader) ?? "-") "
                            + "lost=\(request.value(forHTTPHeaderField: TonoAPIClient.pathFailedHeader) ?? "absent")"
                    )
                    return ControlPlaneAnswer(
                        status: 202,
                        body: Data(#"{"challengeId":"c-080b","expiresIn":600,"message":"sent"}"#.utf8),
                        bodyFailure: nil
                    )
                }
            )
        }
        let start = TonoEmailStartRequest(
            email: "lost-paths@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
        )

        // The system resolver answers the first try: nothing was lost.
        let answered = try await client(port: port.rawValue).startEmailSignIn(start).challengeId
        // Nothing listens on loopback port 1: the system resolver is refused
        // before any byte is sent, and the pinned addresses carry the request.
        let fellBack = try await client(port: 1).startEmailSignIn(start).challengeId

        XCTAssertEqual([answered, fellBack], ["c-080a", "c-080b"])
        XCTAssertEqual(
            heads.entries, ["system_dns lost="],
            "a first-try success sends the header, present and empty, on the wire"
        )
        XCTAssertEqual(
            pinnedHeaders.entries, ["pinned lost=system_dns"],
            "the request that lost the system resolver names it"
        )
    }

    /// Reads one request to the end of its body and records its
    /// `X-Tono-Path` and `X-Tono-Path-Failed` values as the wire carried
    /// them, then answers a sign-in start.
    private nonisolated static func answerSignInStart(
        on connection: NWConnection, log: PathHeaderLog, received: Data = Data()
    ) {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 4_096) { data, _, complete, error in
            guard error == nil, let data, !data.isEmpty, received.count + data.count <= 16_384 else {
                connection.cancel()
                return
            }
            var request = received
            request.append(data)
            guard let end = request.range(of: Data("\r\n\r\n".utf8)) else {
                if complete { connection.cancel() } else { answerSignInStart(on: connection, log: log, received: request) }
                return
            }
            let lines = String(decoding: request[..<end.lowerBound], as: UTF8.self)
                .components(separatedBy: "\r\n")
            func header(_ name: String) -> String? {
                for line in lines {
                    guard let colon = line.firstIndex(of: ":"),
                          line[..<colon].lowercased() == name else { continue }
                    return line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces)
                }
                return nil
            }
            let length = header("content-length").flatMap(Int.init) ?? 0
            guard request.count - end.upperBound >= length else {
                if complete { connection.cancel() } else { answerSignInStart(on: connection, log: log, received: request) }
                return
            }
            log.record("\(header("x-tono-path") ?? "-") lost=\(header("x-tono-path-failed") ?? "absent")")
            let body = #"{"challengeId":"c-080a","expiresIn":600,"message":"sent"}"#
            let response = "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\n"
                + "Content-Length: \(body.utf8.count)\r\nConnection: close\r\n\r\n\(body)"
            connection.send(content: Data(response.utf8), isComplete: true, completion: .contentProcessed { _ in
                connection.cancel()
            })
        }
    }

    /// Decision 077: the path that answered is remembered in the app profile,
    /// so a new client for the same host (the next launch) tries it first and
    /// does not pay the dead paths again before its first request.
    func testARememberedPathIsTriedFirstByANewClientForTheSameHost() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        let key = TonoAPIClient.preferredPathKey(forHost: host)
        defer { AppProfile.defaults.removeObject(forKey: key) }
        AppProfile.defaults.set(["label": "relay", "at": Date().timeIntervalSince1970], forKey: key)
        let systemRequests = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            systemRequests.record()
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        let pinnedAttempts = PathCallCounter()
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                pinnedAttempts.record()
                throw URLError(.cannotConnectToHost)
            },
            relayPath: ControlPlanePath(label: "relay") { _, _ in
                ControlPlaneAnswer(
                    status: 202,
                    body: Data(#"{"challengeId":"c-077b","expiresIn":600,"message":"sent"}"#.utf8),
                    bodyFailure: nil
                )
            }
        )

        let challengeId = try await api.startEmailSignIn(TonoEmailStartRequest(
            email: "remembered@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
        )).challengeId

        XCTAssertEqual(challengeId, "c-077b")
        XCTAssertEqual(systemRequests.count, 0, "the remembered relay goes first; the system resolver is not tried")
        XCTAssertEqual(pinnedAttempts.count, 0)
    }

    /// Backlog A4 (D14-A): a pre-login probe that completed a handshake only
    /// over the relay is kept, so the next launch's first sign-in goes to the
    /// relay; a probe result more than a day old is ignored and the system
    /// resolver goes first again.
    func testAPreLoginProbeThatReachedOnlyTheRelaySendsTheFirstSignInThereUntilItIsADayOld() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        let key = TonoAPIClient.preferredPathKey(forHost: host)
        AppProfile.defaults.removeObject(forKey: key)
        defer { AppProfile.defaults.removeObject(forKey: key) }
        let systemRequests = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            systemRequests.record()
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        let relayAttempts = PathCallCounter()
        // One launch: a client over the same host and the same paths.
        func launch() -> TonoAPIClient {
            var pinned = ControlPlanePath(label: "pinned") { _, _ in throw URLError(.cannotConnectToHost) }
            pinned.handshake = { false }
            var relay = ControlPlanePath(label: "relay") { _, _ in
                relayAttempts.record()
                return ControlPlaneAnswer(
                    status: 202,
                    body: Data(#"{"challengeId":"c-a4","expiresIn":600,"message":"sent"}"#.utf8),
                    bodyFailure: nil
                )
            }
            relay.handshake = { true }
            return TonoAPIClient(
                baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
                offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
                pinnedPath: pinned, relayPath: relay, systemHandshake: { false }
            )
        }
        let request = TonoEmailStartRequest(
            email: "probe@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
        )

        // Sign-in screen of the first launch: the probe alone, no request.
        await launch().probePathsBeforeSignIn()
        XCTAssertEqual(systemRequests.count + relayAttempts.count, 0, "the probe sends no request")

        // The next launch's first sign-in goes to the relay.
        _ = try await launch().startEmailSignIn(request)
        XCTAssertEqual(systemRequests.count, 0, "the probed relay goes first; the dead system resolver is not paid")
        XCTAssertEqual(relayAttempts.count, 1)

        // A day-old probe result is ignored: the system resolver goes first.
        AppProfile.defaults.set(
            ["label": "relay", "at": Date().timeIntervalSince1970 - 25 * 60 * 60], forKey: key
        )
        _ = try await launch().startEmailSignIn(request)
        XCTAssertEqual(systemRequests.count, 1, "an expired probe result does not reorder the paths")
        XCTAssertEqual(relayAttempts.count, 2, "the usual walk still reaches the relay")
    }

    func testASilentPinnedReadClosesItsRequestAtTheHeadBudget() async throws {
        let fixture = ManualPinnedTransport()
        let host = "pinned-budget.invalid"
        let path = ControlPlanePath.pinned(
            host: host, endpoints: [.init(address: "192.0.2.1", port: 443)], runtime: fixture.runtime
        )
        let request = URLRequest(url: URL(string: "https://\(host)/api/v1/auth/methods")!)
        let task = Task {
            // The old production path has no bounded exchange: exercise that
            // same unbounded send, rather than failing on a missing test API.
            if let bounded = path.exchangeWithinHeadBudget {
                return try await bounded(request, 1024, 15)
            }
            return try await path.exchange(request, 1024)
        }
        await fulfillment(of: [fixture.waiting, fixture.scheduled], timeout: 5)
        fixture.advance(to: 15)
        XCTAssertEqual(fixture.cancelCount, 1, "a silent TLS-ready pinned read must close at the head budget")
        fixture.lateReady()
        fixture.respond("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}", end: true)
        XCTAssertEqual(fixture.sendCount, 1, "callbacks from the expired request must not send again")
        task.cancel() // deterministic cleanup of the old unbounded implementation
        do {
            _ = try await task.value
            XCTFail("a late response must not replace the expired head budget")
        } catch {
            XCTAssertEqual((error as? URLError)?.code, .timedOut)
        }
        XCTAssertEqual(fixture.cancelCount, 1, "expiry and cancellation settle exactly once")
    }

    func testAPinnedReadDoesNotAbandonAnAnsweredSlowBody() async throws {
        let fixture = ManualPinnedTransport()
        let path = ControlPlanePath.pinned(
            host: "slow-body.invalid", endpoints: [.init(address: "192.0.2.1", port: 443)], runtime: fixture.runtime
        )
        let bounded = try XCTUnwrap(path.exchangeWithinHeadBudget)
        let task = Task {
            try await bounded(URLRequest(url: URL(string: "https://slow-body.invalid/")!), 1024, 15)
        }
        await fulfillment(of: [fixture.waiting, fixture.scheduled], timeout: 5)
        fixture.respond("HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\n\r\n", end: false)
        fixture.advance(to: 15)
        XCTAssertEqual(fixture.cancelCount, 0, "the final status disarms the head deadline, not the body deadline")
        fixture.respond("{}", end: true)
        let answer = try await task.value
        XCTAssertEqual(answer.status, 401, "a slow refusal must not become a retryable timeout")
        XCTAssertEqual(answer.body, Data("{}".utf8))
        XCTAssertNil(answer.bodyFailure)
    }

    func testThePinnedHeadDeadlineIsSharedByAllAddresses() async throws {
        let fixture = ManualPinnedTransport(connectsOnAttempt: 2)
        var attempts = fixture.attempts.makeAsyncIterator()
        let path = ControlPlanePath.pinned(
            host: "shared-budget.invalid",
            endpoints: [.init(address: "192.0.2.1", port: 443), .init(address: "192.0.2.2", port: 443)],
            runtime: fixture.runtime
        )
        let bounded = try XCTUnwrap(path.exchangeWithinHeadBudget)
        let task = Task {
            try await bounded(URLRequest(url: URL(string: "https://shared-budget.invalid/")!), 1024, 15)
        }
        _ = await attempts.next()
        fixture.advance(to: 5) // first of two pins spends its half of the 10 s connect budget
        _ = await attempts.next()
        fixture.flush() // the second pin accepts TLS but holds the response
        fixture.advance(to: 15)
        XCTAssertEqual(fixture.cancelCount, 2, "the second pin gets 10 s remaining, not a fresh 15 s")
        task.cancel()
        do { _ = try await task.value; XCTFail("silent second pin must time out") }
        catch { XCTAssertEqual((error as? URLError)?.code, .timedOut) }
        XCTAssertEqual(fixture.sendCount, 1, "only the connected pin sends HTTP")
    }

    func testCancellingAPinnedReadIsolatesItsLateCallbackFromTheNextRead() async throws {
        let fixture = ManualPinnedTransport()
        var attempts = fixture.attempts.makeAsyncIterator()
        let path = ControlPlanePath.pinned(
            host: "cancel-budget.invalid", endpoints: [.init(address: "192.0.2.1", port: 443)], runtime: fixture.runtime
        )
        let bounded = try XCTUnwrap(path.exchangeWithinHeadBudget)
        let request = URLRequest(url: URL(string: "https://cancel-budget.invalid/")!)
        let first = Task { try await bounded(request, 1024, 15) }
        _ = await attempts.next()
        fixture.flush()
        first.cancel()
        do { _ = try await first.value; XCTFail("caller cancellation must propagate") }
        catch { XCTAssertTrue(error is CancellationError) }
        XCTAssertEqual(fixture.cancelCount, 1, "the old connection is closed before its waiter resumes")
        let second = Task { try await bounded(request, 1024, 15) }
        _ = await attempts.next()
        fixture.flush()
        fixture.respond("HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n", end: true, read: 0)
        XCTAssertEqual(fixture.cancelCount, 1, "the retired callback cannot settle the new request")
        fixture.respond("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}", end: true)
        let answer = try await second.value
        XCTAssertEqual(answer.status, 200)
        fixture.advance(to: 45)
        XCTAssertEqual(fixture.cancelCount, 2, "late timers cannot complete either request twice")
        XCTAssertEqual(fixture.sendCount, 2)
    }

    func testAPinnedPostNeverUsesTheReadHeadBudget() async throws {
        let fixture = ManualPinnedTransport()
        let path = ControlPlanePath.pinned(
            host: "post-budget.invalid", endpoints: [.init(address: "192.0.2.1", port: 443)], runtime: fixture.runtime
        )
        let bounded = try XCTUnwrap(path.exchangeWithinHeadBudget)
        var request = URLRequest(url: URL(string: "https://post-budget.invalid/api/v1/auth/email/start")!)
        request.httpMethod = "POST"
        let post = request
        let task = Task { try await bounded(post, 1024, 15) }
        await fulfillment(of: [fixture.waiting, fixture.scheduled], timeout: 5)
        fixture.advance(to: 15)
        XCTAssertEqual(fixture.cancelCount, 0, "a possibly delivered POST keeps its original exchange deadline")
        task.cancel()
        do { _ = try await task.value; XCTFail("caller cancellation must propagate") }
        catch { XCTAssertTrue(error is CancellationError) }
        XCTAssertEqual(fixture.sendCount, 1, "the POST is never resent")
    }

    /// Simulated blackholed resolver answer: the system path never returns a
    /// status line. A read waits for it only the head budget, then goes on to
    /// the pinned addresses, instead of holding them back for the session's
    /// 45 s.
    func testASilentSystemPathHandsAReadToThePinnedAddressesWithinTheHeadBudget() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        defer { AppProfile.defaults.removeObject(forKey: TonoAPIClient.preferredPathKey(forHost: host)) }
        let systemRequests = PathCallCounter()
        HeldAccountProtocol.install(host) { _ in
            // Never answers: packets to the resolved address are dropped.
            systemRequests.record()
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        let pinnedAttempts = PathCallCounter()
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                pinnedAttempts.record()
                return ControlPlaneAnswer(status: 200, body: Data(Self.enabledMethods.utf8), bodyFailure: nil)
            },
            systemHeadBudget: 0.5
        )

        let startedAt = Date()
        let methods = try await api.authMethods()
        let elapsed = Date().timeIntervalSince(startedAt)

        XCTAssertTrue(methods.email.enabled, "the pinned addresses answer the read")
        XCTAssertEqual(systemRequests.count, 1)
        XCTAssertEqual(pinnedAttempts.count, 1)
        XCTAssertLessThan(elapsed, 10, "the silent system path held the read for \(elapsed) s")
    }

    /// Simulated dead first relay: it takes the TCP connection and never
    /// answers TLS. The relay walk gives it its share of the connect budget,
    /// then dials the second relay, and the whole walk ends within the
    /// budget. Both relays are loopback listeners; neither speaks TLS.
    func testASilentFirstRelayLeavesTheSecondRelayTheRestOfTheConnectBudget() async throws {
        let queue = DispatchQueue(label: "net.tono.tests.relay-walk")
        let held = PathHeaderLog()
        let secondReached = PathCallCounter()
        let kept = HeldConnections()
        func listen(_ onConnection: @escaping @Sendable (NWConnection) -> Void) async throws -> NWListener {
            let parameters = NWParameters.tcp
            parameters.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: .any)
            let listener = try NWListener(using: parameters)
            let ready = expectation(description: "loopback relay is ready")
            listener.stateUpdateHandler = { state in
                if case .ready = state { ready.fulfill() }
            }
            listener.newConnectionHandler = onConnection
            listener.start(queue: queue)
            await fulfillment(of: [ready], timeout: 3)
            return listener
        }
        let silent = try await listen { connection in
            // Accepted and kept open, never a byte back.
            kept.keep(connection)
            held.record("held")
            connection.start(queue: queue)
        }
        let refusing = try await listen { connection in
            secondReached.record()
            connection.cancel()
        }
        defer {
            for listener in [silent, refusing] {
                listener.newConnectionHandler = nil
                listener.stateUpdateHandler = nil
                listener.cancel()
            }
            kept.cancelAll()
        }
        let endpoints = try [silent, refusing].map {
            ControlPlaneEndpoint(address: "127.0.0.1", port: try XCTUnwrap($0.port).rawValue)
        }
        var request = URLRequest(url: URL(string: "https://api.example.test/api/v1/auth/methods")!)
        request.httpMethod = "GET"

        let startedAt = Date()
        var thrown: (any Error)?
        do {
            _ = try await PinnedControlPlaneExchange.send(
                request, label: "relay", host: "api.example.test", endpoints: endpoints,
                connectBudget: 2, userAgent: "Tono/test", maximumResponseBytes: 1_024
            )
        } catch {
            thrown = error
        }
        let elapsed = Date().timeIntervalSince(startedAt)

        XCTAssertEqual((thrown as? URLError)?.code, .cannotConnectToHost, "got: \(String(describing: thrown))")
        XCTAssertEqual(held.entries, ["held"], "the first relay was dialled once")
        XCTAssertEqual(secondReached.count, 1, "the second relay was dialled after the first stayed silent")
        XCTAssertLessThan(elapsed, 3.5, "the relay walk took \(elapsed) s against a 2 s connect budget")
    }

    /// Simulated blackholed resolver answer for a sign-in POST: its timeout
    /// may mean the request arrived, so it is not re-sent on another path.
    /// The paths are handshaken at once instead (no request, nothing
    /// identifying), and the user's retry goes first to the one that
    /// completed TLS rather than waiting out the dead system path again.
    func testASignInPostThatTimedOutOnTheSystemPathSendsTheRetryToAPathThatHandshakes() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        let key = TonoAPIClient.preferredPathKey(forHost: host)
        AppProfile.defaults.removeObject(forKey: key)
        defer { AppProfile.defaults.removeObject(forKey: key) }
        let systemRequests = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            systemRequests.record()
            request.client?.urlProtocol(request, didFailWithError: URLError(.timedOut))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        let pinnedAttempts = PathCallCounter()
        var pinned = ControlPlanePath(label: "pinned") { _, _ in
            pinnedAttempts.record()
            return ControlPlaneAnswer(
                status: 202,
                body: Data(#"{"challengeId":"c-reroute","expiresIn":600,"message":"sent"}"#.utf8),
                bodyFailure: nil
            )
        }
        pinned.handshake = { true }
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: pinned, systemHandshake: { false }
        )
        let request = TonoEmailStartRequest(
            email: "reroute@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
        )

        var first: String
        do {
            first = try await api.startEmailSignIn(request).challengeId
        } catch {
            first = "error"
        }
        XCTAssertEqual(first, "error", "a timed-out POST is not re-sent on another path")
        XCTAssertEqual(pinnedAttempts.count, 0)
        for _ in 0..<50 where (AppProfile.defaults.dictionary(forKey: key)?["label"] as? String) != "pinned" {
            try await Task.sleep(for: .milliseconds(100))
        }
        let retried = try await api.startEmailSignIn(request).challengeId

        XCTAssertEqual(retried, "c-reroute", "the retry goes first to the path that completed TLS")
        XCTAssertEqual(systemRequests.count, 1, "the dead system path is not paid again")
        XCTAssertEqual(pinnedAttempts.count, 1)
    }

    /// Decision 077: when no path answers, the transport failure names every
    /// path's own failure, as the Windows client's combined message does, so
    /// one audit line tells support what each path saw.
    func testEveryPathFailureIsNamedWhenNoPathAnswers() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        defer { AppProfile.defaults.removeObject(forKey: TonoAPIClient.preferredPathKey(forHost: host)) }
        HeldAccountProtocol.install(host) { request in
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost, userInfo: [
                NSLocalizedDescriptionKey: "resolver refused",
            ]))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                throw URLError(.cannotConnectToHost, userInfo: [NSLocalizedDescriptionKey: "pinned: 1.2.3.4 no route"])
            },
            relayPath: ControlPlanePath(label: "relay") { _, _ in
                throw URLError(.cannotConnectToHost, userInfo: [NSLocalizedDescriptionKey: "relay: 5.6.7.8:2053 refused"])
            }
        )

        var detail: String?
        do {
            _ = try await api.startEmailSignIn(TonoEmailStartRequest(
                email: "allfail@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
            ))
        } catch let error as TonoAPIClient.APIError {
            if case let .unreachable(paths) = error { detail = paths.detail }
        }

        // URLSession may reword the resolver's error; the shape and the two
        // pinned-client failures are the behaviour.
        XCTAssertTrue(detail?.hasPrefix("system_dns[") == true, "got: \(detail ?? "no transport error")")
        XCTAssertTrue(
            detail?.hasSuffix("]; pinned[pinned: 1.2.3.4 no route]; relay[relay: 5.6.7.8:2053 refused]") == true,
            "got: \(detail ?? "no transport error")"
        )
    }

    /// Simulated DNS failure with both relays down: when no path answers, the
    /// error the sign-in screen shows says where it failed, route by route
    /// (the system resolver's name lookup, the fixed addresses, the relays),
    /// and what to do, from the walk's own error classes rather than the
    /// system's localized text.
    func testAnUnansweredSignInNamesEveryRouteItTriedAndHowEachFailed() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        defer { AppProfile.defaults.removeObject(forKey: TonoAPIClient.preferredPathKey(forHost: host)) }
        HeldAccountProtocol.install(host) { request in
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotFindHost))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in throw URLError(.cannotConnectToHost) },
            relayPath: ControlPlanePath(label: "relay") { _, _ in throw URLError(.cannotConnectToHost) }
        )

        var thrown: (any Error)?
        do {
            _ = try await api.startEmailSignIn(TonoEmailStartRequest(
                email: "where@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
            ))
        } catch {
            thrown = error
        }

        guard case let .unreachable(paths)? = thrown as? TonoAPIClient.APIError else {
            return XCTFail("expected the routes the sign-in tried, got: \(String(describing: thrown))")
        }
        XCTAssertEqual(paths.attempts, [
            .init(path: "system_dns", failure: "dns"),
            .init(path: "pinned", failure: "connect"),
            .init(path: "relay", failure: "connect"),
        ])
        XCTAssertFalse(paths.stoppedEarly)
        let message = try XCTUnwrap((thrown as? LocalizedError)?.errorDescription)
        XCTAssertEqual(message, paths.userMessage)
        for route in ["system_dns", "pinned", "relay"] {
            XCTAssertTrue(message.contains(ControlPlaneUnreachable.routeName(route)), message)
        }
        XCTAssertTrue(message.contains(ControlPlaneUnreachable.failureName("dns")), message)
        XCTAssertFalse(message.contains(host), "no host name in the copy")
    }

    /// Simulated Protected Offline with every relay down: while the gate's
    /// fail-closed barrier holds (PF lets the relays through), a sign-in no
    /// route answered names the relays and says Tono keeps protection on; it
    /// does not send the user to turn protection off (decision 091). The
    /// failed sign-in itself never releases protection.
    func testAnUnreachableSignInWhileProtectionHoldsNamesTheRelaysAndKeepsProtection() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        defer { AppProfile.defaults.removeObject(forKey: TonoAPIClient.preferredPathKey(forHost: host)) }
        HeldAccountProtocol.install(host) { request in
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        let keychain = testKeychain(host)
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: keychain, session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in throw URLError(.cannotConnectToHost) },
            relayPath: ControlPlanePath(label: "relay") { _, _ in throw URLError(.cannotConnectToHost) }
        )
        let disarms = PathCallCounter()
        let account = AccountSession(
            api: api, keychain: keychain, sidecar: TonoSidecarService(),
            descriptorConsumer: { _ in },
            killSwitchDisarmConsumer: { disarms.record() },
            gateProtectionHoldConsumer: { .blocking }
        )
        account.state = .signedOut

        await account.requestEmailCode(email: "protected@example.test", deviceName: "Test Mac")

        guard case let .error(message) = account.state else {
            return XCTFail("expected the sign-in error, got: \(account.state)")
        }
        XCTAssertTrue(message.contains(ControlPlaneUnreachable.protectedHint), message)
        XCTAssertTrue(ControlPlaneUnreachable(attempts: [.init(path: "relay", failure: "connect")], stoppedEarly: false, detail: "")
            .message(protection: .unconfirmed).contains(ControlPlaneUnreachable.unconfirmedProtectedHint),
            "a barrier no helper answer confirmed is worded as one that may still be on")
        XCTAssertTrue(message.contains(ControlPlaneUnreachable.routeName("relay")), message)
        XCTAssertFalse(message.contains("Restore internet"), "the copy does not suggest turning protection off")
        XCTAssertEqual(disarms.count, 0, "a failed sign-in never turns protection off")
    }

    /// #588: a server certificate this Mac's clock cannot date names the
    /// clock. NTP is blocked while protection is on, so the generic
    /// "could not reach Tono" leaves the user nothing to fix.
    func testACertificateTheClockCannotDateNamesTheMacClock() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        HeldAccountProtocol.install(host) { request in
            request.client?.urlProtocol(request, didFailWithError: URLError(.serverCertificateHasBadDate))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory)
        )

        var message: String?
        do {
            _ = try await api.startEmailSignIn(TonoEmailStartRequest(
                email: "clock@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
            ))
        } catch {
            message = (error as? LocalizedError)?.errorDescription
        }

        XCTAssertTrue(
            message?.contains("date and time") == true,
            "a certificate date failure must name the clock, got: \(message ?? "no error")"
        )
    }

    /// H21-O-F8: a server certificate the trust store refused (a TLS-intercepting
    /// middlebox or a portal answering for Tono's host) names the interception
    /// and reaches the support report as its class token; a date failure stays
    /// the clock's.
    func testACertificateTheTrustStoreRefusedNamesTheInterceptingNetwork() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        HeldAccountProtocol.install(host) { request in
            request.client?.urlProtocol(request, didFailWithError: URLError(.serverCertificateUntrusted))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory)
        )
        NetworkInterception.record(intercepted: false)

        var thrown: (any Error)?
        do {
            _ = try await api.startEmailSignIn(TonoEmailStartRequest(
                email: "intercepted@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
            ))
        } catch {
            thrown = error
        }

        XCTAssertEqual(thrown as? TonoAPIClient.APIError, .tlsIntercepted, "got: \(String(describing: thrown))")
        XCTAssertEqual((thrown as? LocalizedError)?.errorDescription, NetworkInterception.userMessage)
        XCTAssertTrue(NetworkInterception.wasObserved)
        XCTAssertFalse(NetworkInterception.isTrustFailure(URLError(.serverCertificateHasBadDate)))
        NetworkInterception.record(intercepted: false)
    }

    /// Simulated poisoned resolver: the system resolver's answer leads to a
    /// server whose certificate is not Tono's, so the trust store refuses it
    /// in the handshake and no request byte leaves. The sign-in POST goes on
    /// to the pinned addresses, which receive it exactly once, instead of
    /// stopping on the system path as an intercepted network.
    func testAPoisonedResolverAnswerHandsTheSignInToThePinnedAddresses() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        defer { AppProfile.defaults.removeObject(forKey: TonoAPIClient.preferredPathKey(forHost: host)) }
        let systemRequests = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            systemRequests.record()
            request.client?.urlProtocol(request, didFailWithError: URLError(.serverCertificateUntrusted))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        let pinnedAttempts = PathCallCounter()
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                pinnedAttempts.record()
                return ControlPlaneAnswer(
                    status: 202,
                    body: Data(#"{"challengeId":"c-poisoned","expiresIn":600,"message":"sent"}"#.utf8),
                    bodyFailure: nil
                )
            }
        )
        NetworkInterception.record(intercepted: false)

        var outcome: String
        do {
            outcome = try await api.startEmailSignIn(TonoEmailStartRequest(
                email: "poisoned@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
            )).challengeId
        } catch {
            outcome = "error: \(error)"
        }

        XCTAssertEqual(outcome, "c-poisoned", "the pinned addresses answer the sign-in")
        XCTAssertEqual(systemRequests.count, 1)
        XCTAssertEqual(pinnedAttempts.count, 1, "the pinned addresses receive the request exactly once")
        XCTAssertFalse(NetworkInterception.wasObserved, "an answer clears the interception verdict")
    }

    /// Simulated TLS reset: the network breaks the system path's handshake
    /// (`secureConnectionFailed`). TLS was never up, so nothing was sent, and
    /// the sign-in POST goes on to the next path exactly once.
    func testAHandshakeResetOnTheSystemPathHandsTheSignInToThePinnedAddresses() async throws {
        let host = "\(UUID().uuidString.lowercased()).invalid"
        defer { AppProfile.defaults.removeObject(forKey: TonoAPIClient.preferredPathKey(forHost: host)) }
        HeldAccountProtocol.install(host) { request in
            request.client?.urlProtocol(request, didFailWithError: URLError(.secureConnectionFailed))
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        let pinnedAttempts = PathCallCounter()
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory),
            pinnedPath: ControlPlanePath(label: "pinned") { _, _ in
                pinnedAttempts.record()
                return ControlPlaneAnswer(
                    status: 202,
                    body: Data(#"{"challengeId":"c-reset","expiresIn":600,"message":"sent"}"#.utf8),
                    bodyFailure: nil
                )
            }
        )

        var outcome: String
        do {
            outcome = try await api.startEmailSignIn(TonoEmailStartRequest(
                email: "reset@example.test", deviceName: "Test Mac", installationId: UUID().uuidString
            )).challengeId
        } catch {
            outcome = "error: \(error)"
        }

        XCTAssertEqual(outcome, "c-reset", "the pinned addresses answer the sign-in")
        XCTAssertEqual(pinnedAttempts.count, 1, "the pinned addresses receive the request exactly once")
    }

    func testLateAuthMethodsFailureDoesNotReplaceAuthenticatedState() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        let task = Task { await account.loadAuthMethods() }
        let request = try await nextRequest(requests)
        account.user = try JSONDecoder().decode(TonoUser.self, from: Data(#"{"id":"new-account","email":"new@example.test"}"#.utf8))
        account.state = .ready
        request.respond(status: 400, body: #"{"error":{"code":"BAD_REQUEST","message":"old failure"}}"#)
        await task.value
        XCTAssertEqual(account.state, .ready)
        XCTAssertFalse(account.authMethodsLoading)
    }

    func testOldFailureCannotReplaceANewerSignedOutPresentation() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        let task = Task { await account.loadAuthMethods() }
        let request = try await nextRequest(requests)
        account.state = .authenticating
        account.state = .signedOut
        request.respond(status: 400, body: #"{"error":{"message":"old failure"}}"#)
        await task.value
        XCTAssertEqual(account.state, .signedOut)
        XCTAssertFalse(account.authMethodsLoading)
    }

    func testOldSuccessCannotReplaceNewerAuthMethods() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        let task = Task { await account.loadAuthMethods() }
        let request = try await nextRequest(requests)
        account.state = .authenticating
        account.state = .signedOut
        let current = TonoAuthMethodsResponse(
            email: TonoAuthMethod(enabled: false, clientId: nil),
            apple: TonoAuthMethod(enabled: false, clientId: nil),
            google: TonoAuthMethod(enabled: false, clientId: nil)
        )
        account.authMethods = current
        request.respond(status: 200, body: Self.enabledMethods)
        await task.value
        XCTAssertEqual(account.authMethods, current)
        XCTAssertEqual(account.state, .signedOut)
    }

    func testCurrentSuccessPublishesMethods() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        let task = Task { await account.loadAuthMethods() }
        let request = try await nextRequest(requests)
        request.respond(status: 200, body: Self.enabledMethods)
        await task.value
        XCTAssertEqual(account.authMethods?.email.enabled, true)
        XCTAssertEqual(account.state, .signedOut)
        XCTAssertFalse(account.authMethodsLoading)
    }

    func testSignInMethodsCarryTheGlobalMailState() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        let task = Task { await account.loadAuthMethods() }
        let request = try await nextRequest(requests)
        request.respond(status: 200, body: #"{"email":{"enabled":true,"publicSignup":true,"signupPaused":true,"deliveryDegraded":true},"apple":{"enabled":false},"google":{"enabled":false}}"#)
        await task.value
        XCTAssertEqual(account.authMethods?.email.publicSignup, true)
        XCTAssertEqual(account.authMethods?.email.signupPaused, true)
        XCTAssertEqual(account.authMethods?.email.deliveryDegraded, true)
    }

    func testFailedMailStateRefreshKeepsTheCodeForm() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        let load = Task { await account.loadAuthMethods() }
        try await nextRequest(requests).respond(status: 200, body: Self.enabledMethods)
        await load.value
        let shown = account.authMethods
        let refresh = Task { await account.refreshMailState() }
        try await nextRequest(requests).respond(status: 400, body: #"{"error":{"message":"outage"}}"#)
        await refresh.value
        XCTAssertEqual(account.authMethods, shown)
        XCTAssertNotNil(account.authMethods)
        XCTAssertEqual(account.state, .signedOut)
    }

    func testProtectionReleaseReloadsTheSignInMethodsItRetired() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        let first = Task { await account.loadAuthMethods() }
        let retired = try await nextRequest(requests)
        // Restore internet clicked while the sign-in screen is still loading.
        let release = Task { await account.restoreDirectInternet() }
        let reload = try await nextRequest(requests)
        reload.respond(status: 200, body: Self.enabledMethods)
        await release.value
        retired.respond(status: 400, body: #"{"error":{"message":"retired failure"}}"#)
        await first.value
        XCTAssertEqual(account.authMethods?.email.enabled, true)
        XCTAssertEqual(account.state, .signedOut)
        XCTAssertFalse(account.authMethodsLoading)
    }

    func testCurrentFailureStillReportsAnError() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        let task = Task { await account.loadAuthMethods() }
        let request = try await nextRequest(requests)
        request.respond(status: 400, body: #"{"error":{"message":"current failure"}}"#)
        await task.value
        XCTAssertEqual(account.state, .error("current failure"))
        XCTAssertFalse(account.authMethodsLoading)
    }

    func testCancelledRequestDoesNotPublishAnError() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        let task = Task { await account.loadAuthMethods() }
        _ = try await nextRequest(requests)
        task.cancel()
        await task.value
        XCTAssertEqual(account.state, .signedOut)
        XCTAssertNil(account.authMethods)
        XCTAssertFalse(account.authMethodsLoading)
    }

    nonisolated private func nextRequest(_ requests: AsyncStream<HeldAccountProtocol>) async throws -> HeldAccountProtocol {
        try await withThrowingTaskGroup(of: HeldAccountProtocol.self) { group in
            group.addTask {
                for await request in requests { return request }
                throw CancellationError()
            }
            group.addTask {
                try await Task.sleep(for: .seconds(5))
                throw URLError(.timedOut)
            }
            defer { group.cancelAll() }
            return try await group.next()!
        }
    }

    private func testKeychain(_ host: String) -> KeychainStore {
        KeychainStore(
            service: "app.tono.tests.account-requests.\(host)",
            suppressionDirectory: testSuppressionDirectory(host)
        )
    }

    private func testSuppressionDirectory(_ host: String) -> URL {
        FileManager.default.temporaryDirectory.appendingPathComponent("tono-credential-suppression-\(host)")
    }

    private func adoptTestAccount(_ account: AccountSession) async throws {
        let user = try JSONDecoder().decode(TonoUser.self, from: Data(Self.originalUser.utf8))
        // Unique per-test keychain namespace, synthetic credentials, removed by
        // every fixture's defer. Never read or overwrite the user's account.
        try await account.api.adopt(TonoAuthResponse(
            accessToken: "test-only-access", refreshToken: "test-only-refresh",
            user: user, device: nil, enrollment: nil
        ))
        account.user = user
        account.state = .ready
    }

    func testSupportReportRequiresConfirmationAndSendsOnlyFrozenPreviewWithActualReceipt() async throws {
        let (account, transport, host, requests) = fixture()
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
        }
        try await adoptTestAccount(account)
        let rawConsent = AppProfile.defaults.object(forKey: SettingsKey.networkLogUploadEnabled) as? Bool
        let remoteConsent = AppProfile.defaults.object(forKey: SettingsKey.remoteDiagnosticsEnabled) as? Bool
        let app = AppState()
        app.isProtectionBlocked = true
        app.errorMessage = "token=private-secret https://browsing.example/private"
        app.connectionCoordinator.connectAttemptID = UUID()
        let observation = await app.collectLocalHealth(account: account, probe: { .init() })
        account.previewSupportReport(try XCTUnwrap(observation))
        let draft = try XCTUnwrap(account.supportReportDraft)
        XCTAssertNil(account.uploadingSupportReportID)
        XCTAssertNil(account.supportReportReceipt)
        // A changed connection cannot send a stale preview, even with the same account.
        await account.confirmSupportReport(id: draft.id, generation: draft.health.generation + 1)
        XCTAssertNil(account.uploadingSupportReportID)
        let task = Task { await account.confirmSupportReport(id: draft.id, generation: draft.health.generation) }
        let pending = try await nextRequest(requests)
        XCTAssertEqual(pending.request.url?.path, "/api/v1/diagnostics/reports")
        XCTAssertEqual(pending.request.httpMethod, "POST")
        XCTAssertEqual(pending.request.value(forHTTPHeaderField: "Authorization"), "Bearer test-only-access")
        var data = pending.request.httpBody ?? Data()
        if let stream = pending.request.httpBodyStream {
            stream.open(); defer { stream.close() }
            var bytes = [UInt8](repeating: 0, count: 4096)
            while stream.hasBytesAvailable {
                let count = stream.read(&bytes, maxLength: bytes.count)
                guard count > 0 else { break }
                data.append(contentsOf: bytes.prefix(count))
            }
        }
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? NSDictionary)
        let preview = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(draft.preview.utf8)) as? NSDictionary)
        XCTAssertEqual(json, preview, "the actual request must match the approved preview")
        XCTAssertEqual(Set(json.allKeys.compactMap { $0 as? String }), ["report"])
        let report = try XCTUnwrap(json["report"] as? [String: Any])
        let wireKeys: Set<String> = ["schemaVersion", "reportedAtMs", "appVersion", "osVersion", "osArch", "serviceProtocol", "serviceBuild", "uiState", "accountState", "selectedServer", "catalogRevision", "killSwitchMode", "killSwitchWanted", "killSwitchLive", "killSwitchLastError", "dnsEnabled", "dnsLastError", "failedStage", "error", "retryAttempt", "totalElapsedMs", "steps", "virtualAdapters", "auditLogPath", "serviceLogPath"]
        XCTAssertTrue(Set(report.keys).isSubset(of: wireKeys))
        XCTAssertEqual(report["schemaVersion"] as? Int, 1)
        XCTAssertEqual(report["auditLogPath"] as? String, "")
        XCTAssertEqual(report["serviceLogPath"] as? String, "")
        XCTAssertNil(report["killSwitchLive"])
        let body = String(decoding: data, as: UTF8.self)
        XCTAssertFalse(body.contains("private-secret"))
        XCTAssertFalse(body.contains("browsing.example"))
        XCTAssertFalse(body.contains(draft.health.attempt!.uuidString))
        XCTAssertFalse(body.contains("test-only-access"))
        pending.respond(status: 201, body: #"{"referenceCode":"TON-NATIVE-73","receivedAt":1790000000}"#)
        await task.value
        let receipt = try XCTUnwrap(account.supportReportReceipt)
        XCTAssertEqual(receipt.server.referenceCode, "TON-NATIVE-73")
        XCTAssertEqual(receipt.server.receivedAt, 1_790_000_000)
        XCTAssertTrue(receipt.copyText.contains(draft.health.attempt!.uuidString))
        XCTAssertEqual(rawConsent, AppProfile.defaults.object(forKey: SettingsKey.networkLogUploadEnabled) as? Bool)
        XCTAssertEqual(remoteConsent, AppProfile.defaults.object(forKey: SettingsKey.remoteDiagnosticsEnabled) as? Bool)
        account.discardSupportReport()
        XCTAssertFalse(draft.lease.isCurrent())
    }

    func testSupportReportAccountRetirementStopsHeldUnauthorizedRetryAndClearsReceipt() async throws {
        let (account, transport, host, requests) = fixture()
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
        }
        try await adoptTestAccount(account)
        let app = AppState()
        let observation = await app.collectLocalHealth(account: account, probe: { .init() })
        account.previewSupportReport(try XCTUnwrap(observation))
        let draft = try XCTUnwrap(account.supportReportDraft)
        let task = Task { await account.confirmSupportReport(id: draft.id, generation: draft.health.generation) }
        let held = try await nextRequest(requests)
        // Retire synchronously before credentials are cleared, as real sign-out does.
        account.invalidateAccountReads()
        XCTAssertFalse(draft.lease.isCurrent())
        HeldAccountProtocol.install(host) { request in
            XCTFail("retired consent must not refresh credentials or retry the report")
            request.respond(status: 500, body: "{}")
        }
        held.respond(status: 401, body: #"{"error":{"message":"expired"}}"#)
        await task.value
        XCTAssertNil(account.supportReportDraft)
        XCTAssertNil(account.supportReportReceipt)
        XCTAssertNil(account.supportReportError)
    }

    func testSupportReportWithoutServerReferenceNeverClaimsReceiptOrEchoesTransportBody() async throws {
        let (account, transport, host, requests) = fixture()
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
        }
        try await adoptTestAccount(account)
        let app = AppState()
        let observation = await app.collectLocalHealth(account: account, probe: { .init() })
        account.previewSupportReport(try XCTUnwrap(observation))
        let draft = try XCTUnwrap(account.supportReportDraft)
        let task = Task { await account.confirmSupportReport(id: draft.id, generation: draft.health.generation) }
        let held = try await nextRequest(requests)
        held.respond(status: 201, body: #"{"referenceCode":"","detail":"private-secret"}"#)
        await task.value
        XCTAssertNil(account.supportReportReceipt)
        XCTAssertNotNil(account.supportReportError)
        XCTAssertFalse(account.supportReportError!.contains("private-secret"))
        XCTAssertEqual(account.supportReportDraft?.preview, draft.preview)
    }

    func testFailedPeriodicUploadRetainsEventsUntilOwnedSnapshotIsAcknowledged() async throws {
        let (account, transport, host, requests) = fixture()
        let buffer = ConnectionTelemetryBuffer.shared
        _ = buffer.drain()
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            _ = buffer.drain()
        }
        try await adoptTestAccount(account)
        AppProfile.defaults.removeObject(forKey: TelemetryOutbox.key)
        account.periodicTelemetryConsent = { true }
        buffer.record("connectBegin")
        let first = Task { await account.uploadPeriodicTelemetryWindow() }
        let failed = try await nextRequest(requests)
        buffer.record("connectOk")
        failed.respond(status: 503, body: #"{"error":{"message":"offline"}}"#)
        await first.value
        account.lastPeriodicTelemetryAt = nil
        let retry = Task { await account.uploadPeriodicTelemetryWindow() }
        let accepted = try await nextRequest(requests)
        let request = accepted.request
        let data: Data
        if let body = request.httpBody { data = body }
        else {
            let stream = try XCTUnwrap(request.httpBodyStream)
            stream.open(); defer { stream.close() }
            var body = Data(); var bytes = [UInt8](repeating: 0, count: 4096)
            while stream.hasBytesAvailable {
                let count = stream.read(&bytes, maxLength: bytes.count)
                guard count > 0 else { break }
                body.append(contentsOf: bytes.prefix(count))
            }
            data = body
        }
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        let window = try XCTUnwrap(json["window"] as? [String: Any])
        let events = try XCTUnwrap(window["events"] as? [[String: Any]])
        XCTAssertEqual(events.compactMap { $0["kind"] as? String }, ["connectBegin", "connectOk"])
        buffer.record("disconnectOk")
        accepted.respond(status: 201, body: #"{"id":"stored-window","receivedAt":1}"#)
        await retry.value
        XCTAssertEqual(buffer.drain().events.map(\.kind), ["disconnectOk"])
    }

    func testRouteByteIntervalNegotiatesSupportAndPreservesFailedAndInFlightBytes() async throws {
        var totals = AppTrafficLedger.RouteSplit(direct: 200)
        let (account, transport, host, requests) = fixture(routeSplitConsumer: { totals })
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            _ = ConnectionTelemetryBuffer.shared.drain()
        }
        try await adoptTestAccount(account)
        // A queued diagnostics body is posted before the window. It has no
        // `window` key, so a leftover from an earlier test steals this request.
        AppProfile.defaults.removeObject(forKey: TelemetryOutbox.key)
        account.periodicTelemetryConsent = { true }
        let startMs = Int64(Date().timeIntervalSince1970 * 1_000) - 8 * 60 * 60 * 1_000
        account.routeTelemetryCursor.setEnabled(true, current: .init(direct: 100), atMs: startMs)

        func begin() async throws -> (Task<Void, Never>, HeldAccountProtocol, [String: Any]) {
            account.lastPeriodicTelemetryAt = nil
            let task = Task { await account.uploadPeriodicTelemetryWindow() }
            do {
                let request = try await nextRequest(requests)
                let data: Data
                if let body = request.request.httpBody {
                    data = body
                } else {
                    let stream = try XCTUnwrap(request.request.httpBodyStream)
                    stream.open(); defer { stream.close() }
                    var body = Data()
                    var bytes = [UInt8](repeating: 0, count: 4096)
                    while stream.hasBytesAvailable {
                        let count = stream.read(&bytes, maxLength: bytes.count)
                        guard count > 0 else { break }
                        body.append(contentsOf: bytes.prefix(count))
                    }
                    data = body
                }
                let json = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
                return (task, request, try XCTUnwrap(json["window"] as? [String: Any]))
            } catch {
                task.cancel()
                throw error
            }
        }

        let (legacyTask, legacy, legacyWindow) = try await begin()
        XCTAssertNil(legacyWindow["bytesByRoute"])
        XCTAssertNil(legacyWindow["routeBytesInterval"])
        legacy.respond(status: 201, body: #"{"id":"legacy"}"#)
        await legacyTask.value
        let (probeTask, probe, probeWindow) = try await begin()
        XCTAssertNil(probeWindow["bytesByRoute"])
        probe.respond(status: 201, body: #"{"id":"supported","routeBytesIntervalVersion":1}"#)
        await probeTask.value
        XCTAssertEqual(account.routeTelemetryCursor.baseline.direct, 100)

        let (failedTask, failed, failedWindow) = try await begin()
        XCTAssertEqual((failedWindow["bytesByRoute"] as? [String: Int64])?["direct"], 100)
        failed.respond(status: 503, body: #"{"error":{"message":"offline"}}"#)
        await failedTask.value
        totals.direct = 300
        let (retryTask, retry, window) = try await begin()
        let interval = try XCTUnwrap(window["routeBytesInterval"] as? [String: Int64])
        XCTAssertEqual(interval["startMs"], startMs)
        XCTAssertEqual(interval["endMs"], window["windowEndMs"] as? Int64)
        XCTAssertGreaterThan(try XCTUnwrap(window["windowStartMs"] as? Int64), startMs)
        XCTAssertEqual((window["bytesByRoute"] as? [String: Int64])?["direct"], 200)
        totals.direct = 350
        retry.respond(status: 201, body: #"{"id":"recovered","routeBytesIntervalVersion":1}"#)
        await retryTask.value
        XCTAssertEqual(account.routeTelemetryCursor.baseline.direct, 300)
        XCTAssertEqual(account.routeTelemetryCursor.baselineAtMs, interval["endMs"])
        let (rollbackTask, rollback, rollbackWindow) = try await begin()
        XCTAssertEqual((rollbackWindow["bytesByRoute"] as? [String: Int64])?["direct"], 50)
        rollback.respond(status: 400, body: #"{"error":{"message":"unknown field"}}"#)
        await rollbackTask.value
        let (renegotiateTask, renegotiate, renegotiateWindow) = try await begin()
        XCTAssertNil(renegotiateWindow["bytesByRoute"])
        XCTAssertNil(renegotiateWindow["routeBytesInterval"])
        renegotiate.respond(status: 201, body: #"{"id":"legacy-again"}"#)
        await renegotiateTask.value
        XCTAssertEqual(account.routeTelemetryCursor.baseline.direct, 300)
        XCTAssertEqual(account.routeTelemetryCursor.baselineAtMs, interval["endMs"])
    }

    func testNoStoreLogReceiptReportsFailureAndRetainsTheUploadCursor() async throws {
        let (account, transport, host, requests) = fixture()
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer {
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            try? FileManager.default.removeItem(at: directory)
        }
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let log = directory.appendingPathComponent("audit.jsonl")
        try Data("{\"a\":1}\n".utf8).write(to: log)
        try await adoptTestAccount(account)
        let api = account.api
        let uploader = DiagnosticsLogUploader(
            auditLogURL: log,
            isEnabled: { true },
            upload: { payload, session, sequence, lines, version, os in
                _ = try await api.uploadDiagnosticsLogSegment(
                    payload: payload, sessionID: session, sequence: sequence,
                    lineCount: lines, clientVersion: version, osVersion: os
                )
            }
        )
        let first = Task { await uploader.sweep() }
        let declined = try await nextRequest(requests)
        XCTAssertEqual(declined.request.url?.path, "/api/v1/diagnostics/logs")
        XCTAssertEqual(declined.request.value(forHTTPHeaderField: "X-Tono-Log-Lines"), "0", "no line before a store")
        declined.respond(status: 200, body: #"{"segment":{"id":"not-stored","receivedAt":1},"stored":false,"reason":"not_enabled"}"#)
        guard case .failed = await first.value else {
            return XCTFail("HTTP success without storage must not be shown as uploaded")
        }
        let retry = Task { await uploader.sweep() }
        let probe = try await nextRequest(requests)
        XCTAssertEqual(probe.request.value(forHTTPHeaderField: "X-Tono-Log-Sequence"), declined.request.value(forHTTPHeaderField: "X-Tono-Log-Sequence"))
        XCTAssertEqual(probe.request.value(forHTTPHeaderField: "X-Tono-Log-Lines"), "0")
        probe.respond(status: 201, body: #"{"segment":{"id":"stored-probe","receivedAt":2},"stored":true}"#)
        let accepted = try await nextRequest(requests)
        XCTAssertEqual(accepted.request.value(forHTTPHeaderField: "X-Tono-Log-Sequence"), "1", "the stored probe's key is not reused")
        XCTAssertEqual(accepted.request.value(forHTTPHeaderField: "X-Tono-Log-Lines"), "1")
        // Stored receipts from older deployments have no `stored` field.
        accepted.respond(status: 201, body: #"{"segment":{"id":"stored-segment","receivedAt":2}}"#)
        guard case .uploaded = await retry.value else {
            return XCTFail("the declined segment must remain available for retry")
        }
        guard case .idle = await uploader.sweep() else {
            return XCTFail("only the stored receipt may consume the segment")
        }
    }

    func testLateEntitlementFailureDoesNotSuspendSignedOutAccount() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let task = Task { await account.refreshAccount() }
        let request = try await nextRequest(requests)
        account.user = nil
        account.state = .signedOut
        request.respond(status: 403, body: #"{"error":{"code":"USER_DISABLED"}}"#)
        await task.value
        XCTAssertEqual(account.state, .signedOut)
        XCTAssertNil(account.entitlementDetail)
    }

    func testLateRefreshCannotOverwriteAnotherAccount() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let task = Task { await account.refreshAccount() }
        let request = try await nextRequest(requests)
        account.user = try JSONDecoder().decode(TonoUser.self, from: Data(#"{"id":"replacement","email":"new@example.test"}"#.utf8))
        request.respond(status: 200, body: "{\"user\":\(Self.originalUser)}")
        await task.value
        XCTAssertEqual(account.user?.id, "replacement")
        XCTAssertEqual(account.state, .ready)
    }

    func testNewestAccountRefreshOwnsTheResult() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let first = Task { await account.refreshAccount() }
        let firstRequest = try await nextRequest(requests)
        let second = Task { await account.refreshAccount() }
        let secondRequest = try await nextRequest(requests)
        secondRequest.respond(status: 200, body: #"{"user":{"id":"original","email":"old@example.test","usageBytes":200}}"#)
        await second.value
        firstRequest.respond(status: 200, body: #"{"user":{"id":"original","email":"old@example.test","usageBytes":100}}"#)
        await first.value
        XCTAssertEqual(account.user?.usageBytes, 200)
    }

    func testSameAccountReauthenticationRetiresAnOldRefresh() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let task = Task { await account.refreshAccount() }
        let request = try await nextRequest(requests)
        account.state = .signedOut
        account.state = .authenticating
        account.state = .ready
        request.respond(status: 403, body: #"{"error":{"code":"USER_DISABLED"}}"#)
        await task.value
        XCTAssertEqual(account.state, .ready)
        XCTAssertNil(account.entitlementDetail)
    }

    func testCurrentEntitlementFailureStillBlocksTheAccount() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let task = Task { await account.refreshAccount() }
        let request = try await nextRequest(requests)
        request.respond(status: 403, body: #"{"error":{"code":"USER_DISABLED"}}"#)
        await task.value
        XCTAssertEqual(account.state, .suspended)
        XCTAssertTrue(account.blockedWhileReady)
    }

    func testRefusedSessionStopsTheCoreAndWithdrawsItsExitsWithProtectionKept() async throws {
        var released = false
        var coreStops = 0
        var exitsWithdrawn = false
        var catalogsInstalled = 0
        var resumes: [Bool] = []
        let (account, transport, host, requests) = fixture(
            descriptorConsumer: { descriptor in if descriptor == nil { coreStops += 1 } },
            catalogConsumer: { _ in catalogsInstalled += 1 },
            cloudFallbackConsumer: { resume in
                // As in AppState: with no installed exit there is nothing to select.
                guard catalogsInstalled > 0 else { throw TonoAPIClient.APIError.invalidResponse }
                resumes.append(resume)
            },
            killSwitchDisarmConsumer: { released = true },
            protectionBlockedConsumer: { true }
        )
        let logUpload = SettingsKey.isNetworkLogUploadEnabled()
        AppProfile.defaults.set(false, forKey: SettingsKey.networkLogUploadEnabled)
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            ManagedExitCatalogOwnership.purge()
            AppProfile.defaults.set(logUpload, forKey: SettingsKey.networkLogUploadEnabled)
        }
        try await adoptTestAccount(account)
        // The running session's catalog carries this device's exit identity.
        ManagedExitCatalogOwnership.adopt("original")
        ManagedExitCatalogOwnership.recordInstalled(owner: "original", discard: { exitsWithdrawn = true })
        // A catalog read still in flight when the refusal arrives.
        let stale = Task { await account.refreshManagedCatalog() }
        _ = try await nextRequest(requests)
        let task = Task { await account.refreshAccount() }
        // The Worker refuses a revoked device, an expired plan, a used-up
        // allowance and a disabled account alike: 401, and 401 on renewal.
        let request = try await nextRequest(requests)
        request.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let renewal = try await nextRequest(requests)
        renewal.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        await task.value
        let deadline = Date().addingTimeInterval(2)
        while coreStops == 0, Date() < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertEqual(account.state, .suspended)
        XCTAssertTrue(exitsWithdrawn, "a refused account's cached exits must not stay installed")
        XCTAssertFalse(ManagedExitCatalogOwnership.accepts("original"), "no exit may be installed for a refused account")
        XCTAssertEqual(coreStops, 1, "the running Core must stop")
        XCTAssertFalse(released, "a suspension must not release PF/DNS protection")

        // Renewed: the same session is accepted again. The in-app flag still
        // says Protected Offline, but the helper confirms a release made
        // outside the app, so the resume must not re-arm.
        account.protectionReleaseConsumer = { .confirmed(requiresProtectionRecovery: false) }
        let recheck = Task { await account.refreshAccount() }
        let renewed = try await nextRequest(requests)
        XCTAssertTrue(renewed.request.url?.path.hasSuffix("/auth/refresh") == true)
        renewed.respond(status: 200, body: #"{"accessToken":"renewed-access","refreshToken":"renewed-refresh"}"#)
        let reread = try await nextRequest(requests)
        reread.respond(status: 200, body: #"{"user":{"id":"original","email":"old@example.test"}}"#)
        let fresh = try await nextRequest(requests)
        XCTAssertTrue(fresh.request.url?.path.hasSuffix("/exit-catalog") == true, "re-acceptance must fetch a fresh catalog, not join the read from before the block")
        fresh.respond(status: 200, body: #"{"revision":1,"yaml":"fixture","sha256":"fixture"}"#)
        await recheck.value
        _ = await stale.value
        XCTAssertEqual(account.state, .ready)
        XCTAssertEqual(catalogsInstalled, 1, "only the fresh catalog may install")
        XCTAssertEqual(resumes, [false], "a helper-confirmed release must not be re-armed")
        XCTAssertFalse(released)
        await account.stopRuntime()
    }

    func testSuspensionStopsTheRunningNetworkLogUploader() async throws {
        let (account, transport, host, requests) = fixture()
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            try? FileManager.default.removeItem(at: directory)
        }
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        try await adoptTestAccount(account)
        // An empty log: the running loop sends nothing of its own here.
        let uploader = DiagnosticsLogUploader(
            auditLogURL: directory.appendingPathComponent("audit.jsonl"),
            isEnabled: { true },
            upload: { _, _, _, _, _, _ in }
        )
        account.diagnosticsLogUploader = uploader
        await uploader.start()
        let task = Task { await account.refreshAccount() }
        let request = try await nextRequest(requests)
        request.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let renewal = try await nextRequest(requests)
        renewal.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        await task.value
        XCTAssertEqual(account.state, .suspended)
        var running = await uploader.isRunning
        let deadline = Date().addingTimeInterval(2)
        while running, Date() < deadline {
            try await Task.sleep(for: .milliseconds(10))
            running = await uploader.isRunning
        }
        XCTAssertFalse(running, "a suspended account's uploader would retry a refused token renewal every sweep")
        await uploader.stop()
    }

    func testCheckAgainDoesNotResumeIntoAHelperRepairTheUserDidNotAskFor() async throws {
        var resumes: [Bool] = []
        let (account, transport, host, requests) = fixture(
            cloudFallbackConsumer: { resumes.append($0) },
            protectionBlockedConsumer: { true }
        )
        let logUpload = SettingsKey.isNetworkLogUploadEnabled()
        AppProfile.defaults.set(false, forKey: SettingsKey.networkLogUploadEnabled)
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            ManagedExitCatalogOwnership.purge()
            AppProfile.defaults.set(logUpload, forKey: SettingsKey.networkLogUploadEnabled)
        }
        try await adoptTestAccount(account)
        account.enterEntitlementBlock(detail: nil)
        // Protected Offline, and the helper rejects this app: a resumed
        // connect would go straight to the helper repair and its admin prompt.
        account.protectionReleaseConsumer = { .rejected }
        let recheck = Task { await account.refreshAccount() }
        let reread = try await nextRequest(requests)
        reread.respond(status: 200, body: "{\"user\":\(Self.originalUser)}")
        let fresh = try await nextRequest(requests)
        XCTAssertTrue(fresh.request.url?.path.hasSuffix("/exit-catalog") == true)
        fresh.respond(status: 200, body: #"{"revision":1,"yaml":"fixture","sha256":"fixture"}"#)
        await recheck.value
        XCTAssertEqual(account.state, .ready)
        XCTAssertEqual(resumes, [false], "Check again must not reconnect into an administrator prompt")
        await account.stopRuntime()
    }

    /// 535R-C-F3: a refusal heard while a runtime start awaits suspends the
    /// account. The stale start must not then mark it ready (or report its
    /// own failure) over `.suspended`.
    func testARefusalDuringARuntimeStartIsNotOverwrittenByThatStart() async throws {
        var account: AccountSession?
        var refuseDuringStart = false
        let (session, transport, host, _) = fixture(
            descriptorConsumer: { descriptor in
                // The start withdraws the descriptor first; the refusal lands
                // while it waits for that.
                guard descriptor == nil, refuseDuringStart, let account else { return }
                refuseDuringStart = false
                account.enterEntitlementBlock(detail: nil)
            },
            cloudFallbackConsumer: { _ in }
        )
        account = session
        let logUpload = SettingsKey.isNetworkLogUploadEnabled()
        AppProfile.defaults.set(false, forKey: SettingsKey.networkLogUploadEnabled)
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            ManagedExitCatalogOwnership.purge()
            AppProfile.defaults.set(logUpload, forKey: SettingsKey.networkLogUploadEnabled)
        }
        try await adoptTestAccount(session)
        refuseDuringStart = true
        await session.startCloudOnlyRuntime()
        XCTAssertEqual(session.state, .suspended, "the refusal owns the state, not the start it interrupted")
        await session.stopRuntime()
    }

    /// 535R-C-F3 (#653 review codex:F1): a refusal heard while `fail` cleans
    /// up after a stale start suspends the account. The failure must not then
    /// replace `.suspended` with its error.
    func testARefusalDuringFailureCleanupIsNotOverwrittenByThatFailure() async throws {
        var account: AccountSession?
        var refuseDuringCleanup = false
        let (session, transport, host, _) = fixture(
            descriptorConsumer: { descriptor in
                // The cleanup withdraws the descriptor; the refusal lands
                // while it waits for that.
                guard descriptor == nil, refuseDuringCleanup, let account else { return }
                refuseDuringCleanup = false
                account.enterEntitlementBlock(detail: nil)
            }
        )
        account = session
        let logUpload = SettingsKey.isNetworkLogUploadEnabled()
        AppProfile.defaults.set(false, forKey: SettingsKey.networkLogUploadEnabled)
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            ManagedExitCatalogOwnership.purge()
            AppProfile.defaults.set(logUpload, forKey: SettingsKey.networkLogUploadEnabled)
        }
        try await adoptTestAccount(session)
        refuseDuringCleanup = true
        await session.fail(TonoSidecarService.Error.commandFailed("Managed cloud catalog is unavailable."))
        XCTAssertEqual(session.state, .suspended, "the refusal owns the state, not the failure it interrupted")
    }

    func testExplicitInvalidationRetiresReadBeforeUserIsCleared() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let task = Task { await account.refreshAccount() }
        let request = try await nextRequest(requests)
        // Logout/stop retire reads before their first asynchronous cleanup,
        // while the old user is still displayed. Do not run real teardown here.
        account.invalidateAccountReads()
        request.respond(status: 403, body: #"{"error":{"code":"USER_DISABLED"}}"#)
        await task.value
        XCTAssertEqual(account.state, .ready)
        XCTAssertNil(account.entitlementDetail)
    }

    func testLateCatalogDoesNotReachConsumerForAnotherAccount() async throws {
        var consumed = 0
        let (account, transport, host, requests) = fixture(catalogConsumer: { _ in consumed += 1 })
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let task = Task { await account.refreshManagedCatalog() }
        let request = try await nextRequest(requests)
        account.user = try JSONDecoder().decode(TonoUser.self, from: Data(#"{"id":"replacement","email":"new@example.test"}"#.utf8))
        request.respond(status: 200, body: #"{"revision":1,"yaml":"fixture","sha256":"fixture"}"#)
        let accepted = await task.value
        XCTAssertFalse(accepted)
        XCTAssertEqual(consumed, 0)
        XCTAssertNil(account.lastCatalogFailureMessage)
    }

    func testCancelledPolicyReadDoesNotInventAnOutage() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let task = Task { await account.refreshManagedTrafficPolicy(attempts: 3) }
        _ = try await nextRequest(requests)
        task.cancel()
        let accepted = await task.value
        XCTAssertFalse(accepted)
        XCTAssertNil(account.lastTrafficPolicyFailureMessage)
    }

    func testCurrentCatalogStillReachesItsConsumer() async throws {
        var consumed = 0
        let (account, transport, host, requests) = fixture(catalogConsumer: { _ in consumed += 1 })
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let task = Task { await account.refreshManagedCatalog() }
        let request = try await nextRequest(requests)
        request.respond(status: 200, body: #"{"revision":1,"yaml":"fixture","sha256":"fixture"}"#)
        let accepted = await task.value
        XCTAssertTrue(accepted)
        XCTAssertEqual(consumed, 1)
        XCTAssertNil(account.catalogRefreshTask)
    }

    func testCurrentPolicyStillReachesItsConsumer() async throws {
        var consumed = 0
        let (account, transport, host, requests) = fixture(trafficPolicyConsumer: { policy in consumed += 1; return policy.revision })
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let task = Task { await account.refreshManagedTrafficPolicy() }
        let request = try await nextRequest(requests)
        request.respond(status: 200, body: #"{"revision":7,"json":"fixture","sha256":"fixture"}"#)
        let accepted = await task.value
        XCTAssertTrue(accepted)
        XCTAssertEqual(consumed, 1)
        XCTAssertEqual(account.lastTrafficPolicyRevision, 7)
    }

    func testLatePolicySuccessDoesNotReachNewAccountConsumer() async throws {
        var consumed = 0
        let (account, transport, host, requests) = fixture(trafficPolicyConsumer: { policy in consumed += 1; return policy.revision })
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let task = Task { await account.refreshManagedTrafficPolicy() }
        let request = try await nextRequest(requests)
        account.user = nil
        account.state = .signedOut
        request.respond(status: 200, body: #"{"revision":7,"json":"fixture","sha256":"fixture"}"#)
        let accepted = await task.value
        XCTAssertFalse(accepted)
        XCTAssertEqual(consumed, 0)
        XCTAssertNil(account.lastTrafficPolicyRevision)
    }

    func testCurrentPolicyFailureStillReportsAnOutage() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let task = Task { await account.refreshManagedTrafficPolicy() }
        let request = try await nextRequest(requests)
        request.respond(status: 400, body: #"{"error":{"message":"current failure"}}"#)
        let accepted = await task.value
        XCTAssertFalse(accepted)
        XCTAssertEqual(account.lastTrafficPolicyFailureMessage, "current failure")
    }

    func testSignedOutSessionDoesNotFetchAuthenticatedCatalogOrPolicy() async {
        let (account, transport, host, _) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        let catalog = await account.refreshManagedCatalog()
        let policy = await account.refreshManagedTrafficPolicy()
        XCTAssertFalse(catalog)
        XCTAssertFalse(policy)
        XCTAssertNil(account.catalogRefreshTask)
        XCTAssertNil(account.lastCatalogFailureMessage)
        XCTAssertNil(account.lastTrafficPolicyFailureMessage)
    }

    func testLeavingAndReturningToSameUserRetiresTheOldRefresh() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let original = account.user
        let task = Task { await account.refreshAccount() }
        let request = try await nextRequest(requests)
        account.user = nil
        account.user = original
        request.respond(status: 403, body: #"{"error":{"code":"USER_DISABLED"}}"#)
        await task.value
        XCTAssertEqual(account.state, .ready)
        XCTAssertNil(account.entitlementDetail)
    }

    func testLateUnauthorizedAfterTokenRefreshDoesNotSuspendSignedOutAccount() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let task = Task { await account.refreshAccount() }
        let request = try await nextRequest(requests)
        request.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let renewal = try await nextRequest(requests)
        XCTAssertTrue(renewal.request.url?.path.hasSuffix("/auth/refresh") == true)
        account.user = nil
        account.state = .signedOut
        renewal.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        await task.value
        XCTAssertEqual(account.state, .signedOut)
        XCTAssertNil(account.entitlementDetail)
    }

    func testBackgroundUploadRefusedSessionSuspendsAndKeepsProtection() async throws {
        var released = false
        let (account, transport, host, requests) = fixture(killSwitchDisarmConsumer: { released = true })
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        AppProfile.defaults.removeObject(forKey: TelemetryOutbox.key)
        account.periodicTelemetryConsent = { true }
        let upload = Task { await account.uploadPeriodicTelemetryWindow() }
        // The Worker refuses an expired plan, a used-up allowance, a disabled
        // account and a revoked device alike: 401 on the request and on its
        // token renewal.
        let window = try await nextRequest(requests)
        window.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let renewal = try await nextRequest(requests)
        XCTAssertTrue(renewal.request.url?.path.hasSuffix("/auth/refresh") == true)
        // Whatever is sent after that refusal meets a transient outage, which
        // must not undo the refusal already seen.
        HeldAccountProtocol.install(host) { request in
            request.respond(status: 503, body: #"{"error":{"message":"offline"}}"#)
        }
        renewal.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        await upload.value
        XCTAssertFalse(released, "a refused session must not release PF/DNS protection")
        XCTAssertEqual(account.state, .suspended)
        XCTAssertTrue(account.blockedWhileReady)
        XCTAssertEqual(account.user?.id, "original")
    }

    func testLaunchRefusedSessionSignsOutAndKeepsProtection() async throws {
        var released = false
        let (account, transport, host, _) = fixture(killSwitchDisarmConsumer: { released = true })
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        // Launch restore after crash cleanup kept protection armed and `me`
        // plus its renewal were refused. restore() itself needs the privileged
        // helper, so its catch is driven directly.
        account.state = .restoring
        account.shouldResumeProtection = true
        HeldAccountProtocol.install(host) { request in
            request.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        }
        await account.fail(TonoAPIClient.APIError.unauthorized, signsOutOnUnauthorized: true)
        XCTAssertFalse(released, "a refused session must not release PF/DNS protection")
        XCTAssertEqual(account.state, .signedOut)
        XCTAssertNil(account.user)
        XCTAssertNil(try testKeychain(host).string(for: .refreshToken))
        XCTAssertTrue(account.shouldResumeProtection)
    }

    /// #582 M1: a launch that cannot reach Tono restores Ready, offline, on a
    /// grant bound to this session's token and to the catalog in memory; a
    /// grant that records a refusal keeps it from Ready.
    func testUnreachableRestoreIsReadyOfflineOnlyOnAGrantMatchingMemory() async throws {
        let directory = Self.offlineGrantDirectory("m1")
        let installed = InstalledCatalogDigests(catalogSha256: "catalog-a", routingSha256: "routing-a")
        let (account, transport, host, _) = fixture(
            offlineGate: OfflineGrantGate(directory: directory),
            installedCatalogConsumer: { installed }
        )
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            ManagedExitCatalogOwnership.purge()
            try? FileManager.default.removeItem(at: directory)
        }
        try await adoptTestAccount(account)
        XCTAssertTrue(account.api.offlineGate.writeGrant(Self.adoptedSessionGrant))
        // Relaunch: the session token is hydrated, the account is not known
        // yet, and the control plane is blackholed.
        account.user = nil
        account.state = .restoring
        HeldAccountProtocol.install(host) { request in
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost))
        }
        let unreachable: Error
        do {
            _ = try await account.api.me()
            return XCTFail("a blackholed control plane cannot answer")
        } catch {
            unreachable = error
        }

        await account.settleRestoreFailure(unreachable)
        XCTAssertEqual(account.state, .ready, "a grant matching memory restores Ready offline")
        XCTAssertEqual(account.offlineVerifiedAt, Date(timeIntervalSince1970: 1))

        let revokedThisSession = #"{"verdict":"revoked","reason":"refused","at":2000,"tokenSha256":""#
            + OfflineGrantGate.tokenDigest("test-only-refresh") + #""}"#
        try ConfigStorage.shared.writeSensitive(
            Data(revokedThisSession.utf8),
            to: directory.appendingPathComponent(OfflineGrantGate.fileName)
        )
        account.state = .restoring
        await account.settleRestoreFailure(unreachable)
        XCTAssertEqual(account.state, .suspended, "a revoked grant is not Ready")
        XCTAssertNil(account.offlineVerifiedAt)
    }

    /// R612-O5: a restore that cannot reach Tono and finds no offline grant
    /// leaves the account in error with the cached catalog still in memory.
    /// Connect, the entry every protected reconnect takes, must refuse it
    /// rather than dial that cached exit.
    func testUnreachableRestoreWithoutAGrantKeepsConnectRefused() async throws {
        let directory = Self.offlineGrantDirectory("o5")
        let installed = InstalledCatalogDigests(catalogSha256: "catalog-a", routingSha256: "routing-a")
        let (account, transport, host, _) = fixture(
            offlineGate: OfflineGrantGate(directory: directory),
            installedCatalogConsumer: { installed }
        )
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            ManagedExitCatalogOwnership.purge()
            try? FileManager.default.removeItem(at: directory)
        }
        try await adoptTestAccount(account)
        // Relaunch with no grant on disk and the control plane blackholed.
        account.user = nil
        account.state = .restoring
        HeldAccountProtocol.install(host) { request in
            request.client?.urlProtocol(request, didFailWithError: URLError(.cannotConnectToHost))
        }
        let unreachable: Error
        do {
            _ = try await account.api.me()
            return XCTFail("a blackholed control plane cannot answer")
        } catch {
            unreachable = error
        }

        await account.settleRestoreFailure(unreachable)
        guard case .error = account.state else {
            return XCTFail("no grant admits this launch offline; got \(account.state)")
        }
        XCTAssertNotNil(
            account.api.offlineGate.connectRefusal(
                catalogDigest: installed.catalogSha256,
                routingToken: installed.routingSha256
            ),
            "Connect must not dial the cached exit of a session Tono neither verified nor admitted offline"
        )
    }

    /// R612-O5: clearing the account (sign-out, account loss) withdraws
    /// Tono's acceptance of its session; Connect must not read a signed-out
    /// session as verified online.
    func testClearingTheAccountWithdrawsItsOnlineAcceptance() async throws {
        let directory = Self.offlineGrantDirectory("o5-sign-out")
        let (account, transport, host, _) = fixture(offlineGate: OfflineGrantGate(directory: directory))
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            ManagedExitCatalogOwnership.purge()
            try? FileManager.default.removeItem(at: directory)
        }
        try await adoptTestAccount(account)
        XCTAssertNil(
            account.api.offlineGate.connectRefusal(catalogDigest: "catalog-a", routingToken: "routing-a"),
            "a sign-in is Tono accepting the session"
        )

        account.clearAccount()

        XCTAssertNotNil(
            account.api.offlineGate.connectRefusal(catalogDigest: "catalog-a", routingToken: "routing-a"),
            "a signed-out session is not accepted online"
        )
    }

    /// #582 M2: the server refusing this session's own renewal overwrites the
    /// offline grant with a revoked verdict. The file is never deleted.
    func testARefusedRenewalOverwritesTheOfflineGrantAsRevoked() async throws {
        let directory = Self.offlineGrantDirectory("m2")
        let (account, transport, host, requests) = fixture(offlineGate: OfflineGrantGate(directory: directory))
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            ManagedExitCatalogOwnership.purge()
            try? FileManager.default.removeItem(at: directory)
        }
        try await adoptTestAccount(account)
        XCTAssertTrue(account.api.offlineGate.writeGrant(Self.adoptedSessionGrant))
        let read = Task { try await account.api.me() }
        let me = try await nextRequest(requests)
        me.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let renewal = try await nextRequest(requests)
        XCTAssertTrue(renewal.request.url?.path.hasSuffix("/auth/refresh") == true)
        renewal.respond(status: 401, body: #"{"error":{"code":"INVALID_REFRESH_TOKEN","message":"Invalid or expired refresh token"}}"#)
        _ = await read.result

        let written = try Data(contentsOf: directory.appendingPathComponent(OfflineGrantGate.fileName))
        let record = try XCTUnwrap(JSONSerialization.jsonObject(with: written) as? [String: Any])
        XCTAssertEqual(record["verdict"] as? String, "revoked", "the refusal must overwrite the grant on disk")
    }

    /// #582: a refused renewal whose body is cut off is still the server's
    /// answer. It revokes the offline grant and is not an unreachable Tono.
    func testARefusedRenewalWithACutOffBodyStillRevokesTheOfflineGrant() async throws {
        let directory = Self.offlineGrantDirectory("cut-off")
        let (account, transport, host, requests) = fixture(offlineGate: OfflineGrantGate(directory: directory))
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            ManagedExitCatalogOwnership.purge()
            try? FileManager.default.removeItem(at: directory)
        }
        try await adoptTestAccount(account)
        XCTAssertTrue(account.api.offlineGate.writeGrant(Self.adoptedSessionGrant))
        let read = Task { try await account.api.me() }
        let me = try await nextRequest(requests)
        me.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let renewal = try await nextRequest(requests)
        XCTAssertTrue(renewal.request.url?.path.hasSuffix("/auth/refresh") == true)
        let refused = HTTPURLResponse(url: renewal.request.url!, statusCode: 401, httpVersion: "HTTP/1.1", headerFields: ["Content-Type": "application/json"])!
        renewal.client?.urlProtocol(renewal, didReceive: refused, cacheStoragePolicy: .notAllowed)
        renewal.client?.urlProtocol(renewal, didFailWithError: URLError(.networkConnectionLost))
        let outcome = await read.result
        if case let .failure(error) = outcome, let apiError = error as? TonoAPIClient.APIError {
            switch apiError {
            case .transport, .unreachable:
                XCTFail("a refused renewal is not an unreachable Tono")
            default:
                break
            }
        }

        let written = try Data(contentsOf: directory.appendingPathComponent(OfflineGrantGate.fileName))
        let record = try XCTUnwrap(JSONSerialization.jsonObject(with: written) as? [String: Any])
        XCTAssertEqual(record["verdict"] as? String, "revoked", "the cut-off refusal must overwrite the grant on disk")
    }

    func testSignInKeepsTheArmedAndResumeIntentsUnlessTheHelperConfirmsRelease() async {
        let (account, transport, host, _) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); KillSwitchService.isArmed = false }
        // A launch 401 kept crash recovery's armed and resume intents; a root
        // emergency disarm since then is known only to the helper, and cannot
        // clear this user's defaults. The status seam stands in for the IPC.
        let app = AppState()
        var helperStatus = KillSwitchService.StatusObservation.unavailable
        var runtime = NetworkProtectionOperations()
        runtime.refreshKillSwitchStatus = { helperStatus }
        app.networkProtection = runtime
        account.protectionReleaseConsumer = { await app.acceptConfirmedProtectionReleaseBeforeSignIn() }
        KillSwitchService.isArmed = true
        account.shouldResumeProtection = true
        await account.retireResumeIntentIfProtectionReleased()
        XCTAssertTrue(account.shouldResumeProtection, "an unreachable helper is no evidence of a release")
        XCTAssertTrue(KillSwitchService.isArmed, "an unreachable helper must not loosen the armed intent")
        helperStatus = .confirmed(requiresProtectionRecovery: false)
        await account.retireResumeIntentIfProtectionReleased()
        XCTAssertFalse(account.shouldResumeProtection, "a confirmed release must not be re-armed by the next sign-in")
        XCTAssertFalse(KillSwitchService.isArmed, "a confirmed release must not be re-armed at the next sleep")
        // A Protected Offline native-update recovery arms without a resume intent.
        KillSwitchService.isArmed = true
        await account.retireResumeIntentIfProtectionReleased()
        XCTAssertFalse(KillSwitchService.isArmed, "an armed intent alone must still meet a confirmed release")
    }

    func testFreshAuthenticationRetiresOnlyAProvenOrphanAIHomeMode() async throws {
        let defaults = AppProfile.defaults
        let savedSession = defaults.object(forKey: SettingsKey.routingSession)
        let savedPreference = defaults.object(forKey: SettingsKey.desktopRoutingMode)
        let savedStrict = defaults.object(forKey: "strictRoutingSessionIntent")
        let savedArmed = KillSwitchService.isArmed
        let savedReassert = KillSwitchService.needsSessionExceptionReassert
        let savedUpdatePending = RuntimeCleanup.nativeUpdatePending
        let savedUpdateBlock = RuntimeCleanup.nativeUpdateBlocksConnect
        let savedLaunchConsumer = RuntimeCleanup.launchProtectionConsumer
        let savedTeardownObserver = ManagedExitCatalogOwnership.accountTeardownObserver
        defer {
            defaults.set(savedSession, forKey: SettingsKey.routingSession)
            defaults.set(savedPreference, forKey: SettingsKey.desktopRoutingMode)
            defaults.set(savedStrict, forKey: "strictRoutingSessionIntent")
            KillSwitchService.isArmed = savedArmed
            KillSwitchService.needsSessionExceptionReassert = savedReassert
            RuntimeCleanup.nativeUpdatePending = savedUpdatePending
            RuntimeCleanup.nativeUpdateBlocksConnect = savedUpdateBlock
            RuntimeCleanup.launchProtectionConsumer = savedLaunchConsumer
            ManagedExitCatalogOwnership.accountTeardownObserver = savedTeardownObserver
        }
        // Seed before construction: clearing disk alone must not leave the
        // coordinator's already-loaded AI Home admission behind.
        defaults.set("ai-home", forKey: SettingsKey.routingSession)
        defaults.removeObject(forKey: SettingsKey.desktopRoutingMode)
        defaults.removeObject(forKey: "strictRoutingSessionIntent")
        KillSwitchService.isArmed = false
        RuntimeCleanup.nativeUpdatePending = false
        RuntimeCleanup.nativeUpdateBlocksConnect = false
        let app = AppState()
        var catalog: TonoExitCatalogResponse?
        var admitted: String?
        var memoryAtAdmission: String?
        var diskAtAdmission: String?
        var runtimeAdmissions = 0
        let (account, transport, host, _) = fixture(
            catalogConsumer: { catalog = $0 },
            cloudFallbackConsumer: { _ in
                guard let catalog else { throw TonoAPIClient.APIError.invalidResponse }
                memoryAtAdmission = app.connectionCoordinator.capturedRoutingMode
                diskAtAdmission = defaults.string(forKey: SettingsKey.routingSession)
                admitted = try DesktopRoutingModeAdmission.admit(
                    held: memoryAtAdmission,
                    saved: defaults.object(forKey: SettingsKey.desktopRoutingMode),
                    homeAvailable: catalog.routing?.homeSocks5 != nil
                )
                runtimeAdmissions += 1
            }
        )
        defer {
            account.catalogSyncTask?.cancel()
            account.deviceRefreshTask?.cancel()
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            account.clearAccount()
        }
        account.systemSleeping = true // no periodic background reads in this fixture
        HeldAccountProtocol.install(host) { request in
            switch request.request.url?.path {
            case "/api/v1/me":
                request.respond(status: 200, body: #"{"user":{"id":"original","email":"old@example.test"}}"#)
            case "/api/v1/exit-catalog":
                request.respond(status: 200, body: #"{"revision":1,"yaml":"fixture","sha256":"fixture"}"#)
            case "/api/v1/devices":
                request.respond(status: 200, body: #"{"devices":[]}"#)
            default:
                XCTFail("unexpected request: \(request.request.url?.path ?? "nil")")
                request.respond(status: 500, body: "{}")
            }
        }
        let user = try JSONDecoder().decode(TonoUser.self, from: Data(Self.originalUser.utf8))
        let response = TonoAuthResponse(
            accessToken: "orphan-access", refreshToken: "orphan-refresh",
            user: user, device: nil, enrollment: nil
        )
        var helperStatus = KillSwitchService.StatusObservation.unavailable
        var selectiveHeld = false
        var selectiveError = false
        var selectiveReads = 0
        var releaseCalls: [String] = []
        var protection = NetworkProtectionOperations()
        protection.refreshKillSwitchStatus = { helperStatus }
        protection.selectiveAIRecoveryPending = {
            selectiveReads += 1
            if selectiveError { throw URLError(.cannotConnectToHost) }
            return selectiveHeld
        }
        protection.disarm = { releaseCalls.append("disarm") }
        protection.releaseAfterFailure = { releaseCalls.append("automatic-release") }
        protection.restoreDNS = { releaseCalls.append("dns"); return true }
        protection.repairForRelease = { releaseCalls.append("repair") }
        app.networkProtection = protection
        account.protectionReleaseConsumer = {
            await app.acceptConfirmedProtectionReleaseBeforeSignIn()
        }
        var freshCalls = 0
        account.freshAuthenticationProtectionReleaseConsumer = { isCurrent in
            freshCalls += 1
            return await app.acceptConfirmedProtectionReleaseBeforeSignIn(
                retireOrphanAIHome: true, authenticationIsCurrent: isCurrent
            )
        }
        func signIn(resume: Bool = true) async {
            await account.deviceRefreshTask?.value
            account.clearAccount()
            account.state = .signedOut
            account.shouldResumeProtection = resume
            catalog = nil
            admitted = nil
            await account.authenticate { response }
            await account.deviceRefreshTask?.value
        }
        func assertHeld(file: StaticString = #filePath, line: UInt = #line) throws {
            XCTAssertEqual(app.connectionCoordinator.capturedRoutingMode, "ai-home", file: file, line: line)
            XCTAssertEqual(defaults.string(forKey: SettingsKey.routingSession), "ai-home", file: file, line: line)
            XCTAssertEqual(try DesktopRoutingModeAdmission.admit(
                held: app.connectionCoordinator.capturedRoutingMode, saved: nil, homeAvailable: false
            ), "ai-home", file: file, line: line)
        }
        func seedOrphan() {
            defaults.set("ai-home", forKey: SettingsKey.routingSession)
            app.connectionCoordinator.capturedRoutingMode = "ai-home"
        }

        await signIn() // unavailable is not proof of release
        try assertHeld()
        helperStatus = .rejected
        await signIn()
        try assertHeld()
        helperStatus = .confirmed(requiresProtectionRecovery: true)
        await signIn()
        try assertHeld()
        helperStatus = .confirmed(requiresProtectionRecovery: false)
        selectiveHeld = true
        app.selectiveAIRecoveryPending = false // the default/cache cannot prove an absent hold
        await signIn()
        try assertHeld()
        selectiveHeld = false
        selectiveError = true
        await signIn()
        try assertHeld()
        selectiveError = false

        app.isConnecting = true
        await signIn()
        try assertHeld()
        app.isConnecting = false
        app.isDisconnecting = true
        await signIn()
        try assertHeld()
        app.isDisconnecting = false
        app.nativeUpdatePending = true
        await signIn()
        try assertHeld()
        app.nativeUpdatePending = false
        defaults.set(true, forKey: "strictRoutingSessionIntent")
        await signIn()
        try assertHeld()
        XCTAssertTrue(defaults.bool(forKey: "strictRoutingSessionIntent"))
        defaults.removeObject(forKey: "strictRoutingSessionIntent")

        let broadEntered = AccountResponseGate()
        let broadReturn = AccountResponseGate()
        app.networkProtection.refreshKillSwitchStatus = {
            broadEntered.open()
            await broadReturn.wait()
            return .confirmed(requiresProtectionRecovery: false)
        }
        let overtaken = Task { await signIn() }
        await broadEntered.wait()
        app.connectionCoordinator.bumpGeneration()
        broadReturn.open()
        await overtaken.value
        try assertHeld()
        app.networkProtection = protection

        // Check again belongs to the existing account, not a new admission.
        account.state = .suspended
        account.blockedWhileReady = true
        account.shouldResumeProtection = true
        let callsBeforeRecheck = freshCalls
        await account.refreshAccount()
        XCTAssertEqual(account.state, .ready)
        XCTAssertFalse(account.shouldResumeProtection)
        XCTAssertEqual(freshCalls, callsBeforeRecheck)
        try assertHeld()
        await account.authenticate { response } // same-account reauthentication too
        try assertHeld()

        // The old implementation skips a record-only sign-in entirely. RED
        // must reach this actual no-Home admission assertion, not a missing API.
        KillSwitchService.isArmed = false
        let readsBeforeSuccess = selectiveReads
        await signIn(resume: false)
        XCTAssertEqual(admitted, "stable", "a fresh no-Home account must not inherit a proven orphan AI Home session")
        guard admitted == "stable" else { return }
        XCTAssertNil(memoryAtAdmission)
        XCTAssertNil(diskAtAdmission)
        XCTAssertEqual(selectiveReads, readsBeforeSuccess + 1)
        XCTAssertNil(defaults.object(forKey: SettingsKey.desktopRoutingMode))
        XCTAssertFalse(defaults.bool(forKey: "strictRoutingSessionIntent"))

        // Activation may have accepted exactly this release while sign-in's
        // broad read was held. The selective proof still has to be fresh.
        seedOrphan()
        let sameReleaseEntered = AccountResponseGate()
        let sameReleaseReturn = AccountResponseGate()
        app.networkProtection.refreshKillSwitchStatus = {
            sameReleaseEntered.open()
            await sameReleaseReturn.wait()
            return .confirmed(requiresProtectionRecovery: false)
        }
        var selectiveGeneration: UInt64?
        app.networkProtection.selectiveAIRecoveryPending = {
            selectiveGeneration = app.connectionCoordinator.protectionOperationGeneration
            return false
        }
        let sameRelease = Task { await signIn(resume: false) }
        await sameReleaseEntered.wait()
        app.acceptConfirmedExternalProtectionRelease()
        let acceptedGeneration = app.connectionCoordinator.protectionOperationGeneration
        sameReleaseReturn.open()
        await sameRelease.value
        XCTAssertEqual(admitted, "stable")
        XCTAssertEqual(selectiveGeneration, acceptedGeneration)
        XCTAssertNil(app.connectionCoordinator.capturedRoutingMode)
        XCTAssertNil(defaults.string(forKey: SettingsKey.routingSession))

        seedOrphan()
        app.networkProtection = protection
        let selectiveEntered = AccountResponseGate()
        let selectiveReturn = AccountResponseGate()
        app.networkProtection.selectiveAIRecoveryPending = {
            selectiveEntered.open()
            await selectiveReturn.wait()
            return false
        }
        let changedDuringSelective = Task { await signIn() }
        await selectiveEntered.wait()
        app.connectionCoordinator.bumpGeneration()
        selectiveReturn.open()
        await changedDuringSelective.value
        try assertHeld()

        app.networkProtection = protection
        app.networkProtection.selectiveAIRecoveryPending = {
            account.invalidateAccountReads()
            return false
        }
        let admissionsBeforeRetirement = runtimeAdmissions
        await signIn()
        try assertHeld()
        XCTAssertEqual(runtimeAdmissions, admissionsBeforeRetirement, "obsolete authentication cannot start a runtime")

        app.networkProtection = protection
        let cancelledEntered = AccountResponseGate()
        let cancelledReturn = AccountResponseGate()
        app.networkProtection.selectiveAIRecoveryPending = {
            cancelledEntered.open()
            await cancelledReturn.wait()
            return false
        }
        let cancelled = Task { await signIn() }
        await cancelledEntered.wait()
        cancelled.cancel()
        cancelledReturn.open()
        await cancelled.value
        try assertHeld()
        XCTAssertEqual(runtimeAdmissions, admissionsBeforeRetirement)
        XCTAssertTrue(releaseCalls.isEmpty, "authentication observes protection; it never disarms, restores DNS or repairs")
    }

    private func adoptReplacementCredentials(_ account: AccountSession) async throws {
        let replacement = try JSONDecoder().decode(TonoUser.self, from: Data(#"{"id":"replacement","email":"new@example.test"}"#.utf8))
        try await account.api.adopt(TonoAuthResponse(
            accessToken: "replacement-access", refreshToken: "replacement-refresh",
            user: replacement, device: nil, enrollment: nil
        ))
    }

    private func assertCancelled(_ result: Result<TonoMeResponse, Error>, file: StaticString = #filePath, line: UInt = #line) {
        switch result {
        case .success: XCTFail("An obsolete authenticated request must be cancelled", file: file, line: line)
        case .failure(let error): XCTAssertTrue(error is CancellationError, "Unexpected error: \(error)", file: file, line: line)
        }
    }

    func testOldTokenRefreshCannotOverwriteNewlyAdoptedCredentials() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let read = Task { try await account.api.me() }
        let me = try await nextRequest(requests)
        me.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let refresh = try await nextRequest(requests)
        XCTAssertTrue(refresh.request.url?.path.hasSuffix("/auth/refresh") == true)
        try await adoptReplacementCredentials(account)
        HeldAccountProtocol.install(host) { request in
            request.respond(status: 200, body: #"{"user":{"id":"original","email":"old@example.test"}}"#)
        }
        refresh.respond(status: 200, body: #"{"accessToken":"old-rotated-access","refreshToken":"old-rotated-refresh"}"#)
        assertCancelled(await read.result)
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "replacement-refresh")
    }

    func testOldLogoutCannotDeleteNewlyAdoptedCredentials() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let logout = Task { await account.api.logout() }
        let request = try await nextRequest(requests)
        XCTAssertTrue(request.request.url?.path.hasSuffix("/auth/logout") == true)
        try await adoptReplacementCredentials(account)
        request.respond(status: 204, body: "")
        await logout.value
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "replacement-refresh")
    }

    func testOldUnauthorizedCannotRenewTheReplacementAccount() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let read = Task { try await account.api.me() }
        let me = try await nextRequest(requests)
        try await adoptReplacementCredentials(account)
        HeldAccountProtocol.install(host) { request in
            if request.request.url?.path.hasSuffix("/auth/refresh") == true {
                request.respond(status: 200, body: #"{"accessToken":"unexpected-access","refreshToken":"unexpected-refresh"}"#)
            } else {
                request.respond(status: 200, body: #"{"user":{"id":"replacement","email":"new@example.test"}}"#)
            }
        }
        me.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        assertCancelled(await read.result)
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "replacement-refresh")
    }

    func testLogoutPreventsLateUnauthorizedFromRotatingTheTokenBeingRevoked() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let read = Task { try await account.api.me() }
        let me = try await nextRequest(requests)
        let logout = Task { await account.api.logout() }
        let revoke = try await nextRequest(requests)
        XCTAssertTrue(revoke.request.url?.path.hasSuffix("/auth/logout") == true)
        HeldAccountProtocol.install(host) { request in
            if request.request.url?.path.hasSuffix("/auth/refresh") == true {
                request.respond(status: 200, body: #"{"accessToken":"unexpected-access","refreshToken":"unexpected-refresh"}"#)
            } else {
                request.respond(status: 200, body: #"{"user":{"id":"original","email":"old@example.test"}}"#)
            }
        }
        me.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        assertCancelled(await read.result)
        revoke.respond(status: 204, body: "")
        await logout.value
        XCTAssertNil(try testKeychain(host).string(for: .refreshToken))
    }

    func testCurrentTokenRefreshStillRotatesAndRetriesTheRead() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let read = Task { try await account.api.me() }
        let me = try await nextRequest(requests)
        me.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let refresh = try await nextRequest(requests)
        refresh.respond(status: 200, body: #"{"accessToken":"rotated-access","refreshToken":"rotated-refresh"}"#)
        let retried = try await nextRequest(requests)
        XCTAssertEqual(retried.request.value(forHTTPHeaderField: "Authorization"), "Bearer rotated-access")
        retried.respond(status: 200, body: #"{"user":{"id":"original","email":"old@example.test"}}"#)
        let response = try await read.value
        XCTAssertEqual(response.user.id, "original")
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "rotated-refresh")
    }

    func testHealthyBearerRetriesFailedRotatedTokenPersistence() async throws {
        let healthyAccess = "test.eyJleHAiOjQxMDI0NDQ4MDB9.test" // exp: 2100-01-01
        let refusal = RefuseOneTokenWrite("rotated-refresh")
        let (account, transport, host, requests) = fixture(keychainUpdate: { refusal.update($0, $1) })
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let first = Task { try await account.api.me() }
        let stale = try await nextRequest(requests)
        stale.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let renewal = try await nextRequest(requests)
        renewal.respond(status: 200, body: "{\"accessToken\":\"\(healthyAccess)\",\"refreshToken\":\"rotated-refresh\"}")
        let replay = try await nextRequest(requests)
        replay.respond(status: 200, body: "{\"user\":\(Self.originalUser)}")
        _ = try await first.value
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "test-only-refresh")

        // The next ordinary read uses the healthy bearer, without rotating it.
        // Its persistence retry must repair the credential a later launch reads.
        let second = Task { try await account.api.me() }
        let healthy = try await nextRequest(requests)
        XCTAssertTrue(healthy.request.url?.path.hasSuffix("/me") == true)
        XCTAssertEqual(healthy.request.value(forHTTPHeaderField: "Authorization"), "Bearer \(healthyAccess)")
        healthy.respond(status: 200, body: "{\"user\":\(Self.originalUser)}")
        _ = try await second.value
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "rotated-refresh")
    }

    func testExitPersistenceDrainsACancelledCallersRenewal() async throws {
        let refusal = RefuseOneTokenWrite("rotated-refresh")
        let (account, transport, host, requests) = fixture(keychainUpdate: { refusal.update($0, $1) })
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let read = Task { try await account.api.me() }
        let stale = try await nextRequest(requests)
        stale.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let renewal = try await nextRequest(requests)
        read.cancel()
        _ = await read.result

        // Cancelling the reader leaves the shared renewal alive. Exit must
        // wait for that answer before retrying the successor's refused write.
        let draining = expectation(description: "Exit observes the unfinished renewal")
        let exiting = Task {
            await account.api.finishCredentialPersistence(renewalObserved: { draining.fulfill() })
        }
        await fulfillment(of: [draining], timeout: 5)
        renewal.respond(status: 200, body: #"{"accessToken":"rotated-access","refreshToken":"rotated-refresh"}"#)
        await exiting.value
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "rotated-refresh")
    }

    /// A delayed bearer refusal must reuse the session that superseded it,
    /// including a decisive replay whose truncated 200 led to transport retry.
    func testSupersededBearerRefusalsReuseTheCurrentTokenWithoutSuspending() async throws {
        let directory = Self.offlineGrantDirectory("stale-bearer")
        let (account, transport, host, requests) = fixture(offlineGate: OfflineGrantGate(directory: directory))
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            try? FileManager.default.removeItem(at: directory)
        }
        try await adoptTestAccount(account)
        XCTAssertTrue(account.api.offlineGate.writeGrant(Self.adoptedSessionGrant))
        let first = Task { try await account.api.me() }
        let firstA = try await nextRequest(requests)
        let late = Task { try await account.api.me() }
        let lateA = try await nextRequest(requests)
        XCTAssertEqual(lateA.request.value(forHTTPHeaderField: "Authorization"), "Bearer test-only-access")

        firstA.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let refreshB = try await nextRequest(requests)
        XCTAssertTrue(refreshB.request.url?.path.hasSuffix("/auth/refresh") == true)
        refreshB.respond(status: 200, body: #"{"accessToken":"access-b","refreshToken":"refresh-b"}"#)
        let decisiveB = try await nextRequest(requests)
        XCTAssertEqual(decisiveB.request.value(forHTTPHeaderField: "Authorization"), "Bearer access-b")

        // A current B refusal legitimately renews to C. Hold that renewal so
        // the truncated replay's transport retry is still built with B.
        let rotation = Task { try await account.api.me() }
        let currentB = try await nextRequest(requests)
        XCTAssertEqual(currentB.request.value(forHTTPHeaderField: "Authorization"), "Bearer access-b")
        currentB.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let refreshC = try await nextRequest(requests)
        XCTAssertTrue(refreshC.request.url?.path.hasSuffix("/auth/refresh") == true)
        let truncated = HTTPURLResponse(url: decisiveB.request.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: ["Content-Type": "application/json"])!
        decisiveB.client?.urlProtocol(decisiveB, didReceive: truncated, cacheStoragePolicy: .notAllowed)
        decisiveB.client?.urlProtocol(decisiveB, didLoad: Data(#"{"user":"#.utf8))
        decisiveB.client?.urlProtocol(decisiveB, didFailWithError: URLError(.networkConnectionLost))
        let retriedB = try await nextRequest(requests)
        XCTAssertEqual(retriedB.request.value(forHTTPHeaderField: "Authorization"), "Bearer access-b")
        refreshC.respond(status: 200, body: #"{"accessToken":"access-c","refreshToken":"refresh-c"}"#)
        let rotatedRead = try await nextRequest(requests)
        XCTAssertEqual(rotatedRead.request.value(forHTTPHeaderField: "Authorization"), "Bearer access-c")
        rotatedRead.respond(status: 200, body: "{\"user\":\(Self.originalUser)}")
        _ = try await rotation.value

        // Even an entitlement-coded stale 401 must bypass the verdict sink
        // and error classification, then replay C without another renewal.
        lateA.respond(status: 401, body: #"{"error":{"code":"USER_DISABLED"}}"#)
        let lateReplay = try await nextRequest(requests)
        XCTAssertTrue(lateReplay.request.url?.path.hasSuffix("/me") == true)
        XCTAssertEqual(lateReplay.request.value(forHTTPHeaderField: "Authorization"), "Bearer access-c")
        lateReplay.respond(status: 200, body: "{\"user\":\(Self.originalUser)}")
        _ = try await late.value
        retriedB.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let decisiveReplay = try await nextRequest(requests)
        XCTAssertTrue(decisiveReplay.request.url?.path.hasSuffix("/me") == true)
        XCTAssertEqual(decisiveReplay.request.value(forHTTPHeaderField: "Authorization"), "Bearer access-c")
        decisiveReplay.respond(status: 200, body: "{\"user\":\(Self.originalUser)}")
        _ = try await first.value

        XCTAssertEqual(account.state, .ready)
        XCTAssertNil(account.entitlementDetail)
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "refresh-c")
        XCTAssertNil(account.api.offlineGate.connectRefusal(catalogDigest: "catalog-a", routingToken: "routing-a"))
        let written = try Data(contentsOf: directory.appendingPathComponent(OfflineGrantGate.fileName))
        let record = try XCTUnwrap(JSONSerialization.jsonObject(with: written) as? [String: Any])
        XCTAssertEqual(record["verdict"] as? String, "granted", "obsolete refusals must not revoke the offline grant")
    }

    func testLogoutCanRenewThenRevokeTheRotatedSession() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let logout = Task { await account.api.logout() }
        let first = try await nextRequest(requests)
        first.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let refresh = try await nextRequest(requests)
        XCTAssertTrue(refresh.request.url?.path.hasSuffix("/auth/refresh") == true)
        refresh.respond(status: 200, body: #"{"accessToken":"rotated-access","refreshToken":"rotated-refresh"}"#)
        let revoke = try await nextRequest(requests)
        XCTAssertTrue(revoke.request.url?.path.hasSuffix("/auth/logout") == true)
        XCTAssertEqual(revoke.request.value(forHTTPHeaderField: "Authorization"), "Bearer rotated-access")
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "rotated-refresh")
        revoke.respond(status: 204, body: "")
        await logout.value
        XCTAssertNil(try testKeychain(host).string(for: .refreshToken))
    }

    func testLogoutRejectsNewAuthenticatedReadsUntilItFinishes() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let logout = Task { await account.api.logout() }
        let revoke = try await nextRequest(requests)
        // The held revocation proves logout has entered its actor-owned phase.
        let read = Task { try await account.api.me() }
        assertCancelled(await read.result)
        revoke.respond(status: 204, body: "")
        await logout.value
        XCTAssertNil(try testKeychain(host).string(for: .refreshToken))
    }

    func testLogoutDrainsAnAlreadyRotatingTokenBeforeRevoking() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let read = Task { try await account.api.me() }
        let me = try await nextRequest(requests)
        me.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let refresh = try await nextRequest(requests)
        let logout = Task { await account.api.logout() }
        refresh.respond(status: 200, body: #"{"accessToken":"rotated-access","refreshToken":"rotated-refresh"}"#)
        let next = try await nextRequest(requests)
        // If the refresh continuation won the actor race, finish that read;
        // either legal ordering must revoke the rotated credential, not its predecessor.
        let revoke: HeldAccountProtocol
        if next.request.url?.path.hasSuffix("/me") == true {
            next.respond(status: 200, body: #"{"user":{"id":"original","email":"old@example.test"}}"#)
            revoke = try await nextRequest(requests)
        } else {
            revoke = next
        }
        XCTAssertTrue(revoke.request.url?.path.hasSuffix("/auth/logout") == true)
        XCTAssertEqual(revoke.request.value(forHTTPHeaderField: "Authorization"), "Bearer rotated-access")
        revoke.respond(status: 204, body: "")
        _ = await read.result
        await logout.value
        XCTAssertNil(try testKeychain(host).string(for: .refreshToken))
    }

    /// 535R-C-F2: Restore internet and sign-out cancel account work and wait
    /// for it. A cancelled read must stop waiting for the token renewal its
    /// 401 started instead of lasting as long as that renewal. The renewal
    /// itself runs on: the server rotates the refresh token, so the next read
    /// uses what it returned.
    func testACancelledReadStopsWaitingForItsTokenRenewal() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let read = Task { try await account.api.me() }
        let me = try await nextRequest(requests)
        me.respond(status: 401, body: #"{"error":{"code":"UNAUTHORIZED"}}"#)
        let refresh = try await nextRequest(requests)
        XCTAssertTrue(refresh.request.url?.path.hasSuffix("/auth/refresh") == true)
        let returned = expectation(description: "the cancelled read returns while its renewal is held")
        let waiter = Task { () -> Result<TonoMeResponse, Error> in
            let result = await read.result
            returned.fulfill()
            return result
        }
        read.cancel()
        await fulfillment(of: [returned], timeout: 2)
        refresh.respond(status: 200, body: #"{"accessToken":"rotated-access","refreshToken":"rotated-refresh"}"#)
        assertCancelled(await waiter.value)
        let next = Task { try await account.api.me() }
        let retried = try await nextRequest(requests)
        XCTAssertEqual(retried.request.value(forHTTPHeaderField: "Authorization"), "Bearer rotated-access")
        retried.respond(status: 200, body: "{\"user\":\(Self.originalUser)}")
        _ = try await next.value
    }

    func testInvalidAdoptionLeavesTheCurrentCredentialsUsable() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        do {
            try await account.api.adopt(TonoAuthResponse(
                accessToken: "invalid-new-access", refreshToken: nil,
                user: try XCTUnwrap(account.user), device: nil, enrollment: nil
            ))
            XCTFail("Missing refresh token must be refused")
        } catch {
            XCTAssertEqual(error as? TonoAPIClient.APIError, .invalidResponse)
        }
        let read = Task { try await account.api.me() }
        let me = try await nextRequest(requests)
        XCTAssertEqual(me.request.value(forHTTPHeaderField: "Authorization"), "Bearer test-only-access")
        me.respond(status: 200, body: #"{"user":{"id":"original","email":"old@example.test"}}"#)
        _ = try await read.value
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "test-only-refresh")
    }

    func testSignOutWhoseKeychainDeleteFailsStaysSignedOutAcrossClientRelaunch() async throws {
        let (account, transport, host, requests) = fixture(
            keychainDelete: { _ in errSecInteractionNotAllowed }
        )
        defer {
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            try? FileManager.default.removeItem(at: testSuppressionDirectory(host))
        }
        try await adoptTestAccount(account)
        let logout = Task { await account.api.logout() }
        let revoke = try await nextRequest(requests)
        XCTAssertTrue(revoke.request.url?.path.hasSuffix("/auth/logout") == true)
        revoke.respond(status: 204, body: "")
        await logout.value

        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "test-only-refresh", "the delete really failed")
        let restorable = try await account.api.hasRestorableSession()
        XCTAssertFalse(restorable)
        let relaunched = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory)
        )
        let relaunchRestorable = try await relaunched.hasRestorableSession()
        XCTAssertFalse(relaunchRestorable, "a sign-out whose delete failed must not restore the account")
    }

    func testClearAccountDropsThePreviousAccountsDiagnosticResidue() {
        let (account, transport, host, _) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        account.lastTrafficPolicyRevision = 7
        account.lastCatalogFailureMessage = "catalog failed"
        account.lastTrafficPolicyFailureMessage = "policy failed"
        account.lastConnectFailureAt = Date()
        account.lastPeriodicTelemetryAt = Date()
        account.clearAccount()
        XCTAssertNil(account.lastTrafficPolicyRevision)
        XCTAssertNil(account.lastCatalogFailureMessage)
        XCTAssertNil(account.lastTrafficPolicyFailureMessage)
        XCTAssertNil(account.lastConnectFailureAt)
        XCTAssertNil(account.lastPeriodicTelemetryAt)
    }

    func testSignOutWhoseDeleteAndTombstoneBothFailStillStaysSignedOutAcrossClientRelaunch() async throws {
        let recordsRefused = RecordSwitch()
        let (account, transport, host, requests) = fixture(
            keychainDelete: { _ in errSecInteractionNotAllowed },
            recoveryRecord: { text, url in
                if recordsRefused.isOn { throw POSIXError(.ENOSPC) }
                try RuntimeCleanup.writeSynced(text, to: url)
            }
        )
        defer {
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            try? FileManager.default.removeItem(at: testSuppressionDirectory(host))
        }
        try await adoptTestAccount(account)
        recordsRefused.turnOn()
        let logout = Task { await account.api.logout() }
        let revoke = try await nextRequest(requests)
        XCTAssertTrue(revoke.request.url?.path.hasSuffix("/auth/logout") == true)
        revoke.respond(status: 204, body: "")
        await logout.value

        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "test-only-refresh", "the delete really failed")
        XCTAssertFalse(try testKeychain(host).isRefreshTokenRestorationSuppressed(), "the tombstone really failed")
        let relaunched = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory)
        )
        let relaunchRestorable = try await relaunched.hasRestorableSession()
        XCTAssertFalse(relaunchRestorable, "without a tombstone the adoption proof must go, or the account comes back")
    }

    func testSignOutWithNoDurableRecordAtAllReportsItAndRefusesTheOldCredentialInProcess() async throws {
        let (account, transport, host, requests) = fixture(
            keychainDelete: { _ in errSecInteractionNotAllowed }
        )
        let directory = testSuppressionDirectory(host)
        defer {
            // Restore write access first so the cleanup below can remove it.
            try? FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: directory.path)
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            try? FileManager.default.removeItem(at: directory)
        }
        try await adoptTestAccount(account)
        // A directory nobody can write to refuses both the tombstone and the
        // removal of the adoption proof, on top of the failing keychain delete.
        try FileManager.default.setAttributes([.posixPermissions: 0o500], ofItemAtPath: directory.path)
        let logout = Task { await account.api.logout() }
        let revoke = try await nextRequest(requests)
        XCTAssertTrue(revoke.request.url?.path.hasSuffix("/auth/logout") == true)
        revoke.respond(status: 204, body: "")
        let durable = await logout.value

        XCTAssertFalse(durable, "nothing durable was written, and the caller must be told")
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "test-only-refresh", "the delete really failed")
        let restorable = try await account.api.hasRestorableSession()
        XCTAssertFalse(restorable, "this process must still refuse the old credential")

        account.noteSignOutDurability(durable)
        XCTAssertTrue(
            account.signInError?.contains("sign you back in after a restart") == true,
            "the notice must say a restart may restore the account"
        )
    }

    func testDurableSignOutLeavesNoSignInNotice() {
        let (account, transport, host, _) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        account.noteSignOutDurability(true)
        XCTAssertNil(account.signInError)
    }

    func testFailedSignInKeychainWriteAndDeleteSuppressesOldAccountAcrossClientRelaunch() async throws {
        let refusal = RefuseOneTokenWrite("new-refresh")
        var disarms = 0
        let (account, transport, host, _) = fixture(
            killSwitchDisarmConsumer: { disarms += 1 },
            keychainUpdate: { refusal.update($0, $1) },
            keychainDelete: { _ in errSecInteractionNotAllowed }
        )
        defer {
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            try? FileManager.default.removeItem(at: testSuppressionDirectory(host))
        }
        try await adoptTestAccount(account)
        account.shouldResumeProtection = true
        let newUser = try JSONDecoder().decode(TonoUser.self, from: Data(#"{"id":"replacement","email":"new@example.test"}"#.utf8))
        HeldAccountProtocol.install(host) { request in
            // Failed adoption now also retires the captured previous session.
            request.respond(status: request.request.url?.path.hasSuffix("auth/logout") == true ? 204 : 401, body: "{}")
        }

        await account.authenticate {
            TonoAuthResponse(
                accessToken: "new-access", refreshToken: "new-refresh",
                user: newUser, device: nil, enrollment: nil
            )
        }

        XCTAssertEqual(account.state, .signedOut)
        XCTAssertNil(account.user)
        XCTAssertEqual(account.signInError, TonoAPIClient.APIError.credentialPersistence.errorDescription)
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "test-only-refresh")
        XCTAssertTrue(try testKeychain(host).isRefreshTokenRestorationSuppressed())
        let restorable = try await account.api.hasRestorableSession()
        let digest = await account.api.currentRefreshTokenDigest()
        XCTAssertFalse(restorable)
        XCTAssertNil(digest)
        let relaunched = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory)
        )
        let relaunchRestorable = try await relaunched.hasRestorableSession()
        let relaunchDigest = await relaunched.currentRefreshTokenDigest()
        XCTAssertFalse(relaunchRestorable)
        XCTAssertNil(relaunchDigest)
        let requests = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            requests.record()
            request.respond(status: 200, body: #"{"user":{"id":"replacement","email":"new@example.test"}}"#)
        }
        do {
            _ = try await account.api.me()
            XCTFail("The failed adoption must not retain an access token")
        } catch {
            XCTAssertEqual(error as? TonoAPIClient.APIError, .unauthorized)
        }
        XCTAssertEqual(requests.count, 0)
        XCTAssertTrue(account.shouldResumeProtection)
        XCTAssertEqual(disarms, 0)
        try await relaunched.adopt(TonoAuthResponse(
            accessToken: "accepted-access", refreshToken: "accepted-refresh",
            user: newUser, device: nil, enrollment: nil
        ))
        XCTAssertFalse(try testKeychain(host).isRefreshTokenRestorationSuppressed())
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "accepted-refresh")
        let nextRelaunch = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!, keychain: testKeychain(host), session: transport,
            offlineGate: OfflineGrantGate(directory: Self.fixtureGrantDirectory)
        )
        let nextRelaunchRestorable = try await nextRelaunch.hasRestorableSession()
        XCTAssertTrue(nextRelaunchRestorable)
    }

    func testDualCredentialRefusalCannotRestoreAnUnadoptedTokenOrSendAnUnsafeReplacement() async throws {
        let directory = Self.offlineGrantDirectory("dual-credential-refusal")
        let credentials = directory.appendingPathComponent("credentials", isDirectory: true)
        let grants = directory.appendingPathComponent("offline", isDirectory: true)
        let host = "\(UUID().uuidString.lowercased()).invalid"
        let service = "app.tono.tests.dual-refusal.\(UUID().uuidString)"
        let previous = "previous-refresh-fixture-only"
        let copy: @Sendable (CFDictionary, UnsafeMutablePointer<CFTypeRef?>?) -> OSStatus = { query, item in
            guard (query as NSDictionary)[kSecAttrAccount as String] as? String == "refreshToken" else { return errSecItemNotFound }
            item?.pointee = Data(previous.utf8) as CFData
            return errSecSuccess
        }
        let removals = PathCallCounter()
        let revocations = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            if request.request.url?.path.hasSuffix("auth/refresh") == true {
                request.respond(status: 200, body: #"{"accessToken":"retired-access","refreshToken":"retired-successor-fixture-only"}"#)
            } else if request.request.url?.path.hasSuffix("auth/logout") == true {
                revocations.record()
                request.respond(status: 204, body: "")
            } else { request.respond(status: 500, body: "{}") }
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? FileManager.default.removeItem(at: directory)
        }
        let refused = KeychainStore(service: service, suppressionDirectory: credentials,
            copyMatching: copy, updateItem: { _, _ in errSecInteractionNotAllowed },
            deleteItem: { _ in removals.record(); return errSecInteractionNotAllowed },
            writeRecoveryRecord: { _, _ in throw POSIXError(.EROFS) })
        let readable = KeychainStore(service: service, suppressionDirectory: credentials, copyMatching: copy)
        let replacement = try JSONDecoder().decode(TonoUser.self, from: Data(#"{"id":"replacement","email":"replacement@example.test"}"#.utf8))
        let response = TonoAuthResponse(accessToken: "new-access", refreshToken: "new-refresh-fixture-only",
                                        user: replacement, device: nil, enrollment: nil)
        let api = TonoAPIClient(baseURL: URL(string: "https://\(host)")!, keychain: refused,
            session: transport, offlineGate: OfflineGrantGate(directory: grants))
        do {
            try await api.adopt(response)
            XCTFail("A refusal-marker failure must not adopt the server's answer")
        } catch { XCTAssertEqual(error as? TonoAPIClient.APIError, .credentialRecoveryRecord) }
        XCTAssertEqual(removals.count, 1)
        XCTAssertEqual(try readable.string(for: .refreshToken), previous, "deletion really refused; the old item remains")
        XCTAssertFalse(try readable.isRefreshTokenRestorationSuppressed(), "denial persistence really failed")
        XCTAssertEqual(revocations.count, 1, "the captured prior session was retired using the existing endpoint")
        let relaunched = TonoAPIClient(baseURL: URL(string: "https://\(host)")!, keychain: readable,
            session: transport, offlineGate: OfflineGrantGate(directory: grants))
        let restored = try await relaunched.hasRestorableSession()
        XCTAssertFalse(restored, "no successful-adoption proof means no recovery, even after storage is readable")
        let digest = await relaunched.currentRefreshTokenDigest()
        XCTAssertNil(digest)
        do { _ = try await relaunched.me(); XCTFail("no old-account request may be admitted") }
        catch { XCTAssertEqual(error as? TonoAPIClient.APIError, .unauthorized) }
        XCTAssertEqual(revocations.count, 1)

        // A prior successful proof is not assumed erased by a refused write:
        // the verification callback must be stopped before it can rebind a device.
        try readable.recordAcceptedRefreshToken(previous)
        let existing = TonoAPIClient(baseURL: URL(string: "https://\(host)")!, keychain: refused,
            session: transport, offlineGate: OfflineGrantGate(directory: grants))
        let previouslyAccepted = try await existing.hasRestorableSession()
        XCTAssertTrue(previouslyAccepted)
        var disarms = 0
        let account = AccountSession(api: existing, keychain: refused, sidecar: TonoSidecarService(),
            descriptorConsumer: { _ in }, killSwitchDisarmConsumer: { disarms += 1 })
        account.shouldResumeProtection = true
        let verifications = PathCallCounter()
        await account.authenticate { verifications.record(); return response }
        XCTAssertEqual(verifications.count, 0, "durable denial must precede the server-mutating callback")
        XCTAssertEqual(account.state, .signedOut)
        XCTAssertEqual(account.signInError, TonoAPIClient.APIError.credentialRecoveryRecord.errorDescription)
        XCTAssertEqual(revocations.count, 2)
        XCTAssertEqual(disarms, 0)
        XCTAssertTrue(account.shouldResumeProtection)

        let heldRevocations = PathCallCounter()
        HeldAccountProtocol.install(host) { _ in heldRevocations.record() }
        let reportedFailure = expectation(description: "local refusal returns without the full network resource timeout")
        let failedAuthentication = Task {
            await account.authenticate { verifications.record(); return response }
            reportedFailure.fulfill()
        }
        await fulfillment(of: [reportedFailure], timeout: 5)
        // If the deadline regresses, keep the failed assertion but release
        // the fixture's held request so the test cannot hang the whole suite.
        transport.invalidateAndCancel()
        await failedAuthentication.value
        XCTAssertEqual(heldRevocations.count, 1)
        XCTAssertEqual(verifications.count, 0)
        XCTAssertEqual(account.state, .signedOut)
        XCTAssertEqual(account.signInError, TonoAPIClient.APIError.credentialRecoveryRecord.errorDescription)
        XCTAssertEqual(disarms, 0)
    }

    func testRecoveryRecordWriteFailureIsNotReportedAsAKeychainRefusal() async throws {
        let directory = Self.offlineGrantDirectory("recovery-record-refusal")
        defer { try? FileManager.default.removeItem(at: directory) }
        let notADirectory = directory.appendingPathComponent("not-a-directory")
        try Data("file".utf8).write(to: notADirectory)
        let writes = PathCallCounter()
        let removals = PathCallCounter()
        let store = KeychainStore(
            service: "app.tono.tests.recovery-record.\(UUID().uuidString)",
            suppressionDirectory: notADirectory,
            copyMatching: { _, _ in errSecItemNotFound },
            updateItem: { _, _ in writes.record(); return errSecInteractionNotAllowed },
            deleteItem: { _ in removals.record(); return errSecSuccess }
        )
        let api = TonoAPIClient(keychain: store, offlineGate: OfflineGrantGate(directory: directory))
        let user = try JSONDecoder().decode(TonoUser.self, from: Data(Self.originalUser.utf8))
        do {
            try await api.adopt(TonoAuthResponse(accessToken: "new-access", refreshToken: "new-refresh", user: user, device: nil, enrollment: nil))
            XCTFail("An unwritable recovery record must fail signed out")
        } catch {
            XCTAssertEqual(error as? TonoAPIClient.APIError, .credentialRecoveryRecord)
        }
        XCTAssertEqual(writes.count, 0, "filesystem refusal happens before a credential replacement")
        XCTAssertEqual(removals.count, 1, "prior credential deletion is still attempted")
        let restorable = try await api.hasRestorableSession()
        XCTAssertFalse(restorable)
    }

    func testCancelledAuthenticationDoesNotAdoptLateCredentials() async throws {
        let (account, transport, host, _) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        let entered = AccountResponseGate()
        let release = AccountResponseGate()
        let user = try JSONDecoder().decode(TonoUser.self, from: Data(Self.originalUser.utf8))
        let authentication = Task {
            await account.authenticate {
                entered.open()
                await release.wait() // deliberately non-cooperative completion
                return TonoAuthResponse(accessToken: "late-access", refreshToken: "late-refresh", user: user, device: nil, enrollment: nil)
            }
        }
        await entered.wait()
        authentication.cancel()
        release.open()
        await authentication.value
        XCTAssertNil(account.user)
        XCTAssertNil(try testKeychain(host).string(for: .refreshToken))
    }

    func testVerifiedEmailSignInDoesNotDependOnDeviceInventoryRead() async throws {
        let (account, transport, host, _) = fixture()
        defer {
            account.catalogSyncTask?.cancel()
            account.deviceRefreshTask?.cancel()
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
        }
        account.emailChallenge = TonoEmailChallengeResponse(
            challengeId: "challenge-fixture", expiresIn: 600, message: "sent"
        )
        let inventoryReads = PathCallCounter()
        HeldAccountProtocol.install(host) { request in
            switch request.request.url?.path {
            case "/api/v1/auth/email/verify":
                request.respond(status: 200, body: #"{"accessToken":"test-only-access","refreshToken":"test-only-refresh","user":{"id":"original","email":"old@example.test"},"device":{"id":"00000000-0000-0000-0000-000000000001","name":"Test Mac","status":"active","current":true}}"#)
            case "/api/v1/devices":
                inventoryReads.record()
                request.respond(status: 503, body: #"{"error":{"code":"TEMPORARY_FAILURE","message":"Inventory temporarily unavailable"}}"#)
            default:
                request.respond(status: 503, body: #"{"error":{"code":"TEMPORARY_FAILURE","message":"Temporarily unavailable"}}"#)
            }
        }

        await account.verifyEmailCode("123456")
        await account.deviceRefreshTask?.value

        XCTAssertEqual(inventoryReads.count, 1)
        XCTAssertEqual(account.state, .ready)
        XCTAssertEqual(account.user?.id, "original")
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "test-only-refresh")
    }

    func testLateDeviceInventoryDoesNotRepopulateASignedOutAccount() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let reload = Task { try await account.reloadDevices() }
        let request = try await nextRequest(requests)
        account.user = nil
        account.state = .signedOut
        request.respond(status: 200, body: #"{"devices":[{"id":"old-device","name":"Old device"}]}"#)
        _ = await reload.result
        XCTAssertTrue(account.devices.isEmpty)
    }

    func testNewestDeviceInventoryOwnsTheResult() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let first = Task { try await account.reloadDevices() }
        let firstRequest = try await nextRequest(requests)
        let second = Task { try await account.reloadDevices() }
        let secondRequest = try await nextRequest(requests)
        secondRequest.respond(status: 200, body: #"{"devices":[{"id":"new-device","name":"New device"}]}"#)
        _ = try await second.value
        firstRequest.respond(status: 200, body: #"{"devices":[{"id":"old-device","name":"Old device"}]}"#)
        _ = await first.result
        XCTAssertEqual(account.devices.map(\.id), ["new-device"])
    }

    func testLateRevokeFailureDoesNotWriteIntoAnotherAccount() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let target = try JSONDecoder().decode(TonoDevice.self, from: Data(#"{"id":"00000000-0000-0000-0000-000000000007","name":"Old device"}"#.utf8))
        let revoke = Task { await account.revoke(target) }
        let request = try await nextRequest(requests)
        account.user = nil
        account.state = .signedOut
        request.respond(status: 400, body: #"{"error":{"message":"old revoke failure"}}"#)
        await revoke.value
        XCTAssertNil(account.deviceActionError)
    }

    func testOlderPolicyResponseDoesNotDowngradeRevisionDiagnostics() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let first = Task { await account.refreshManagedTrafficPolicy() }
        let firstRequest = try await nextRequest(requests)
        let second = Task { await account.refreshManagedTrafficPolicy() }
        let secondRequest = try await nextRequest(requests)
        secondRequest.respond(status: 200, body: #"{"revision":8,"json":"fixture","sha256":"fixture"}"#)
        _ = await second.value
        firstRequest.respond(status: 200, body: #"{"revision":7,"json":"fixture","sha256":"fixture"}"#)
        _ = await first.value
        XCTAssertEqual(account.lastTrafficPolicyRevision, 8)
    }

    func testCancelledFallbackCannotReactivateProtection() async throws {
        var activated = false
        let (account, transport, host, _) = fixture(cloudFallbackConsumer: { _ in activated = true })
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let fallback = Task { try await account.activateCloudFallback(resumeProtection: true) }
        fallback.cancel()
        _ = await fallback.result
        XCTAssertFalse(activated)
    }

    /// CLIENT-PROPAGATING-SLOW-RETRY: a launch with no cached catalog that
    /// hears 503 `EXIT_IDENTITY_PROPAGATING` waits without a terminal error and
    /// asks again soon. A read retired while it waits is never consumed; a
    /// later 200 completes the start.
    func testPropagatingIdentityWithoutACacheWaitsAndStartsOnALaterCatalog() async throws {
        var consumed = 0
        var activated = false
        let (account, transport, host, requests) = fixture(
            catalogConsumer: { _ in consumed += 1 },
            cloudFallbackConsumer: { _ in
                guard consumed > 0 else { throw TonoSidecarService.Error.commandFailed("No managed cloud exit is available.") }
                activated = true
            }
        )
        let logUpload = SettingsKey.isNetworkLogUploadEnabled()
        AppProfile.defaults.set(false, forKey: SettingsKey.networkLogUploadEnabled)
        defer {
            transport.invalidateAndCancel(); HeldAccountProtocol.remove(host)
            try? testKeychain(host).remove(.refreshToken)
            ManagedExitCatalogOwnership.purge()
            AppProfile.defaults.set(logUpload, forKey: SettingsKey.networkLogUploadEnabled)
        }
        try await adoptTestAccount(account)
        account.state = .restoring
        account.identityPropagatingRetryDelay = .milliseconds(10)
        let propagating = #"{"error":{"code":"EXIT_IDENTITY_PROPAGATING","message":"Exit identity is waiting for every served exit node to acknowledge it"}}"#
        let catalog = #"{"revision":1,"yaml":"fixture","sha256":"fixture"}"#

        // A read retired while the start waits is not consumed.
        let stale = Task { await account.startCloudOnlyRuntime() }
        try await nextRequest(requests).respond(status: 503, body: propagating)
        try await nextRequest(requests).respond(status: 503, body: propagating)
        let retired = try await nextRequest(requests)
        XCTAssertEqual(account.state, .restoring, "propagating is a wait, not a terminal error")
        account.invalidateAccountReads()
        retired.respond(status: 200, body: catalog)
        await stale.value
        XCTAssertEqual(consumed, 0)
        XCTAssertFalse(activated)
        XCTAssertEqual(account.state, .restoring)

        // The current start waits through propagation, then starts on the 200.
        let start = Task { await account.startCloudOnlyRuntime() }
        try await nextRequest(requests).respond(status: 503, body: propagating)
        try await nextRequest(requests).respond(status: 503, body: propagating)
        let retry = try await nextRequest(requests)
        XCTAssertEqual(account.state, .restoring, "propagating is a wait, not a terminal error")
        retry.respond(status: 200, body: catalog)
        await start.value
        XCTAssertEqual(consumed, 1)
        XCTAssertTrue(activated)
        XCTAssertEqual(account.state, .ready)
        await account.stopRuntime()
    }

    func testPolicyDiagnosticsReportTheActuallyInstalledRevision() async throws {
        let (account, transport, host, requests) = fixture(trafficPolicyConsumer: { _ in 100 })
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let refresh = Task { await account.refreshManagedTrafficPolicy() }
        let request = try await nextRequest(requests)
        request.respond(status: 200, body: #"{"revision":7,"json":"fixture","sha256":"fixture"}"#)
        let accepted = await refresh.value
        XCTAssertTrue(accepted)
        XCTAssertEqual(account.lastTrafficPolicyRevision, 100)
    }

    func testRuntimeMonitorCancellationDrainsBeforeReturning() async {
        let (account, transport, host, _) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        let entered = AccountResponseGate()
        let release = AccountResponseGate()
        var finished = false
        account.runtimeMonitor = Task {
            await withTaskCancellationHandler {
                entered.open()
                await release.wait()
                finished = true
            } onCancel: {
                Task { @MainActor in release.open() }
            }
        }
        await entered.wait()
        await account.cancelRuntimeMonitor()
        XCTAssertTrue(finished)
        XCTAssertNil(account.runtimeMonitor)
    }

    func testAccountEntryPointsCannotStartDuringCleanup() async {
        let (account, transport, host, _) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        let release = AccountResponseGate()
        let cleanup = account.accountLifecycle.enqueueCleanup(kind: .signOut) {
            await release.wait()
        }
        // Even invalid input cannot replace the cleanup's current presentation.
        await account.requestEmailCode(email: "invalid", deviceName: "fixture")
        await account.verifyEmailCode("123")
        XCTAssertEqual(account.state, .signedOut)
        XCTAssertTrue(account.accountLifecycle.isBusy)
        release.open()
        await cleanup.value
        XCTAssertFalse(account.accountLifecycle.isBusy)
    }

    func testAccountReleaseCannotDisarmAfterDisconnectOwnerRetainsProtection() async {
        let app = AppState()
        app.isConnected = true
        app.coreRuntime.isRunning = true
        var coreRunning = true
        var barrierArmed = true
        var events: [String] = []
        var runtime = NetworkProtectionOperations()
        runtime.repairForRelease = {}
        runtime.stopCore = { _ in events.append("stop-refused"); return false }
        runtime.coreStatus = { (coreRunning, true) }
        runtime.restoreDNS = { events.append("dns-restored"); return true }
        runtime.disableSystemProxy = {}
        runtime.disarm = { events.append("disarmed"); barrierArmed = false }
        runtime.restrictToBootstrap = { events.append("restricted"); barrierArmed = true }
        app.networkProtection = runtime
        let (account, transport, host, _) = fixture(killSwitchDisarmConsumer: {
            await app.disconnectAndWait(releaseKillSwitch: true)
        })
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }

        // The real AccountSession -> AppState -> coordinator release path runs;
        // only helper/system I/O is replaced. Account cleanup cannot overrule
        // the owner's refusal to open PF while its Core remains alive.
        await account.releaseNetworkProtection()
        XCTAssertTrue(barrierArmed, "account fallback must not disarm after Core-stop refusal")
        XCTAssertTrue(app.isProtectionBlocked)
        XCTAssertFalse(app.isConnected)
        XCTAssertFalse(app.isDisconnecting)
        XCTAssertEqual(events, ["stop-refused", "dns-restored", "restricted"])

        // A later explicit retry still owns the same transaction and may open
        // PF after a successful stop; retaining protection is not a dead end.
        events.removeAll()
        app.networkProtection.stopCore = { runtime in
            coreRunning = false
            runtime.isRunning = false
            events.append("stopped")
            return true
        }
        await account.releaseNetworkProtection()
        XCTAssertFalse(barrierArmed)
        XCTAssertFalse(app.isProtectionBlocked)
        XCTAssertEqual(events, ["stopped", "dns-restored", "disarmed"])
    }

    func testProtectionReleaseMakesInterruptedAuthenticatedStartupRetryable() throws {
        let (account, transport, host, _) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        account.user = try JSONDecoder().decode(TonoUser.self, from: Data(Self.originalUser.utf8))
        for interrupted: AccountSession.State in [.restoring, .authenticating, .enrolling] {
            account.state = interrupted
            account.finishInterruptedAccountWorkAfterProtectionRelease()
            guard case .error = account.state else {
                XCTFail("Interrupted account startup must offer retry, not remain busy or claim ready")
                continue
            }
        }
    }

    func testProtectionReleaseReturnsAnUnownedInterruptedStartupToSignIn() {
        let (account, transport, host, _) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        for interrupted: AccountSession.State in [.restoring, .authenticating, .enrolling] {
            account.state = interrupted
            account.finishInterruptedAccountWorkAfterProtectionRelease()
            XCTAssertEqual(account.state, .signedOut)
        }
    }

    func testProtectionReleasePreservesEstablishedAccountPresentations() {
        let (account, transport, host, _) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host) }
        for stable: AccountSession.State in [.ready, .signedOut, .suspended, .error("existing error")] {
            account.state = stable
            account.finishInterruptedAccountWorkAfterProtectionRelease()
            XCTAssertEqual(account.state, stable)
        }
    }

    private static let originalUser = #"{"id":"original","email":"old@example.test"}"#

    private static let enabledMethods = #"{"email":{"enabled":true},"apple":{"enabled":false},"google":{"enabled":false}}"#

    func testTelemetry429CarriesRetryAfterWithoutLoggingOut() async throws {
        let (account, transport, host, requests) = fixture()
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let send = Task { try await account.api.uploadSavedTelemetry(path: "telemetry/diagnostics", body: Data("{}".utf8)) }
        let request = try await nextRequest(requests)
        request.respond(status: 429, body: #"{"error":{"code":"RATE_LIMITED","message":"wait"}}"#, headers: ["Retry-After": "123"])
        do {
            try await send.value
            XCTFail("429 must not be acknowledged as storage")
        } catch {
            XCTAssertEqual(error as? TonoAPIClient.APIError, .rateLimited(retryAfter: 123))
            XCTAssertTrue(AccountSession.shouldQueueTelemetry(error))
        }
        XCTAssertEqual(account.state, .ready)
        XCTAssertEqual(account.user?.id, "original")
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "test-only-refresh")
    }

    func testDeviceReauthRefusalRetainsLoginAndDoesNotDisarmProtection() async throws {
        var disarms = 0
        let (account, transport, host, requests) = fixture(killSwitchDisarmConsumer: { disarms += 1 })
        defer { transport.invalidateAndCancel(); HeldAccountProtocol.remove(host); try? testKeychain(host).remove(.refreshToken) }
        try await adoptTestAccount(account)
        let refresh = Task { await account.refreshAccount() }
        let request = try await nextRequest(requests)
        request.respond(status: 403, body: #"{"error":{"code":"DEVICE_REAUTH_REQUIRED","message":"verify device"}}"#)
        await refresh.value
        XCTAssertEqual(account.state, .suspended)
        XCTAssertEqual(account.user?.id, "original")
        XCTAssertEqual(try testKeychain(host).string(for: .refreshToken), "test-only-refresh")
        XCTAssertEqual(disarms, 0)
        XCTAssertEqual(account.entitlementDetail, TonoAPIClient.APIError.entitlementBlocked(code: "DEVICE_REAUTH_REQUIRED", message: nil).errorDescription)
    }

    func testHelperProtocolVersionSupportsNodeHomeFloor() {
        XCTAssertFalse(HelperProtocolVersion.supportsNodeHome(nil))
        XCTAssertFalse(HelperProtocolVersion.supportsNodeHome("invalid"))
        XCTAssertFalse(HelperProtocolVersion.supportsNodeHome("4.52.79"))
        XCTAssertTrue(HelperProtocolVersion.supportsNodeHome("4.52.80"))
        XCTAssertTrue(HelperProtocolVersion.supportsNodeHome("4.53.0"))
        XCTAssertTrue(HelperProtocolVersion.supportsNodeHome(HelperProtocolVersion.current))
    }

    func testExitCatalogAdvertisesNodeHomeOnlyWhenAcceptProviderEnabled() async throws {
        for (capable, expectedHeader) in [(false, "hy2"), (true, "hy2, node-home")] {
            let host = "\(UUID().uuidString.lowercased()).invalid"
            let (requests, continuation) = AsyncStream<HeldAccountProtocol>.makeStream()
            HeldAccountProtocol.install(host) { continuation.yield($0) }
            let config = URLSessionConfiguration.ephemeral
            config.protocolClasses = [HeldAccountProtocol.self]
            let transport = URLSession(configuration: config)
            let keychain = testKeychain(host)
            let grantDir = Self.offlineGrantDirectory("exit-catalog-node-home-\(capable)")
            defer {
                transport.invalidateAndCancel()
                HeldAccountProtocol.remove(host)
                try? keychain.remove(.refreshToken)
                try? FileManager.default.removeItem(at: grantDir)
            }
            let api = TonoAPIClient(
                baseURL: URL(string: "https://\(host)")!,
                keychain: keychain,
                session: transport,
                offlineGate: OfflineGrantGate(directory: grantDir),
                nodeHomeAcceptProvider: { capable }
            )
            let user = try JSONDecoder().decode(TonoUser.self, from: Data(Self.originalUser.utf8))
            try await api.adopt(TonoAuthResponse(
                accessToken: "test-access",
                refreshToken: "test-refresh",
                user: user,
                device: nil,
                enrollment: nil
            ))
            let fetch = Task { try await api.exitCatalog() }
            let request = try await nextRequest(requests)
            XCTAssertEqual(request.request.value(forHTTPHeaderField: "X-Tono-Accept"), expectedHeader)
            request.respond(
                status: 200,
                body: #"{"revision":1,"yaml":"proxies: []","sha256":"abc","hy2AutoSwitch":false}"#
            )
            let response = try await fetch.value
            XCTAssertEqual(response.revision, 1)
        }
    }

    func testHelperProtocolVersionRejectsMalformedNodeHomeVersions() {
        XCTAssertFalse(HelperProtocolVersion.supportsNodeHome(nil))
        XCTAssertFalse(HelperProtocolVersion.supportsNodeHome("4.52.79"))
        XCTAssertFalse(HelperProtocolVersion.supportsNodeHome("4.52.invalid.80"))
        XCTAssertFalse(HelperProtocolVersion.supportsNodeHome("4.52..80"))
        XCTAssertFalse(HelperProtocolVersion.supportsNodeHome("+4.52.80"))
        XCTAssertFalse(HelperProtocolVersion.supportsNodeHome("4.52"))
        XCTAssertTrue(HelperProtocolVersion.supportsNodeHome("4.52.80"))
        XCTAssertTrue(HelperProtocolVersion.supportsNodeHome("4.53.0"))
        XCTAssertTrue(HelperProtocolVersion.supportsNodeHome("5.0.0"))
    }

    func testExitCatalogPreservesLastConfirmedNodeHomeCapabilityAcrossUnreachableProbes() async throws {
        let host = "exit-catalog-node-home-probe-\(UUID().uuidString.lowercased()).invalid"
        let (requests, continuation) = AsyncStream<HeldAccountProtocol>.makeStream()
        HeldAccountProtocol.install(host) { continuation.yield($0) }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HeldAccountProtocol.self]
        let transport = URLSession(configuration: config)
        let keychain = testKeychain(host)
        let grantDir = Self.offlineGrantDirectory("exit-catalog-node-home-probe")
        defer {
            transport.invalidateAndCancel()
            HeldAccountProtocol.remove(host)
            try? keychain.remove(.refreshToken)
            try? FileManager.default.removeItem(at: grantDir)
        }

        final class SequenceProbe: @unchecked Sendable {
            private let lock = NSLock()
            private var values: [Bool?] = [nil, true, nil, false, nil]
            func next() -> Bool? {
                lock.lock(); defer { lock.unlock() }
                return values.isEmpty ? nil : values.removeFirst()
            }
        }
        let probe = SequenceProbe()
        let api = TonoAPIClient(
            baseURL: URL(string: "https://\(host)")!,
            keychain: keychain,
            session: transport,
            offlineGate: OfflineGrantGate(directory: grantDir),
            nodeHomeCapabilityProbe: { probe.next() }
        )
        let user = try JSONDecoder().decode(TonoUser.self, from: Data(Self.originalUser.utf8))
        try await api.adopt(TonoAuthResponse(
            accessToken: "test-access",
            refreshToken: "test-refresh",
            user: user,
            device: nil,
            enrollment: nil
        ))

        let expectedHeaders = ["hy2", "hy2, node-home", "hy2, node-home", "hy2", "hy2"]
        for expectedHeader in expectedHeaders {
            let fetch = Task { try await api.exitCatalog() }
            let request = try await nextRequest(requests)
            XCTAssertEqual(request.request.value(forHTTPHeaderField: "X-Tono-Accept"), expectedHeader)
            request.respond(
                status: 200,
                body: #"{"revision":1,"yaml":"proxies: []","sha256":"abc","hy2AutoSwitch":false}"#
            )
            _ = try await fetch.value
        }
    }

}

/// Loopback connections a test keeps open until it ends.
nonisolated private final class HeldConnections: @unchecked Sendable {
    private let lock = NSLock()
    private var connections: [NWConnection] = []
    func keep(_ connection: NWConnection) {
        lock.lock(); defer { lock.unlock() }
        connections.append(connection)
    }
    func cancelAll() {
        lock.lock(); defer { lock.unlock() }
        connections.forEach { $0.cancel() }
        connections = []
    }
}

/// How often one control-plane path was entered (#584).
/// What a control-plane path saw, in order.
nonisolated private final class PathHeaderLog: @unchecked Sendable {
    private let lock = NSLock()
    private var recorded: [String] = []
    func record(_ entry: String) {
        lock.lock(); defer { lock.unlock() }
        recorded.append(entry)
    }
    var entries: [String] {
        lock.lock(); defer { lock.unlock() }
        return recorded
    }
}

nonisolated private final class PathCallCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var value = 0
    func record() {
        lock.lock(); defer { lock.unlock() }
        value += 1
    }
    var count: Int {
        lock.lock(); defer { lock.unlock() }
        return value
    }
}

@MainActor
private final class AccountResponseGate {
    private var opened = false
    private var waiters: [CheckedContinuation<Void, Never>] = []
    func wait() async {
        guard !opened else { return }
        await withCheckedContinuation { waiters.append($0) }
    }
    func open() {
        opened = true
        let pending = waiters
        waiters.removeAll()
        for waiter in pending { waiter.resume() }
    }

}
