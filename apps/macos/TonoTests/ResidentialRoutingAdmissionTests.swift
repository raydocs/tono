import CryptoKit
import XCTest
@testable import Tono

final class ResidentialRoutingAdmissionTests: XCTestCase {
    func testMalformedResidentialDirectivesCannotDecodeAsNoHomeRoute() {
        for routing in [
            #"{"homeProxy":17}"#,
            #"{"homeSocks5":"not-an-upstream"}"#,
            #"{"homeSocks5":{"host":"home.example","port":"bad","username":"u","password":"p"}}"#,
            #"{"homeSocks5":{"host":"home.example","port":11080,"username":"u"}}"#,
            #"[]"#,
        ] {
            let json = #"{"revision":1,"yaml":"proxies: []","sha256":"test","routing":\#(routing)}"#
            XCTAssertThrowsError(try JSONDecoder().decode(TonoExitCatalogResponse.self, from: Data(json.utf8)), routing)
        }
    }

    func testCatalogAdmissionRejectsMissingOrInvalidDeclaredHomeBeforePersistence() throws {
        XCTAssertThrowsError(try ConfigPipeline.validateRequiredResidentialRouting(
            .init(homeProxy: "missing-home"), nodes: []
        ))
        XCTAssertThrowsError(try ConfigPipeline.validateRequiredResidentialRouting(
            .init(homeSocks5: .init(host: "home.example", port: 11080, username: "u", password: "")),
            nodes: []
        ))
        XCTAssertNoThrow(try ConfigPipeline.validateRequiredResidentialRouting(
            .init(defaultProxy: "missing-default"), nodes: []
        ))
        XCTAssertNoThrow(try ConfigPipeline.validateRequiredResidentialRouting(
            .init(homeProxy: "ignored-name", homeSocks5: .init(
                host: "home.example", port: 11080, username: "u", password: "p"
            )), nodes: []
        ))
    }

    func testAbsentHomeAndAnInvalidDefaultHintStillDecode() throws {
        let json = #"{"revision":1,"yaml":"proxies: []","sha256":"test","routing":{"defaultProxy":17}}"#
        let decoded = try JSONDecoder().decode(TonoExitCatalogResponse.self, from: Data(json.utf8))
        XCTAssertNil(decoded.routing?.homeProxy)
        XCTAssertNil(decoded.routing?.homeSocks5)
        XCTAssertNil(decoded.routing?.defaultProxy)
    }

    private struct RoutingDigestV2VectorFile: Decodable {
        struct Vector: Decodable {
            let name: String
            let routing: TonoExitCatalogRouting?
            let preimage: String
            let sha256: String
        }

        let version: Int
        let vectors: [Vector]
    }

