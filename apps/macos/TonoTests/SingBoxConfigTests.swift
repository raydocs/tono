import XCTest
import CryptoKit
@testable import Tono

final class SingBoxConfigTests: XCTestCase {
    private func strictAntiLeakDocuments() throws -> [[String: Any]] {
        ConfigPipeline.managedDirectBundlePathsOverride = ["/Applications/WeChat.app/"]
        defer { ConfigPipeline.managedDirectBundlePathsOverride = nil }
        let overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: "Fixture Beta", claudeHomeNodeName: "Fixture Alpha",
            allowLocalNetworkDevices: true)
        let plan = ConfigPipeline.ManagedDirectRuntimePolicy(physicalInterface: "en0",
            domainPins: [],
            webDomainPins: [.init(host: "www.qq.com", addresses: ["101.32.104.4"], ports: [443])],
            webDomainSuffixes: [.init(host: "example.cn", ports: [80, 443])],
            mediaEndpoints: [], directResolverHosts: ["www.qq.com"], trusted: true, nativeAppDirect: true)
        let stable = try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: nodes(), directPlan: plan)
        return [
            try XCTUnwrap(JSONSerialization.jsonObject(with: stable.runtimeJSON) as? [String: Any]),
            try ThreeTierRoutingContract.graph(home: "Tono-Home-Residential", physicalInterface: "en0",
                                               fakeRange: "198.18.128.0/20", variant: .threeTier),
        ]
    }

    private func isEarlyThreeTierLANRoute(_ rule: [String: Any]) -> Bool {
        guard rule["action"] as? String == "route",
              rule["type"] as? String == "logical",
              rule["mode"] as? String == "and",
              rule["outbound"] as? String == ThreeTierRoutingContract.direct,
              let subrules = rule["rules"] as? [[String: Any]],
              subrules.count == 2,
              let cidrs = subrules[0]["ip_cidr"] as? [String],
              cidrs == ThreeTierRoutingContract.lanIPv4CIDRs || cidrs == ThreeTierRoutingContract.lanIPv6CIDRs,
              subrules[1]["invert"] as? Bool == true,
              let excluded = subrules[1]["rules"] as? [[String: Any]],
              let suffixes = excluded.compactMap({ $0["domain_suffix"] as? [String] }).first else {
            return false
        }
        return Set(ConfigPipeline.publicStunSuffixes).isSubset(of: Set(suffixes))
    }

    private func assertAntiLeakReject(_ matches: ([String: Any]) -> Bool, precedesLAN: Bool = false,
                                      file: StaticString = #filePath, line: UInt = #line) throws {
        for document in try strictAntiLeakDocuments() {
            let rules = try XCTUnwrap((document["route"] as? [String: Any])?["rules"] as? [[String: Any]])
            let reject = try XCTUnwrap(rules.firstIndex(where: matches), file: file, line: line)
            let dns = try XCTUnwrap(rules.lastIndex { $0["action"] as? String == "hijack-dns" },
                                    file: file, line: line)
            let route = try XCTUnwrap(rules.firstIndex {
                $0["action"] as? String == "route" && (precedesLAN || !isEarlyThreeTierLANRoute($0))
            }, file: file, line: line)
            XCTAssertEqual(rules[reject]["action"] as? String, "reject", file: file, line: line)
            XCTAssertLessThan(dns, reject, file: file, line: line)
            XCTAssertLessThan(reject, route, file: file, line: line)
        }
    }

    func testEncryptedDNSRejectPrecedesEveryDirectPermit() throws {
        try assertAntiLeakReject({ $0["port"] as? [Int] == ConfigPipeline.encryptedDNSPorts }, precedesLAN: true)
    }

    func testRawSTUNPortRejectPrecedesEveryDirectPermit() throws {
        try assertAntiLeakReject {
            $0["port"] as? [Int] == ConfigPipeline.stunUDPPorts && $0["network"] as? [String] == ["udp", "icmp"]
        }
    }

    func testPublicSTUNRejectPrecedesEveryDirectPermit() throws {
        try assertAntiLeakReject {
            ($0["domain_suffix"] as? [String]) == ConfigPipeline.publicStunSuffixes
                && $0["network"] as? [String] == ["udp", "icmp"]
        }
    }

    func testOverseasIPv4UDPRejectPrecedesEveryDirectPermit() throws {
        try assertAntiLeakReject {
            ($0["ip_cidr"] as? [String]) == ConfigPipeline.overseasUDPRejectIPv4CIDRs
                && $0["network"] as? [String] == ["udp", "icmp"]
        }
    }

    func testOverseasIPv6UDPRejectPrecedesEveryDirectPermit() throws {
        XCTAssertFalse(ConfigPipeline.overseasUDPRejectIPv6CIDRs.contains { cidr in
            let lower = cidr.lowercased()
            return lower.hasPrefix("fe80:") || lower.hasPrefix("fc") || lower.hasPrefix("fd")
                || lower.hasPrefix("ff") || lower.hasPrefix("::1/")
        }, "overseas IPv6 UDP reject must never swallow Continuity or LAN IPv6")
        try assertAntiLeakReject {
            ($0["ip_cidr"] as? [String]) == ConfigPipeline.overseasUDPRejectIPv6CIDRs
                && $0["network"] as? [String] == ["udp", "icmp"] && $0["ip_version"] as? Int == 6
        }
    }

    func testHTTPSAndSVCBAreSuppressedBeforeDNSResolvers() throws {
        let documents = try strictAntiLeakDocuments() + [
            try ThreeTierRoutingContract.graph(home: "Tono-Home-Residential", physicalInterface: "en0",
                                               fakeRange: "198.18.128.0/20", variant: .aiHome),
        ]
        for document in documents {
            let rules = try XCTUnwrap((document["dns"] as? [String: Any])?["rules"] as? [[String: Any]])
            let firstUpstream = try XCTUnwrap(rules.firstIndex {
                $0["action"] as? String == "evaluate"
                    || (($0["server"] as? String).map { $0 != "Tono-FakeIP" } == true)
            })
            let suppressed = rules.indices.filter { index in
                rules[index]["query_type"] as? [String] == ["HTTPS", "SVCB"]
                    && rules[index]["action"] as? String == "predefined"
                    && rules[index]["rcode"] as? String == "NOERROR"
            }
            XCTAssertFalse(suppressed.isEmpty)
            for index in suppressed {
                XCTAssertEqual(Set(rules[index]["inbound"] as? [String] ?? []),
                               ["Tono-DNS", "Tono-TUN", "Tono-Mixed"])
                XCTAssertLessThan(index, firstUpstream)
            }
        }
    }

    private typealias Snapshot = ConfigPipeline.SingBoxOfflineSnapshot
    private typealias Requirements = ConfigPipeline.SingBoxDerivedRequirements
    private let secret = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8="

    private func reference() throws -> [String: Any] {
        let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let data = try Data(contentsOf: root.appendingPathComponent(
            "docs/reports/sing-box-evaluation/migration-m0/reference.json"))
        // Do not silently compare with a subsequently edited shared contract.
        XCTAssertEqual(SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined(),
                       "f9977c06ccddf1001a77f0fe6ec13c5ffce4c053f8b721de908501fdf04ddbc0")
        return try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    private func nodes() throws -> [ProxyNode] {
        let input = try XCTUnwrap(reference()["input"] as? [String: Any])
        return try XCTUnwrap(input["nodes"] as? [[String: Any]]).map { raw in
            var node = ProxyNode(name: try XCTUnwrap(raw["name"] as? String))
            node.type = .vless
            node.server = try XCTUnwrap(raw["server"] as? String)
            node.port = try XCTUnwrap(raw["port"] as? Int)
            node.uuid = raw["uuid"] as? String
            node.tls = true
            node.network = "tcp"
            node.sni = raw["servername"] as? String
            node.clientFingerprint = raw["client-fingerprint"] as? String
            node.flow = raw["flow"] as? String
            let reality = try XCTUnwrap(raw["reality-opts"] as? [String: Any])
            node.realityPublicKey = reality["public-key"] as? String
            node.realityShortId = reality["short-id"] as? String
            return node
        }
    }

    /// A managed hy2 block read by the production catalog parser, so the
    /// published key name is part of what the test pins.
    private func catalogHY2(name: String, server: String, spki: String, downMbps: Int? = nil) throws -> ProxyNode {
        let downLine = downMbps.map { "\n    down-mbps: \($0)" } ?? ""
        let yaml = """
        proxies:
          - name: \(name)
            type: hysteria2
            server: \(server)
            port: 443
            password: 11111111-1111-4111-8111-111111111111
            sni: exit.example.com
            fingerprint: \(String(repeating: "ab", count: 32))
            certificate-public-key-sha256: "\(spki)"\(downLine)
        """
        return try XCTUnwrap(ConfigParser.parseSubscription(yaml).first)
    }

    private func snapshot(_ object: [String: Any], identity: String = "synthetic-owner",
                          status: Snapshot.Status = .syntheticOfflineOnly) throws -> Snapshot {
        let data = try JSONSerialization.data(withJSONObject: object, options: [.sortedKeys])
        let digest = Data(SHA256.hash(data: data)).base64EncodedString()
            .replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
        return Snapshot(rawJSON: data, identity: identity, revision: 17, digest: digest, status: status)
    }

    private func catalog(_ values: [ProxyNode]? = nil, routing: [String: Any] = [:]) throws -> Snapshot {
        let data = try JSONEncoder().encode(values ?? nodes())
        return try snapshot(["nodes": JSONSerialization.jsonObject(with: data), "routing": routing])
    }

    private func policy() throws -> [String: Any] {
        let input = try XCTUnwrap(reference()["input"] as? [String: Any])
        return try XCTUnwrap(input["policy_document"] as? [String: Any])
    }

    private func draft(catalog: Snapshot? = nil, policy: Snapshot? = nil,
                       plan: ConfigPipeline.ManagedDirectRuntimePolicy? = nil,
                       requirements: Requirements? = Requirements(nativeAppDirect: false),
                       mixedPort: Int = 29190, controllerPort: Int = 29191,
                       secret: String? = nil, selected: String = "Fixture Beta") throws -> ConfigPipeline.SingBoxRuntimeDraft {
        try ConfigPipeline.makeSingBoxOfflineDraft(
            catalog: catalog ?? self.catalog(), policy: policy ?? snapshot(self.policy()),
            selected: selected, directPlan: plan, derivedRequirements: requirements,
            platform: "macos-arm64", controllerPort: controllerPort, mixedPort: mixedPort,
            controllerSecret: secret ?? self.secret, generation: 73
        )
    }

    func testAsymmetricReferenceAndDraftOnlyReceipt() throws {
        let value = try draft()
        var expected = try XCTUnwrap(reference()["windows_runtime"] as? [String: Any])
        var inbounds = try XCTUnwrap(expected["inbounds"] as? [[String: Any]])
        inbounds[0]["interface_name"] = "utun199"
        expected["inbounds"] = inbounds
        let actual = try XCTUnwrap(JSONSerialization.jsonObject(with: value.runtimeJSON) as? NSDictionary)
        XCTAssertEqual(actual, expected as NSDictionary)
        XCTAssertEqual(value.dialEndpoints, [.init(host: "9.9.9.9", port: 8443, transport: "tcp")])
        XCTAssertEqual(value.runtimeSHA256, SHA256.hash(data: value.runtimeJSON).map { String(format: "%02x", $0) }.joined())
        XCTAssertEqual(value.generation, 73)
        XCTAssertEqual(value.catalogSnapshot.revision, 17)
        XCTAssertEqual(value.lifecycle, .syntheticDraftOnly)
        XCTAssertEqual(value.selectedIndex, 1)
        XCTAssertFalse(value.runtimeJSON.starts(with: [0xEF, 0xBB, 0xBF]))
    }

    func testDiagnosticReflectionDoesNotExposeCredentialsOrNodes() throws {
        let value = try draft()
        var diagnostics = "\(value) \(String(reflecting: value)) \(value.catalogSnapshot)"
        dump(value, to: &diagnostics)
        XCTAssertFalse(diagnostics.contains(secret))
        XCTAssertFalse(diagnostics.contains("11111111-1111"))
        XCTAssertFalse(diagnostics.contains("Fixture Beta"))
        XCTAssertFalse(diagnostics.contains("9.9.9.9"))
        XCTAssertFalse(diagnostics.contains("3p7bfXt9"))
    }

    func testRawPolicyCannotBeFilteredIntoNoRequirements() throws {
        var raw = try policy()
        raw["domains"] = [["host": "invalid requirement", "ports": [443]]]
        XCTAssertThrowsError(try draft(policy: snapshot(raw))) {
            XCTAssertEqual($0 as? ConfigPipeline.SingBoxError, .unsupportedPolicy)
        }
        raw = try policy()
        raw["futureRouting"] = []
        XCTAssertThrowsError(try draft(policy: snapshot(raw))) {
            XCTAssertEqual($0 as? ConfigPipeline.SingBoxError, .unsupportedPolicy)
        }
        raw = try policy()
        raw["version"] = 4
        XCTAssertThrowsError(try draft(policy: snapshot(raw))) {
            XCTAssertEqual($0 as? ConfigPipeline.SingBoxError, .unsupportedPolicy)
        }
    }

    func testNilAndEmptyDirectPlanDoNotEraseProductDefaults() throws {
        XCTAssertThrowsError(try draft(requirements: nil))
        XCTAssertThrowsError(try draft(requirements: Requirements()))
        let empty = ConfigPipeline.ManagedDirectRuntimePolicy(
            physicalInterface: "en0", domainPins: [], mediaEndpoints: [])
        XCTAssertTrue(empty.isEmpty)
        XCTAssertTrue(empty.nativeAppDirect)
        XCTAssertThrowsError(try draft(plan: empty)) {
            XCTAssertEqual($0 as? ConfigPipeline.SingBoxError, .unsupportedPolicy)
        }
        var unknown = Requirements(nativeAppDirect: false)
        unknown.additionalCapabilities = ["udp"]
        XCTAssertThrowsError(try draft(requirements: unknown))
    }

    func testPresentInvalidHomeRoutingAndDerivedHomeAreRejected() throws {
        XCTAssertThrowsError(try draft(catalog: catalog(routing: ["homeProxy": ""]))) {
            XCTAssertEqual($0 as? ConfigPipeline.SingBoxError, .unsupportedHomeRoute)
        }
        XCTAssertThrowsError(try draft(catalog: catalog(routing: ["homeSocks5": NSNull()]))) {
            XCTAssertEqual($0 as? ConfigPipeline.SingBoxError, .unsupportedHomeRoute)
        }
        var requirements = Requirements(nativeAppDirect: false)
        requirements.homeRoute = true
        XCTAssertThrowsError(try draft(requirements: requirements))
    }

    func testUnselectedHy2IsRejectedWithoutPinConversion() throws {
        var values = try nodes()
        values[0].type = .hysteria2
        values[0].tlsFingerprint = String(repeating: "ab", count: 32)
        XCTAssertThrowsError(try draft(catalog: catalog(values))) {
            XCTAssertEqual($0 as? ConfigPipeline.SingBoxError, .unsupportedTransport)
            XCTAssertEqual(String(describing: $0), "TONO_SINGBOX_UNSUPPORTED_TRANSPORT")
        }
    }

    func testAdmissionAndExplicitFingerprintCannotBeBypassed() throws {
        var values = try nodes()
        values[0].clientFingerprint = nil
        XCTAssertThrowsError(try draft(catalog: catalog(values))) {
            XCTAssertEqual($0 as? ConfigPipeline.SingBoxError, .unsupportedFingerprint)
        }
        values = try nodes()
        values[0].server = "127.0.0.1"
        XCTAssertThrowsError(try draft(catalog: catalog(values))) {
            XCTAssertEqual($0 as? ConfigPipeline.SingBoxError, .invalidNode)
        }
        values = try nodes()
        values[0].name = "Tono-DNS"
        XCTAssertThrowsError(try draft(catalog: catalog(values)))
        XCTAssertThrowsError(try draft(selected: "not-in-catalog"))
    }

    func testUntrustedSnapshotDoesNotProduceDraft() throws {
        XCTAssertThrowsError(try draft(policy: snapshot(policy(), status: .expired))) {
            XCTAssertEqual($0 as? ConfigPipeline.SingBoxError, .untrustedSnapshot)
        }
        XCTAssertThrowsError(try draft(policy: snapshot(policy(), identity: "other-owner")))
        let good = try snapshot(policy())
        let bad = Snapshot(rawJSON: good.rawJSON, identity: good.identity, revision: 17,
                           digest: "mismatched", status: .syntheticOfflineOnly)
        XCTAssertThrowsError(try draft(policy: bad))
    }

    func testMixedDisabledAndControlRefusals() throws {
        let value = try draft(mixedPort: 0)
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: value.runtimeJSON) as? [String: Any])
        XCTAssertEqual((object["inbounds"] as? [Any])?.count, 2)
        XCTAssertThrowsError(try draft(mixedPort: 29191))
        XCTAssertThrowsError(try draft(controllerPort: 53))
        XCTAssertThrowsError(try draft(secret: String(secret.dropLast())))
    }

    func testExclusionsAreNumericSortedAndDeduplicatedWithoutWideningPermits() throws {
        var values = try nodes()
        values[0].server = "11.0.0.1"
        values[1].server = "2.0.0.1"
        var third = values[0]
        third.name = "Third"
        values.append(third)
        let value = try draft(catalog: catalog(values))
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: value.runtimeJSON) as? [String: Any])
        let tun = try XCTUnwrap((object["inbounds"] as? [[String: Any]])?.first)
        XCTAssertEqual(tun["route_exclude_address"] as? [String], ["2.0.0.1/32", "11.0.0.1/32"])
        XCTAssertEqual(value.dialEndpoints, [.init(host: "2.0.0.1", port: 8443, transport: "tcp")])
    }

    func testHY2WithPublishedSPKIPinGetsPinnedSingBoxOutbound() throws {
        let spki = Data(repeating: 0xab, count: 32).base64EncodedString()
        var values = try nodes()
        let hy2 = try catalogHY2(name: "Fixture Alpha · hy2", server: values[0].server, spki: spki)
        XCTAssertNil(ConfigPipeline.singBoxUnavailableReason(hy2))
        values.append(hy2)
        let overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: hy2.name)
        let result = try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: values, directPlan: nil)
        XCTAssertEqual(result.unavailableNodes, [:])
        XCTAssertEqual(result.dialEndpoints, [.init(host: values[0].server, port: 443, transport: "udp")])
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: result.runtimeJSON) as? [String: Any])
        let outbounds = try XCTUnwrap(json["outbounds"] as? [[String: Any]])
        let outbound = try XCTUnwrap(outbounds.first { $0["tag"] as? String == hy2.name })
        XCTAssertEqual(outbound["tls"] as? NSDictionary, [
            "enabled": true, "server_name": "exit.example.com", "certificate_public_key_sha256": [spki],
        ] as NSDictionary)
        XCTAssertEqual(outbound["keep_alive_period"] as? String, "5s")
        XCTAssertNil(outbound["idle_timeout"])
        XCTAssertNil(outbound["disable_chrome_parrot"])
        XCTAssertNil(outbound["down_mbps"])
        XCTAssertNil(outbound["up_mbps"])

        let hy2Brutal = try catalogHY2(name: "Fixture Alpha · hy2", server: values[0].server, spki: spki, downMbps: 100)
        var brutalValues = try nodes()
        brutalValues.append(hy2Brutal)
        let brutalOverlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: hy2Brutal.name)
        let brutalResult = try ConfigPipeline.buildSingBoxRuntime(overlay: brutalOverlay, nodes: brutalValues, directPlan: nil)
        let brutalJSON = try XCTUnwrap(JSONSerialization.jsonObject(with: brutalResult.runtimeJSON) as? [String: Any])
        let brutalOutbounds = try XCTUnwrap(brutalJSON["outbounds"] as? [[String: Any]])
        let brutalOutbound = try XCTUnwrap(brutalOutbounds.first { $0["tag"] as? String == hy2Brutal.name })
        XCTAssertEqual(brutalOutbound["down_mbps"] as? Int, 100)
        XCTAssertNil(brutalOutbound["up_mbps"])

        var low = hy2Brutal
        low.hy2DownMbps = 9
        XCTAssertNil(ConfigPipeline.canonicalHy2DownMbps(low.hy2DownMbps))
        var high = hy2Brutal
        high.hy2DownMbps = 501
        XCTAssertNil(ConfigPipeline.canonicalHy2DownMbps(high.hy2DownMbps))

        let leadingZeroYAML = """
        proxies:
          - name: Fixture LeadingZero · hy2
            type: hysteria2
            server: \(values[0].server)
            port: 443
            password: 11111111-1111-4111-8111-111111111111
            sni: exit.example.com
            fingerprint: \(String(repeating: "ab", count: 32))
            certificate-public-key-sha256: "\(spki)"
            down-mbps: 0100
        """
        let leadingZeroNode = try XCTUnwrap(ConfigParser.parseSubscription(leadingZeroYAML).first)
        XCTAssertNil(leadingZeroNode.hy2DownMbps)
    }

    func testProductRuntimePreservesHomeDirectAndRejectsHY2WithoutSPKIPin() throws {
        var overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: "Fixture Beta", claudeHomeNodeName: "Fixture Alpha")
        let plan = ConfigPipeline.ManagedDirectRuntimePolicy(physicalInterface: "en0",
            domainPins: [], webDomainPins: [.init(host: "www.qq.com", addresses: ["101.32.104.4"], ports: [443])],
            mediaEndpoints: [], directResolverHosts: ["www.qq.com"], trusted: true)
        var values = try nodes()
        var hy2 = values[0]
        hy2.name = "Fixture Alpha · hy2"
        hy2.type = .hysteria2
        hy2.network = "udp"
        hy2.password = "11111111-1111-4111-8111-111111111111"
        hy2.tlsFingerprint = String(repeating: "ab", count: 32)
        values.append(hy2)
        // Pinned sibling: its outbound reaches the bytes the fixed core checks below.
        values.append(try catalogHY2(name: "Fixture Beta · hy2", server: values[1].server,
                                     spki: Data(repeating: 0xcd, count: 32).base64EncodedString()))
        // Hosted CI has no reviewed app installed; supply the discovered path.
        ConfigPipeline.managedDirectBundlePathsOverride = ["/Applications/WeChat.app/"]
        defer { ConfigPipeline.managedDirectBundlePathsOverride = nil }
        let result = try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: values, directPlan: plan)
        XCTAssertEqual(result.unavailableNodes, [hy2.name: "TONO_SINGBOX_HY2_DER_PIN_UNSUPPORTED"])
        XCTAssertEqual(Set(result.dialEndpoints.map(\.host)), Set([values[0].server, values[1].server]))
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: result.runtimeJSON) as? [String: Any])
        let inbounds = try XCTUnwrap(json["inbounds"] as? [[String: Any]])
        XCTAssertNil(inbounds[0]["stack"])
        XCTAssertEqual(inbounds[0]["dns_mode"] as? String, "disabled")
        let outbounds = try XCTUnwrap(json["outbounds"] as? [[String: Any]])
        XCTAssertFalse(outbounds.contains { $0["tag"] as? String == hy2.name })
        XCTAssertFalse(outbounds.contains { $0["type"] as? String == "urltest" })
        let home = try XCTUnwrap(outbounds.first { $0["tag"] as? String == "Tono-Claude-Home" })
        XCTAssertEqual(home["outbounds"] as? [String], ["Fixture Alpha"])
        let route = try XCTUnwrap(json["route"] as? [String: Any])
        let rules = try XCTUnwrap(route["rules"] as? [[String: Any]])
        let homeRule = try XCTUnwrap(rules.firstIndex { $0["outbound"] as? String == "Tono-Claude-Home" })
        let directRule = try XCTUnwrap(rules.firstIndex { $0["outbound"] as? String == "Tono-China-App" })
        XCTAssertLessThan(homeRule, directRule)
        let homeSuffixes = try XCTUnwrap(rules[homeRule]["domain_suffix"] as? [String])
        let udpRule = try XCTUnwrap(rules.firstIndex {
            $0["network"] as? String == "udp" && $0["action"] as? String == "reject"
                && ($0["domain_suffix"] as? [String])?.contains("claude.ai") == true
        })
        let rejectedSuffixes = try XCTUnwrap(rules[udpRule]["domain_suffix"] as? [String])
        XCTAssertLessThan(udpRule, directRule)
        // Independent owner-requested hosts: a missing list entry must fail
        // even if both compilers faithfully emit the same incomplete list.
        for host in [
            "clau.de", "cdn.usefathom.com", "g.ai", "dify.ai", "poe.com",
            "groq.com", "sora.com", "cursor.sh", "ampcode.com", "cursor.com", "js.workos.com", "githubcopilot.com", "kiro.dev", "hark.com", "jasper.ai", "openart.ai",
            "clipdrop.co", "chatgpt.site", "deepmind.com", "ai.google.dev",
            "gemini.google", "openrouter.ai", "api.github.com", "deepmind.google",
            "api.jetbrains.ai", "jules.google.com", "notebooklm.google",
            "antigravity.google", "aida.googleapis.com", "generativeai.google",
            "makersuite.google.com", "antigravity-unleash.goog", "geller-pa.googleapis.com",
            "gateway.ai.cloudflare.com", "aisandbox-pa.googleapis.com", "cloudcode-pa.googleapis.com",
            "robinfrontend-pa.googleapis.com", "alkalicore-pa.clients6.google.com",
            "daily-cloudcode-pa.googleapis.com", "proactivebackend-pa.googleapis.com",
            "alkalimakersuite-pa.clients6.google.com",
            "google.com", "googleapis.com", "github.com", "githubusercontent.com", "githubassets.com",
            "reddit.com", "redd.it", "redditmedia.com", "redditstatic.com", "reddit.map.fastly.net",
            "tiktok.com", "tiktokv.com", "tiktokcdn.com", "tiktokcdn-us.com", "ttlivecdn.com",
        ] {
            XCTAssertTrue(homeSuffixes.contains(host), host)
            XCTAssertTrue(rejectedSuffixes.contains(host), host)
            XCTAssertThrowsError(try ConfigPipeline.validatedWebDirectDomain(host, trusted: true), host)
        }
        for shared in ["google.dev", "cloudflare.com", "gstatic.com", "youtube.com",
                       "bytedance.com", "ibyteimg.com", "fastly.net", "akamaized.net", "edgesuite.net"] {
            XCTAssertFalse(homeSuffixes.contains(shared), shared)
        }
        let cloudRule = try XCTUnwrap(rules.firstIndex {
            $0["network"] as? String == "tcp" && $0["outbound"] as? String == "Tono-Exit"
                && ($0["domain_suffix"] as? [String])?.contains("youtubei.googleapis.com") == true
        })
        XCTAssertLessThan(cloudRule, homeRule)
        let cloudSuffixes = try XCTUnwrap(rules[cloudRule]["domain_suffix"] as? [String])
        for host in ["youtube.com", "googlevideo.com", "youtube.googleapis.com", "youtubei.googleapis.com",
                     "youtube-ui.l.google.com", "pornhub.com", "phncdn.com"] {
            XCTAssertTrue(cloudSuffixes.contains(host), host)
            XCTAssertThrowsError(try ConfigPipeline.validatedWebDirectDomain(host, trusted: true), host)
        }
        let yaml = try Fixture.ownedRuntime(overlay: overlay, nodes: nodes(), directPolicy: plan)
        let googleHome = try XCTUnwrap(yaml.range(of: "DOMAIN-SUFFIX,googleapis.com)),Tono-Claude-Home"))
        let processHome = try XCTUnwrap(yaml.range(of: "PROCESS-NAME,Claude"))
        for host in ["youtubei.googleapis.com", "googlevideo.com", "pornhub.com", "phncdn.com"] {
            let cloud = try XCTUnwrap(yaml.range(of: "DOMAIN-SUFFIX,\(host))),Tono-Exit"))
            XCTAssertLessThan(cloud.lowerBound, googleHome.lowerBound)
            XCTAssertLessThan(cloud.lowerBound, processHome.lowerBound)
        }
        XCTAssertTrue(rules.contains { $0["mode"] as? String == "and" })
        XCTAssertTrue(result.directEndpoints.contains(.init(address: "223.5.5.5", port: 443, transport: "tcp")))
        overlay.selectedNodeName = hy2.name
        XCTAssertThrowsError(try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: values, directPlan: plan))
        // Hosted CI checks these actual Swift-emitted bytes with the fixed core.
        if let path = ProcessInfo.processInfo.environment["TEST_RUNNER_TONO_EMIT_SINGBOX"]
            ?? ProcessInfo.processInfo.environment["TONO_EMIT_SINGBOX"] {
            try result.runtimeJSON.write(to: URL(fileURLWithPath: path))
        }
    }

    func testAssistantDestinationsPrecedeReviewedBundleDirectWithoutAHomeHop() throws {
        let overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: "Fixture Beta")
        let plan = ConfigPipeline.ManagedDirectRuntimePolicy(physicalInterface: "en0",
            domainPins: [], webDomainPins: [], mediaEndpoints: [], trusted: true, nativeAppDirect: true)
        ConfigPipeline.managedDirectBundlePathsOverride = ["/Applications/WeChat.app/"]
        defer { ConfigPipeline.managedDirectBundlePathsOverride = nil }
        let result = try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: nodes(), directPlan: plan)
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: result.runtimeJSON) as? [String: Any])
        let rules = try XCTUnwrap((json["route"] as? [String: Any])?["rules"] as? [[String: Any]])
        let appDirect = try XCTUnwrap(rules.firstIndex { $0["outbound"] as? String == ConfigPipeline.appDirectGroupName })
        func precedesDirect(network: String, action: String, outbound: String?, key: String, value: String) {
            let index = rules.firstIndex { candidate in
                candidate["network"] as? String == network
                    && candidate["action"] as? String == action
                    && candidate["outbound"] as? String == outbound
                    && (candidate[key] as? [String])?.contains(value) == true
            }
            XCTAssertLessThan(try XCTUnwrap(index), appDirect)
        }
        precedesDirect(network: "tcp", action: "route", outbound: ConfigPipeline.exitGroupName, key: "domain_suffix", value: "claude.ai")
        precedesDirect(network: "tcp", action: "route", outbound: ConfigPipeline.exitGroupName, key: "ip_cidr", value: "160.79.104.0/21")
        precedesDirect(network: "udp", action: "reject", outbound: nil, key: "domain_suffix", value: "claude.ai")
        precedesDirect(network: "udp", action: "reject", outbound: nil, key: "ip_cidr", value: "160.79.104.0/21")
        let node = Fixture.realityNode()
        let yaml = try Fixture.ownedRuntime(
            overlay: Fixture.overlay(selectedNodeName: node.name),
            nodes: [node],
            directPolicy: plan
        )
        // `rulePathRegex` hex-escapes `/` and `.`. A search for the raw path
        // never matches the emitted PROCESS-PATH-REGEX payload.
        let wechatRegex = ConfigPipeline.rulePathRegex(for: "/Applications/WeChat.app/")
        let bundle = try XCTUnwrap(yaml.range(of: "PROCESS-PATH-REGEX,\(wechatRegex)"))
        for marker in [
            "DOMAIN-SUFFIX,claude.ai)),Tono-Exit",
            "DOMAIN-SUFFIX,claude.ai)),REJECT",
            "IP-CIDR,160.79.104.0/21,no-resolve)),Tono-Exit",
            "IP-CIDR,160.79.104.0/21,no-resolve)),REJECT",
        ] {
            XCTAssertLessThan(try XCTUnwrap(yaml.range(of: marker)).lowerBound, bundle.lowerBound)
        }
    }

    func testDashScopeRoutesAndDNSPrecedeAlibabaDirectWithoutOrWithAHomeHop() throws {
        let values = try nodes()
        let plan = ConfigPipeline.ManagedDirectRuntimePolicy(physicalInterface: "en0",
            domainPins: [], webDomainPins: [], mediaEndpoints: [], trusted: true)
        let check: (String?) throws -> Void = { home in
            let overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
                externalController: "127.0.0.1:29191", secret: self.secret, tunEnabled: true,
                selectedNodeName: "Fixture Beta", claudeHomeNodeName: home)
            let result = try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: values, directPlan: plan)
            let json = try XCTUnwrap(JSONSerialization.jsonObject(with: result.runtimeJSON) as? [String: Any])
            let route = try XCTUnwrap(json["route"] as? [String: Any])
            let rules = try XCTUnwrap(route["rules"] as? [[String: Any]])
            let direct = try XCTUnwrap(rules.firstIndex {
                $0["domain_suffix"] as? [String] == ["aliyuncs.com"] && $0["outbound"] as? String == ConfigPipeline.webDirectGroupName
            })
            let dns = try XCTUnwrap(json["dns"] as? [String: Any])
            let dnsRules = try XCTUnwrap(dns["rules"] as? [[String: Any]])
            let directDNS = try XCTUnwrap(dnsRules.firstIndex { $0["server"] as? String == "Tono-China-DNS" })
            let target = home == nil ? ConfigPipeline.exitGroupName : ConfigPipeline.claudeHomeGroupName
            for suffix in ["dashscope-intl.aliyuncs.com", "dashscope-us.aliyuncs.com", "maas.aliyuncs.com"] {
                let tcp = try XCTUnwrap(rules.firstIndex {
                    $0["network"] as? String == "tcp" && ($0["domain_suffix"] as? [String])?.contains(suffix) == true && $0["outbound"] as? String == target
                }, suffix)
                let udp = try XCTUnwrap(rules.firstIndex {
                    $0["network"] as? String == "udp" && ($0["domain_suffix"] as? [String])?.contains(suffix) == true && $0["action"] as? String == "reject"
                }, suffix)
                XCTAssertLessThan(tcp, direct, suffix)
                XCTAssertLessThan(udp, direct, suffix)
                let protectedDNS = try XCTUnwrap(dnsRules.firstIndex {
                    ($0["domain_suffix"] as? [String])?.contains(suffix) == true && $0["server"] as? String == "Tono-FakeIP"
                }, suffix)
                let outboundDNS = try XCTUnwrap(dnsRules.firstIndex {
                    ($0["domain_suffix"] as? [String])?.contains(suffix) == true && $0["server"] as? String == "Tono-DoH"
                }, suffix)
                let backupDNS = try XCTUnwrap(dnsRules.firstIndex {
                    ($0["domain_suffix"] as? [String])?.contains(suffix) == true && $0["server"] as? String == "Tono-DoH-Backup"
                }, suffix)
                let failedDNS = try XCTUnwrap(dnsRules.firstIndex {
                    ($0["domain_suffix"] as? [String])?.contains(suffix) == true && $0["action"] as? String == "reject"
                }, "failed protected lookups must not fall through to China DNS: \(suffix)")
                let primaryResponse = try XCTUnwrap(dnsRules.dropFirst(outboundDNS + 1).first)
                XCTAssertEqual(primaryResponse["match_response"] as? String, dnsRules[outboundDNS]["tag"] as? String)
                XCTAssertEqual(primaryResponse["response_rcode"] as? String, "NOERROR")
                XCTAssertEqual(primaryResponse["action"] as? String, "respond")
                let backupResponse = try XCTUnwrap(dnsRules.dropFirst(backupDNS + 1).first)
                XCTAssertEqual(backupResponse["match_response"] as? String, dnsRules[backupDNS]["tag"] as? String)
                XCTAssertEqual(backupResponse["action"] as? String, "respond")
                XCTAssertLessThan(protectedDNS, directDNS, suffix)
                XCTAssertLessThan(outboundDNS, directDNS, suffix)
                XCTAssertLessThan(outboundDNS, backupDNS, suffix)
                XCTAssertLessThan(backupDNS, directDNS, suffix)
                XCTAssertLessThan(backupDNS, failedDNS, suffix)
                XCTAssertLessThan(failedDNS, directDNS, suffix)
            }
        }
        try check(nil)
        try check("Fixture Alpha")
    }

    func testDirectRoutesNeverMatchOnProcessName() throws {
        // A plan opens root's web ports in PF, so any rule that sends a
        // basename to a direct outbound lets a renamed process leave untunneled.
        let overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: "Fixture Beta")
        let plan = ConfigPipeline.ManagedDirectRuntimePolicy(physicalInterface: "en0",
            domainPins: [], webDomainPins: [.init(host: "www.qq.com", addresses: ["101.32.104.4"], ports: [443])],
            mediaEndpoints: [], directResolverHosts: ["www.qq.com"], trusted: true)
        let result = try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: nodes(), directPlan: plan)
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: result.runtimeJSON) as? [String: Any])
        let rules = try XCTUnwrap((json["route"] as? [String: Any])?["rules"] as? [[String: Any]])
        let direct: Set<String> = ["DIRECT", ConfigPipeline.appDirectGroupName, ConfigPipeline.webDirectGroupName]
        let directRules = rules.filter { direct.contains($0["outbound"] as? String ?? "") }
        XCTAssertFalse(directRules.contains { $0["process_name"] != nil })
        XCTAssertFalse(directRules.contains { $0["process_path"] != nil },
                       "a process identity alone cannot authorize public DIRECT")
    }

    func testContinuityLocalBypassDoesNotForcePublicAppleTrafficDirectWithoutPolicy() throws {
        // With "Allow local network devices" on, the document main built.
        let overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: "Fixture Beta", allowLocalNetworkDevices: true)
        let result = try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: nodes(), directPlan: nil)
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: result.runtimeJSON) as? [String: Any])
        let route = try XCTUnwrap(json["route"] as? [String: Any])
        let rules = try XCTUnwrap(route["rules"] as? [[String: Any]])
        let localIndex = try XCTUnwrap(rules.firstIndex {
            $0["outbound"] as? String == "DIRECT" && $0["ip_cidr"] != nil
        })
        let local = Set(try XCTUnwrap(rules[localIndex]["ip_cidr"] as? [String]))
        XCTAssertTrue(Set(["169.254.0.0/16", "fe80::/10", "fc00::/7", "224.0.0.0/4", "ff00::/8"])
            .isSubset(of: local), "AWDL/link-local and multicast remain direct")
        let inbounds = try XCTUnwrap(json["inbounds"] as? [[String: Any]])
        let tun = try XCTUnwrap(inbounds.first { $0["type"] as? String == "tun" })
        let excluded = Set(try XCTUnwrap(tun["route_exclude_address"] as? [String]))
        let capturedUnlessExcluded: Set<String> = [
            "10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16",
            "224.0.0.0/4", "255.255.255.255/32", "fe80::/10", "fc00::/7", "ff00::/8",
        ]
        XCTAssertTrue(capturedUnlessExcluded.isSubset(of: excluded),
            "Darwin auto-route must not deliver link broadcast or multicast to utun")
        XCTAssertFalse(excluded.contains { $0.hasSuffix("/0") },
            "route exclusion must not punch out a default route")
        let ipv6RejectIndex = try XCTUnwrap(rules.firstIndex {
            $0["ip_version"] as? Int == 6 && $0["action"] as? String == "reject" && $0["ip_cidr"] == nil && $0["network"] == nil
        })
        XCTAssertLessThan(localIndex, ipv6RejectIndex, "local IPv6 must bypass the public IPv6 reject")
        XCTAssertFalse(rules.contains {
            $0["outbound"] as? String == "DIRECT" && $0["process_path"] != nil
                && $0["ip_cidr"] == nil
        }, "Apple public TCP traffic must not bypass a healthy tunnel without matching PF authorization")
        XCTAssertEqual(route["final"] as? String, ConfigPipeline.exitGroupName)
    }

    /// A29: "Allow local network devices" off in the Core.
    /// - The private, CGNAT, link-local and ULA ranges are refused before any
    ///   direct route, whether the flow came through the TUN, the loopback
    ///   mixed proxy or a reviewed app's route.
    /// - A flow a direct rule matches by name or process (a hostname resolved
    ///   later, at dial time) is resolved where it is routed and refused when
    ///   the answer is local, before that direct rule.
    /// - On adds nothing: the document main built.
    func testLocalNetworkDevicesOffRejectsLocalRangesAndLateResolvedNames() throws {
        ConfigPipeline.managedDirectBundlePathsOverride = ["/Applications/WeChat.app/"]
        defer { ConfigPipeline.managedDirectBundlePathsOverride = nil }
        let plan = ConfigPipeline.ManagedDirectRuntimePolicy(physicalInterface: "en0",
            domainPins: [], webDomainPins: [.init(host: "www.qq.com", addresses: ["101.32.104.4"], ports: [443])],
            mediaEndpoints: [], directResolverHosts: ["www.qq.com"], trusted: true, nativeAppDirect: true)
        func rules(allow: Bool) throws -> [[String: Any]] {
            let overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
                externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
                selectedNodeName: "Fixture Beta", allowLocalNetworkDevices: allow)
            let result = try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: nodes(), directPlan: plan)
            let json = try XCTUnwrap(JSONSerialization.jsonObject(with: result.runtimeJSON) as? [String: Any])
            return try XCTUnwrap((json["route"] as? [String: Any])?["rules"] as? [[String: Any]])
        }
        XCTAssertEqual(Set(ConfigPipeline.localNetworkDeviceCIDRs), [
            "10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "100.64.0.0/10",
            "169.254.0.0/16", "fe80::/10", "fc00::/7",
        ])
        let localReject: NSDictionary = ["ip_cidr": ConfigPipeline.localNetworkDeviceCIDRs,
                                         "action": "reject", "no_drop": true]
        let direct: Set<String> = ["DIRECT", ConfigPipeline.appDirectGroupName, ConfigPipeline.webDirectGroupName]
        let off = try rules(allow: false)
        let reject = try XCTUnwrap(off.firstIndex { $0 as NSDictionary == localReject })
        let firstDirect = try XCTUnwrap(off.firstIndex { direct.contains($0["outbound"] as? String ?? "") })
        XCTAssertLessThan(reject, firstDirect, "the local ranges are refused before any direct route")

        // Every direct rule that does not match the destination by address is
        // preceded by a resolve of the same match and a reject of a local answer.
        var nameMatchedDirect = 0
        for (index, rule) in off.enumerated() {
            guard direct.contains(rule["outbound"] as? String ?? ""),
                  rule["ip_cidr"] == nil, rule["type"] == nil else { continue }
            nameMatchedDirect += 1
            XCTAssertGreaterThanOrEqual(index, 2)
            let resolve = off[index - 2]
            let lateReject = off[index - 1]
            XCTAssertEqual(resolve["action"] as? String, "resolve")
            XCTAssertEqual(lateReject["action"] as? String, "reject")
            XCTAssertEqual(lateReject["type"] as? String, "logical")
            let parts = try XCTUnwrap(lateReject["rules"] as? [[String: Any]])
            XCTAssertEqual(parts.last?["ip_cidr"] as? [String], ConfigPipeline.localNetworkDeviceCIDRs)
            for key in ["domain_suffix", "process_path_regex", "port", "network"] where rule[key] != nil {
                XCTAssertEqual(resolve[key] as? NSObject, rule[key] as? NSObject, key)
                XCTAssertEqual(parts.first?[key] as? NSObject, rule[key] as? NSObject, key)
            }
            if rule["outbound"] as? String != "DIRECT" {
                XCTAssertEqual(resolve["server"] as? String, "Tono-China-DNS",
                               "resolved with the direct outbound's own resolver")
            }
        }
        XCTAssertGreaterThanOrEqual(nameMatchedDirect, 3, "web suffix, reviewed app and mDNS-port rules")

        let on = try rules(allow: true)
        XCTAssertFalse(on.contains { $0 as NSDictionary == localReject })
        XCTAssertFalse(on.contains { $0["action"] as? String == "resolve" && $0["domain"] == nil })
        XCTAssertEqual(on.count, off.count - 1 - 2 * nameMatchedDirect, "on is main's document")
    }

    func testThreeTierSnapshotCompilesFixedDNSAndPassesThePackagedParser() throws {
        let values = try nodes()
        var overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: "Fixture Beta", claudeHomeSocks5: .init(
                host: "9.9.9.8", port: 11080, username: "fixture-user", password: "fixture-password"))
        let stable = try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: values, directPlan: nil)
        let result = try ConfigPipeline.buildThreeTierSingBoxRuntime(overlay: overlay, nodes: values, physicalInterface: "en0", fakeIPSlot: 3)
        let document = try XCTUnwrap(JSONSerialization.jsonObject(with: result.runtimeJSON) as? [String: Any])
        XCTAssertTrue(ThreeTierRoutingContract.admits(document))
        let rules = try XCTUnwrap((document["route"] as? [String: Any])?["rules"] as? [[String: Any]])
        let video = try XCTUnwrap(rules.firstIndex { ($0["domain_suffix"] as? [String])?.contains("youtubei.googleapis.com") == true && $0["action"] as? String == "route" })
        let home = try XCTUnwrap(rules.firstIndex { ($0["domain_suffix"] as? [String])?.contains("googleapis.com") == true && $0["action"] as? String == "route" })
        let domestic = try XCTUnwrap(rules.firstIndex { $0["outbound"] as? String == "Tono-ThreeTier-Direct" && ($0["domain"] as? [String])?.contains("www.bilibili.com") == true })
        let earlyLAN = rules[..<home].filter { $0["outbound"] as? String == "Tono-ThreeTier-Direct" }
        XCTAssertFalse(earlyLAN.isEmpty, "LAN routes precede Home")
        XCTAssertTrue(earlyLAN.allSatisfy { $0["type"] as? String == "logical" && $0["mode"] as? String == "and" },
                      "A direct row before Home is only a LAN row that also excludes protected names")
        XCTAssertLessThan(video, home)
        XCTAssertLessThan(home, domestic)
        XCTAssertEqual(rules[video]["outbound"] as? String, "Tono-Exit")
        XCTAssertEqual(rules[home]["outbound"] as? String, "Tono-Home-Residential")
        XCTAssertTrue((rules[domestic]["domain"] as? [String])?.contains("www.bilibili.com") == true)
        XCTAssertNil(rules[domestic]["domain_suffix"])
        XCTAssertEqual(rules[domestic]["network"] as? String, "tcp")
        let cloud = try XCTUnwrap(rules.firstIndex { ($0["domain"] as? [String])?.contains("www.wikipedia.org") == true && $0["action"] as? String == "route" })
        let ordinary = try XCTUnwrap(rules.firstIndex { $0["outbound"] as? String == "Tono-ThreeTier-Direct" && $0["domain"] == nil && $0["type"] == nil })
        XCTAssertLessThan(home, cloud)
        XCTAssertLessThan(cloud, ordinary)
        XCTAssertEqual(rules[cloud]["outbound"] as? String, "Tono-Exit")
        XCTAssertTrue(NSDictionary(dictionary: rules[ordinary]).isEqual(to: ["network": "tcp", "port": [80, 443], "action": "route", "outbound": "Tono-ThreeTier-Direct"]),
                      "Unlisted ordinary hosts and public cached IPs use DIRECT without a country-list match")
        XCTAssertEqual(rules[ordinary - 3]["server"] as? String, "Tono-ThreeTier-China-DNS")
        XCTAssertEqual(rules[ordinary - 2]["action"] as? String, "reject", "Private DNS answers cannot escape the default path")
        XCTAssertTrue(NSDictionary(dictionary: rules[ordinary - 1]).isEqual(to: ["network": "tcp", "ip_cidr": ["160.79.104.0/21"], "action": "route", "outbound": "Tono-Home-Residential"]),
                      "Late ordinary answers must recheck Home CIDRs before DIRECT")
        XCTAssertTrue(NSDictionary(dictionary: rules[domestic - 1]).isEqual(to: rules[ordinary - 1]),
                      "An explicit domestic hostname cannot bypass a resolved Home CIDR either")
        XCTAssertEqual((document["route"] as? [String: Any])?["final"] as? String, "Tono-ThreeTier-Direct")
        XCTAssertEqual(rules.last?["action"] as? String, "reject")
        let dns = try XCTUnwrap(document["dns"] as? [String: Any])
        let servers = try XCTUnwrap(dns["servers"] as? [[String: Any]])
        XCTAssertEqual(servers[0]["inet4_range"] as? String, "198.18.176.0/20")
        XCTAssertEqual(servers[2]["detour"] as? String, "Tono-Home-Residential")
        XCTAssertEqual(servers[2]["server"] as? String, "1.1.1.1")
        XCTAssertEqual(servers[3]["detour"] as? String, "Tono-ThreeTier-Direct")
        XCTAssertEqual(dns["final"] as? String, "Tono-ThreeTier-China-DNS")
        let dnsRules = try XCTUnwrap(dns["rules"] as? [[String: Any]])
        XCTAssertTrue(NSDictionary(dictionary: try XCTUnwrap(dnsRules.last)).isEqual(to: ["action": "route", "server": "Tono-ThreeTier-China-DNS"]))
        XCTAssertTrue(dnsRules.contains { $0["domain"] == nil && $0["domain_suffix"] == nil && $0["inbound"] != nil && $0["server"] as? String == "Tono-FakeIP" })
        XCTAssertTrue(rules[..<home].contains { $0["action"] as? String == "resolve" && $0["server"] as? String == "Tono-ThreeTier-Home-DNS" })
        var bad = document
        var wrongDNS = dns
        var wrongServers = servers
        wrongServers[2]["detour"] = "Tono-Exit"
        wrongDNS["servers"] = wrongServers
        bad["dns"] = wrongDNS
        XCTAssertFalse(ThreeTierRoutingContract.admits(bad))
        var wrongRoute = try XCTUnwrap(document["route"] as? [String: Any])
        var wrongRules = rules
        wrongRules[home]["outbound"] = "Tono-ThreeTier-Direct"
        wrongRoute["rules"] = wrongRules
        bad = document
        bad["route"] = wrongRoute
        XCTAssertFalse(ThreeTierRoutingContract.admits(bad), "Default DIRECT must not weaken a recognized Home match")
        XCTAssertThrowsError(try ConfigPipeline.buildThreeTierSingBoxRuntime(overlay: overlay, nodes: values, physicalInterface: "utun199"))
        XCTAssertEqual(try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: values, directPlan: nil).runtimeJSON, stable.runtimeJSON)
        overlay.claudeHomeSocks5 = nil
        XCTAssertThrowsError(try ConfigPipeline.buildThreeTierSingBoxRuntime(overlay: overlay, nodes: values, physicalInterface: "en0"))
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent("tono-three-tier-check-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let config = directory.appendingPathComponent("config.json")
        try result.runtimeJSON.write(to: config)
        let process = Process()
        process.executableURL = try XCTUnwrap(CoreRuntimeManager().findBinary())
        process.arguments = ["check", "-D", directory.path, "-c", config.path]
        let output = Pipe()
        process.standardOutput = output
        process.standardError = output
        try process.run()
        process.waitUntilExit()
        XCTAssertEqual(process.terminationStatus, 0, String(decoding: output.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self))
    }

    /// Provider Home lines are gateway names (decodo's `isp.decodo.com`), not
    /// addresses. Both strict modes compile them, and the packaged core accepts
    /// the result; a special-use name is still refused.
    func testStrictModesAcceptAHostnameHomeLine() throws {
        let values = try nodes()
        var overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: "Fixture Beta", claudeHomeSocks5: .init(
                host: "ISP.Decodo.com", port: 10080, username: "fixture-user", password: "fixture-password"))
        for variant in [ThreeTierRoutingContract.Variant.threeTier, .aiHome] {
            let result = try ConfigPipeline.buildThreeTierSingBoxRuntime(overlay: overlay, nodes: values,
                physicalInterface: "en0", fakeIPSlot: 3, variant: variant)
            let document = try XCTUnwrap(JSONSerialization.jsonObject(with: result.runtimeJSON) as? [String: Any])
            XCTAssertTrue(variant == .aiHome ? ThreeTierRoutingContract.admitsAIHome(document)
                : ThreeTierRoutingContract.admits(document))
            let outbounds = try XCTUnwrap(document["outbounds"] as? [[String: Any]])
            let home = try XCTUnwrap(outbounds.first { $0["type"] as? String == "socks" })
            XCTAssertEqual(home["server"] as? String, "isp.decodo.com")
            XCTAssertEqual(home["detour"] as? String, "Tono-Exit", "the cloud node resolves and dials the Home gateway")
            XCTAssertFalse(result.dialEndpoints.contains { $0.host.contains("decodo") }, "no direct permit for the Home gateway")
            let directory = FileManager.default.temporaryDirectory.appendingPathComponent("tono-home-hostname-\(UUID().uuidString)")
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            defer { try? FileManager.default.removeItem(at: directory) }
            let config = directory.appendingPathComponent("config.json")
            try result.runtimeJSON.write(to: config)
            let process = Process()
            process.executableURL = try XCTUnwrap(CoreRuntimeManager().findBinary())
            process.arguments = ["check", "-D", directory.path, "-c", config.path]
            let output = Pipe()
            process.standardOutput = output
            process.standardError = output
            try process.run()
            process.waitUntilExit()
            XCTAssertEqual(process.terminationStatus, 0, String(decoding: output.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self))
        }
        overlay.claudeHomeSocks5 = .init(host: "printer.local", port: 10080, username: "fixture-user", password: "fixture-password")
        XCTAssertThrowsError(try ConfigPipeline.buildThreeTierSingBoxRuntime(overlay: overlay, nodes: values,
            physicalInterface: "en0", variant: .aiHome))
    }

    /// AI Home: the three-tier AI rules, Home DNS and Home outbound, but every
    /// other flow (UDP, LAN, unlisted hosts) goes DIRECT; only AI UDP is refused.
    func testAIHomeSnapshotKeepsAIOnHomeAndSendsTheRestDirect() throws {
        let values = try nodes()
        var overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: "Fixture Beta", claudeHomeSocks5: .init(
                host: "9.9.9.8", port: 11080, username: "fixture-user", password: "fixture-password"))
        let threeTier = try ConfigPipeline.buildThreeTierSingBoxRuntime(overlay: overlay, nodes: values, physicalInterface: "en0", fakeIPSlot: 3)
        let result = try ConfigPipeline.buildThreeTierSingBoxRuntime(overlay: overlay, nodes: values,
            physicalInterface: "en0", fakeIPSlot: 3, variant: .aiHome)
        let document = try XCTUnwrap(JSONSerialization.jsonObject(with: result.runtimeJSON) as? [String: Any])
        let strict = try XCTUnwrap(JSONSerialization.jsonObject(with: threeTier.runtimeJSON) as? [String: Any])
        XCTAssertTrue(ThreeTierRoutingContract.admitsAIHome(document))
        XCTAssertFalse(ThreeTierRoutingContract.admits(document))
        XCTAssertFalse(ThreeTierRoutingContract.isThreeTierRuntime(document), "the helper must not bind it strict")
        XCTAssertEqual(ThreeTierRoutingContract.routingMode(of: document), "ai-home")
        XCTAssertFalse(ThreeTierRoutingContract.admitsAIHome(strict))
        let route = try XCTUnwrap(document["route"] as? [String: Any])
        let rules = try XCTUnwrap(route["rules"] as? [[String: Any]])
        XCTAssertEqual(route["final"] as? String, "Tono-AIHome-Direct")
        XCTAssertFalse(rules.contains { $0["action"] as? String == "reject" && $0.keys.sorted() == ["action"] },
                       "no catch-all reject: unlisted traffic reaches the DIRECT final")
        XCTAssertFalse(rules.contains { ($0["network"] as? [String])?.contains("udp") == true && $0["domain_suffix"] == nil
                           && $0["ip_cidr"] == nil && $0["domain"] == nil },
                       "ordinary UDP is not refused")
        let homeRoutes = rules.indices.filter { rules[$0]["outbound"] as? String == "Tono-Home-Residential" }
        // Suffixes, Home CIDR, auxiliary Home suffixes, then the two late CIDR rechecks.
        XCTAssertEqual(homeRoutes.count, 5)
        for index in homeRoutes {
            let rule = rules[index]
            XCTAssertEqual(rule["network"] as? String, "tcp")
            let next = rules[index + 1]
            XCTAssertEqual(next["network"] as? [String], ["udp", "icmp"])
            XCTAssertEqual(next["action"] as? String, "reject")
            for key in ["domain_suffix", "ip_cidr"] {
                XCTAssertEqual(next[key] as? NSObject, rule[key] as? NSObject, key)
            }
        }
        XCTAssertTrue(rules.last.map { NSDictionary(dictionary: $0).isEqual(to: rules[homeRoutes.last! + 1]) } == true,
                      "every flow resolved late rechecks the Home CIDRs before the DIRECT final")
        let strictRoute = try XCTUnwrap(strict["route"] as? [String: Any])
        let strictRules = try XCTUnwrap(strictRoute["rules"] as? [[String: Any]])
        let strictHome = strictRules.filter { $0["outbound"] as? String == "Tono-Home-Residential" }
        XCTAssertTrue(NSArray(array: homeRoutes.map { rules[$0] }).isEqual(to: strictHome), "AI matches equal three-tier's")
        XCTAssertFalse(rules.contains { ($0["domain_suffix"] as? [String])?.contains("anthropic.com") == true
                           && ["Tono-AIHome-Direct", "Tono-Exit"].contains($0["outbound"] as? String ?? "") })
        let dns = try XCTUnwrap(document["dns"] as? [String: Any])
        let servers = try XCTUnwrap(dns["servers"] as? [[String: Any]])
        XCTAssertEqual(servers[2]["tag"] as? String, "Tono-AIHome-Home-DNS")
        XCTAssertEqual(servers[2]["detour"] as? String, "Tono-Home-Residential")
        XCTAssertEqual(servers[3]["detour"] as? String, "Tono-AIHome-Direct")
        let rename = { (text: String) in text.replacingOccurrences(of: "Tono-ThreeTier-", with: "Tono-AIHome-") }
        let strictDNS = try JSONSerialization.data(withJSONObject: try XCTUnwrap(strict["dns"]), options: [.sortedKeys])
        XCTAssertEqual(try JSONSerialization.data(withJSONObject: dns, options: [.sortedKeys]),
                       Data(rename(String(decoding: strictDNS, as: UTF8.self)).utf8), "DNS equals three-tier's modulo tags")
        var leaking = document
        var leakingRoute = route
        var leakingRules = rules
        leakingRules[homeRoutes[0]]["outbound"] = "Tono-AIHome-Direct"
        leakingRoute["rules"] = leakingRules
        leaking["route"] = leakingRoute
        XCTAssertFalse(ThreeTierRoutingContract.admitsAIHome(leaking), "an AI match sent DIRECT is refused")
        overlay.allowLocalNetworkDevices = true
        XCTAssertNoThrow(try ConfigPipeline.buildThreeTierSingBoxRuntime(overlay: overlay, nodes: values,
            physicalInterface: "en0", variant: .aiHome))
        let withLANPreference = try ConfigPipeline.buildThreeTierSingBoxRuntime(overlay: overlay, nodes: values, physicalInterface: "en0", fakeIPSlot: 3)
        XCTAssertEqual(withLANPreference.runtimeJSON, threeTier.runtimeJSON, "Three-tier LAN does not depend on the Stable setting")
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent("tono-ai-home-check-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let config = directory.appendingPathComponent("config.json")
        try result.runtimeJSON.write(to: config)
        let process = Process()
        process.executableURL = try XCTUnwrap(CoreRuntimeManager().findBinary())
        process.arguments = ["check", "-D", directory.path, "-c", config.path]
        let output = Pipe()
        process.standardOutput = output
        process.standardError = output
        try process.run()
        process.waitUntilExit()
        XCTAssertEqual(process.terminationStatus, 0, String(decoding: output.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self))
    }

    /// The off document, with the reviewed app and web-direct routes it
    /// rewrites, is one the packaged sing-box accepts (`sing-box check`,
    /// what the helper runs before it starts the Core).
    func testLocalNetworkDevicesOffDocumentPassesSingBoxCheck() throws {
        ConfigPipeline.managedDirectBundlePathsOverride = ["/Applications/WeChat.app/"]
        defer { ConfigPipeline.managedDirectBundlePathsOverride = nil }
        let plan = ConfigPipeline.ManagedDirectRuntimePolicy(physicalInterface: "en0",
            domainPins: [], webDomainPins: [.init(host: "www.qq.com", addresses: ["101.32.104.4"], ports: [443])],
            mediaEndpoints: [], directResolverHosts: ["www.qq.com"], trusted: true, nativeAppDirect: true)
        let overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: "Fixture Beta", allowLocalNetworkDevices: false)
        let result = try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: nodes(), directPlan: plan)
        let binary = try XCTUnwrap(CoreRuntimeManager().findBinary(), "the packaged sing-box is part of the app")
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-a29-check-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let config = directory.appendingPathComponent("config.json")
        try result.runtimeJSON.write(to: config)
        let process = Process()
        process.executableURL = binary
        process.arguments = ["check", "-D", directory.path, "-c", config.path]
        let output = Pipe()
        process.standardOutput = output
        process.standardError = output
        try process.run()
        process.waitUntilExit()
        let text = String(decoding: output.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
        XCTAssertEqual(process.terminationStatus, 0, text)
    }

    func testWebDirectClientQueriesAreFakeIPBeforeRealResolvers() throws {
        ConfigPipeline.managedDirectBundlePathsOverride = ["/Applications/WeChat.app/"]
        defer { ConfigPipeline.managedDirectBundlePathsOverride = nil }
        let overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: "Fixture Beta", claudeHomeNodeName: "Fixture Alpha")
        let plan = ConfigPipeline.ManagedDirectRuntimePolicy(physicalInterface: "en0",
            domainPins: [], webDomainPins: [.init(host: "www.qq.com", addresses: ["101.32.104.4"], ports: [443])],
            mediaEndpoints: [], directResolverHosts: ["www.qq.com"], trusted: true)
        let result = try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: nodes(), directPlan: plan)
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: result.runtimeJSON) as? [String: Any])
        let dns = try XCTUnwrap(json["dns"] as? [String: Any])
        XCTAssertNil(dns["reverse_mapping"])
        let dnsRules = try XCTUnwrap(dns["rules"] as? [[String: Any]])
        let fakePin = try XCTUnwrap(dnsRules.firstIndex {
            $0["server"] as? String == "Tono-FakeIP" && ($0["domain"] as? [String]) == ["www.qq.com"]
                && ($0["query_type"] as? [String]) == ["A"]
        })
        let fakeSuffix = try XCTUnwrap(dnsRules.firstIndex {
            $0["server"] as? String == "Tono-FakeIP"
                && ($0["domain_suffix"] as? [String])?.contains("qq.com") == true
                && ($0["query_type"] as? [String]) == ["A"]
        })
        let hostsRule = try XCTUnwrap(dnsRules.firstIndex { $0["server"] as? String == "Tono-Hosts" })
        let chinaSuffix = try XCTUnwrap(dnsRules.firstIndex {
            $0["server"] as? String == "Tono-China-DNS"
                && ($0["domain_suffix"] as? [String])?.contains("wechat.com") == true
        })
        XCTAssertLessThan(fakePin, hostsRule)
        XCTAssertLessThan(fakeSuffix, chinaSuffix)
        let earlySuffixes = try XCTUnwrap(dnsRules[fakeSuffix]["domain_suffix"] as? [String])
        XCTAssertFalse(earlySuffixes.contains("wechat.com"))
        XCTAssertFalse(earlySuffixes.contains("anthropic.com"))
        let outbounds = try XCTUnwrap(json["outbounds"] as? [[String: Any]])
        let webDirect = try XCTUnwrap(outbounds.first { $0["tag"] as? String == ConfigPipeline.webDirectProxyName })
        XCTAssertEqual((webDirect["domain_resolver"] as? [String: Any])?["server"] as? String, "Tono-China-DNS")
        let routeRules = try XCTUnwrap((json["route"] as? [String: Any])?["rules"] as? [[String: Any]])
        let assistant = try XCTUnwrap(routeRules.firstIndex {
            $0["outbound"] as? String == "Tono-Claude-Home"
                && ($0["domain_suffix"] as? [String])?.contains("anthropic.com") == true
        })
        let web = try XCTUnwrap(routeRules.firstIndex {
            $0["outbound"] as? String == ConfigPipeline.webDirectGroupName
                && ($0["domain_suffix"] as? [String]) == ["qq.com"]
        })
        XCTAssertLessThan(assistant, web)
    }

    /// MAC-WEB-PINS-SUFFIX-STALE: a pin that a policy suffix covers kept being
    /// resolved from its committed address, which a retired CDN answer left
    /// dead, while the suffix rule beside it would have dialed the live one.
    func testAWebPinThatAPolicySuffixCoversIsNotResolvedStatically() throws {
        let overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: "Fixture Beta", claudeHomeNodeName: "Fixture Alpha")
        let plan = ConfigPipeline.ManagedDirectRuntimePolicy(physicalInterface: "en0",
            domainPins: [],
            webDomainPins: [
                .init(host: "static.example.cn", addresses: ["101.32.104.5"], ports: [443]),
                .init(host: "img.example.org", addresses: ["101.32.104.6"], ports: [443]),
            ],
            webDomainSuffixes: [.init(host: "example.cn", ports: [80, 443])],
            mediaEndpoints: [], trusted: true)
        let result = try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: nodes(), directPlan: plan)
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: result.runtimeJSON) as? [String: Any])
        let servers = try XCTUnwrap((json["dns"] as? [String: Any])?["servers"] as? [[String: Any]])
        let hosts = try XCTUnwrap(servers.first { $0["tag"] as? String == "Tono-Hosts" })
        let predefined = try XCTUnwrap(hosts["predefined"] as? [String: Any])
        XCTAssertEqual(predefined.keys.sorted(), ["img.example.org"])
        let routeRules = try XCTUnwrap((json["route"] as? [String: Any])?["rules"] as? [[String: Any]])
        let resolved = routeRules.filter { $0["action"] as? String == "resolve" }.flatMap { $0["domain"] as? [String] ?? [] }
        XCTAssertEqual(resolved, ["img.example.org"])
    }

    func testAnUncoveredWebPinStaysLoadBearingWhileAPolicySuffixExists() {
        let suffix = ConfigPipeline.DirectDomainSuffix(host: "example.cn", ports: [80, 443])
        func plan(_ pins: [ConfigPipeline.DirectDomainPin]) -> ConfigPipeline.ManagedDirectRuntimePolicy {
            ConfigPipeline.ManagedDirectRuntimePolicy(physicalInterface: "en0", domainPins: [],
                webDomainPins: pins, webDomainSuffixes: [suffix], mediaEndpoints: [], trusted: true)
        }
        XCTAssertTrue(plan([.init(host: "img.example.org", addresses: ["101.32.104.6"], ports: [443])]).pinsAreLoadBearing)
        XCTAssertTrue(plan([.init(host: "static.example.cn", addresses: ["101.32.104.5"], ports: [443, 8443])]).pinsAreLoadBearing,
                      "a port the suffix does not route leaves the pin deciding that dial")
        XCTAssertFalse(plan([.init(host: "static.example.cn", addresses: ["101.32.104.5"], ports: [443])]).pinsAreLoadBearing)
    }

    /// #1258: a replacement Core starts with an empty fake-IP table and
    /// allocates from the start of its range. On the replaced process's range,
    /// a name an app still has cached resolves to another name.
    func testAReplacementDocumentLeavesThePreviousFakeIPRange() throws {
        let rotation = SingBoxFakeIPRotation(defaults: nil)
        let running = try fakeIPRange(writeDocument(rotation, selected: "Fixture Beta"))
        let replacement = try writeDocument(rotation, selected: "Fixture Alpha")
        let replacementRange = try fakeIPRange(replacement)
        XCTAssertNotEqual(replacementRange, running)
        // A range is as large as the one a process had before the pool was
        // split: a smaller one wraps sooner and hands a cached address to
        // another name. The DNS proof accepts every range.
        for range in [running, replacementRange] {
            XCTAssertTrue(range.hasSuffix(".0/20"))
            XCTAssertTrue(ProtectedDNSProbe.isFakeIP(String(range.dropLast(4)) + "1"))
            XCTAssertGreaterThanOrEqual(try XCTUnwrap(Int(range.split(separator: ".")[2])), 128)
        }
        // Outside the new range the cached address is a plain IP to sing-box.
        // It is refused before a home, DIRECT or exit rule can dial it, and so
        // is one cached from a build that still used the old pool. `no_drop`:
        // the refusal stays a reset however many connections retry at once.
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: replacement) as? [String: Any])
        let rules = try XCTUnwrap((json["route"] as? [String: Any])?["rules"] as? [[String: Any]])
        let fakeIP: NSDictionary = ["ip_cidr": ["198.18.128.0/17", "198.18.16.0/20"], "action": "reject",
                                    "no_drop": true]
        let index = try XCTUnwrap(rules.firstIndex { NSDictionary(dictionary: $0).isEqual(fakeIP) })
        XCTAssertFalse(rules[..<index].contains { $0["outbound"] != nil },
                       "the cached range is refused before a home, DIRECT or exit rule can dial it")
    }

    /// The full reload skips the Core restart when the document it wrote is the
    /// one installed. Only that document keeps its range, whatever was written
    /// and not installed in between. Every other path restarts the Core.
    func testOnlyAReloadOfTheInstalledDocumentKeepsItsFakeIPRange() throws {
        let rotation = SingBoxFakeIPRotation(defaults: nil)
        let installed = try writeDocument(rotation, selected: "Fixture Beta")
        let digest = SHA256.hash(data: installed).map { String(format: "%02x", $0) }.joined()
        // Another config is written and its /core/sync fails.
        _ = try writeDocument(rotation, selected: "Fixture Alpha", installed: digest, keeping: true)
        XCTAssertEqual(
            try writeDocument(rotation, selected: "Fixture Beta", installed: digest, keeping: true),
            installed
        )
        // A pins refresh restarts the Core with the same config.
        XCTAssertNotEqual(try fakeIPRange(writeDocument(rotation, selected: "Fixture Beta")),
                          try fakeIPRange(installed))
    }

    /// Apps hold cached addresses in the installed document's range. Documents
    /// that are written and never installed must not walk a later one back onto
    /// that range, nor make the reload forget which range it is.
    func testDocumentsThatAreNotInstalledLeaveTheInstalledFakeIPRangeAlone() throws {
        let rotation = SingBoxFakeIPRotation(defaults: nil)
        let installed = try writeDocument(rotation, selected: "Fixture Beta")
        let digest = SHA256.hash(data: installed).map { String(format: "%02x", $0) }.joined()
        for _ in 0..<ConfigPipeline.singBoxFakeIPSlots {
            let attempt = try writeDocument(rotation, selected: "Fixture Alpha", installed: digest)
            XCTAssertNotEqual(try fakeIPRange(attempt), try fakeIPRange(installed))
        }
        XCTAssertEqual(
            try writeDocument(rotation, selected: "Fixture Beta", installed: digest, keeping: true),
            installed
        )
    }

    /// A relaunched app adopts the Core the last one started. Its first
    /// document takes the slot after that Core's, not an unrelated one.
    func testARelaunchedAppTakesTheFakeIPSlotAfterTheLastOne() throws {
        let suite = "tono-fake-ip-rotation-\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        defaults.set(41, forKey: SingBoxFakeIPRotation.defaultsKey)
        var slots: [Int] = []
        for _ in 0..<2 {
            _ = SingBoxFakeIPRotation(defaults: defaults).document { slot in
                slots.append(slot)
                return Data()
            }
        }
        XCTAssertEqual(slots, [41, 42])
    }

    private func writeDocument(
        _ rotation: SingBoxFakeIPRotation, selected: String, installed: String? = nil,
        keeping: Bool = false
    ) throws -> Data {
        let overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: selected)
        let values = try nodes()
        return try rotation.document(installed: installed, keeping: keeping) { slot in
            try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: values,
                                                   directPlan: nil, fakeIPSlot: slot).runtimeJSON
        }
    }

    private func fakeIPRange(_ document: Data) throws -> String {
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: document) as? [String: Any])
        let servers = try XCTUnwrap((json["dns"] as? [String: Any])?["servers"] as? [[String: Any]])
        return try XCTUnwrap(servers.first { $0["type"] as? String == "fakeip" }?["inet4_range"] as? String)
    }

    func testProductRuntimeRequiresChromeAndSequentialDoH() throws {
        var values = try nodes()
        values[0].clientFingerprint = "firefox"
        values[1].clientFingerprint = nil
        let overlay = ConfigPipeline.OverlayConfig(mixedPort: 29190,
            externalController: "127.0.0.1:29191", secret: secret, tunEnabled: true,
            selectedNodeName: "Fixture Beta")
        let result = try ConfigPipeline.buildSingBoxRuntime(overlay: overlay, nodes: values, directPlan: nil)
        XCTAssertEqual(result.unavailableNodes, ["Fixture Alpha": "TONO_SINGBOX_UNSUPPORTED_FINGERPRINT"])
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: result.runtimeJSON) as? [String: Any])
        let outbounds = try XCTUnwrap(json["outbounds"] as? [[String: Any]])
        XCTAssertFalse(outbounds.contains { $0["tag"] as? String == "Fixture Alpha" })
        let beta = try XCTUnwrap(outbounds.first { $0["tag"] as? String == "Fixture Beta" })
        let tls = try XCTUnwrap(beta["tls"] as? [String: Any])
        XCTAssertEqual((tls["utls"] as? [String: Any])?["fingerprint"] as? String, "chrome")
        let dns = try XCTUnwrap(json["dns"] as? [String: Any])
        let servers = try XCTUnwrap(dns["servers"] as? [[String: Any]])
        XCTAssertEqual(servers[0]["inet4_range"] as? String, "198.18.128.0/20")
        XCTAssertTrue(servers.allSatisfy { ["fakeip", "https"].contains($0["type"] as? String ?? "") })
        XCTAssertEqual(servers[1]["server"] as? String, "1.1.1.1")
        XCTAssertEqual((servers[1]["tls"] as? [String: Any])?["alpn"] as? [String], ["h2"])
        XCTAssertEqual(servers[1]["detour"] as? String, ConfigPipeline.exitGroupName)
        XCTAssertEqual(servers[2]["tag"] as? String, "Tono-DoH-Backup")
        XCTAssertEqual(servers[2]["server"] as? String, "8.8.8.8")
        XCTAssertEqual((servers[2]["tls"] as? [String: Any])?["server_name"] as? String, "dns.google")
        XCTAssertEqual((servers[2]["tls"] as? [String: Any])?["alpn"] as? [String], ["h2"])
        XCTAssertEqual(servers[2]["detour"] as? String, ConfigPipeline.exitGroupName)
        let rules = try XCTUnwrap(dns["rules"] as? [[String: Any]])
        let fake = try XCTUnwrap(rules.first { $0["server"] as? String == "Tono-FakeIP" })
        XCTAssertEqual(fake["rewrite_ttl"] as? Int, 30)
        XCTAssertEqual(dns["final"] as? String, "Tono-DoH")
        let generalEvaluate = rules.filter {
            $0["action"] as? String == "evaluate" && $0["domain_suffix"] == nil
        }.map { $0["server"] as? String }
        XCTAssertEqual(generalEvaluate, ["Tono-DoH", "Tono-DoH-Backup"])
        XCTAssertFalse(rules.contains { $0["race"] != nil })
        XCTAssertTrue(ProtectedDNSProbe.isFakeIP("198.18.16.1"))
        XCTAssertTrue(ProtectedDNSProbe.isFakeIP("198.18.31.255"))
        XCTAssertTrue(ProtectedDNSProbe.isFakeIP("198.19.0.1"))
        XCTAssertFalse(ProtectedDNSProbe.isFakeIP("198.18.0.1"))
        XCTAssertFalse(ProtectedDNSProbe.isFakeIP("198.18.0.2"))
        XCTAssertFalse(ProtectedDNSProbe.isFakeIP("1.1.1.1"))
        var selectedFirefox = values
        selectedFirefox[1].clientFingerprint = "firefox"
        var rejected = overlay
        rejected.selectedNodeName = "Fixture Beta"
        XCTAssertThrowsError(try ConfigPipeline.buildSingBoxRuntime(
            overlay: rejected, nodes: selectedFirefox, directPlan: nil
        )) { error in
            XCTAssertEqual(error as? ConfigPipeline.SingBoxError, .unsupportedFingerprint)
        }
        SingBoxDelayGate.prove()
        XCTAssertTrue(SingBoxDelayGate.isProven)
        SingBoxDelayGate.suspend()
        XCTAssertFalse(SingBoxDelayGate.isProven)
    }

    func testProductRuntimeEmitsStandaloneSignedTCPDirectRulesWithoutNativeAppDirect() throws {
        let overlay = ConfigPipeline.OverlayConfig(
            mixedPort: 29190,
            externalController: "127.0.0.1:29191",
            secret: secret,
            tunEnabled: true,
            selectedNodeName: "Fixture Beta",
            claudeHomeNodeName: "Fixture Alpha"
        )
        let plan = ConfigPipeline.ManagedDirectRuntimePolicy(
            physicalInterface: "en0",
            domainPins: [],
            webDomainPins: [],
            webDomainSuffixes: [],
            mediaEndpoints: [],
            tcpEndpoints: [
                .init(address: "139.224.114.71", port: 55300, transport: "tcp"),
            ],
            tcpDirectAddresses: ["81.69.152.51", "103.253.207.41"],
            directResolverHosts: [],
            trusted: true,
            nativeAppDirect: false
        )
        let result = try ConfigPipeline.buildSingBoxRuntime(
            overlay: overlay,
            nodes: nodes(),
            directPlan: plan
        )
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: result.runtimeJSON) as? [String: Any])
        let rules = try XCTUnwrap((json["route"] as? [String: Any])?["rules"] as? [[String: Any]])
        XCTAssertTrue(rules.contains { rule in
            rule["network"] as? String == "tcp"
                && rule["ip_cidr"] as? [String] == ["139.224.114.71/32"]
                && rule["port"] as? [Int] == [55300]
                && rule["action"] as? String == "route"
                && rule["outbound"] as? String == ConfigPipeline.directProxyName
        })
        for address in ["81.69.152.51", "103.253.207.41"] {
            XCTAssertTrue(rules.contains { rule in
                rule["network"] as? String == "tcp"
                    && rule["ip_cidr"] as? [String] == ["\(address)/32"]
                    && rule["port"] == nil
                    && rule["action"] as? String == "route"
                    && rule["outbound"] as? String == ConfigPipeline.directProxyName
            })
        }
    }

    func testHomeTunnelCompilesVLESSSelectorAcrossModesAndRejectsTampering() throws {
        var allNodes = try nodes()
        let beta = try XCTUnwrap(allNodes.first { $0.name == "Fixture Beta" })
        let hy2 = try catalogHY2(
            name: "Fixture Beta · hy2",
            server: beta.server,
            spki: Data(repeating: 0xcd, count: 32).base64EncodedString()
        )
        allNodes.append(hy2)
        let clientUuid = "22222222-3333-4444-8555-666666666666"
        XCTAssertNotEqual(clientUuid.lowercased(), beta.uuid?.lowercased())
        let tunnel = TonoExitCatalogHomeTunnel(
            homeExitId: "exit-beta",
            clientUuid: clientUuid,
            exitBaseNames: ["Fixture Alpha", "Fixture Beta"]
        )

        let hy2Overlay = ConfigPipeline.OverlayConfig(
            mixedPort: 29190,
            externalController: "127.0.0.1:29191",
            secret: secret,
            tunEnabled: true,
            selectedNodeName: "Fixture Beta · hy2",
            claudeHomeTunnel: tunnel
        )
        let stableResult = try ConfigPipeline.buildSingBoxRuntime(
            overlay: hy2Overlay,
            nodes: allNodes,
            directPlan: nil
        )
        XCTAssertTrue(stableResult.dialEndpoints.contains(
            .init(host: beta.server, port: UInt16(beta.port), transport: "tcp")
        ))
        XCTAssertTrue(stableResult.dialEndpoints.contains(
            .init(host: hy2.server, port: UInt16(hy2.port), transport: "udp")
        ))

        let vlessOverlay = ConfigPipeline.OverlayConfig(
            mixedPort: 29190,
            externalController: "127.0.0.1:29191",
            secret: secret,
            tunEnabled: true,
            selectedNodeName: "Fixture Beta",
            claudeHomeTunnel: tunnel
        )
        let threeTierResult = try ConfigPipeline.buildThreeTierSingBoxRuntime(
            overlay: vlessOverlay,
            nodes: allNodes,
            physicalInterface: "en0",
            variant: .threeTier
        )
        let aiHomeResult = try ConfigPipeline.buildThreeTierSingBoxRuntime(
            overlay: vlessOverlay,
            nodes: allNodes,
            physicalInterface: "en0",
            variant: .aiHome
        )

        let stableDoc = try XCTUnwrap(JSONSerialization.jsonObject(with: stableResult.runtimeJSON) as? [String: Any])
        let threeTierDoc = try XCTUnwrap(JSONSerialization.jsonObject(with: threeTierResult.runtimeJSON) as? [String: Any])
        let aiHomeDoc = try XCTUnwrap(JSONSerialization.jsonObject(with: aiHomeResult.runtimeJSON) as? [String: Any])
        XCTAssertTrue(ThreeTierRoutingContract.admits(threeTierDoc))
        XCTAssertTrue(ThreeTierRoutingContract.admitsAIHome(aiHomeDoc))

        let stableOutbounds = try XCTUnwrap(stableDoc["outbounds"] as? [[String: Any]])
        let claudeHomeSel = try XCTUnwrap(stableOutbounds.first { $0["tag"] as? String == ConfigPipeline.claudeHomeGroupName })
        XCTAssertEqual(claudeHomeSel["type"] as? String, "selector")
        XCTAssertEqual(claudeHomeSel["default"] as? String, ConfigPipeline.homeResidentialProxyName)
        XCTAssertEqual(claudeHomeSel["outbounds"] as? [String], [ConfigPipeline.homeResidentialProxyName])

        for protectedDoc in [threeTierDoc, aiHomeDoc] {
            let protectedOutbounds = try XCTUnwrap(protectedDoc["outbounds"] as? [[String: Any]])
            XCTAssertFalse(protectedOutbounds.contains { $0["tag"] as? String == ConfigPipeline.claudeHomeGroupName })
        }

        let singBoxBinary = try XCTUnwrap(CoreRuntimeManager().findBinary(), "the packaged sing-box is part of the app")
        let checkDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-home-tunnel-check-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: checkDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: checkDir) }

        for (index, jsonData) in [stableResult.runtimeJSON, threeTierResult.runtimeJSON, aiHomeResult.runtimeJSON].enumerated() {
            let doc = try XCTUnwrap(JSONSerialization.jsonObject(with: jsonData) as? [String: Any])
            let outbounds = try XCTUnwrap(doc["outbounds"] as? [[String: Any]])
            XCTAssertTrue(ThreeTierRoutingContract.admitsHomeTunnelOutbounds(outbounds, requirePresent: true))

            let outboundTags = Set(outbounds.compactMap { $0["tag"] as? String })
            let route = try XCTUnwrap(doc["route"] as? [String: Any])
            if let finalTag = route["final"] as? String {
                XCTAssertTrue(outboundTags.contains(finalTag), "route.final \(finalTag) missing in doc \(index)")
            }
            for rule in (route["rules"] as? [[String: Any]] ?? []) {
                if let target = rule["outbound"] as? String {
                    XCTAssertTrue(outboundTags.contains(target), "route rule target \(target) missing in doc \(index)")
                }
            }

            let configPath = checkDir.appendingPathComponent("config-\(index).json")
            try jsonData.write(to: configPath)
            let process = Process()
            process.executableURL = singBoxBinary
            process.arguments = ["check", "-D", checkDir.path, "-c", configPath.path]
            let output = Pipe()
            process.standardOutput = output
            process.standardError = output
            try process.run()
            process.waitUntilExit()
            let text = String(decoding: output.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
            XCTAssertEqual(process.terminationStatus, 0, "sing-box check failed for doc \(index): \(text)")

            let exitSel = try XCTUnwrap(outbounds.first { $0["tag"] as? String == ConfigPipeline.exitGroupName })
            let exitChoices = try XCTUnwrap(exitSel["outbounds"] as? [String])
            XCTAssertFalse(exitChoices.contains { $0.hasPrefix(ConfigPipeline.homeTunnelOutboundPrefix) })

            let homeSel = try XCTUnwrap(outbounds.first { $0["tag"] as? String == ConfigPipeline.homeResidentialProxyName })
            XCTAssertEqual(homeSel["default"] as? String, "Tono-Home-Fixture Beta")
            XCTAssertEqual(homeSel["interrupt_exist_connections"] as? Bool, true)
            XCTAssertEqual(homeSel["outbounds"] as? [String], ["Tono-Home-Fixture Beta", "Tono-Home-Fixture Alpha"])

            let homeBeta = try XCTUnwrap(outbounds.first { $0["tag"] as? String == "Tono-Home-Fixture Beta" })
            XCTAssertEqual(homeBeta["type"] as? String, "vless")
            XCTAssertEqual(homeBeta["network"] as? String, "tcp")
            XCTAssertEqual(homeBeta["uuid"] as? String, clientUuid)
            XCTAssertNil(homeBeta["detour"])
        }

        // Tamper checks against ThreeTierRoutingContract.
        var reusedUuidDoc = threeTierDoc
        var reusedOutbounds = try XCTUnwrap(reusedUuidDoc["outbounds"] as? [[String: Any]])
        if let idx = reusedOutbounds.firstIndex(where: { $0["tag"] as? String == "Tono-Home-Fixture Beta" }) {
            reusedOutbounds[idx]["uuid"] = beta.uuid
        }
        reusedUuidDoc["outbounds"] = reusedOutbounds
        XCTAssertFalse(ThreeTierRoutingContract.admits(reusedUuidDoc))

        // Cross-pair cloud UUID reuse (Fixture Alpha UUID used on Tono-Home-Fixture Beta).
        let alpha = try XCTUnwrap(allNodes.first { $0.name == "Fixture Alpha" })
        var crossPairUuidDoc = threeTierDoc
        var crossPairOutbounds = try XCTUnwrap(crossPairUuidDoc["outbounds"] as? [[String: Any]])
        if let idx = crossPairOutbounds.firstIndex(where: { $0["tag"] as? String == "Tono-Home-Fixture Beta" }) {
            crossPairOutbounds[idx]["uuid"] = alpha.uuid
        }
        crossPairUuidDoc["outbounds"] = crossPairOutbounds
        XCTAssertFalse(ThreeTierRoutingContract.admits(crossPairUuidDoc))

        // Inconsistent h: UUID across two Tono-Home-* outbounds.
        var mismatchedHomeUuidDoc = threeTierDoc
        var mismatchedOutbounds = try XCTUnwrap(mismatchedHomeUuidDoc["outbounds"] as? [[String: Any]])
        if let idx = mismatchedOutbounds.firstIndex(where: { $0["tag"] as? String == "Tono-Home-Fixture Alpha" }) {
            mismatchedOutbounds[idx]["uuid"] = "99999999-8888-4777-8666-555555555555"
        }
        mismatchedHomeUuidDoc["outbounds"] = mismatchedOutbounds
        XCTAssertFalse(ThreeTierRoutingContract.admits(mismatchedHomeUuidDoc))

        // Disabled TLS / missing Reality / invalid key or short_id on both base & home outbounds.
        let tlsMutations: [(inout [String: Any]) -> Void] = [
            { $0["enabled"] = false },
            { $0.removeValue(forKey: "reality") },
            { $0["utls"] = ["enabled": false, "fingerprint": "chrome"] as [String: Any] },
            {
                if var reality = $0["reality"] as? [String: Any] {
                    reality["public_key"] = "key"
                    $0["reality"] = reality
                }
            },
            {
                if var reality = $0["reality"] as? [String: Any] {
                    reality["short_id"] = "abc"
                    $0["reality"] = reality
                }
            },
        ]
        for mutateTLS in tlsMutations {
            var badTlsDoc = threeTierDoc
            var badTlsOutbounds = try XCTUnwrap(badTlsDoc["outbounds"] as? [[String: Any]])
            for tag in ["Fixture Beta", "Tono-Home-Fixture Beta"] {
                if let idx = badTlsOutbounds.firstIndex(where: { $0["tag"] as? String == tag }),
                   var tls = badTlsOutbounds[idx]["tls"] as? [String: Any] {
                    mutateTLS(&tls)
                    badTlsOutbounds[idx]["tls"] = tls
                }
            }
            badTlsDoc["outbounds"] = badTlsOutbounds
            XCTAssertFalse(ThreeTierRoutingContract.admits(badTlsDoc))
        }

        // Unhyphenated 32-hex cloud UUID aliasing hUuid on another outbound must be rejected.
        var unhyphenatedCloudUuidDoc = threeTierDoc
        var unhyphenatedOutbounds = try XCTUnwrap(unhyphenatedCloudUuidDoc["outbounds"] as? [[String: Any]])
        if let idx = unhyphenatedOutbounds.firstIndex(where: { $0["tag"] as? String == "Fixture Beta" }) {
            unhyphenatedOutbounds[idx]["uuid"] = clientUuid.replacingOccurrences(of: "-", with: "")
        }
        unhyphenatedCloudUuidDoc["outbounds"] = unhyphenatedOutbounds
        XCTAssertFalse(ThreeTierRoutingContract.admits(unhyphenatedCloudUuidDoc))

        // NSNumber(value: 1) sneaking past NSDictionary equality on homeTls must be rejected.
        var numericBoolDoc = threeTierDoc
        var numericBoolOutbounds = try XCTUnwrap(numericBoolDoc["outbounds"] as? [[String: Any]])
        if let idx = numericBoolOutbounds.firstIndex(where: { $0["tag"] as? String == "Tono-Home-Fixture Beta" }),
           var homeTls = numericBoolOutbounds[idx]["tls"] as? [String: Any] {
            homeTls["enabled"] = NSNumber(value: 1)
            numericBoolOutbounds[idx]["tls"] = homeTls
        }
        numericBoolDoc["outbounds"] = numericBoolOutbounds
        XCTAssertFalse(ThreeTierRoutingContract.admits(numericBoolDoc))

        // Compile-time check rejects clientUuid colliding with a filtered/unavailable VLESS node.
        var nodesWithFiltered = try nodes()
        if let alphaIdx = nodesWithFiltered.firstIndex(where: { $0.name == "Fixture Alpha" }) {
            nodesWithFiltered[alphaIdx].clientFingerprint = "firefox"
            nodesWithFiltered[alphaIdx].uuid = clientUuid
        }
        let filteredCollisionOverlay = ConfigPipeline.OverlayConfig(
            mixedPort: 29190,
            externalController: "127.0.0.1:29191",
            secret: secret,
            tunEnabled: true,
            selectedNodeName: "Fixture Beta",
            claudeHomeTunnel: TonoExitCatalogHomeTunnel(
                homeExitId: "exit-beta",
                clientUuid: clientUuid,
                exitBaseNames: ["Fixture Beta"]
            )
        )
        XCTAssertThrowsError(try ConfigPipeline.buildSingBoxRuntime(
            overlay: filteredCollisionOverlay,
            nodes: nodesWithFiltered,
            directPlan: nil
        )) {
            XCTAssertEqual($0 as? ConfigPipeline.SingBoxError, .unsupportedHomeRoute)
        }

        // Lone non-selector/non-socks outbound named Tono-Home-Residential must be rejected in Stable.
        var loneVlessHome = try XCTUnwrap(threeTierDoc["outbounds"] as? [[String: Any]])
        loneVlessHome.removeAll { ($0["tag"] as? String ?? "").hasPrefix("Tono-Home-") }
        var rogueHome = try XCTUnwrap(loneVlessHome.first { $0["tag"] as? String == "Fixture Beta" })
        rogueHome["tag"] = ConfigPipeline.homeResidentialProxyName
        loneVlessHome.append(rogueHome)
        XCTAssertFalse(ThreeTierRoutingContract.admitsHomeTunnelOutbounds(loneVlessHome, requirePresent: false))

        // Legacy socks outbound named Tono-Home-Residential still passes Stable when requirePresent == false.
        var legacySocksHome = try XCTUnwrap(threeTierDoc["outbounds"] as? [[String: Any]])
        legacySocksHome.removeAll { ($0["tag"] as? String ?? "").hasPrefix("Tono-Home-") }
        legacySocksHome.append([
            "type": "socks", "tag": ConfigPipeline.homeResidentialProxyName, "version": "5",
            "server": "home.example", "server_port": 1080, "username": "u", "password": "p",
            "network": "tcp", "detour": ConfigPipeline.exitGroupName,
        ])
        XCTAssertTrue(ThreeTierRoutingContract.admitsHomeTunnelOutbounds(legacySocksHome, requirePresent: false))
        XCTAssertFalse(ThreeTierRoutingContract.admitsHomeTunnelOutbounds(legacySocksHome, requirePresent: true))

        var detourDoc = aiHomeDoc
        var detourOutbounds = try XCTUnwrap(detourDoc["outbounds"] as? [[String: Any]])
        if let idx = detourOutbounds.firstIndex(where: { $0["tag"] as? String == "Tono-Home-Fixture Beta" }) {
            detourOutbounds[idx]["detour"] = ConfigPipeline.exitGroupName
        }
        detourDoc["outbounds"] = detourOutbounds
        XCTAssertFalse(ThreeTierRoutingContract.admitsAIHome(detourDoc))

        var mixedSocks = threeTierDoc
        var mixedOutbounds = try XCTUnwrap(mixedSocks["outbounds"] as? [[String: Any]])
        mixedOutbounds.append(["type": "socks", "tag": "bad-socks", "detour": ConfigPipeline.exitGroupName])
        mixedSocks["outbounds"] = mixedOutbounds
        XCTAssertFalse(ThreeTierRoutingContract.admits(mixedSocks))

        var leakedExit = threeTierDoc
        var leakedOutbounds = try XCTUnwrap(leakedExit["outbounds"] as? [[String: Any]])
        if let idx = leakedOutbounds.firstIndex(where: { $0["tag"] as? String == ConfigPipeline.exitGroupName }) {
            leakedOutbounds[idx]["outbounds"] = ["Fixture Alpha", "Fixture Beta", "Tono-Home-Fixture Beta"]
        }
        leakedExit["outbounds"] = leakedOutbounds
        XCTAssertFalse(ThreeTierRoutingContract.admits(leakedExit))
    }

    func testHomeTunnelCompilesFlagPrefixedYAMLNodeAndStripsTagForSingBoxCheck() throws {
        let rawName = "🇺🇸 US Reality 01"
        let yaml = """
        proxies:
          - name: \(rawName)
            type: vless
            server: 93.184.216.34
            port: 443
            uuid: aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa
            tls: true
            sni: www.microsoft.com
            flow: xtls-rprx-vision
            network: tcp
            reality-opts:
              public-key: "3p7bfXt9wbTTW2HC7OQ1Nz-DQ8hbeGdNrfx-FG-IK08"
              short-id: "0123456789abcdef"
        """
        let parsedNodes = ConfigParser.parseSubscription(yaml)
        let flagged = try XCTUnwrap(parsedNodes.first)
        XCTAssertEqual(flagged.name, "US Reality 01")
        XCTAssertEqual(flagged.catalogWireName, rawName)

        let tunnel = TonoExitCatalogHomeTunnel(
            homeExitId: "exit-flag",
            clientUuid: "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
            exitBaseNames: [rawName]
        )
        let overlay = ConfigPipeline.OverlayConfig(
            mixedPort: 29190,
            externalController: "127.0.0.1:29191",
            secret: secret,
            tunEnabled: true,
            selectedNodeName: flagged.name,
            claudeHomeTunnel: tunnel
        )
        let stableResult = try ConfigPipeline.buildSingBoxRuntime(
            overlay: overlay,
            nodes: parsedNodes,
            directPlan: nil
        )
        let threeTierResult = try ConfigPipeline.buildThreeTierSingBoxRuntime(
            overlay: overlay,
            nodes: parsedNodes,
            physicalInterface: "en0",
            variant: .threeTier
        )
        let threeTierDoc = try XCTUnwrap(JSONSerialization.jsonObject(with: threeTierResult.runtimeJSON) as? [String: Any])
        XCTAssertTrue(ThreeTierRoutingContract.admits(threeTierDoc))

        let stableDoc = try XCTUnwrap(JSONSerialization.jsonObject(with: stableResult.runtimeJSON) as? [String: Any])
        for doc in [stableDoc, threeTierDoc] {
            let outbounds = try XCTUnwrap(doc["outbounds"] as? [[String: Any]])
            XCTAssertTrue(outbounds.contains { $0["tag"] as? String == "US Reality 01" })
            XCTAssertTrue(outbounds.contains { $0["tag"] as? String == "Tono-Home-US Reality 01" })
        }

        let singBoxBinary = try XCTUnwrap(CoreRuntimeManager().findBinary(), "the packaged sing-box is part of the app")
        let checkDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-flag-tunnel-check-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: checkDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: checkDir) }

        for (index, data) in [stableResult.runtimeJSON, threeTierResult.runtimeJSON].enumerated() {
            let path = checkDir.appendingPathComponent("config-\(index).json")
            try data.write(to: path)
            let process = Process()
            process.executableURL = singBoxBinary
            process.arguments = ["check", "-D", checkDir.path, "-c", path.path]
            let output = Pipe()
            process.standardOutput = output
            process.standardError = output
            try process.run()
            process.waitUntilExit()
            let text = String(decoding: output.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
            XCTAssertEqual(process.terminationStatus, 0, "sing-box check failed for flagged doc \(index): \(text)")
        }
    }
}