    @MainActor
    func testSharedRoutingDigestV2VectorsMatchPreimageAndHashAndRejectInvalidInputs() throws {
        let root = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let fixtureURL = root.appendingPathComponent("tooling/scripts/tests/fixtures/routing-digest-v2-vectors.json")
        let parsed = try JSONDecoder().decode(RoutingDigestV2VectorFile.self, from: Data(contentsOf: fixtureURL))
        XCTAssertEqual(parsed.version, 2)
        XCTAssertEqual(parsed.vectors.count, 7)

        for vector in parsed.vectors {
            let preimage = try AppState.catalogRoutingV2Preimage(routing: vector.routing)
            XCTAssertEqual(preimage, vector.preimage, "preimage mismatch for \(vector.name)")
            let digest = try AppState.catalogRoutingDigestV2(routing: vector.routing)
            XCTAssertEqual(digest, vector.sha256, "sha256 mismatch for \(vector.name)")
            XCTAssertEqual(
                try AppState.verifiedCatalogRoutingToken(
                    routing: vector.routing,
                    version: 2,
                    servedDigest: vector.sha256
                ),
                vector.sha256,
                "verifiedCatalogRoutingToken failed for \(vector.name)"
            )
        }

        let validTunnel = TonoExitCatalogHomeTunnel(
            homeExitId: "he-1",
            clientUuid: "11111111-2222-4333-8444-555555555555",
            exitBaseNames: ["Los Angeles · Mesa"]
        )
        XCTAssertThrowsError(try AppState.catalogRoutingDigestV2(routing: .init(
            homeTunnel: .init(homeExitId: "he\n1", clientUuid: validTunnel.clientUuid, exitBaseNames: validTunnel.exitBaseNames)
        )))
        XCTAssertThrowsError(try AppState.catalogRoutingDigestV2(routing: .init(
            homeTunnel: .init(homeExitId: "he\u{001F}1", clientUuid: validTunnel.clientUuid, exitBaseNames: validTunnel.exitBaseNames)
        )))
        XCTAssertThrowsError(try AppState.catalogRoutingDigestV2(routing: .init(
            homeTunnel: .init(homeExitId: validTunnel.homeExitId, clientUuid: validTunnel.clientUuid, exitBaseNames: ["Los Angeles, Mesa"])
        )))
        XCTAssertThrowsError(try AppState.verifiedCatalogRoutingToken(
            routing: .init(homeTunnel: validTunnel),
            version: nil,
            servedDigest: nil
        ))
        XCTAssertThrowsError(try AppState.verifiedCatalogRoutingToken(
            routing: .init(homeTunnel: validTunnel),
            version: 1,
            servedDigest: nil
        ))
        XCTAssertThrowsError(try AppState.verifiedCatalogRoutingToken(
            routing: .init(homeTunnel: validTunnel),
            version: 3,
            servedDigest: nil
        ))
        let expected = try AppState.catalogRoutingDigestV2(routing: .init(homeTunnel: validTunnel))
        XCTAssertThrowsError(try AppState.verifiedCatalogRoutingToken(
            routing: .init(homeTunnel: validTunnel),
            version: 2,
            servedDigest: expected + "-tampered"
        ))
        XCTAssertThrowsError(try AppState.verifiedCatalogRoutingToken(
            routing: .init(homeTunnel: validTunnel),
            version: 2,
            servedDigest: nil
        ))
        XCTAssertThrowsError(try AppState.verifiedCatalogRoutingToken(
            routing: .init(homeTunnel: validTunnel),
            version: 2,
            servedDigest: ""
        ))
    }

    @MainActor
    func testCatalogRoutingV2PreimagePreservesAndOrdersCanonicalUTF8Equivalents() throws {
        let nfc = "Caf\u{00E9}"
        let nfd = "Cafe\u{0301}"
        let preimage = try AppState.catalogRoutingV2Preimage(routing: .init(
            homeTunnel: .init(
                homeExitId: "he-utf8",
                clientUuid: "11111111-2222-4333-8444-555555555555",
                exitBaseNames: [nfc, nfd, nfc]
            )
        ))
        XCTAssertEqual(
            preimage,
            "v2\n\n\n\n\n\n\nhe-utf8\u{001F}11111111-2222-4333-8444-555555555555\u{001F}\(nfd),\(nfc)"
        )
    }

    private func fixtureVLESSNode(name: String, server: String, port: Int = 443, uuid: String = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa") throws -> ProxyNode {
        let yaml = """
        proxies:
          - name: \(name)
            type: vless
            server: \(server)
            port: \(port)
            uuid: \(uuid)
            tls: true
            sni: www.microsoft.com
            flow: xtls-rprx-vision
            network: tcp
            reality-opts:
              public-key: "3p7bfXt9wbTTW2HC7OQ1Nz-DQ8hbeGdNrfx-FG-IK08"
              short-id: "0123456789abcdef"
        """
        return try XCTUnwrap(ConfigParser.parseSubscription(yaml).first)
    }

    private func fixtureHY2Node(name: String, server: String, port: Int = 8443) throws -> ProxyNode {
        let spki = Data(repeating: 0xcd, count: 32).base64EncodedString()
        let yaml = """
        proxies:
          - name: \(name)
            type: hysteria2
            server: \(server)
            port: \(port)
            password: 11111111-1111-4111-8111-111111111111
            sni: exit.example.com
            fingerprint: \(String(repeating: "ab", count: 32))
            certificate-public-key-sha256: "\(spki)"
        """
        return try XCTUnwrap(ConfigParser.parseSubscription(yaml).first)
    }

    func testValidatedHomeTunnelRejectsEmptyUnknownHY2OrReusedUUID() throws {
        let vless = try fixtureVLESSNode(name: "Exit One", server: "93.184.216.34")
        let vlessTwoUUID = "cccccccc-cccc-4ccc-8ccc-cccccccccccc"
        let vlessTwo = try fixtureVLESSNode(name: "Exit Two", server: "93.184.216.35", uuid: vlessTwoUUID)
        let hy2 = try fixtureHY2Node(name: "Exit One · hy2", server: "93.184.216.34")
        let nodes = [vless, vlessTwo, hy2]
        let hUuid = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"

        XCTAssertNil(ConfigPipeline.validatedHomeTunnel(
            .init(homeExitId: "", clientUuid: hUuid, exitBaseNames: ["Exit One"]),
            nodes: nodes
        ))
        XCTAssertNil(ConfigPipeline.validatedHomeTunnel(
            .init(homeExitId: "exit-1", clientUuid: hUuid, exitBaseNames: []),
            nodes: nodes
        ))
        XCTAssertNil(ConfigPipeline.validatedHomeTunnel(
            .init(homeExitId: "exit-1", clientUuid: hUuid, exitBaseNames: ["Exit One · hy2"]),
            nodes: nodes
        ))
        XCTAssertNil(ConfigPipeline.validatedHomeTunnel(
            .init(homeExitId: "exit-1", clientUuid: hUuid, exitBaseNames: ["Missing"]),
            nodes: nodes
        ))
        XCTAssertNil(ConfigPipeline.validatedHomeTunnel(
            .init(homeExitId: "exit-1", clientUuid: "AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA", exitBaseNames: ["Exit One"]),
            nodes: nodes
        ))
        XCTAssertNil(ConfigPipeline.validatedHomeTunnel(
            .init(homeExitId: "exit-1", clientUuid: vlessTwoUUID.uppercased(), exitBaseNames: ["Exit One"]),
            nodes: nodes
        ))
        XCTAssertThrowsError(try ConfigPipeline.validateRequiredResidentialRouting(
            .init(homeTunnel: .init(homeExitId: "exit-1", clientUuid: vless.uuid ?? "", exitBaseNames: ["Exit One"])),
            nodes: nodes
        ))
        // Base name "Residential" collides with "Tono-Home-Residential" selector tag.
        let residentialNode = try fixtureVLESSNode(name: "Residential", server: "93.184.216.36", uuid: "dddddddd-dddd-4ddd-8ddd-dddddddddddd")
        XCTAssertNil(ConfigPipeline.validatedHomeTunnel(
            .init(homeExitId: "exit-1", clientUuid: hUuid, exitBaseNames: ["Residential"]),
            nodes: nodes + [residentialNode]
        ))
        // NFC catalog node name does not match NFD exitBaseNames entry under byte-exact lookup.
        let nfcNode = try fixtureVLESSNode(name: "Caf\u{00E9}", server: "93.184.216.37", uuid: "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee")
        XCTAssertNil(ConfigPipeline.validatedHomeTunnel(
            .init(homeExitId: "exit-1", clientUuid: hUuid, exitBaseNames: ["Cafe\u{0301}"]),
            nodes: nodes + [nfcNode]
        ))
        XCTAssertNotNil(ConfigPipeline.validatedHomeTunnel(
            .init(homeExitId: "exit-1", clientUuid: hUuid, exitBaseNames: ["Exit One"]),
            nodes: nodes
        ))
    }

    @MainActor
    func testActivityRouteExplanationRecognizesHomeTunnelOutboundTerminals() {
        let conn = APIConnection(
            id: "conn-1",
            metadata: APIConnectionMetadata(
                network: "tcp",
                type: "HTTPS",
                process: "Claude",
                processPath: nil,
                sourceIP: nil,
                destinationIP: "160.79.104.10",
                sourcePort: nil,
                destinationPort: "443",
                host: "claude.ai"
            ),
            upload: 0,
            download: 0,
            start: "2026-11-28T00:00:00Z",
            chains: ["Tono-Home-Fixture Beta", "Tono-Home-Residential"],
            rule: "DOMAIN-SUFFIX",
            rulePayload: "claude.ai"
        )
        let explanation = ActivityRouteExplanation(
            connection: conn,
            catalog: [],
            residentialTerminal: ConfigPipeline.homeResidentialProxyName
        )
        XCTAssertEqual(explanation.path, .residential)
    }

    @MainActor
    func testClaudeHomeDialEndpointsDeduplicatesSameVLESSAndKeepsTCPAlongsideHY2() throws {
        let vless = try fixtureVLESSNode(name: "Exit One", server: "93.184.216.34", port: 443)
        let hy2 = try fixtureHY2Node(name: "Exit One · hy2", server: "93.184.216.34", port: 8443)
        let app = AppState()
        app.proxyRegions = [ProxyRegion(id: AppState.managedCatalogRegionID, name: "TONO CLOUD", nodes: [vless, hy2])]
        app.managedCatalogRouting = TonoExitCatalogRouting(
            homeTunnel: .init(
                homeExitId: "exit-1",
                clientUuid: "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                exitBaseNames: ["Exit One"]
            )
        )
        XCTAssertEqual(app.claudeHomeDialEndpoints(excluding: vless), [])
        XCTAssertEqual(
            app.claudeHomeDialEndpoints(excluding: hy2),
            [.init(host: "93.184.216.34", port: 443, transport: "tcp")]
        )
    }

    @MainActor
    func testValidatedHomeTunnelMatchesRawYAMLNameWithLeadingFlagEmoji() throws {
        let flagged = try fixtureVLESSNode(name: "🇺🇸 US Reality 01", server: "93.184.216.38")
        XCTAssertEqual(flagged.name, "US Reality 01")
        XCTAssertEqual(flagged.catalogWireName, "🇺🇸 US Reality 01")
        let flaggedHY2 = try fixtureHY2Node(name: "🇺🇸 US Reality 01 · hy2", server: "93.184.216.38")
        let flaggedResidential = try fixtureVLESSNode(
            name: "🇺🇸 Residential",
            server: "93.184.216.39",
            uuid: "dddddddd-dddd-4ddd-8ddd-dddddddddddd"
        )
        let hUuid = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"

        let admitted = ConfigPipeline.validatedHomeTunnel(
            .init(homeExitId: "exit-us", clientUuid: hUuid, exitBaseNames: ["🇺🇸 US Reality 01"]),
            nodes: [flagged, flaggedHY2]
        )
        XCTAssertEqual(admitted?.exitBaseNames, ["🇺🇸 US Reality 01"])
        if let admitted {
            XCTAssertEqual(
                ConfigPipeline.selectedHomeTunnelExit(
                    selectedNodeName: flaggedHY2.name,
                    tunnel: admitted,
                    nodes: [flagged, flaggedHY2]
                )?.catalogWireName,
                "🇺🇸 US Reality 01"
            )
            XCTAssertEqual(
                ConfigPipeline.selectedHomeTunnelExit(
                    selectedNodeName: "🇺🇸 US Reality 01 · hy2",
                    tunnel: admitted,
                    nodes: [flagged, flaggedHY2]
                )?.catalogWireName,
                "🇺🇸 US Reality 01"
            )
        }
        // Stripped name must not match a flag-prefixed raw catalog name.
        XCTAssertNil(ConfigPipeline.validatedHomeTunnel(
            .init(homeExitId: "exit-us", clientUuid: hUuid, exitBaseNames: ["US Reality 01"]),
            nodes: [flagged, flaggedHY2]
        ))
        // Stripped "Residential" from "🇺🇸 Residential" still collides with Tono-Home-Residential.
        XCTAssertNil(ConfigPipeline.validatedHomeTunnel(
            .init(homeExitId: "exit-res", clientUuid: hUuid, exitBaseNames: ["🇺🇸 Residential"]),
            nodes: [flagged, flaggedResidential]
        ))
    }

    @MainActor
    func testConnectingCatalogUpdateIgnoresUnrelatedCityAndTeardownClearsPendingFlag() async throws {
        let storage = ConfigStorage.shared
        let savedFiles = ["regions.json", "rules.json", "config.json"].map { name in
            let url = storage.appSupportDirectory.appendingPathComponent(name)
            return (url, try? Data(contentsOf: url))
        }
        let defaults = AppProfile.defaults
        let savedSelection = defaults.object(forKey: SettingsKey.selectedProxyTargetName)
        defer {
            defaults.set(savedSelection, forKey: SettingsKey.selectedProxyTargetName)
            for (url, data) in savedFiles {
                if let data { try? storage.writeSensitive(data, to: url) }
                else { try? FileManager.default.removeItem(at: url) }
            }
            ManagedExitCatalogOwnership.purge()
        }

        let owner = "connecting-catalog-owner"
        ManagedExitCatalogOwnership.adopt(owner)
        let app = AppState()
        let mesa = try fixtureVLESSNode(name: "🇺🇸 US Reality 01", server: "203.0.114.10")
        let tokyo = try fixtureVLESSNode(
            name: "🇯🇵 Japan Reality 01",
            server: "203.0.114.11",
            uuid: "cccccccc-cccc-4ccc-8ccc-cccccccccccc"
        )

        func makeCatalog(revision: Int, nodes: [ProxyNode], clientUuid: String) throws -> ManagedExitCatalogCache {
            let body = try nodes.map { node in
                var named = node
                named.name = node.catalogWireName
                return try ConfigPipeline.ownedNodeYAML(named)
            }.joined()
            let yaml = "proxies:\n" + body
            let sha = Data(SHA256.hash(data: Data(yaml.utf8))).base64EncodedString()
                .replacingOccurrences(of: "=", with: "")
                .replacingOccurrences(of: "+", with: "-")
                .replacingOccurrences(of: "/", with: "_")
            let routing = TonoExitCatalogRouting(
                homeTunnel: .init(
                    homeExitId: "he-flag",
                    clientUuid: clientUuid,
                    exitBaseNames: [mesa.catalogWireName]
                )
            )
            return ManagedExitCatalogCache(
                revision: revision,
                yaml: yaml,
                sha256: sha,
                updatedAt: nil,
                routing: routing,
                routingDigestVersion: 2,
                routingSha256: try AppState.catalogRoutingDigestV2(routing: routing),
                owner: owner
            )
        }

        try await app.installManagedExitCatalog(
            try makeCatalog(revision: 1, nodes: [mesa], clientUuid: "11111111-2222-4333-8444-555555555555"),
            persistCache: false,
            allowRuntimeTransition: false
        )
        XCTAssertTrue(app.applyProxySelection(mesa.name))
        app.isConnecting = true

        // Adding an unrelated city while connecting must not set managedCatalogReloadPending.
        try await app.installManagedExitCatalog(
            try makeCatalog(revision: 2, nodes: [mesa, tokyo], clientUuid: "11111111-2222-4333-8444-555555555555"),
            persistCache: false,
            allowRuntimeTransition: true
        )
        XCTAssertFalse(app.managedCatalogReloadPending)

        // Rotating the homeTunnel credential while connecting must set managedCatalogReloadPending.
        try await app.installManagedExitCatalog(
            try makeCatalog(revision: 3, nodes: [mesa, tokyo], clientUuid: "22222222-3333-4444-8555-666666666666"),
            persistCache: false,
            allowRuntimeTransition: true
        )
        XCTAssertTrue(app.managedCatalogReloadPending)

        // Teardown / reset must clear any deferred reload flag before the next session.
        app.prepareTeardownState(releaseKillSwitch: false)
        XCTAssertFalse(app.managedCatalogReloadPending)
        app.managedCatalogReloadPending = true
        app.resetReleasedSessionHistory()
        XCTAssertFalse(app.managedCatalogReloadPending)

        // Baseline captured at Core config build ignores unrelated cities even when stale pending was set.
        let installedNodes = app.proxyRegions
            .filter { $0.id != "custom" }
            .flatMap(\.nodes)
        let installedMesa = try XCTUnwrap(app.selectedExitNode())
        let r3Exits = AppState.homeTunnelExits(for: app.managedCatalogRouting?.homeTunnel, in: installedNodes)
        app.connectingCatalogBaseline = AppState.CatalogRuntimeBaseline(
            selectedNodeName: installedMesa.name,
            selectedNode: installedMesa,
            homeNode: installedMesa,
            homeTunnel: app.managedCatalogRouting?.homeTunnel,
            homeTunnelExits: r3Exits,
            routingToken: app.managedCatalogRoutingToken
        )
        app.isConnected = false
        app.isConnecting = true
        app.managedCatalogReloadPending = true
        let seoul = try fixtureVLESSNode(
            name: "🇰🇷 Korea Reality 01",
            server: "203.0.114.12",
            uuid: "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee"
        )
        try await app.installManagedExitCatalog(
            try makeCatalog(revision: 4, nodes: [mesa, tokyo, seoul], clientUuid: "22222222-3333-4444-8555-666666666666"),
            persistCache: false,
            allowRuntimeTransition: true
        )
        XCTAssertFalse(app.managedCatalogReloadPending)
        app.isConnecting = false
        app.connectingCatalogBaseline = nil
        await app.finishPendingPersistence()
    }
}
