import Foundation
import Darwin
import CryptoKit

extension SocketServer {
    static func runOrphanedBootstrapSelectiveReleaseSelfTest() -> Bool {
        var intentPresent = true
        var events: [String] = []
        do {
            try releaseOrphanedBootstrapProtection(
                disarm: {
                    events.append("disarm")
                    intentPresent = false
                },
                applySelectiveLayer: {
                    events.append(intentPresent ? "applied-before-disarm" : "apply-ai-hold")
                }
            )
        } catch { return false }
        return events == ["disarm", "apply-ai-hold"]
    }

    static func runStrictStartupProofGraceSelfTests() -> Bool {
        var failures: [String] = []
        func check(_ name: String, _ condition: Bool) {
            if !condition { failures.append(name) }
        }
        let second: UInt64 = 1_000_000_000
        let boundAt: UInt64 = 100 * second
        let grace = strictBindStartGraceSeconds
        check("grace-is-30s", grace == 30)
        // Inside 30s bind -> start window: proof stays alive while Core has not yet appeared.
        check("keeps-at-bind", !shouldExpireStrictProof(
            coreRunning: false, coreObservedRunning: false,
            boundAtNs: boundAt, nowNs: boundAt, graceSeconds: grace
        ))
        check("keeps-at-10s-tick", !shouldExpireStrictProof(
            coreRunning: false, coreObservedRunning: false,
            boundAtNs: boundAt, nowNs: boundAt + 10 * second, graceSeconds: grace
        ))
        check("keeps-just-before-expiry", !shouldExpireStrictProof(
            coreRunning: false, coreObservedRunning: false,
            boundAtNs: boundAt, nowNs: boundAt + 30 * second - 1, graceSeconds: grace
        ))
        // After 30s without Core ever starting: proof expires.
        check("expires-at-grace-boundary", shouldExpireStrictProof(
            coreRunning: false, coreObservedRunning: false,
            boundAtNs: boundAt, nowNs: boundAt + 30 * second, graceSeconds: grace
        ))
        check("expires-after-grace", shouldExpireStrictProof(
            coreRunning: false, coreObservedRunning: false,
            boundAtNs: boundAt, nowNs: boundAt + 40 * second, graceSeconds: grace
        ))
        check("expires-without-bind-timestamp", shouldExpireStrictProof(
            coreRunning: false, coreObservedRunning: false,
            boundAtNs: nil, nowNs: boundAt, graceSeconds: grace
        ))
        check("expires-if-clock-before-bind", shouldExpireStrictProof(
            coreRunning: false, coreObservedRunning: false,
            boundAtNs: boundAt, nowNs: boundAt - 1, graceSeconds: grace
        ))
        // Core observed running then stopped (crash): expires immediately even inside 30s.
        check("expires-immediately-after-crash", shouldExpireStrictProof(
            coreRunning: false, coreObservedRunning: true,
            boundAtNs: boundAt, nowNs: boundAt + 1, graceSeconds: grace
        ))
        check("expires-immediately-after-crash-without-boundAt", shouldExpireStrictProof(
            coreRunning: false, coreObservedRunning: true,
            boundAtNs: nil, nowNs: boundAt, graceSeconds: grace
        ))
        // Running Core never expires the proof.
        check("never-expires-while-running", !shouldExpireStrictProof(
            coreRunning: true, coreObservedRunning: true,
            boundAtNs: boundAt, nowNs: boundAt + 999 * second, graceSeconds: grace
        ))
        if !failures.isEmpty {
            FileHandle.standardError.write(Data(
                "self-test: strict startup proof grace failed: \(failures.joined(separator: ", "))\n".utf8
            ))
        }
        return failures.isEmpty
    }

    static func runStrictProofRebindSelfTests() -> Bool {
        var failures: [String] = []
        func check(_ name: String, _ condition: Bool) {
            if !condition { failures.append(name) }
        }
        guard let interface = KillSwitchManager.physicalEgressInterfaces().first else {
            FileHandle.standardError.write(Data("self-test: no physical egress interface for strict proof test\n".utf8))
            return false
        }
        var template = Array((FileManager.default.temporaryDirectory.path + "/tono-strict-rebind-test.XXXXXX").utf8CString)
        guard mkdtemp(&template) != nil else { return false }
        let root = String(cString: template)
        defer { try? FileManager.default.removeItem(atPath: root) }
        let authDir = root + "/auth"
        let snapshotPath = root + "/config.json"

        do {
            let graph = try ThreeTierRoutingContract.graph(
                home: "Tono-Home-Residential",
                physicalInterface: interface,
                fakeRange: "198.18.176.0/20"
            )
            var runtime = try JSONSerialization.jsonObject(with: Data(coreLifecycleTestJSON.utf8)) as! [String: Any]
            runtime["route"] = graph["route"]
            runtime["dns"] = graph["dns"]
            runtime["outbounds"] = [
                ["type": "vless", "tag": "Fixture Cloud", "server": "9.9.9.9", "server_port": 8443,
                 "uuid": "11111111-1111-4111-8111-111111111111"],
                ["type": "selector", "tag": "Tono-Exit", "outbounds": ["Fixture Cloud"], "default": "Fixture Cloud"],
                ["type": "socks", "tag": "Tono-Home-Residential", "server": "203.0.114.60", "server_port": 11080,
                 "version": "5", "username": "fixture-user", "password": "fixture-password", "network": "tcp", "detour": "Tono-Exit"],
                graph["direct_outbound"] as! [String: Any],
            ]
            let data = try JSONSerialization.data(withJSONObject: runtime)
            let digest = SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
            try data.write(to: URL(fileURLWithPath: snapshotPath))
            chmod(snapshotPath, 0o600)

            try FileManager.default.createDirectory(atPath: authDir, withIntermediateDirectories: true)
            chmod(authDir, 0o700)
            let authority = ReleaseAuthority(directory: authDir, owner: geteuid())
            func writeRecord(_ record: ReleaseAuthority.Record) throws {
                let encoded = try JSONEncoder().encode(record)
                try encoded.write(to: URL(fileURLWithPath: authority.recordPath))
                chmod(authority.recordPath, 0o600)
            }
            var secured = ReleaseAuthority.Record()
            secured.mode = .secured
            secured.generation = 20
            secured.strictRuntimeDigest = digest
            try writeRecord(secured)

            // Direct StrictRuntimeProof construction accepts valid graph and rejects hy2.
            if let folded = CoreManager.foldedRuntime(data) {
                let directProof = try? StrictRuntimeProof(folded, generation: 20, digest: digest)
                check("direct-proof-valid", directProof?.generation == 20 && directProof?.digest == digest
                    && directProof?.interface == interface
                    && directProof?.exits == [.init(address: "9.9.9.9", transport: "tcp", port: 8443)])
                var hy2Runtime = folded
                if var outbounds = hy2Runtime["outbounds"] as? [[String: Any]], !outbounds.isEmpty {
                    outbounds[0]["type"] = "hysteria2"
                    hy2Runtime["outbounds"] = outbounds
                }
                check("direct-proof-rejects-hy2", (try? StrictRuntimeProof(hy2Runtime, generation: 20, digest: digest)) == nil)

                let validTLS: [String: Any] = [
                    "enabled": true,
                    "server_name": "www.microsoft.com",
                    "utls": ["enabled": true, "fingerprint": "chrome"],
                    "reality": ["enabled": true, "public_key": "3p7bfXt9wbTTW2HC7OQ1Nz-DQ8hbeGdNrfx-FG-IK08", "short_id": "0123456789abcdef"],
                ]
                var tunnelRuntime = folded
                tunnelRuntime["outbounds"] = [
                    ["type": "vless", "tag": "Fixture Cloud", "server": "9.9.9.9", "server_port": 8443,
                     "uuid": "11111111-1111-4111-8111-111111111111", "network": "tcp", "tls": validTLS],
                    ["type": "vless", "tag": "Tono-Home-Fixture Cloud", "server": "9.9.9.9", "server_port": 8443,
                     "uuid": "22222222-2222-4222-8222-222222222222", "network": "tcp", "tls": validTLS],
                    ["type": "selector", "tag": "Tono-Exit", "outbounds": ["Fixture Cloud"], "default": "Fixture Cloud"],
                    ["type": "selector", "tag": "Tono-Home-Residential", "outbounds": ["Tono-Home-Fixture Cloud"],
                     "default": "Tono-Home-Fixture Cloud", "interrupt_exist_connections": true],
                    graph["direct_outbound"] as! [String: Any],
                ]
                let tunnelProof = try? StrictRuntimeProof(tunnelRuntime, generation: 20, digest: digest)
                check("direct-proof-dedup-home-tunnel", tunnelProof?.exits == [.init(address: "9.9.9.9", transport: "tcp", port: 8443)])
            } else {
                check("direct-proof-valid", false)
            }

            // Re-derivation succeeds for matching (digest, generation).
            let rebound = try CoreManager.rebindStrictProofIfAdmitted(
                digest: digest,
                generation: 20,
                strictIntentActive: true,
                authority: authority,
                snapshotPath: snapshotPath,
                requireRootSnapshot: false
            )
            check("rebind-valid-succeeds", rebound?.generation == 20 && rebound?.digest == digest
                && rebound?.interface == interface
                && rebound?.exits == [.init(address: "9.9.9.9", transport: "tcp", port: 8443)])

            // Inactive strict intent returns nil without error.
            let inactive = try CoreManager.rebindStrictProofIfAdmitted(
                digest: digest,
                generation: 20,
                strictIntentActive: false,
                authority: authority,
                snapshotPath: snapshotPath,
                requireRootSnapshot: false
            )
            check("inactive-strict-returns-nil", inactive == nil)

            func expectRejected(_ name: String, digest testDigest: String, generation testGeneration: UInt64?) {
                do {
                    _ = try CoreManager.rebindStrictProofIfAdmitted(
                        digest: testDigest,
                        generation: testGeneration,
                        strictIntentActive: true,
                        authority: authority,
                        snapshotPath: snapshotPath,
                        requireRootSnapshot: false
                    )
                    failures.append(name)
                } catch HelperFailure.invalid {
                    check(name, true)
                } catch {
                    failures.append(name)
                }
            }

            expectRejected("mismatched-digest-rejected", digest: String(repeating: "a", count: 64), generation: 20)
            expectRejected("mismatched-generation-rejected", digest: digest, generation: 21)
            expectRejected("nil-generation-rejected", digest: digest, generation: nil)

            // Tampered snapshot on disk is rejected even with matching authority record.
            try Data("{}".utf8).write(to: URL(fileURLWithPath: snapshotPath))
            expectRejected("tampered-snapshot-rejected", digest: digest, generation: 20)
            try data.write(to: URL(fileURLWithPath: snapshotPath))

            // Released authority record is rejected.
            var released = try authority.load()
            released.mode = .released
            try writeRecord(released)
            expectRejected("released-authority-rejected", digest: digest, generation: 20)
        } catch {
            failures.append("unexpected-error-\(error)")
        }

        if !failures.isEmpty {
            FileHandle.standardError.write(Data(
                "self-test: strict proof rebind failed: \(failures.joined(separator: ", "))\n".utf8
            ))
        }
        return failures.isEmpty
    }
}

extension KillSwitchManager {
    static func runLifecycleSelfTests() -> Bool {
        let testAnchor = "tono.lifecycle-test"
        guard geteuid() == 0 else {
            FileHandle.standardError.write(Data("""
            lifecycle self-test needs root: it loads rules through pfctl.
              sudo <helper> --lifecycle-self-test
            The rules go into the unreferenced anchor "\(testAnchor)", so no
            traffic decision changes and the production anchor is untouched.

            """.utf8))
            return false
        }
        let scratch = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-lifecycle-test.conf").path
        defer {
            _ = try? run("/sbin/pfctl", ["-a", testAnchor, "-F", "all"])
            try? FileManager.default.removeItem(atPath: scratch)
        }

        func state(reviewedBundleDirect: Bool) -> KillSwitchState {
            KillSwitchState(
                armed: true,
                tailscaleBootstrapEnabled: false,
                apiHosts: [],
                exitHints: [],
                tunnelInterfaces: ["utun199"],
                // A Tailscale control host: only those keep a `tono-control`
                // permit (decision 086 never permits the Tono API host's addresses).
                resolvedHosts: ["controlplane.tailscale.com": ["1.1.1.1"]],
                pinnedHosts: ["controlplane.tailscale.com": ["1.1.1.1"]],
                derpEndpoints: [],
                cachedDERPEndpoints: [],
                proxyTargets: [
                    .init(host: "8.8.4.4", transport: "tcp", port: 443,
                          addresses: ["8.8.4.4"]),
                ],
                sessionDirectEndpoints: [],
                reviewedBundleDirectEnabled: reviewedBundleDirect,
                allowLocalNetworkDevices: true
            )
        }

        /// Loads a rendered ruleset and returns what the kernel holds, or nil
        /// when the parser refused it.
        func load(_ rules: String) -> String? {
            guard (try? Data(rules.utf8).write(
                to: URL(fileURLWithPath: scratch)
            )) != nil else { return nil }
            guard let applied = try? run(
                "/sbin/pfctl", ["-a", testAnchor, "-f", scratch]
            ), applied.status == 0 else {
                FileHandle.standardError.write(Data(
                    "lifecycle: pfctl refused the ruleset\n".utf8
                ))
                return nil
            }
            guard let shown = try? run("/sbin/pfctl", ["-a", testAnchor, "-sr"]),
                  shown.status == 0,
                  let text = String(data: shown.output, encoding: .utf8)
            else { return nil }
            return text
        }

        // pfctl normalises what it prints, so match on the parts that carry
        // meaning rather than on the rendered line. Calibrated against real
        // output: a port list expands into one rule per port.
        // Calibrated against what the kernel actually reports. A port list is
        // expanded into one rule per port per protocol, and `from any to any`
        // is unique to this permit — the exact-address exceptions all print as
        // `to <address>`. Counting exactly pins the port set too, so quietly
        // widening it fails here instead of shipping.
        let expectedPermitRules = reviewedBundleDirectPorts.count * 2
        func permitCount(_ shown: String) -> Int {
            shown.split(separator: "\n").filter {
                $0.contains("from any to any port = ") && $0.contains("user = 0")
            }.count
        }

        var failures: [String] = []
        func check(_ name: String, _ ok: Bool) {
            if !ok { failures.append(name) }
        }

        // 1. Armed with the reviewed-bundle permit: it must be installed, and
        //    the catch-all must still be the last word.
        let physicalInterfaces = physicalEgressInterfaces()
        let armedRules = renderRules(
            state: state(reviewedBundleDirect: true), allowedUID: 501,
            physicalInterfaces: physicalInterfaces
        )
        guard let armed = load(armedRules) else {
            FileHandle.standardError.write(Data("lifecycle: armed ruleset failed to load\n".utf8))
            return false
        }
        if ProcessInfo.processInfo.environment["TONO_LIFECYCLE_DUMP"] != nil {
            FileHandle.standardError.write(Data("--- kernel holds ---\n\(armed)\n".utf8))
        }
        check("armed-permit-installed", permitCount(armed) == expectedPermitRules)
        check("kernel-lan-dns-interfaces", lanDNSInterfaces(in: armed) == physicalInterfaces)
        check("armed-fails-closed", armed.contains("block drop out quick all"))
        // Order is only observable in what the kernel holds. A permit placed
        // after the catch-all parses, prints, and satisfies every substring
        // assertion while being dead — the packet is dropped before it is
        // reached.
        let permitBeforeCatchAll: Bool = {
            guard let block = armed.range(of: "block drop out quick all") else {
                return false
            }
            guard let lastPermit = armed.range(
                of: "from any to any port = ", options: .backwards
            ) else { return false }
            return lastPermit.lowerBound < block.lowerBound
        }()
        check("permit-precedes-catch-all", permitBeforeCatchAll)
        check("armed-keeps-tunnel", armed.contains("utun199"))
        // Captured here, not at the end: later steps overwrite the anchor, and the
        // emergency ruleset in step 6 legitimately has only loopback and the
        // catch-all — querying labels after it reports two classes and says nothing
        // about the armed set.
        let armedLabels: String? = {
            guard let out = try? run("/sbin/pfctl", ["-a", testAnchor, "-s", "labels"]),
                  out.status == 0 else { return nil }
            return String(data: out.output, encoding: .utf8)
        }()

        // 2. A re-arm that omits the flag must revoke it. This is the shipped
        //    bug from the other direction: the convergence arm dropped the
        //    argument and the permit disappeared under a live session while the
        //    rule engine still routed that bundle direct.
        guard let withoutPermit = load(renderRules(state: state(reviewedBundleDirect: false), allowedUID: 501)) else {
            FileHandle.standardError.write(Data("lifecycle: re-armed ruleset failed to load\n".utf8))
            return false
        }
        check("re-arm-without-flag-revokes", permitCount(withoutPermit) == 0)
        check("re-arm-still-fails-closed", withoutPermit.contains("block drop out quick all"))

        // 3. The convergence sequence that actually shipped broken: arm, then
        //    arm again for the same session. The permit must survive.
        guard let convergence = load(renderRules(state: state(reviewedBundleDirect: true), allowedUID: 501)) else {
            FileHandle.standardError.write(Data("lifecycle: convergence arm failed to load\n".utf8))
            return false
        }
        check("convergence-arm-keeps-permit", permitCount(convergence) == expectedPermitRules)

        // 4. The fault that reached customers, in its real shape.
        //
        // A re-arm flushes every PF state on the machine exactly when it removes
        // a pass rule that the previous ruleset had — correct as a security
        // rule, and devastating as an accident. The pin-refresh transaction
        // arms twice: once with the union of old and new endpoints, then again
        // to converge on the new set. That second arm dropped its
        // `reviewedBundleDirect` argument, so it removed all eight permit rules,
        // which made every refresh a machine-wide state flush. Long-lived
        // streams died mid-response roughly every twenty minutes.
        //
        // Not a rendering property and not a parsing property: both arms are
        // individually valid and both load. It is a property of the pair, which
        // is why nothing caught it.
        let firstArmPassRules = passRules(
            in: renderRules(state: state(reviewedBundleDirect: true), allowedUID: 501)
        )
        let convergedPassRules = passRules(
            in: renderRules(state: state(reviewedBundleDirect: true), allowedUID: 501)
        )
        let droppedPermitPassRules = passRules(
            in: renderRules(state: state(reviewedBundleDirect: false), allowedUID: 501)
        )
        check(
            "convergence-arm-does-not-revoke",
            firstArmPassRules.isSubset(of: convergedPassRules)
        )
        // The same comparison against the broken shape, which is what gives the
        // assertion above its teeth: if dropping the permit did not register as
        // a revocation, passing it would not be protecting anything.
        check(
            "dropping-the-permit-registers-as-revocation",
            !firstArmPassRules.isSubset(of: droppedPermitPassRules)
        )

        // 5. The predicate behind the reported flush bit. Note the limit: this
        //    covers whether a withdrawal is *detected* as one, not whether the
        //    bit `arm` returns is wired to that detection. Both read the same
        //    local, so they can only diverge if someone edits one of them, but
        //    proving the wiring needs a real arm — the install-and-start
        //    integration coverage that does not exist yet.
        check(
            "flush-reported-when-a-pass-rule-is-withdrawn",
            !firstArmPassRules.isSubset(of: droppedPermitPassRules)
        )
        check(
            "no-flush-reported-when-nothing-is-withdrawn",
            firstArmPassRules.isSubset(of: convergedPassRules)
        )
        // Widening must not count as a withdrawal, or every added endpoint would
        // sever the session it was added for.
        let widened = passRules(
            in: renderRules(
                state: KillSwitchState(
                    armed: true,
                    tailscaleBootstrapEnabled: false,
                    apiHosts: [],
                    exitHints: [],
                    tunnelInterfaces: ["utun199"],
                    resolvedHosts: [
                        "controlplane.tailscale.com": ["1.1.1.1"],
                        "login.tailscale.com": ["9.9.9.9"],
                    ],
                    pinnedHosts: ["controlplane.tailscale.com": ["1.1.1.1"]],
                    derpEndpoints: [],
                    cachedDERPEndpoints: [],
                    proxyTargets: [
                        .init(host: "8.8.4.4", transport: "tcp", port: 443,
                              addresses: ["8.8.4.4"]),
                    ],
                    sessionDirectEndpoints: [],
                    reviewedBundleDirectEnabled: true,
                    allowLocalNetworkDevices: true
                ),
                allowedUID: 501
            )
        )
        check("widening-is-not-a-withdrawal", firstArmPassRules.isSubset(of: widened))

        // 6. Emergency reset leaves loopback and the catch-all, nothing else.
        let emergency = emergencyState(preserving: state(reviewedBundleDirect: true))
        guard let emergencyShown = load(renderRules(state: emergency, allowedUID: 501)) else {
            FileHandle.standardError.write(Data("lifecycle: emergency ruleset failed to load\n".utf8))
            return false
        }
        check("emergency-drops-permit", permitCount(emergencyShown) == 0)
        check("emergency-drops-tunnel", !emergencyShown.contains("utun199"))
        check("emergency-fails-closed", emergencyShown.contains("block drop out quick all"))

        // 7. The boundary has to be measurable, which means the exact permits
        //    have to exist in the kernel.
        //
        //    pfctl merges rules it considers interchangeable, and an exact permit
        //    is a strict subset of the reviewed-bundle permit that subsumes it.
        //    Measured on a live armed machine: 58 exact permits in the rendered
        //    file, 13 rules in the kernel, none of them exact. Every question
        //    about what the boundary permits had to be answered by probing egress
        //    because there was no counter to read.
        //
        //    `armed` above is rendered from a state whose only proxy target is
        //    8.8.4.4:443/tcp, with the reviewed-bundle permit on — so tcp/443 for
        //    root is exactly the subsumption case. Without the class labels the
        //    renderer emits, the assertion below reads 0.
        check("exact-permit-survives-the-load", armed.contains("to 8.8.4.4"))
        check(
            "every-rendered-rule-is-labelled",
            armedRules
                .split(separator: "\n")
                .filter { $0.hasPrefix("pass") || $0.hasPrefix("block") }
                .allSatisfy { $0.contains(#"label ""#) }
        )
        //    And the measurement surface itself: `-s labels` is what makes "is the
        //    exit pin carrying traffic, or is the bundle permit absorbing it" a
        //    number rather than an inference. Read from the armed set captured in
        //    step 1.
        if let labelText = armedLabels {
            for expected in ["tono-loopback", "tono-continuity", "tono-mdns", "tono-igmp",
                             "tono-multicast", "tono-dns-multicast",
                             "tono-fragment-multicast", "tono-ssdp", "tono-linklocal",
                             "tono-lan-fragment",
                             "tono-tunnel", "tono-control", "tono-exit",
                             "tono-bundle", "tono-block"] {
                check("labels-report-\(expected)", labelText.contains(expected))
            }
        } else {
            check("labels-are-queryable", false)
        }

        // 8. The emergency block's standalone main ruleset, used when
        //    /etc/pf.conf cannot be loaded, must itself parse, or the fallback
        //    is as dead as the file it replaces. Parse-only (`-n`): nothing
        //    is loaded and no packet decision changes.
        let standaloneMain = scratch + ".main"
        defer { try? FileManager.default.removeItem(atPath: standaloneMain) }
        if (try? Data(renderRules(state: emergency, allowedUID: 501).utf8)
                .write(to: URL(fileURLWithPath: scratch))) != nil,
           (try? Data(renderStandaloneMain(childPath: scratch).utf8)
                .write(to: URL(fileURLWithPath: standaloneMain))) != nil {
            check(
                "standalone-emergency-main-parses",
                (try? run("/sbin/pfctl", ["-nf", standaloneMain]))?.status == 0
            )
        } else {
            check("standalone-emergency-main-written", false)
        }

        // 8b. Decision 086: the tunnel-less ruleset's relay permit is accepted
        //     by the kernel as rendered, and no Cloudflare address reaches it.
        let relayState = KillSwitchState(
            armed: true, tailscaleBootstrapEnabled: false, apiHosts: ["api.afk.ccwu.cc"],
            exitHints: [], tunnelInterfaces: [],
            resolvedHosts: ["api.afk.ccwu.cc": ["104.20.26.170", "172.66.162.98"]],
            pinnedHosts: ["api.afk.ccwu.cc": ["104.20.26.170", "172.66.162.98"]],
            derpEndpoints: [], cachedDERPEndpoints: [], proxyTargets: [],
            sessionDirectEndpoints: [], reviewedBundleDirectEnabled: false,
            allowLocalNetworkDevices: false
        )
        if let relayShown = load(renderRules(
            state: relayState, allowedUID: 501, physicalInterfaces: physicalInterfaces
        )) {
            check("kernel-holds-relay-permit",
                  relayShown.contains("179.253.244.3 port = 2053")
                    && relayShown.contains("179.255.154.17 port = 2053")
                    && !relayShown.contains("179.253.233.220 port = 2053")
                    && !relayShown.contains("154.84.56.196 port = 2053"))
            check("kernel-relay-permit-is-user-only", relayShown.split(separator: "\n")
                .filter { $0.contains("2053") }
                .allSatisfy { $0.contains("user = 501") && !$0.contains("user = 0") })
            check("kernel-has-no-cloudflare-permit",
                  !relayShown.contains("104.20.26.170") && !relayShown.contains("172.66.162.98"))
        } else {
            check("relay-ruleset-loads", false)
        }

        // 9. The helper holds a PF enable reference of its own. Before, it ran
        //    `pfctl -e` only when PF was off, so when another program had
        //    enabled PF first the helper held nothing, and that program's
        //    `pfctl -X` stopped PF under an armed kill switch. Unlike the checks
        //    above this touches global PF state, so it is net-zero: both tokens
        //    it takes are released, returning PF to whatever state it started in.
        let referenceRecord = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-lifecycle-pf.reference").path
        unlink(referenceRecord)
        // A start state pfctl did not answer for reads as enabled, so nothing
        // below may disable PF on it (#639 review, codex:F2).
        let startedState = try? pfEnabled()
        check("reference-start-state-read", startedState != nil)
        let startedEnabled = startedState ?? true
        if let foreign = try? run("/sbin/pfctl", ["-E"]), foreign.status == 0,
           let foreignToken = parsePFEnableToken(
            String(decoding: foreign.output, as: UTF8.self)
           ) {
            let held = (try? holdPFEnableReference(recordPath: referenceRecord)) != nil
            let recorded = readPFEnableReference(referenceRecord)
            check("reference-recorded", held && recorded != nil && recorded?.token != foreignToken)
            check(
                "reference-listed",
                recorded.map { (try? pfEnableReferenceListed($0.token)) == true } == true
            )
            _ = try? run("/sbin/pfctl", ["-X", foreignToken])
            check("reference-survives-foreign-release", (try? pfEnabled()) == true)
            try? holdPFEnableReference(recordPath: referenceRecord)
            check("reference-reused-while-live", readPFEnableReference(referenceRecord) == recorded)
            try? releasePFEnableReference(recordPath: referenceRecord)
            check(
                "reference-released",
                recorded.map { (try? pfEnableReferenceListed($0.token)) == false } == true
                    && readPFEnableReference(referenceRecord) == nil
            )
            check("reference-release-restores-pf", (try? pfEnabled()) == startedEnabled)
        } else {
            check("reference-foreign-token", false)
        }

        // 9b. A token whose record cannot be written must not outlive the call
        //     (TM-claude-6): a helper whose startup keeps failing took one more
        //     at every launchd restart. PF stays enabled, on the kernel's one
        //     anonymous reference, which only `pfctl -d` drops — so this check
        //     disables PF again only if it started disabled. The listing is
        //     compared by its numeric words, as `pfEnableReferenceListed` reads
        //     a token: with no token at all the kernel answers ENOENT, so
        //     pfctl's exit status is no signal here.
        func listedReferenceWords() -> Set<String>? {
            guard let listed = try? run("/sbin/pfctl", ["-s", "References"]) else { return nil }
            return Set(
                String(decoding: listed.output, as: UTF8.self)
                    .split(whereSeparator: \.isWhitespace)
                    .filter { $0.allSatisfy(\.isWholeNumber) }
                    .map(String.init)
            )
        }
        let unwritableRecord = "/nonexistent-tono-\(getpid())/pf.reference"
        let listedBefore = listedReferenceWords()
        try? holdPFEnableReference(recordPath: unwritableRecord)
        let listedAfter = listedReferenceWords()
        check(
            "unrecorded-reference-not-kept",
            listedBefore != nil && listedAfter != nil
                && listedAfter!.subtracting(listedBefore!).isEmpty && (try? pfEnabled()) == true
        )
        try? releasePFEnableReference(recordPath: unwritableRecord)
        if !startedEnabled { _ = try? run("/sbin/pfctl", ["-d"]) }

        // 9c. A release must not forget a token it could not check (#639
        //     review, opus:F2 and codex:F1). The reference query runs past a
        //     zero deadline, so pfctl gives no answer: that is not "no longer
        //     listed", and the record must outlive the call. The token is a
        //     made-up number, and no `-X` runs.
        let unansweredRecord = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-lifecycle-unanswered.reference").path
        unlink(unansweredRecord)
        if let boot = try? TonoAuthenticatedPeer.bootSession(),
           let record = try? JSONSerialization.data(
            withJSONObject: ["token": "4294967311", "boot": boot],
            options: [.sortedKeys]
           ),
           (try? atomicWrite(path: unansweredRecord, data: record, permissions: 0o600)) != nil {
            let released = (try? releasePFEnableReference(
                recordPath: unansweredRecord,
                queryDeadline: 0
            )) != nil
            check(
                "reference-kept-past-unanswered-query",
                !released && readPFEnableReference(unansweredRecord)?.token == "4294967311"
            )
        } else {
            check("reference-unanswered-record-written", false)
        }
        unlink(unansweredRecord)

        // 9d. The `-E` recovery claims a listed token only when the row's age
        //     puts it inside the killed child's own lifetime (#639 review,
        //     opus:F1 = codex:F1). A token outlives the pfctl that took it and
        //     PIDs come back, so an older row under the same PID is another
        //     program's, and disarm would `-X` it. Rows are newest first, as
        //     xnu lists them. Parsing only: no pfctl runs.
        let referenceHeader = "TOKENS:\n"
            + "PID      Process Name                 TOKEN                    TIMESTAMP\n"
        let olderHolderRow =
            "4242     pfctl                        1111111111111111111      0 days 02:00:00\n"
        let childRow =
            "4242     pfctl                        2222222222222222222      0 days 00:00:40\n"
        func recoveredToken(
            _ rows: String,
            listedTo: time_t = 10_000,
            listedBefore: Set<String> = []
        ) -> String? {
            pfEnableToken(
                takenBy: 4242,
                spawned: 9_950,
                exited: 9_970,
                listedFrom: 10_000,
                listedTo: listedTo,
                listedBefore: listedBefore,
                in: referenceHeader + rows
            )
        }
        // One `-E` takes at most one token, so a second row inside the
        // lifetime proves neither. A listing spanning 10_000...10_001 places
        // a 30 s row at 9_970...9_971, one second past the exit, and a 31 s
        // row wholly inside it (#643 review, grok:F3).
        let secondChildRow =
            "4242     pfctl                        3333333333333333333      0 days 00:00:45\n"
        let straddlingRow =
            "4242     pfctl                        4444444444444444444      0 days 00:00:30\n"
        let fittingRow =
            "4242     pfctl                        5555555555555555555      0 days 00:00:31\n"
        check(
            "recovered-token-only-within-child-lifetime",
            recoveredToken(olderHolderRow) == nil
                && recoveredToken(childRow + olderHolderRow) == "2222222222222222222"
                && recoveredToken(childRow + secondChildRow) == nil
                && recoveredToken(straddlingRow, listedTo: 10_001) == nil
                && recoveredToken(fittingRow, listedTo: 10_001) == "5555555555555555555"
        )
        // pfctl prints each clock field as two digits. An empty or short
        // field is another shape, not 40 s, and claims nothing (#643 review,
        // codex:F3).
        check(
            "recovered-token-age-shape-strict",
            recoveredToken(
                "4242     pfctl                        2222222222222222222      0 days 00::00:40\n"
            ) == nil
                && recoveredToken(
                    "4242     pfctl                        2222222222222222222      0 days 0:00:40\n"
                ) == nil
        )
        // A wall clock stepped back before the spawn can place an older
        // token's row inside the window. A token listed before the spawn is
        // never the child's: alone it claims nothing, and beside the child's
        // own row it does not hide that one (#643 review, opus:F3).
        check(
            "recovered-token-not-listed-before-spawn",
            recoveredToken(childRow, listedBefore: ["2222222222222222222"]) == nil
                && recoveredToken(
                    childRow + secondChildRow,
                    listedBefore: ["3333333333333333333"]
                ) == "2222222222222222222"
        )
        // The snapshot before `-E` counts only when pfctl listed every
        // token: its `TOKENS:` table, or the line it prints when the kernel
        // holds none. pfctl exits 0 after failing to list (`DIOCGETSTARTERS:
        // <error>`) and 1 when /dev/pf will not open; neither answer is a
        // snapshot, and with none the recovery claims nothing (#643 review,
        // grok:F1).
        check(
            "reference-snapshot-only-from-full-listing",
            pfReferenceSnapshot(
                status: 0,
                output: "pfctl: DIOCGETSTARTERS: Operation not permitted\n"
            ) == nil
                && pfReferenceSnapshot(status: 1, output: "pfctl: /dev/pf: Permission denied\n") == nil
                && pfReferenceSnapshot(status: 0, output: "No pf starter references held\n") == []
                && pfReferenceSnapshot(status: 0, output: referenceHeader + childRow)?
                    .contains("2222222222222222222") == true
        )

        // 9e. A token the record-failure fallback could not confirm releasing
        //     stays in memory for the next check and disarm (#639 review,
        //     codex:F2). The record cannot be written, as in 9b, and the `-X`
        //     gives no answer, which is no release: forgetting the token leaks
        //     it. The injected release throws as `run` does past its deadline,
        //     so nothing races a clock.
        unrecordedPFEnableReference = nil
        try? holdPFEnableReference(
            recordPath: unwritableRecord,
            releaseToken: { _ in
                throw HelperFailure.system("pfctl did not finish within 15 seconds.")
            }
        )
        let keptToken = unrecordedPFEnableReference
        check(
            "unanswered-fallback-release-keeps-token",
            keptToken.map { (try? pfEnableReferenceListed($0.token)) == true } == true
        )
        //     Disarm must then actually release it (#643 review, grok:F3).
        //     Checked before any cleanup, since `pfctl -d` would drop every
        //     token itself. PF stays enabled past this disarm, on the
        //     anonymous reference the fallback took and only `pfctl -d`
        //     drops, so that is the state checked here; 9f checks PF back at
        //     its starting state.
        let keptTokenReleased = (try? releasePFEnableReference(recordPath: unwritableRecord)) != nil
        check(
            "unanswered-fallback-token-released-at-disarm",
            keptTokenReleased
                && keptToken.map { (try? pfEnableReferenceListed($0.token)) == false } == true
                && (try? pfEnabled()) == true
        )
        if !startedEnabled { _ = try? run("/sbin/pfctl", ["-d"]) }

        // 9f. A token a newer recorded one replaced is forgotten only once
        //     pfctl has answered for it (#643 review, grok:F2). Its `-X` ran
        //     under `try?` after the record already named the new token, so
        //     one with no answer leaked with nothing left to release it. A
        //     real hold records a token; a second hold whose held check reads
        //     that record as not held (as when `pfctl -s info` answers with a
        //     failure status) takes a new one and replaces it, and the
        //     injected release of the replaced token gives no answer. It must
        //     stay listed and tracked, and disarm must release both tokens
        //     and leave PF where it started, with no cleanup first.
        let supersedingRecord = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-lifecycle-superseding.reference").path
        unlink(supersedingRecord)
        supersededPFEnableReferences = []
        unrecordedPFEnableReference = nil
        try? holdPFEnableReference(recordPath: supersedingRecord)
        if let older = readPFEnableReference(supersedingRecord),
           (try? pfEnableReferenceListed(older.token)) == true {
            try? holdPFEnableReference(
                recordPath: supersedingRecord,
                releaseToken: { _ in
                    throw HelperFailure.system("pfctl did not finish within 15 seconds.")
                },
                heldReference: { _ in nil }
            )
            let newer = readPFEnableReference(supersedingRecord)
            check(
                "unanswered-superseded-release-keeps-token",
                newer != nil && newer?.token != older.token
                    && supersededPFEnableReferences.map(\.reference) == [older]
                    && (try? pfEnableReferenceListed(older.token)) == true
            )
            let supersededReleased =
                (try? releasePFEnableReference(recordPath: supersedingRecord)) != nil
            check(
                "superseded-token-released-at-disarm",
                supersededReleased && supersededPFEnableReferences.isEmpty
                    && (try? pfEnableReferenceListed(older.token)) == false
                    && newer.map { (try? pfEnableReferenceListed($0.token)) == false } == true
                    && (try? pfEnabled()) == startedEnabled
            )
            let leftovers = [older.token, newer?.token].compactMap { $0 }
            for token in leftovers where (try? pfEnableReferenceListed(token)) == true {
                _ = try? run("/sbin/pfctl", ["-X", token])
            }
        } else {
            check("superseded-older-token", false)
            try? releasePFEnableReference(recordPath: supersedingRecord)
        }
        supersededPFEnableReferences = []
        unlink(supersedingRecord)
        if !startedEnabled { _ = try? run("/sbin/pfctl", ["-d"]) }

        // 9g. A replaced token whose `-X` went unanswered may have been
        //     released after all, and xnu can then issue the same value to
        //     another program (#643 review, opus:F1/F2). A retry releases it
        //     only while the listing still shows the row seen before that
        //     `-X`; under another PID it is someone else's, and it is
        //     forgotten with no `-X`. The token is a real one this helper
        //     holds, so it is listed, and the injected release only records
        //     that it was asked.
        let reissuedRecord = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-lifecycle-reissued.reference").path
        unlink(reissuedRecord)
        supersededPFEnableReferences = []
        unrecordedPFEnableReference = nil
        try? holdPFEnableReference(recordPath: reissuedRecord)
        if let held = readPFEnableReference(reissuedRecord),
           (try? pfEnableReferenceListed(held.token)) == true {
            supersededPFEnableReferences = [.init(
                reference: held,
                releaseTried: true,
                row: .init(pid: "1", process: "launchd", issuedFrom: 0, issuedTo: 0)
            )]
            var releasedAgain = false
            try? releaseSupersededPFEnableReferences(
                boot: held.boot,
                keeping: nil,
                releaseToken: { _ in releasedAgain = true }
            )
            check(
                "reissued-superseded-token-not-released",
                !releasedAgain && supersededPFEnableReferences.isEmpty
                    && (try? pfEnableReferenceListed(held.token)) == true
            )
        } else {
            check("reissued-superseded-held-token", false)
        }
        supersededPFEnableReferences = []
        try? releasePFEnableReference(recordPath: reissuedRecord)
        unlink(reissuedRecord)
        if !startedEnabled { _ = try? run("/sbin/pfctl", ["-d"]) }

        // 9h. A disarm that cannot read the boot identity cannot tell this
        //     boot's tokens from another's, so it forgets none of them: the
        //     record, the unrecorded token and the replaced ones all stay
        //     for a later disarm (#643 review, opus:F2). Made-up tokens from
        //     a made-up boot; no pfctl runs.
        let unknownBootRecord = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-lifecycle-unknown-boot.reference").path
        unlink(unknownBootRecord)
        let unknownBootRecorded = PFEnableReference(token: "4294967313", boot: "tono-self-test-boot")
        let unknownBootPending = PFEnableReference(token: "4294967317", boot: "tono-self-test-boot")
        let unknownBootReplaced = PFEnableReference(token: "4294967319", boot: "tono-self-test-boot")
        if let record = try? JSONSerialization.data(
            withJSONObject: ["token": unknownBootRecorded.token, "boot": unknownBootRecorded.boot],
            options: [.sortedKeys]
           ),
           (try? atomicWrite(path: unknownBootRecord, data: record, permissions: 0o600)) != nil {
            unrecordedPFEnableReference = unknownBootPending
            supersededPFEnableReferences = [.init(reference: unknownBootReplaced)]
            let released = (try? releasePFEnableReference(
                recordPath: unknownBootRecord,
                bootSession: { throw HelperFailure.system("Boot session unavailable.") }
            )) != nil
            check(
                "unknown-boot-release-keeps-references",
                !released && readPFEnableReference(unknownBootRecord) == unknownBootRecorded
                    && unrecordedPFEnableReference == unknownBootPending
                    && supersededPFEnableReferences.map(\.reference) == [unknownBootReplaced]
            )
        } else {
            check("unknown-boot-record-written", false)
        }
        unrecordedPFEnableReference = nil
        supersededPFEnableReferences = []
        unlink(unknownBootRecord)

        // 9i. A release forgets a token only once pfctl has listed every
        //     token and it was not among them (#643 review 8fa64f3b,
        //     grok:F1). macOS 26 pfctl warns `DIOCGETSTARTERS: <error>` and
        //     exits 0 when it cannot list: that answer says nothing about any
        //     token, so the record, the unrecorded token and the replaced
        //     ones all stay. Made-up tokens and boot, an injected listing; no
        //     pfctl runs.
        let unlistedRecord = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-lifecycle-unlisted.reference").path
        unlink(unlistedRecord)
        let unlistedBoot = "tono-self-test-boot"
        let unlistedRecorded = PFEnableReference(token: "4294967323", boot: unlistedBoot)
        let unlistedPending = PFEnableReference(token: "4294967329", boot: unlistedBoot)
        let unlistedReplaced = PFEnableReference(token: "4294967331", boot: unlistedBoot)
        if let record = try? JSONSerialization.data(
            withJSONObject: ["token": unlistedRecorded.token, "boot": unlistedBoot],
            options: [.sortedKeys]
           ),
           (try? atomicWrite(path: unlistedRecord, data: record, permissions: 0o600)) != nil {
            unrecordedPFEnableReference = unlistedPending
            supersededPFEnableReferences = [.init(reference: unlistedReplaced)]
            let released = (try? releasePFEnableReference(
                recordPath: unlistedRecord,
                bootSession: { unlistedBoot },
                listReferences: { _ in
                    .init(
                        status: 0,
                        output: Data("pfctl: DIOCGETSTARTERS: Operation not permitted\n".utf8)
                    )
                }
            )) != nil
            check(
                "unlisted-references-kept",
                !released && readPFEnableReference(unlistedRecord) == unlistedRecorded
                    && unrecordedPFEnableReference == unlistedPending
                    && supersededPFEnableReferences.map(\.reference) == [unlistedReplaced]
            )
        } else {
            check("unlisted-record-written", false)
        }
        unrecordedPFEnableReference = nil
        supersededPFEnableReferences = []
        unlink(unlistedRecord)

        // 9j. A retry that cannot read the replaced token's row this pass
        //     proves nothing either way (#643 review 8fa64f3b, grok:F2,
        //     codex:F1): a row that does not parse, or a listing window a
        //     clock step inverted, keeps the entry for the next pass, with no
        //     `-X`. Only a readable row under another PID or process, or an
        //     issue range apart from the one seen, is another issue. An
        //     injected listing; no pfctl runs.
        let retriedReplaced = PFEnableReference(token: "4294967333", boot: unlistedBoot)
        supersededPFEnableReferences = [.init(
            reference: retriedReplaced,
            releaseTried: true,
            row: .init(pid: "4242", process: "pfctl", issuedFrom: 9_960, issuedTo: 9_960)
        )]
        var retriedRelease = false
        let retried = (try? releaseSupersededPFEnableReferences(
            boot: unlistedBoot,
            keeping: nil,
            releaseToken: { _ in retriedRelease = true },
            listReferences: { _ in
                .init(status: 0, output: Data((referenceHeader
                    + "4242     pfctl                        4294967333               0 days 0:00:40\n"
                ).utf8))
            }
        )) != nil
        check(
            "unreadable-superseded-row-kept",
            !retried && !retriedRelease
                && supersededPFEnableReferences.map(\.reference) == [retriedReplaced]
                && pfEnableRow(
                    of: "2222222222222222222",
                    listedFrom: 10_001,
                    listedTo: 10_000,
                    in: referenceHeader + childRow
                ) == nil
        )
        supersededPFEnableReferences = []

        // 10. Full removal (`--emergency-reset`) takes back exactly the hook an
        //     arm wrote into /etc/pf.conf, keeps a line the user added later,
        //     and deletes both `.tono-backup` files (H19-O-F6). Fixture paths
        //     only; the live /etc files are never touched.
        let removalRoot = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-hook-removal-\(getpid())").path
        defer { try? FileManager.default.removeItem(atPath: removalRoot) }
        let unhooked = """
        scrub-anchor "com.apple/*"
        nat-anchor "com.apple/*"
        rdr-anchor "com.apple/*"
        dummynet-anchor "com.apple/*"
        anchor "com.apple/*"
        load anchor "com.apple" from "/etc/pf.anchors/com.apple"

        """
        let userAddition = "anchor \"user.custom\"\n"
        do {
            try FileManager.default.createDirectory(
                atPath: removalRoot, withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
            let firstArm = try hookedMainConfiguration(unhooked)
            let reArm = try hookedMainConfiguration(firstArm)
            for (name, hooked) in [("first-arm", firstArm), ("re-armed", reArm)] {
                let main = "\(removalRoot)/pf.conf"
                let backups = ["\(removalRoot)/pf.conf.tono-backup", "\(removalRoot)/hosts.tono-backup"]
                try atomicWrite(path: main, data: Data((hooked + userAddition).utf8), permissions: 0o644)
                for backup in backups {
                    try atomicWrite(path: backup, data: Data(unhooked.utf8), permissions: 0o600)
                }
                try removeMainHookAndBackups(mainPath: main, backupPaths: backups)
                let after = String(
                    data: try secureRead(main, maximumBytes: 1024 * 1024), encoding: .utf8
                )
                check("\(name)-removal-restores-the-unhooked-file", after == unhooked + userAddition)
                check("\(name)-removal-deletes-both-backups",
                      backups.allSatisfy { !FileManager.default.fileExists(atPath: $0) })
            }
        } catch {
            check("hook-removal-fixture-failed", false)
        }

        // 11. An /etc/hosts the release cannot use never stops the release
        //     (BRICK-M2): pins go only after the anchor is flushed and the
        //     intent is gone, and a failure there is logged, not thrown.
        //     Recorded effects only; nothing live is touched.
        var releaseSteps: [String] = []
        let released = (try? releaseSequence(
            writePlaceholder: { releaseSteps.append("placeholder") },
            flushAnchor: {
                releaseSteps.append("flush")
                return HelperCommandResult(status: 0, output: Data())
            },
            anchorStillActive: { releaseSteps.append("query"); return false },
            removeIntent: { releaseSteps.append("intent") },
            removeHostsPins: {
                releaseSteps.append("hosts")
                throw HelperFailure.invalid("A root-owned file is unsafe.")
            },
            restoreDisplacedMain: { releaseSteps.append("main") },
            releaseEnableReference: { releaseSteps.append("reference") }
        )) != nil
        check(
            "release-survives-unusable-hosts",
            released && releaseSteps == ["placeholder", "flush", "query", "intent", "hosts", "main", "reference"]
        )

        // 11b. A rule file that cannot be rewritten (disk full, directory
        //      unwritable) must not block the release either: the anchor is
        //      still flushed and the intent still removed, as for the hosts
        //      pins above. The displaced-main restore is skipped — a legacy
        //      /etc/pf.conf would `load anchor from` the stale rules the
        //      release could not clear — so "main" must not run. Recorded
        //      effects only; nothing live is touched.
        var unwritableReleaseSteps: [String] = []
        let unwritableReleased = (try? releaseSequence(
            writePlaceholder: {
                unwritableReleaseSteps.append("placeholder")
                throw HelperFailure.system("Could not commit a root-owned file.")
            },
            flushAnchor: {
                unwritableReleaseSteps.append("flush")
                return HelperCommandResult(status: 0, output: Data())
            },
            anchorStillActive: { unwritableReleaseSteps.append("query"); return false },
            removeIntent: { unwritableReleaseSteps.append("intent") },
            removeHostsPins: { unwritableReleaseSteps.append("hosts") },
            restoreDisplacedMain: { unwritableReleaseSteps.append("main") },
            releaseEnableReference: { unwritableReleaseSteps.append("reference") }
        )) != nil
        check(
            "release-survives-unwritable-placeholder",
            unwritableReleased
                && unwritableReleaseSteps == ["placeholder", "flush", "query", "intent", "hosts", "reference"]
        )

        // 12. A release puts back the main ruleset the emergency block
        //     displaced, only by reloading /etc/pf.conf and only when that
        //     file declares Tono's anchor (BRICK-M6, BRICK-M9). The on-disk
        //     hook does not load the rule file. Fixture paths; the reload is
        //     recorded, no pfctl runs.
        let displacedRoot = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-displaced-main-\(getpid())").path
        defer { try? FileManager.default.removeItem(atPath: displacedRoot) }
        do {
            try FileManager.default.createDirectory(
                atPath: displacedRoot, withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
            let marker = "\(displacedRoot)/pf.tono-main.conf"
            let main = "\(displacedRoot)/pf.conf"
            let standalone = Data(renderStandaloneMain(childPath: killSwitchPFPath).utf8)
            let hooked = try Data(hookedMainConfiguration(unhooked).utf8)
            var reloads: [String] = []
            var reloadStatus: Int32 = 0
            func restore() -> Bool {
                restoreDisplacedMainRuleset(standalonePath: marker, mainPath: main, reload: { path in
                    reloads.append(path)
                    return HelperCommandResult(status: reloadStatus, output: Data())
                })
            }
            try atomicWrite(path: main, data: hooked, permissions: 0o644)
            try atomicWrite(path: marker, data: standalone, permissions: 0o600)
            let reloaded = restore() && reloads == [killSwitchMainPFPath]
                && !FileManager.default.fileExists(atPath: marker)
            try atomicWrite(path: marker, data: standalone, permissions: 0o600)
            reloadStatus = 1
            let failedReloadKept = !restore() && reloads == [killSwitchMainPFPath, killSwitchMainPFPath]
                && FileManager.default.fileExists(atPath: marker)
            reloadStatus = 0
            try atomicWrite(path: main, data: Data(unhooked.utf8), permissions: 0o644)
            let hooklessKept = !restore() && reloads.count == 2
                && FileManager.default.fileExists(atPath: marker)
            unlink(marker)
            try atomicWrite(path: main, data: hooked, permissions: 0o644)
            let unmarkedUntouched = restore() && reloads.count == 2
            check(
                "displaced-main-restored-only-through-a-hooked-pf-conf",
                reloaded && failedReloadKept && hooklessKept && unmarkedUntouched
            )
        } catch {
            check("displaced-main-fixture-failed", false)
        }

        if failures.isEmpty { return true }
        FileHandle.standardError.write(Data(
            "lifecycle self-test failed: \(failures.joined(separator: ", "))\n".utf8
        ))
        return false
    }

    static func runSelfTests() -> Bool {
        let strictLAN = [runStrictLANLiveSelfTest(), runStrictLANCoreDeathSelfTest(), runStrictLANDNSSelfTest()]
        guard strictLAN.allSatisfy({ $0 }),
              runCoreSyncRecoverySelfTests(),
              SocketServer.runStrictStartupProofGraceSelfTests(),
              SocketServer.runStrictProofRebindSelfTests() else { return false }
        do {
            guard canonicalPublicAddress("8.8.8.8") == "8.8.8.8",
                  canonicalPublicAddress("2606:4700:4700::1111") != nil,
                  canonicalPublicAddress("127.0.0.1") == nil,
                  canonicalPublicAddress("10.0.0.1") == nil,
                  canonicalPublicAddress("100.64.0.1") == nil,
                  canonicalPublicAddress("192.168.1.1") == nil,
                  canonicalPublicAddress("::1") == nil,
                  canonicalPublicAddress("fd00::1") == nil,
                  try normalizeHost("ControlPlane.Tailscale.com.") ==
                    "controlplane.tailscale.com" else {
                return false
            }
            // A withdrawal may only take the narrow per-address kill when every
            // rule it removed is expressible as an address. These checks first
            // went into `pfSyntaxAccepts`, which returns early without root — so
            // they passed by never executing, and two mutations of the function
            // they cover went undetected. They live here because this is the
            // function `--self-test` actually calls.
            // Carry the class labels the renderer now emits: the reducer has to
            // find the address in the rule text that actually reaches it, and a
            // trailing `label "..."` sits after the `port` clause the pattern
            // anchors on. Unlabelled inputs would test a shape no longer produced.
            let exitPermit =
                "pass out quick inet proto tcp to 198.12.84.154 port 443 "
                + "user { 0, 501 } keep state (if-bound) label \"tono-control\""
            let otherPermit =
                "pass out quick inet proto udp to 43.146.27.19 port 8000 "
                + "user { 0, 501 } keep state (if-bound) label \"tono-derp\""
            let sixPermit =
                "pass out quick inet6 proto tcp to 2606:4700::1111 port 443 "
                + "user { 0, 501 } keep state (if-bound) label \"tono-control\""
            let interfaceRule =
                "pass in quick on utun199 all keep state (if-bound) label \"tono-tunnel\""
            let anyRule =
                "pass out quick inet proto tcp from any to any port 443 "
                + "user { 0, 501 } keep state (if-bound) label \"tono-bundle\""
            // Same address on a second port. This is where de-duplication is
            // reachable at all: the parameter is a Set, so identical rules are
            // already collapsed before this function sees them, and only two
            // distinct rules reducing to one host exercise it. The first version
            // of this check passed the same rule twice and therefore proved
            // nothing — a mutation that dropped de-duplication survived it.
            let exitPermitPort80 =
                "pass out quick inet proto tcp to 198.12.84.154 port 80 "
                + "user { 0, 501 } keep state (if-bound) label \"tono-control\""
            guard withdrawnHosts([exitPermit]) == ["198.12.84.154"],
                  // Membership and de-duplication, not order: the hosts are
                  // iterated to run one kill each, so order is not a behaviour.
                  // `sorted()` in the implementation is for reproducible logs,
                  // and an order assertion here would depend on Set hashing —
                  // it survived being reversed, which is the correct outcome.
                  // Membership, not order: the hosts are iterated to run one
                  // kill each, so order is not a behaviour. `sorted()` in the
                  // implementation is for reproducible logs, and an order
                  // assertion would depend on Set hashing — it survived being
                  // reversed, which is the correct outcome.
                  Set(withdrawnHosts([exitPermit, otherPermit]) ?? [])
                    == ["198.12.84.154", "43.146.27.19"],
                  withdrawnHosts([exitPermit, exitPermitPort80])
                    == ["198.12.84.154"],
                  withdrawnHosts([sixPermit]) == ["2606:4700::1111"],
                  // The two shapes that must never take the narrow path.
                  withdrawnHosts([interfaceRule]) == nil,
                  withdrawnHosts([anyRule]) == nil,
                  // One unreducible rule poisons the set: a partial targeted kill
                  // would leave behind the states of the rule it could not read.
                  withdrawnHosts([exitPermit, interfaceRule]) == nil,
                  withdrawnHosts([]) == [] else {
                return false
            }
            // The baseline-to-disposal mapping, which `withdrawnHosts` alone
            // does not cover. The nil case carries the most weight: every
            // mutator that opens egress, or that commits a ruleset it cannot
            // finish recording, clears the baseline precisely so the next arm
            // lands here — and a nil resolving to anything but `.full` would
            // turn each of those into a silent skip of the flush.
            guard stateDisposal(replacing: nil, with: [exitPermit]) == .full,
                  stateDisposal(replacing: Set([exitPermit]), with: [exitPermit]) == .keep,
                  // Widening keeps states: the endpoint was added for the very
                  // session those states belong to.
                  stateDisposal(
                    replacing: Set([exitPermit]),
                    with: [exitPermit, otherPermit]
                  ) == .keep,
                  stateDisposal(
                    replacing: Set([exitPermit, otherPermit]),
                    with: [otherPermit]
                  ) == .targeted(["198.12.84.154"]),
                  // One unreducible withdrawal takes the machine-wide flush
                  // rather than a partial targeted kill.
                  stateDisposal(
                    replacing: Set([exitPermit, interfaceRule]),
                    with: []
                  ) == .full else {
                return false
            }
            let sample = Data(
                #"{"Regions":{"1":{"Nodes":[{"HostName":"derp.example.com","IPv4":"8.8.8.8","IPv6":"2606:4700:4700::1111","DERPPort":443,"STUNPort":3478}]}}}"#
                    .utf8
            )
            let endpoints = try parseDERPMap(sample)
            guard endpoints.count == 4 else { return false }
            let lookupAddresses = try parseSystemLookupAddresses(Data("""
            name: api.example.com
            ipv6_address: 2606:4700:4700::1111

            name: api.example.com
            ip_address: 1.1.1.1
            """.utf8))
            guard lookupAddresses == ["2606:4700:4700::1111", "1.1.1.1"] else {
                return false
            }
            let directEndpoints = try validateSessionDirectEndpoints([
                ["address": "223.5.5.5", "transport": "udp", "port": 8000],
                ["address": "103.253.207.41", "transport": "tcp", "port": 55300],
                ["address": "119.29.29.29", "transport": "tcp", "port": 80],
                ["address": "1.0.0.1", "transport": "udp", "port": 443],
                ["address": "223.5.5.5", "transport": "udp", "port": 8000],
            ])
            guard directEndpoints.count == 4,
                  directEndpoints.map(\.json).map({ $0["transport"] as? String }) ==
                    ["tcp", "tcp", "udp", "udp"] else { return false }
            let invalidDirectEndpoints: [Any] = [
                [["address": "10.0.0.1", "transport": "tcp", "port": 443]],
                [["address": "2606:4700:4700::1111", "transport": "tcp", "port": 443]],
                [["address": "8.8.8.0/24", "transport": "tcp", "port": 443]],
                [["address": "example.com", "transport": "tcp", "port": 443]],
                [["address": "103.253.207.41", "transport": "tcp", "port": 53]],
                [["address": "103.253.207.41", "transport": "tcp", "port": 853]],
                [["address": "103.253.207.41", "transport": "tcp", "port": 0]],
                [["address": "1.1.1.1", "transport": "tcp", "port": 443]],
                [["address": "8.8.8.8", "transport": "tcp", "port": 443]],
                [["address": "160.79.104.10", "transport": "tcp", "port": 443]],
                [["address": "149.154.167.91", "transport": "tcp", "port": 443]],
                [["address": "179.253.244.3", "transport": "tcp", "port": 443]],
                [["address": "223.5.5.5", "transport": "udp", "port": 80]],
                [["address": "223.5.5.5", "transport": "quic", "port": 443]],
                Array(repeating: ["address": "223.5.5.5", "transport": "tcp", "port": 443], count: 257),
            ]
            for invalid in invalidDirectEndpoints {
                do {
                    _ = try validateSessionDirectEndpoints(invalid)
                    return false
                } catch {}
            }
            let directTCPAddresses = try validateSessionDirectTCPAddresses([
                "103.253.207.41", "81.69.152.51", "103.253.207.41",
            ])
            guard directTCPAddresses == ["103.253.207.41", "81.69.152.51"] else { return false }
            let invalidDirectTCPAddresses: [Any] = [
                ["10.0.0.1"],
                ["2606:4700:4700::1111"],
                ["103.253.207.0/24"],
                ["example.com"],
                ["1.1.1.1"],
                ["8.8.8.8"],
                ["160.79.104.10"],
                ["149.154.167.91"],
                ["179.253.244.3"],
                Array(repeating: "81.69.152.51", count: 65),
            ]
            for invalid in invalidDirectTCPAddresses {
                do {
                    _ = try validateSessionDirectTCPAddresses(invalid)
                    return false
                } catch {}
            }
            let state = KillSwitchState(
                armed: true,
                tailscaleBootstrapEnabled: true,
                apiHosts: [],
                exitHints: [],
                tunnelInterfaces: [],
                resolvedHosts: ["api.example.com": ["1.1.1.1"]],
                pinnedHosts: ["api.example.com": ["1.1.1.1"]],
                derpEndpoints: endpoints,
                cachedDERPEndpoints: endpoints,
                proxyTargets: [
                    .init(
                        host: "8.8.4.4",
                        transport: "tcp",
                        port: 8443,
                        addresses: ["8.8.4.4"]
                    ),
                ],
                sessionDirectEndpoints: directEndpoints,
                reviewedBundleDirectEnabled: true,
                allowLocalNetworkDevices: false
            )
            let rules = renderRules(state: state, allowedUID: 501)
            // The same session once its TUN is up: the only state in which the
            // reviewed-bundle permit may render.
            let tunneledRules = renderRules(
                state: .init(
                    armed: true,
                    tailscaleBootstrapEnabled: state.tailscaleBootstrapEnabled,
                    apiHosts: state.apiHosts,
                    exitHints: state.exitHints,
                    tunnelInterfaces: ["utun199"],
                    resolvedHosts: state.resolvedHosts,
                    pinnedHosts: state.pinnedHosts,
                    derpEndpoints: state.derpEndpoints,
                    cachedDERPEndpoints: state.cachedDERPEndpoints,
                    proxyTargets: state.proxyTargets,
                    sessionDirectEndpoints: state.sessionDirectEndpoints,
                    reviewedBundleDirectEnabled: true,
                    allowLocalNetworkDevices: true
                ),
                allowedUID: 501
            )
            let emergencyState = emergencyState(preserving: state)
            let emergencyRules = renderRules(
                state: emergencyState,
                allowedUID: 501
            )
            let cloudRules = renderRules(
                state: .init(
                    armed: true,
                    tailscaleBootstrapEnabled: false,
                    apiHosts: ["api.example.com"],
                    exitHints: [],
                    tunnelInterfaces: ["utun199"],
                    resolvedHosts: ["api.example.com": ["1.1.1.1"]],
                    pinnedHosts: ["api.example.com": ["1.1.1.1"]],
                    derpEndpoints: [],
                    cachedDERPEndpoints: [],
                    proxyTargets: state.proxyTargets,
                    sessionDirectEndpoints: [],
            reviewedBundleDirectEnabled: false,
            allowLocalNetworkDevices: true
                ),
                allowedUID: 501,
                physicalInterfaces: ["en0", "en7"]
            )
            // D7 (A29): "Allow local network devices". On is the ruleset main
            // rendered before the setting existed, pinned line for line. Off is
            // that ruleset minus exactly the private, link-local, ULA and
            // discovery-multicast passes; no line is added or reordered.
            let localNetworkOnExpected = [
                "# Managed by Tono Kill Switch — do not edit",
                "pass in quick on lo0 all keep state (if-bound) label \"tono-loopback\"",
                "pass out quick on lo0 all no state label \"tono-loopback\"",
                "pass out quick inet proto igmp to 224.0.0.0/4 allow-opts no state label \"tono-igmp\"",
                "pass in quick inet proto igmp to 224.0.0.0/4 allow-opts no state label \"tono-igmp\"",
                "pass in quick on awdl0 all no state label \"tono-continuity\"",
                "pass out quick on awdl0 all no state label \"tono-continuity\"",
                "pass in quick on llw0 all no state label \"tono-continuity\"",
                "pass out quick on llw0 all no state label \"tono-continuity\"",
                "pass in quick on bridge100 all no state label \"tono-continuity\"",
                "pass out quick on bridge100 all no state label \"tono-continuity\"",
                "pass out quick inet proto udp to 224.0.0.251 port 5353 keep state (if-bound) label \"tono-mdns\"",
                "pass in quick inet proto udp to 224.0.0.251 port 5353 keep state (if-bound) label \"tono-mdns\"",
                "pass out quick inet6 proto udp to ff02::fb port 5353 keep state (if-bound) label \"tono-mdns\"",
                "pass in quick inet6 proto udp to ff02::fb port 5353 keep state (if-bound) label \"tono-mdns\"",
                "block drop out quick on { en0, en7 } inet proto { tcp, udp } to { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 } port { 53, 853 } label \"tono-lan-dns\"",
                "block drop out quick on { en0, en7 } inet6 proto { tcp, udp } to { fe80::/10, fc00::/7, ff00::/8 } port { 53, 853 } label \"tono-lan-dns\"",
                "block drop out quick inet proto { tcp, udp } to { 224.0.0.0/24, 255.255.255.255 } port { 53, 853 } label \"tono-dns-multicast\"",
                "block drop out quick inet to { 224.0.0.0/24, 255.255.255.255 } fragment label \"tono-fragment-multicast\"",
                "block drop out quick inet proto tcp to { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 } fragment label \"tono-lan-fragment\"",
                "block drop out quick inet6 proto tcp to { fe80::/10, fc00::/7, ff00::/8 } fragment label \"tono-lan-fragment\"",
                "block drop out quick inet proto udp to { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 } fragment label \"tono-lan-fragment\"",
                "block drop out quick inet6 proto udp to { fe80::/10, fc00::/7, ff00::/8 } fragment label \"tono-lan-fragment\"",
                "pass out quick inet to { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 } no state label \"tono-lan\"",
                "pass in quick inet from { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 } keep state (if-bound) label \"tono-lan\"",
                "pass out quick inet6 to fe80::/10 no state label \"tono-linklocal\"",
                "pass in quick inet6 to fe80::/10 keep state (if-bound) label \"tono-linklocal\"",
                "pass out quick inet6 to { ff00::/8, fc00::/7 } no state label \"tono-linklocal\"",
                "pass in quick inet6 from { fe80::/10, ff00::/8, fc00::/7 } keep state (if-bound) label \"tono-linklocal\"",
                "pass out quick inet proto udp from any port 68 to 255.255.255.255 port 67 keep state (if-bound) label \"tono-dhcp\"",
                "pass in quick inet proto udp from any port 67 to any port 68 no state label \"tono-dhcp\"",
                "pass out quick inet6 proto ipv6-icmp icmp6-type { 133, 134, 135, 136, 137 } keep state (if-bound) label \"tono-ndp\"",
                "pass in quick inet6 proto ipv6-icmp icmp6-type { 133, 134, 135, 136, 137 } keep state (if-bound) label \"tono-ndp\"",
                "pass out quick inet to { 224.0.0.0/24, 255.255.255.255 } no state label \"tono-multicast\"",
                "pass out quick inet proto udp to 239.255.255.250 port 1900 no state label \"tono-ssdp\"",
                "pass in quick on utun199 all keep state (if-bound) label \"tono-tunnel\"",
                "pass out quick on utun199 all keep state (if-bound) label \"tono-tunnel\"",
                "pass out quick inet proto tcp to 8.8.4.4 port 8443 user root keep state (if-bound) label \"tono-exit\"",
                "block drop out quick all label \"tono-block\"",
            ]
            let localNetworkGatedLabels = [
                "label \"tono-lan\"", "label \"tono-linklocal\"",
                "label \"tono-multicast\"", "label \"tono-ssdp\"",
            ]
            let localNetworkOnMatchesMain = cloudRules
                == localNetworkOnExpected.joined(separator: "\n") + "\n"
            if !localNetworkOnMatchesMain {
                FileHandle.standardError.write(Data(
                    "self-test: Allow local network devices on does not render main's ruleset\n".utf8
                ))
            }
            // The `cloudRules` session with the setting and the reviewed-bundle
            // permit chosen per case.
            func localNetworkRules(allow: Bool, bundle: Bool) -> String {
                renderRules(
                    state: .init(
                        armed: true,
                        tailscaleBootstrapEnabled: false,
                        apiHosts: ["api.example.com"],
                        exitHints: [],
                        tunnelInterfaces: ["utun199"],
                        resolvedHosts: ["api.example.com": ["1.1.1.1"]],
                        pinnedHosts: ["api.example.com": ["1.1.1.1"]],
                        derpEndpoints: [],
                        cachedDERPEndpoints: [],
                        proxyTargets: state.proxyTargets,
                        sessionDirectEndpoints: [],
                        reviewedBundleDirectEnabled: bundle,
                        allowLocalNetworkDevices: allow
                    ),
                    allowedUID: 501,
                    physicalInterfaces: ["en0", "en7"]
                )
            }
            let localNetworkOffRules = localNetworkRules(allow: false, bundle: false)
            // Review R1: with the reviewed-bundle permit (root, any address, web
            // ports) off must drop exactly that traffic to the local ranges
            // first; on keeps main's bundle rules with nothing added.
            let localNetworkOffBundleRules = localNetworkRules(allow: false, bundle: true)
            let bundlePermits = [
                "pass out quick inet proto tcp from any to any port { 80, 443, 8000, 8080 } user root keep state (if-bound) label \"tono-bundle\"",
                "pass out quick inet proto udp from any to any port { 80, 443, 8000, 8080 } user root keep state (if-bound) label \"tono-bundle\"",
            ]
            let bundleLocalBlock = "block drop out quick inet proto { tcp, udp } to { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10, 169.254.0.0/16, 224.0.0.0/4, 255.255.255.255 } port { 80, 443, 8000, 8080 } user root label \"tono-bundle-local\""
            let localNetworkOffKeepsOnlyMDNS: Bool = {
                let gated = localNetworkOnExpected.filter { line in
                    localNetworkGatedLabels.contains { line.hasSuffix($0) }
                }
                let expectedOff = localNetworkOnExpected.filter { !gated.contains($0) }
                // Every outbound or inbound pass that still names a private,
                // link-local, ULA, multicast or broadcast destination: only
                // IGMP (protocol 2, group membership that mDNS needs), the four
                // mDNS passes (group and port) and the DHCP broadcast.
                let localDestinations = [
                    "10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16", "100.64.0.0/10",
                    "fe80::", "fc00::/7", "ff00::/8", "ff02::", "224.0.0.0/4",
                    "224.0.0.0/24", "224.0.0.251", "239.", "255.255.255.255",
                ]
                let localPasses = localNetworkOffRules.split(separator: "\n")
                    .map(String.init)
                    .filter { line in
                        line.hasPrefix("pass") && localDestinations.contains(where: line.contains)
                    }
                let allowedLocalPasses = [
                    "pass out quick inet proto igmp to 224.0.0.0/4 allow-opts no state label \"tono-igmp\"",
                    "pass in quick inet proto igmp to 224.0.0.0/4 allow-opts no state label \"tono-igmp\"",
                    "pass out quick inet proto udp to 224.0.0.251 port 5353 keep state (if-bound) label \"tono-mdns\"",
                    "pass in quick inet proto udp to 224.0.0.251 port 5353 keep state (if-bound) label \"tono-mdns\"",
                    "pass out quick inet6 proto udp to ff02::fb port 5353 keep state (if-bound) label \"tono-mdns\"",
                    "pass in quick inet6 proto udp to ff02::fb port 5353 keep state (if-bound) label \"tono-mdns\"",
                    "pass out quick inet proto udp from any port 68 to 255.255.255.255 port 67 keep state (if-bound) label \"tono-dhcp\"",
                ]
                var expectedOffBundle = expectedOff
                expectedOffBundle.insert(
                    contentsOf: [bundleLocalBlock] + bundlePermits,
                    at: expectedOffBundle.count - 1
                )
                var expectedOnBundle = localNetworkOnExpected
                expectedOnBundle.insert(contentsOf: bundlePermits, at: expectedOnBundle.count - 1)
                return gated.count == 8
                    && localNetworkOffRules == expectedOff.joined(separator: "\n") + "\n"
                    && localPasses == allowedLocalPasses
                    && localNetworkOffBundleRules == expectedOffBundle.joined(separator: "\n") + "\n"
                    && localNetworkRules(allow: true, bundle: true)
                        == expectedOnBundle.joined(separator: "\n") + "\n"
                    // The on → off swap withdraws range passes, which no
                    // address list can express: every state is flushed, so no
                    // LAN flow established under on survives into off.
                    && stateDisposal(
                        replacing: passRules(in: cloudRules),
                        with: passRules(in: localNetworkOffRules)
                    ) == .full
            }()
            if !localNetworkOffKeepsOnlyMDNS {
                FileHandle.standardError.write(Data(
                    "self-test: Allow local network devices off still passes the local network\n".utf8
                ))
            }
            let inactiveState = KillSwitchState(
                armed: true,
                tailscaleBootstrapEnabled: false,
                apiHosts: [],
                exitHints: [],
                tunnelInterfaces: ["utun199"],
                resolvedHosts: [:],
                pinnedHosts: state.pinnedHosts,
                derpEndpoints: [],
                cachedDERPEndpoints: state.cachedDERPEndpoints,
                proxyTargets: state.proxyTargets,
                sessionDirectEndpoints: [],
            reviewedBundleDirectEnabled: false,
            allowLocalNetworkDevices: false
            )
            let inactiveRules = renderRules(
                state: inactiveState,
                allowedUID: 501
            )
            let inactiveHosts = renderHostsMappings(state: inactiveState)
            let (_, cacheOnlyResolved) = try resolveHosts(
                ["api.example.com"],
                previous: state.pinnedHosts,
                includeTailscaleBootstrap: false,
                allowSystemResolution: false
            )
            let hosts = renderHostsMappings(state: state)
            let installedHosts = try replacingManagedHosts(
                in: "127.0.0.1 localhost\n",
                replacement: hosts
            )
            let removedHosts = try replacingManagedHosts(
                in: hosts,
                replacement: nil
            )
            let bootstrapPins = try validateBootstrapPins(
                ["api.example.com": ["1.1.1.1"]],
                requestedHosts: ["api.example.com"]
            )
            let rejectedUnrequestedPin: Bool
            do {
                _ = try validateBootstrapPins(
                    ["other.example.com": ["8.8.8.8"]],
                    requestedHosts: ["api.example.com"]
                )
                rejectedUnrequestedPin = false
            } catch {
                rejectedUnrequestedPin = true
            }
            let rejectedPrivateTarget: Bool
            do {
                _ = try resolveProxyTargets(
                    [[
                        "host": "10.0.0.1",
                        "transport": "tcp",
                        "port": 443,
                    ]],
                    previous: []
                )
                rejectedPrivateTarget = false
            } catch {
                rejectedPrivateTarget = true
            }
            let acceptedUDPProxyTarget: Bool
            do {
                _ = try resolveProxyTargets(
                    [[
                        "host": "8.8.4.4",
                        "transport": "udp",
                        "port": 443,
                    ]],
                    previous: []
                )
                acceptedUDPProxyTarget = true
            } catch {
                acceptedUDPProxyTarget = false
            }
            let rejectedQuicProxyTarget: Bool
            do {
                _ = try resolveProxyTargets(
                    [[
                        "host": "8.8.4.4",
                        "transport": "quic",
                        "port": 443,
                    ]],
                    previous: []
                )
                rejectedQuicProxyTarget = false
            } catch {
                rejectedQuicProxyTarget = true
            }
            let persisted = persistentObject(state, allowedUID: 501)
            // Split into named steps: as a single boolean chain this grew past
            // what the type checker will solve in reasonable time.
            // The reviewed-bundle permit must stay root-only and stay bound to
            // the fixed port list; an "any port" form would let a routing
            // mistake exfiltrate anywhere.
            let bundleRequired = [
                "pass out quick inet proto tcp from any to any " +
                    "port { 80, 443, 8000, 8080 } user root keep state (if-bound)",
                "pass out quick inet proto udp from any to any " +
                    "port { 80, 443, 8000, 8080 } user root keep state (if-bound)",
            ]
            let required = [
                // Decision 086: without a tunnel the control plane is the relays.
                "pass out quick inet proto tcp to 179.253.244.3 port 2053 user 501 "
                    + "keep state (if-bound) label \"tono-api-relay\"",
                "to 8.8.8.8 port 443 user root keep state (if-bound)",
                "proto udp",
                "to 8.8.4.4 port 8443 user root keep state (if-bound)",
                "pass out quick inet proto tcp to 119.29.29.29 port 80 user root keep state (if-bound)",
                "pass out quick inet proto tcp to 103.253.207.41 port 55300 user root keep state (if-bound)",
                "pass out quick inet proto udp to 223.5.5.5 port 8000 user root keep state (if-bound)",
                "pass in quick on lo0 all keep state (if-bound)",
                "pass out quick on lo0 all no state",
                "block drop out quick all",
            ]
            let forbidden = [
                // Never a permit without a user clause, and never all ports.
                "pass out quick inet proto tcp user root keep state (if-bound)",
                "pass out quick inet proto tcp from any to any " +
                    "port { 80, 443, 8000, 8080 } keep state (if-bound)",
                // PF rejects `port` that is not attached to a host spec. This
                // shipped once and cost two builds: the ruleset failed to parse,
                // so no session could arm at all. The substring only matches the
                // broken form, since the correct one reads `to any port {`.
                "proto tcp port {",
                "proto udp port {",
                // The bootstrap permit must never be world-usable again.
                "to 1.1.1.1 port 443 keep state (if-bound)",
                "to 8.8.8.8 port 443 keep state (if-bound)",
                "proto tcp to any",
                // An unlabelled rule is a rule pfctl is free to merge away. The
                // exact permits are a strict subset of the reviewed-bundle permit,
                // so without a label the optimizer collapses them and the boundary
                // stops being readable from a counter — measured on a live machine
                // as 58 rendered permits against 13 kernel rules, none of them
                // exact. `keep state (if-bound)` followed by a line break is the
                // shape of a rule that lost its label.
                "keep state (if-bound)\n",
            ]
            let ruleShapesHold = required.allSatisfy(rules.contains)
                && !forbidden.contains(where: rules.contains)
                // The API host's own address (here 1.1.1.1) is never a
                // control permit; 1.1.1.1:443 for root below is a session
                // direct endpoint this state also carries.
                && !rules.contains("to 1.1.1.1 port 443 user { 0, 501 }")
            let bundleShapesHold = bundleRequired.allSatisfy(tunneledRules.contains)
                && !forbidden.contains(where: tunneledRules.contains)
            // #586: the connect's first arm runs before the TUN exists, where
            // this address-free permit is root web-port egress on the physical
            // interface. A tunnel-less state that asks for it must not get it.
            let bundleOffWithoutTunnel = !rules.contains("label \"tono-bundle\"")
            // #608: /core/sync withholds the permit while the Core restarts
            // without its utun, with no state flush, and leaves the full set as
            // the baseline. Against it, an arm that really drops the permit
            // still flushes, and the app's arm restoring it once the tunnel
            // exists withdraws nothing.
            let tunneledPassRules = passRules(in: tunneledRules)
            let bundleFreePassRules = tunneledPassRules.filter { !$0.contains("label \"tono-bundle\"") }
            var withheldRules = ""
            var withholdDisposal: StateDisposal?
            var rollbackRules = ""
            if case let .withhold(narrowed, disposal, rollback) =
                reviewedBundleWithholding(loaded: tunneledRules, baseline: tunneledPassRules) {
                withheldRules = narrowed
                withholdDisposal = disposal
                rollbackRules = rollback
            }
            let withheldOnlyTheBundle: Bool = passRules(in: withheldRules) == bundleFreePassRules
                && tunneledPassRules.count - bundleFreePassRules.count == 2
                && withheldRules.contains("block drop out quick all")
            let withheldWithoutFlush: Bool = withholdDisposal == StateDisposal.keep
            let realRemovalStillFlushes: Bool =
                stateDisposal(replacing: tunneledPassRules, with: bundleFreePassRules) == .full
            let restoreIsWidening: Bool =
                stateDisposal(replacing: tunneledPassRules, with: tunneledPassRules) == .keep
            let unknownBaselineUntouched: Bool =
                reviewedBundleWithholding(loaded: tunneledRules, baseline: nil) == .notLoaded
            // R609-F1: a failed load puts the file back exactly as read, so it
            // matches the baseline and a later call retries; a completed
            // withhold is recognised as done; any other file means the permit
            // may be loaded, and /core/sync must keep the old Core running.
            let rollbackRestoresTheFile: Bool = rollbackRules == tunneledRules
            let completedWithholdIsDone: Bool =
                reviewedBundleWithholding(loaded: withheldRules, baseline: tunneledPassRules) == .notLoaded
            let mismatchKeepsTheCore: Bool =
                reviewedBundleWithholding(loaded: rules, baseline: tunneledPassRules) == .unknown
            let bundleWithheldForCoreSync = withheldOnlyTheBundle && withheldWithoutFlush
                && realRemovalStillFlushes && restoreIsWidening && unknownBaselineUntouched
                && rollbackRestoresTheFile && completedWithholdIsDone && mismatchKeepsTheCore
            // Continuity is TUN-scoped: empty tunnelInterfaces (this `state`)
            // must not keep Sidecar as a side channel; a live utun must. The
            // six interface passes keep no state: macOS creates and destroys
            // awdl0/llw0/bridge100 on demand, and PF must hold no if-bound
            // state entries on them.
            let continuityNeedles = [
                "pass in quick on awdl0 all no state label \"tono-continuity\"",
                "pass out quick on awdl0 all no state label \"tono-continuity\"",
                "pass in quick on llw0 all no state label \"tono-continuity\"",
                "pass out quick on llw0 all no state label \"tono-continuity\"",
                "pass in quick on bridge100 all no state label \"tono-continuity\"",
                "pass out quick on bridge100 all no state label \"tono-continuity\"",
                "to 224.0.0.251 port 5353",
                "to ff02::fb port 5353",
                "to fe80::/10",
            ]
            let continuityOffWithoutTunnel = !continuityNeedles.contains(where: rules.contains)
            // Scoped to the physical interfaces, so a company VPN's DNS on its
            // own utun is not blocked.
            let lanDNSBlock = "block drop out quick on { en0, en7 } inet proto { tcp, udp } to { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 } port { 53, 853 }"
            let lanDNSBlockedFirst: Bool = {
                guard let block = cloudRules.range(of: lanDNSBlock),
                      let lan = cloudRules.range(of: "label \"tono-lan\"") else { return false }
                return block.lowerBound < lan.lowerBound
            }()
            let continuityOnWithTunnel = continuityNeedles.allSatisfy(cloudRules.contains)
                && !cloudRules.split(separator: "\n").contains {
                    $0.contains("label \"tono-continuity\"") && $0.contains("keep state")
                }
            if !continuityOnWithTunnel {
                FileHandle.standardError.write(Data(
                    "self-test: Continuity passes missing or keeping state with a tunnel\n".utf8
                ))
            }
            // IGMP reports and router queries carry the Router Alert option,
            // and PF drops an IPv4 packet with options unless the rule passing
            // it says `allow-opts`. Both IGMP passes must sit ahead of every
            // pass without it that would match the packet first: the
            // Continuity interface passes and `tono-lan`. Link-local multicast
            // and broadcast discovery leave on their own pass, never on a DNS
            // port, and never as a fragment, which PF matches without ports;
            // of the routable multicast groups only SSDP's is passed, and only
            // its port.
            let lanDiscoveryDNSBlock = "block drop out quick inet proto { tcp, udp } to { 224.0.0.0/24, 255.255.255.255 } port { 53, 853 } label \"tono-dns-multicast\""
            let lanDiscoveryFragmentBlock = "block drop out quick inet to { 224.0.0.0/24, 255.255.255.255 } fragment label \"tono-fragment-multicast\""
            let lanDiscoveryPass = "pass out quick inet to { 224.0.0.0/24, 255.255.255.255 } no state label \"tono-multicast\""
            let ssdpPass = "pass out quick inet proto udp to 239.255.255.250 port 1900 no state label \"tono-ssdp\""
            let igmpOut = "pass out quick inet proto igmp to 224.0.0.0/4 allow-opts no state label \"tono-igmp\""
            let igmpIn = "pass in quick inet proto igmp to 224.0.0.0/4 allow-opts no state label \"tono-igmp\""
            let lanDiscoveryNeedles = [
                igmpOut, igmpIn, lanDiscoveryDNSBlock, lanDiscoveryFragmentBlock, lanDiscoveryPass,
                ssdpPass,
            ]
            let lanDiscoveryHolds: Bool = {
                guard lanDiscoveryNeedles.allSatisfy(cloudRules.contains),
                      !lanDiscoveryNeedles.contains(where: rules.contains),
                      !cloudRules.contains("239.255.0.0/16"),
                      let igmpOutAt = cloudRules.range(of: igmpOut),
                      let igmpInAt = cloudRules.range(of: igmpIn),
                      let continuity = cloudRules.range(of: "label \"tono-continuity\""),
                      let lan = cloudRules.range(of: "label \"tono-lan\""),
                      let block = cloudRules.range(of: lanDiscoveryDNSBlock),
                      let fragmentBlock = cloudRules.range(of: lanDiscoveryFragmentBlock),
                      let pass = cloudRules.range(of: lanDiscoveryPass) else { return false }
                let firstOptionlessPass = min(continuity.lowerBound, lan.lowerBound)
                return igmpOutAt.lowerBound < firstOptionlessPass
                    && igmpInAt.lowerBound < firstOptionlessPass
                    && block.lowerBound < pass.lowerBound
                    && fragmentBlock.lowerBound < pass.lowerBound
            }()
            if !lanDiscoveryHolds {
                FileHandle.standardError.write(Data(
                    "self-test: IGMP or LAN discovery multicast is not passed with a tunnel\n".utf8
                ))
            }
            // A stateful pass creates state from a SYN only (`flags S/SA` is
            // the default), so a TCP connection that predates the arm, or
            // whose state a flush removed, matched no rule and was dropped by
            // the final block. The outbound loopback, LAN and link-local
            // passes therefore keep no state.
            let establishedFlowNeedles = [
                "pass out quick on lo0 all no state label \"tono-loopback\"",
                "pass out quick inet to { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 } no state label \"tono-lan\"",
                "pass out quick inet6 to fe80::/10 no state label \"tono-linklocal\"",
                "pass out quick inet6 to { ff00::/8, fc00::/7 } no state label \"tono-linklocal\"",
            ]
            let establishedFlowsSurvive = establishedFlowNeedles.allSatisfy(cloudRules.contains)
                && rules.contains(establishedFlowNeedles[0])
            if !establishedFlowsSurvive {
                FileHandle.standardError.write(Data(
                    "self-test: an outbound loopback, LAN or link-local pass still needs a SYN\n".utf8
                ))
            }
            // PF skips every rule with a port or a TCP flag set when it
            // matches a fragment. The stateful LAN pass had `flags S/SA`, so a
            // TCP fragment fell to the final block; without state the pass
            // would match it by address and carry it past the port 53/853
            // block. TCP fragments to those destinations are dropped first.
            let tcpFragmentBlocks = [
                "block drop out quick inet proto tcp to { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 } fragment label \"tono-lan-fragment\"",
                "block drop out quick inet6 proto tcp to { fe80::/10, fc00::/7, ff00::/8 } fragment label \"tono-lan-fragment\"",
            ]
            let tcpFragmentsStayBlocked: Bool = {
                guard let firstPass = establishedFlowNeedles.dropFirst()
                    .compactMap({ cloudRules.range(of: $0)?.lowerBound }).min()
                else { return false }
                return tcpFragmentBlocks.allSatisfy { block in
                    cloudRules.range(of: block).map { $0.lowerBound < firstPass } ?? false
                } && !tcpFragmentBlocks.contains(where: rules.contains)
            }()
            if !tcpFragmentsStayBlocked {
                FileHandle.standardError.write(Data(
                    "self-test: a TCP fragment can reach a stateless LAN or link-local pass\n".utf8
                ))
            }
            // The supervisor reinstalls saved state before any TUN exists,
            // and only while the Core is running. Boot, launch and status()
            // do not. A saved utun that is not up must render the no-tunnel
            // form: no Continuity, mDNS, LAN,
            // link-local pass and no rule for that utun (DHCP and NDP render in
            // every ruleset). A utun
            // that is up (a helper restart mid-session) is kept. The
            // reinstall needs root and pfctl, so this checks the
            // `restorableState` filter it renders through.
            let bootRestoreRules = renderRules(
                state: restorableState(inactiveState, interfaceExists: { _ in false }),
                allowedUID: 501
            )
            let tunnelOnlyLabels = [
                "tono-continuity", "tono-mdns", "tono-igmp", "tono-lan", "tono-linklocal",
                "tono-multicast", "tono-dns-multicast",
                "tono-fragment-multicast", "tono-ssdp", "tono-tunnel",
            ]
            let bootRestoreHasNoTunnelPass =
                !tunnelOnlyLabels.contains(where: bootRestoreRules.contains)
                && !bootRestoreRules.contains("utun199")
                && restorableState(
                    inactiveState, interfaceExists: { $0 == "utun199" }
                ).tunnelInterfaces == ["utun199"]
            if !bootRestoreHasNoTunnelPass {
                FileHandle.standardError.write(Data(
                    "self-test: boot restore rendered a tunnel-only pass without a tunnel\n".utf8
                ))
            }
            // Whole-string equality, so the class labels belong here too: this is
            // the one assertion that pins the emergency ruleset exactly, and it is
            // what caught the label change before it shipped.
            let emergencyExpected = [
                "# Managed by Tono Kill Switch — do not edit",
                "pass in quick on lo0 all keep state (if-bound) label \"tono-loopback\"",
                "pass out quick on lo0 all no state label \"tono-loopback\"",
                "pass out quick inet proto udp from any port 68 to 255.255.255.255 port 67 keep state (if-bound) label \"tono-dhcp\"",
                "pass in quick inet proto udp from any port 67 to any port 68 no state label \"tono-dhcp\"",
                "pass out quick inet6 proto ipv6-icmp icmp6-type { 133, 134, 135, 136, 137 } no state label \"tono-ndp\"",
                "pass in quick inet6 proto ipv6-icmp icmp6-type { 133, 134, 135, 136, 137 } no state label \"tono-ndp\"",
                "block drop out quick all label \"tono-block\"",
                "",
            ].joined(separator: "\n")
            let cloudRequired = [
                "pass in quick on utun199 all keep state (if-bound)",
                "pass out quick on utun199 all keep state (if-bound)",
                // DHCP leaves only as a limited broadcast, and a reply creates no
                // state that could carry port 68 back out to its sender.
                "from any port 68 to 255.255.255.255 port 67 keep state (if-bound)",
                "from any port 67 to any port 68 no state",
            ]
            let cloudForbidden = [
                "from any port 68 to any port 67",
                "from any port 67 to any port 68 keep state",
                "pass in quick on en",
                "pass out quick on en",
                // Continuity emits mDNS UDP; a VLESS-only session still must
                // not inherit an extra UDP *exit* permit.
                "to 8.8.4.4 port 443",
                // A session that did not ask for it must not inherit the permit.
                "port { 80, 443, 8000, 8080 }",
                // Decision 086: connected, the control plane uses the tunnel;
                // neither the API host's address nor a relay is permitted.
                "to 1.1.1.1 port 443",
                "label \"tono-api-relay\"",
            ]
            let cloudShapesHold = cloudRequired.allSatisfy(cloudRules.contains)
                && !cloudForbidden.contains(where: cloudRules.contains)
            let noStrayPermits = !rules.contains("to any port 443")
                && !inactiveRules.contains("to 1.1.1.1 port 443")
                && !inactiveHosts.contains("api.example.com")
            // Each comparison bound separately: the dictionary/array element
            // types make a single chain expensive for the type checker.
            let inactivePinsMatch: Bool = inactiveState.pinnedHosts == state.pinnedHosts
            let emergencyPinsMatch: Bool = emergencyState.pinnedHosts == state.pinnedHosts
            let derpCacheMatch: Bool =
                emergencyState.cachedDERPEndpoints == state.cachedDERPEndpoints
            let emergencySessionCleared: Bool =
                emergencyState.sessionDirectEndpoints.isEmpty
                && emergencyState.sessionDirectTCPAddresses.isEmpty
            let sessionNotPersisted: Bool = persisted["sessionDirectEndpoints"] == nil
                && persisted["sessionDirectTCPAddresses"] == nil
            var tcpDirectState = KillSwitchState(
                armed: true,
                tailscaleBootstrapEnabled: state.tailscaleBootstrapEnabled,
                apiHosts: state.apiHosts,
                exitHints: state.exitHints,
                tunnelInterfaces: ["utun199"],
                resolvedHosts: state.resolvedHosts,
                pinnedHosts: state.pinnedHosts,
                derpEndpoints: state.derpEndpoints,
                cachedDERPEndpoints: state.cachedDERPEndpoints,
                proxyTargets: state.proxyTargets,
                sessionDirectEndpoints: state.sessionDirectEndpoints,
                reviewedBundleDirectEnabled: true,
                allowLocalNetworkDevices: true
            )
            tcpDirectState.sessionDirectTCPAddresses = directTCPAddresses
            let tcpDirectRules = renderRules(state: tcpDirectState, allowedUID: 501)
            let tcpDirectRendered =
                tcpDirectRules.contains(
                    "pass out quick inet proto tcp to 103.253.207.41 port { 1:52, 54:852, 854:65535 } user root keep state (if-bound) label \"tono-direct\""
                )
                && withdrawnHosts(
                    Set(passRules(in: tcpDirectRules)).subtracting(passRules(in: tunneledRules))
                ) == ["103.253.207.41", "81.69.152.51"]
                && Self.emergencyState(preserving: tcpDirectState).sessionDirectTCPAddresses.isEmpty
                && persistentObject(tcpDirectState, allowedUID: 501)["sessionDirectTCPAddresses"] == nil
            let tcpDirectParse = pfSyntaxAccepts(tcpDirectRules)
            let statesAgree = inactivePinsMatch && emergencyPinsMatch
                && derpCacheMatch && emergencySessionCleared && sessionNotPersisted
                && tcpDirectRendered && (tcpDirectParse ?? true)
            let cacheOnlyMatch: Bool = cacheOnlyResolved["api.example.com"] == ["1.1.1.1"]
            let bootstrapMatch: Bool = bootstrapPins["api.example.com"] == ["1.1.1.1"]
            let pinsAgree = cacheOnlyMatch && bootstrapMatch && rejectedUnrequestedPin
            let hostsAgree = hosts.contains("1.1.1.1 api.example.com")
                && !hosts.contains("localhost")
                && installedHosts.contains(killSwitchHostsEndMarker)
                && removedHosts.isEmpty
            // Reported, not silently folded in: a skip must not read as a pass.
            // The tunneled set holds every line of `rules` plus the bundle permit.
            let armedParse = pfSyntaxAccepts(tunneledRules)
            let bootstrapParse = pfSyntaxAccepts(cloudRules)
            // Decision 086: the tunnel-less set carries the relay permit
            // (`user <uid>`, a form no other rule uses). The "Allow local
            // network devices" off ruleset (with the bundle permit and its
            // local-range block, a superset of the plain off lines) is parsed
            // beside the on one (`cloudRules`), under the same skip rule.
            let relayParse = pfSyntaxAccepts(rules)
            let localNetworkOffParse = pfSyntaxAccepts(localNetworkOffBundleRules)
            let pfParses: Bool
            switch (armedParse, bootstrapParse, relayParse, localNetworkOffParse) {
            case (nil, _, _, _), (_, nil, _, _), (_, _, nil, _), (_, _, _, nil):
                let warning = "warn: PF syntax check skipped (needs root); "
                    + "run `sudo tono-core-helper --self-test` to include it\n"
                FileHandle.standardError.write(Data(warning.utf8))
                pfParses = true
            case let (armed?, bootstrap?, relay?, localNetworkOff?):
                pfParses = armed && bootstrap && relay && localNetworkOff
            }
            // R609-F2: a command past its deadline is killed and fails. It
            // must never hold the helper's request thread, nor read as done.
            let deadlineStarted = Date()
            let overranFailed: Bool
            do {
                _ = try run("/bin/sleep", ["6.0417"], deadline: 0.5)
                overranFailed = false
            } catch {
                overranFailed = true
            }
            let deadlineElapsed = Date().timeIntervalSince(deadlineStarted)
            let overranChildGone =
                (try? run("/usr/bin/pgrep", ["-f", "^/bin/sleep 6.0417$"]))?.status == 1
            let commandDeadlineHolds = overranFailed && deadlineElapsed < 4 && overranChildGone
            if !commandDeadlineHolds {
                let failure = "self-test: command-deadline failed (threw \(overranFailed), "
                    + "\(deadlineElapsed) s, child gone \(overranChildGone))\n"
                FileHandle.standardError.write(Data(failure.utf8))
            }
            // R643-F1: an unrecorded PF enable token survives a hold whose
            // listing gives no answer. Only a full listing proves it gone;
            // a `DIOCGETSTARTERS` warning (exit 0) or a denied open (exit 1)
            // must throw instead of reading as "not listed", or the hold
            // clears the only handle to a reference that may still be held.
            let pendingToken = PFEnableReference(token: "2222222222222222222", boot: "test-boot")
            let listedRow = "4242     pfctl                        2222222222222222222      0 days 00:00:40\n"
            let tokensHeader = "TOKENS:\n"
                + "PID      Process Name                 TOKEN                    TIMESTAMP\n"
            func heldWithStagedListing(status: Int32, output: String) throws -> Bool {
                try unrecordedPFEnableReferenceHeld(
                    pendingToken,
                    deadline: 5,
                    listReferences: { _ in .init(status: status, output: Data(output.utf8)) }
                )
            }
            let listedWhenPresent = (try? heldWithStagedListing(
                status: 0, output: tokensHeader + listedRow
            )) == true
            let clearedWhenAbsent = (try? heldWithStagedListing(
                status: 0, output: "No pf starter references held\n"
            )) == false
            let warningThrows = (try? heldWithStagedListing(
                status: 0, output: "pfctl: DIOCGETSTARTERS: Operation not permitted\n"
            )) == nil
            let deniedThrows = (try? heldWithStagedListing(
                status: 1, output: "pfctl: /dev/pf: Permission denied\n"
            )) == nil
            let unansweredListingKeepsUnrecordedToken =
                listedWhenPresent && clearedWhenAbsent && warningThrows && deniedThrows
            if !unansweredListingKeepsUnrecordedToken {
                let failure = "self-test: unanswered PF listing did not keep the unrecorded token\n"
                FileHandle.standardError.write(Data(failure.utf8))
            }
            let sampleMain = """
            scrub-anchor "com.apple/*"
            anchor "com.apple/*"
            load anchor "com.apple" from "/etc/pf.anchors/com.apple"

            """
            let diskHook = try hookedMainConfiguration(sampleMain)
            let anchorLine = "anchor \"\(killSwitchAnchor)\"\n"
            let loadLine = "load anchor \"\(killSwitchAnchor)\" from \"\(killSwitchPFPath)\""
            let oldHook = diskHook.replacingOccurrences(
                of: anchorLine,
                with: anchorLine + loadLine + "\n"
            )
            let migrated = try hookedMainConfiguration(oldHook)
            let kernel = try kernelMainConfiguration(disk: oldHook, childPath: killSwitchPFPath)
            let bootAnchorHolds = !mainConfigurationLoadsKillSwitchRules(diskHook)
                && !mainConfigurationLoadsKillSwitchRules(migrated)
                && mainConfigurationLoadsKillSwitchRules(oldHook)
                && kernel.contains(loadLine)
                && kernel.components(separatedBy: loadLine).count == 2
                && (try? kernelMainConfiguration(disk: diskHook, childPath: "relative")) == nil
            let watchdogReleases = !watchdogShouldRestoreNetwork(
                consecutiveCoreDownChecks: coreDownRestoreThreshold - 1
            ) && watchdogShouldRestoreNetwork(
                consecutiveCoreDownChecks: coreDownRestoreThreshold
            )
            // MAC-ORPHAN-BOOTSTRAP-PF: a bootstrap-only block (empty
            // tunnelInterfaces) outlives the app only when the recorded
            // owner stayed dead past the threshold. A committed session, a
            // helper that restarted mid-session (no owner), and a live
            // owner are all untouched however long the loop runs.
            let orphanedBootstrapUntouched = SocketServer.orphanedBootstrapAction(
                stateFilePresent: true, bootstrapOnly: false, ownerRecorded: true,
                ownerAlive: false, consecutiveChecks: 99
            ) == .reset
                && SocketServer.orphanedBootstrapAction(
                    stateFilePresent: true, bootstrapOnly: true, ownerRecorded: false,
                    ownerAlive: false, consecutiveChecks: 99
                ) == .reset
                && SocketServer.orphanedBootstrapAction(
                    stateFilePresent: true, bootstrapOnly: true, ownerRecorded: true,
                    ownerAlive: true, consecutiveChecks: 99
                ) == .reset
                && SocketServer.orphanedBootstrapAction(
                    stateFilePresent: false, bootstrapOnly: true, ownerRecorded: true,
                    ownerAlive: false, consecutiveChecks: 99
                ) == .reset
            let orphanedBootstrapReleases = SocketServer.orphanedBootstrapAction(
                stateFilePresent: true, bootstrapOnly: true, ownerRecorded: true,
                ownerAlive: false,
                consecutiveChecks: SocketServer.orphanedBootstrapReleaseThreshold - 1
            ) == .count
                && SocketServer.orphanedBootstrapAction(
                    stateFilePresent: true, bootstrapOnly: true, ownerRecorded: true,
                    ownerAlive: false,
                    consecutiveChecks: SocketServer.orphanedBootstrapReleaseThreshold
                ) == .release
            // MAC-ORPHAN-TUNNEL-SESSION (#1269): a committed session whose
            // owner died keeps its tunnel while the exit answers. With an
            // uplink present and the exit unreachable for the whole
            // threshold, nobody is left to lift the block, so it releases.
            // A live owner, no recorded owner, no uplink and a probe that
            // has not answered never count toward that.
            func orphanedTunnel(
                committed: Bool = true, ownerRecorded: Bool = true, ownerAlive: Bool = false,
                uplinkPresent: Bool = true, exitReachable: Bool? = false, failures: Int
            ) -> OrphanedTunnelAction {
                SocketServer.orphanedTunnelAction(
                    stateFilePresent: true, committed: committed, ownerRecorded: ownerRecorded,
                    ownerAlive: ownerAlive, uplinkPresent: uplinkPresent,
                    exitReachable: exitReachable, consecutiveFailures: failures
                )
            }
            let threshold = SocketServer.orphanedTunnelReleaseThreshold
            let orphanedTunnelReleases = orphanedTunnel(failures: threshold - 1) == .count
                && orphanedTunnel(failures: threshold) == .release
                && orphanedTunnel(exitReachable: true, failures: threshold) == .reset
                && orphanedTunnel(exitReachable: nil, failures: threshold) == .wait
                && orphanedTunnel(ownerAlive: true, failures: threshold) == .reset
                && orphanedTunnel(ownerRecorded: false, failures: threshold) == .reset
                && orphanedTunnel(uplinkPresent: false, failures: threshold) == .reset
                && orphanedTunnel(committed: false, failures: threshold) == .reset
                && [(200, ExitDelayVerdict.reachable), (503, .unreachable), (504, .unreachable), (401, .unknown)]
                    .allSatisfy { status, verdict in
                        UpdateRuntime.exitDelayVerdict(
                            data: Data(#"{"delay":120}"#.utf8),
                            response: HTTPURLResponse(
                                url: URL(fileURLWithPath: "/"), statusCode: status, httpVersion: nil, headerFields: nil
                            ),
                            error: nil
                        ) == verdict
                    }
                && UpdateRuntime.exitDelayVerdict(data: nil, response: nil, error: URLError(.cannotConnectToHost)) == .unknown
            if !orphanedTunnelReleases {
                FileHandle.standardError.write(Data(
                    "self-test: a committed session whose owner died is not released when its exit stays unreachable\n".utf8
                ))
            }
            // MAC-ORPHAN-OWNER-RELAUNCH: an owner that died with protection
            // still held is brought back at once, again after the spacing,
            // and then no more. A live or unknown owner, no protection, a
            // sleeping Mac and a pending native update never relaunch.
            func relaunch(
                protectionPresent: Bool = true, ownerRecorded: Bool = true, ownerAlive: Bool = false,
                awake: Bool = true, updatePending: Bool = false, attempts: Int = 0, checksSinceLastAttempt: Int = 0
            ) -> Bool {
                SocketServer.orphanedOwnerRelaunchDue(
                    protectionPresent: protectionPresent, ownerRecorded: ownerRecorded, ownerAlive: ownerAlive,
                    awake: awake, updatePending: updatePending, attempts: attempts,
                    checksSinceLastAttempt: checksSinceLastAttempt
                )
            }
            let spacing = SocketServer.orphanedOwnerRelaunchSpacing
            let orphanedOwnerRelaunches = relaunch()
                && !relaunch(attempts: 1, checksSinceLastAttempt: spacing - 1)
                && relaunch(attempts: 1, checksSinceLastAttempt: spacing)
                && !relaunch(attempts: SocketServer.orphanedOwnerRelaunchLimit, checksSinceLastAttempt: 99)
                && !relaunch(ownerAlive: true)
                && !relaunch(ownerRecorded: false)
                && !relaunch(protectionPresent: false)
                && !relaunch(awake: false)
                && !relaunch(updatePending: true)
            if !orphanedOwnerRelaunches {
                FileHandle.standardError.write(Data(
                    "self-test: an owner that died with protection held is not relaunched exactly twice\n".utf8
                ))
            }
            return ruleShapesHold
                && bundleShapesHold
                && bundleOffWithoutTunnel
                && bundleWithheldForCoreSync
                && continuityOffWithoutTunnel
                && continuityOnWithTunnel
                && lanDiscoveryHolds
                && establishedFlowsSurvive
                && tcpFragmentsStayBlocked
                && bootRestoreHasNoTunnelPass
                && lanDNSBlockedFirst
                && localNetworkOnMatchesMain
                && localNetworkOffKeepsOnlyMDNS
                && emergencyRules == emergencyExpected
                && cloudShapesHold
                && pfParses
                && noStrayPermits
                && statesAgree
                && pinsAgree
                && hostsAgree
                && rejectedPrivateTarget
                && acceptedUDPProxyTarget
                && rejectedQuicProxyTarget
                && commandDeadlineHolds
                && unansweredListingKeepsUnrecordedToken
                && bootAnchorHolds
                && watchdogReleases
                && orphanedBootstrapUntouched
                && orphanedBootstrapReleases
                && orphanedTunnelReleases
                && orphanedOwnerRelaunches
                && failureRecoveryReleasesNetwork(strictKillSwitchEnabled: false)
                && !failureRecoveryReleasesNetwork(strictKillSwitchEnabled: true)
                && shouldReinstallKillSwitch(coreRunning: true)
                && !shouldReinstallKillSwitch(coreRunning: false)
                && !shouldReleaseLeftoverAtLaunch(coreRunning: true, stateFilePresent: true)
                && shouldReleaseLeftoverAtLaunch(coreRunning: false, stateFilePresent: true)
                && !shouldReleaseLeftoverAtLaunch(coreRunning: false, stateFilePresent: false)
                && !SocketServer.shouldRestoreSavedDNSAtLaunch(coreRunning: true, snapshotPresent: true)
                && SocketServer.shouldRestoreSavedDNSAtLaunch(coreRunning: false, snapshotPresent: true)
                && !SocketServer.shouldRestoreSavedDNSAtLaunch(coreRunning: false, snapshotPresent: false)
        } catch {
            return false
        }
    }

    /// The old general intent may be gone when an automatic release dies.
    /// A fresh reader must resume only the persisted selective disposition.
    static func runInterruptedSelectiveReleaseSelfTest() -> Bool {
        struct Interrupted: Error {}
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-selective-recovery-\(UUID().uuidString)")
        let record = directory.appendingPathComponent("intent").path
        var generalIntentPresent = true
        var applied = false
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
            defer { try? FileManager.default.removeItem(at: directory) }
            do {
                try releaseWithAIHold(
                    preserveAIHold: true,
                    recordDisposition: { try saveSelectiveRecoveryDisposition($0, path: record) },
                    release: {
                        generalIntentPresent = false
                        throw Interrupted()
                    },
                    applySelectiveLayer: { applied = true },
                    removeSelectiveLayer: { true }
                )
                return false
            } catch is Interrupted {}
            guard !generalIntentPresent, !applied,
                  try selectiveRecoveryDisposition(path: record) == true else { return false }
            reconcileSelectiveRecovery(
                generalIntentPresent: generalIntentPresent,
                disposition: try selectiveRecoveryDisposition(path: record),
                applySelectiveLayer: { applied = true }
            )
            guard applied else { return false }
            try releaseWithAIHold(
                preserveAIHold: false,
                recordDisposition: { try saveSelectiveRecoveryDisposition($0, path: record) },
                release: {}, applySelectiveLayer: { return }, removeSelectiveLayer: { true },
                completeRemoval: { try saveSelectiveRemovalCompleted(path: record) }
            )
            applied = false
            reconcileSelectiveRecovery(
                generalIntentPresent: false,
                disposition: try selectiveRecoveryDisposition(path: record),
                applySelectiveLayer: { applied = true }
            )
            return !applied
        } catch { return false }
    }

    /// An explicit Restore that died after releasing broad intent left AI
    /// routes and resolver files in place across launches (#1169). A fresh
    /// reader finishes only a pending removal; a completed tombstone removes
    /// nothing later.
    static func runInterruptedExplicitRemovalSelfTest() -> Bool {
        struct Interrupted: Error {}
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-selective-removal-\(UUID().uuidString)")
        let record = directory.appendingPathComponent("intent").path
        var removals = 0
        func resume() {
            reconcileSelectiveRecovery(
                generalIntentPresent: false,
                disposition: try? selectiveRecoveryDisposition(path: record),
                removalPending: selectiveRemovalPending(path: record),
                applySelectiveLayer: {},
                removeSelectiveLayer: { removals += 1; return true },
                completeRemoval: { try saveSelectiveRemovalCompleted(path: record) }
            )
        }
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
            defer { try? FileManager.default.removeItem(at: directory) }
            do {
                try releaseWithAIHold(
                    preserveAIHold: false,
                    recordDisposition: { try saveSelectiveRecoveryDisposition($0, path: record) },
                    clearDisposition: { try clearSelectiveRecoveryDisposition(path: record) },
                    release: { throw Interrupted() },
                    applySelectiveLayer: {},
                    removeSelectiveLayer: { removals += 1; return true },
                    completeRemoval: { try saveSelectiveRemovalCompleted(path: record) }
                )
                return false
            } catch is Interrupted {}
            guard removals == 0, selectiveRemovalPending(path: record) else { return false }
            resume()
            guard removals == 1, !selectiveRemovalPending(path: record),
                  try selectiveRecoveryDisposition(path: record) == false else { return false }
            resume()
            return removals == 1
        } catch { return false }
    }

    /// A cleanup that fails (a resolver it could not restore) keeps the
    /// removal pending instead of writing "released", so a later pass retries.
    static func runFailedSelectiveRemovalRetrySelfTest() -> Bool {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-selective-retry-\(UUID().uuidString)")
        let record = directory.appendingPathComponent("intent").path
        var removals = 0
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
            defer { try? FileManager.default.removeItem(at: directory) }
            let settled = try releaseWithAIHold(
                preserveAIHold: false,
                recordDisposition: { try saveSelectiveRecoveryDisposition($0, path: record) },
                clearDisposition: { try clearSelectiveRecoveryDisposition(path: record) },
                release: {},
                applySelectiveLayer: {},
                removeSelectiveLayer: { removals += 1; return false },
                completeRemoval: { try saveSelectiveRemovalCompleted(path: record) }
            )
            guard !settled, removals == 1, selectiveRemovalPending(path: record) else { return false }
            let retried = reconcileSelectiveRecovery(
                generalIntentPresent: false,
                disposition: try selectiveRecoveryDisposition(path: record),
                removalPending: selectiveRemovalPending(path: record),
                applySelectiveLayer: {},
                removeSelectiveLayer: { removals += 1; return true },
                completeRemoval: { try saveSelectiveRemovalCompleted(path: record) }
            )
            return retried && removals == 2 && !selectiveRemovalPending(path: record)
        } catch { return false }
    }

    /// A failed arm or sleep barrier must not flush a ruleset pfctl never
    /// replaced. Only a load that was accepted, or that never answered, may
    /// have committed.
    static func runFailedCommitReleaseSelfTest() -> Bool {
        !failedCommitReleasesInstalledBlock(load: .notIssued, strictKillSwitchEnabled: false)
            && !failedCommitReleasesInstalledBlock(load: .rejected, strictKillSwitchEnabled: false)
            && failedCommitReleasesInstalledBlock(
                load: .acceptedOrUnknown,
                strictKillSwitchEnabled: false
            )
            && !failedCommitReleasesInstalledBlock(
                load: .acceptedOrUnknown,
                strictKillSwitchEnabled: true
            )
    }

    /// A29: how a failed arm is settled, with every effect injected, so this
    /// runs without root and touches no live anchor, state or Core.
    /// - A re-arm of the live session never releases, however often it fails
    ///   and whether or not a baseline survived the previous failure (the
    ///   nil-baseline retry used to be read as a first arm and released).
    /// - An unreadable saved state counts as a live session.
    /// - A failed on→off tightening installs the block-all; when that cannot
    ///   be installed the caller must stop the Core. Neither releases.
    /// - The core-down watchdog never releases during that protected fault.
    /// - The first arm of a new session keeps today's release.
    static func runLiveSessionReArmKeepsBlockSelfTest() -> Bool {
        struct InstallFailed: Error {}
        func state(tunnels: [String], allow: Bool = false) -> KillSwitchState {
            KillSwitchState(
                armed: true, tailscaleBootstrapEnabled: false,
                apiHosts: [], exitHints: [], tunnelInterfaces: tunnels,
                resolvedHosts: [:], pinnedHosts: [:], derpEndpoints: [],
                cachedDERPEndpoints: [], proxyTargets: [], sessionDirectEndpoints: [],
                reviewedBundleDirectEnabled: false, allowLocalNetworkDevices: allow
            )
        }
        let liveOff = state(tunnels: ["utun199"])
        let liveOn = state(tunnels: ["utun199"], allow: true)
        let bootstrap = state(tunnels: [])
        var released = 0
        func settle(
            _ load: KernelLoadOutcome, live: Bool, tightening: Bool,
            install: () throws -> Void = {}
        ) -> FailedArmOutcome {
            settleFailedArm(
                load: load, liveSessionReArm: live, tighteningUnconfirmed: tightening,
                release: { released += 1 }, installStricterBlock: install
            )
        }

        // Session identity comes from the saved state alone.
        let identity = isLiveSessionReArm(previous: liveOn, previousUnreadable: false, next: liveOff)
            && isLiveSessionReArm(previous: nil, previousUnreadable: true, next: liveOff)
            && !isLiveSessionReArm(previous: bootstrap, previousUnreadable: false, next: liveOff)
            && !isLiveSessionReArm(previous: nil, previousUnreadable: false, next: liveOff)
            && !isLiveSessionReArm(previous: liveOff, previousUnreadable: false, next: state(tunnels: ["utun200"]))

        // Consecutive failures of the same session's re-arm (off → off, so no
        // tightening): the first leaves no baseline, the second used to be
        // classified as a first arm. Both keep the block.
        let consecutive = settle(.acceptedOrUnknown, live: true, tightening: false) == .kept
            && settle(.acceptedOrUnknown, live: true, tightening: false) == .kept
            && settle(.rejected, live: true, tightening: false) == .kept
            && settle(.notIssued, live: true, tightening: false) == .kept

        // On → off tightening.
        let tighteningDetected = localNetworkTighteningUnconfirmed(next: liveOff, lastCommitted: true)
            && localNetworkTighteningUnconfirmed(next: liveOff, lastCommitted: nil)
            && !localNetworkTighteningUnconfirmed(next: liveOff, lastCommitted: false)
            && !localNetworkTighteningUnconfirmed(next: liveOn, lastCommitted: true)
            && !localNetworkTighteningUnconfirmed(next: bootstrap, lastCommitted: true)
        var stricterInstalled = 0
        let postLoadFault = settle(.acceptedOrUnknown, live: true, tightening: true, install: {
            stricterInstalled += 1
        })
        let rejectedLoadFault = settle(.rejected, live: true, tightening: true, install: {
            stricterInstalled += 1
        })
        let unstoppableFault = settle(.acceptedOrUnknown, live: true, tightening: true, install: {
            throw InstallFailed()
        })
        let fault = postLoadFault == .faultStricterBlock
            && rejectedLoadFault == .faultStricterBlock
            && stricterInstalled == 2
            && unstoppableFault == .faultStopCore
        let watchdogHolds = !watchdogShouldRestoreNetwork(consecutiveCoreDownChecks: 99, localNetworkFault: true)
            && watchdogShouldRestoreNetwork(consecutiveCoreDownChecks: 99, localNetworkFault: false)
        let nothingReleasedYet = released == 0

        // The first arm of a new session: today's policy.
        let newSession = settle(.acceptedOrUnknown, live: false, tightening: false) == .released
            && released == 1
            && settle(.rejected, live: false, tightening: false) == .kept
            && released == 1

        // The protected fault persists beside the saved state: a simulated
        // helper restart in the same boot keeps it and skips the startup
        // release; a disarm (the user's Disconnect) clears it; a fault from
        // another boot is dropped (that boot follows the existing launch
        // policy); an unreadable marker holds.
        let markerDirectory = FileManager.default.temporaryDirectory
            .appendingPathComponent("tono-a29-fault-\(UUID().uuidString)")
        try? FileManager.default.createDirectory(at: markerDirectory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: markerDirectory) }
        let marker = markerDirectory.appendingPathComponent("protected-fault").path
        let plainWrite: (String, Data) throws -> Void = { try $1.write(to: URL(fileURLWithPath: $0)) }
        let plainRead: (String) throws -> Data = { try Data(contentsOf: URL(fileURLWithPath: $0)) }
        let persisted: Bool = {
            guard (try? recordProtectedFault(path: marker, bootSession: { "boot-A" }, write: plainWrite)) != nil
            else { return false }
            let survivesRestart = persistedProtectedFaultHolds(
                path: marker, bootSession: { "boot-A" }, read: plainRead
            )
            let startupKeepsBlock = !startupReleasesLeftoverBlock(
                coreRunning: false, stateFilePresent: true, protectedFault: survivesRestart
            )
            let startupReleasesOtherwise = startupReleasesLeftoverBlock(
                coreRunning: false, stateFilePresent: true, protectedFault: false
            )
            clearProtectedFault(path: marker)
            let disconnectClears = !persistedProtectedFaultHolds(
                path: marker, bootSession: { "boot-A" }, read: plainRead
            )
            _ = try? recordProtectedFault(path: marker, bootSession: { "boot-A" }, write: plainWrite)
            let otherBootDropped = !persistedProtectedFaultHolds(
                path: marker, bootSession: { "boot-B" }, read: plainRead
            ) && !FileManager.default.fileExists(atPath: marker)
            _ = try? recordProtectedFault(path: marker, bootSession: { "boot-A" }, write: plainWrite)
            let unreadableHolds = persistedProtectedFaultHolds(
                path: marker, bootSession: { "boot-A" }, read: { _ in throw InstallFailed() }
            )
            return survivesRestart && startupKeepsBlock && startupReleasesOtherwise
                && disconnectClears && otherBootDropped && unreadableHolds
        }()

        let passed = identity && consecutive && tighteningDetected && fault
            && watchdogHolds && nothingReleasedYet && newSession && persisted
        if !passed {
            FileHandle.standardError.write(Data(
                ("self-test: failed-arm settlement (identity \(identity), consecutive \(consecutive), "
                    + "tightening \(tighteningDetected), fault \(fault), watchdog \(watchdogHolds), "
                    + "unreleased \(nothingReleasedYet), new session \(newSession), "
                    + "persisted \(persisted))\n").utf8
            ))
        }
        return passed
    }

    /// A29 review (f7c83f65) major 1: a bootstrap restriction (no tunnel),
    /// which an automatic preserve teardown issues, does not end the
    /// protected fault; only a tunnel commit or a disarm does.
    static func runPreserveTeardownKeepsProtectedFaultSelfTest() -> Bool {
        func state(tunnels: [String]) -> KillSwitchState {
            KillSwitchState(
                armed: true, tailscaleBootstrapEnabled: false,
                apiHosts: [], exitHints: [], tunnelInterfaces: tunnels,
                resolvedHosts: [:], pinnedHosts: [:], derpEndpoints: [],
                cachedDERPEndpoints: [], proxyTargets: [], sessionDirectEndpoints: [],
                reviewedBundleDirectEnabled: false, allowLocalNetworkDevices: false
            )
        }
        let passed = !commitEndsProtectedFault(state(tunnels: []))
            && commitEndsProtectedFault(state(tunnels: ["utun199"]))
        if !passed {
            FileHandle.standardError.write(Data(
                "self-test: a bootstrap restriction ended the protected fault\n".utf8
            ))
        }
        return passed
    }

    /// A29 review (2dd4e3d3) F1: while a protected fault is held, a failed
    /// arm never releases, whatever its tunnel. Drives `failedArm`, the path
    /// `arm` takes after its commit threw, with the release, stricter block
    /// and persistence injected: a bootstrap restriction (not a live re-arm)
    /// whose load PF accepted and whose enable/flush/verification then
    /// failed keeps the block and the intent; so does a new tunnel's first
    /// arm (stricter block). Without a fault, the same bootstrap failure
    /// still takes the ordinary release.
    static func runHeldFaultFailedArmKeepsBlockSelfTest() -> Bool {
        struct VerificationFailed: Error {}
        var released = 0
        var stricter = 0
        var persisted = 0
        func fail(
            live: Bool, tightening: Bool, faultHeld: inout Bool
        ) -> (error: Error, bumpsGeneration: Bool) {
            failedArm(
                error: VerificationFailed(),
                load: .acceptedOrUnknown,
                liveSessionReArm: live,
                tighteningUnconfirmed: tightening,
                faultHeld: &faultHeld,
                release: { released += 1 },
                installStricterBlock: { stricter += 1 },
                persist: { persisted += 1; return nil }
            )
        }
        // Held fault → bootstrap arm (no tunnel, so neither live nor a
        // tightening) → post-load failure.
        var held = true
        let bootstrap = fail(live: false, tightening: false, faultHeld: &held)
        let bootstrapKept = released == 0 && held
            && (bootstrap.error as? HelperFailure)?.code == liveReArmFailedCode
        // Held fault → a new tunnel's first arm (off, not live) fails.
        let newTunnel = fail(live: false, tightening: true, faultHeld: &held)
        let newTunnelKept = released == 0 && held && stricter == 1
            && (newTunnel.error as? HelperFailure)?.code == localNetworkFaultCode
        // No fault: the ordinary first-arm release is unchanged.
        var noFault = false
        _ = fail(live: false, tightening: false, faultHeld: &noFault)
        let ordinaryReleases = released == 1 && !noFault
        let passed = bootstrapKept && newTunnelKept && ordinaryReleases && persisted == 2
        if !passed {
            FileHandle.standardError.write(Data(
                ("self-test: a failed arm released while the protected fault was held (bootstrap \(bootstrapKept), "
                    + "new tunnel \(newTunnelKept), ordinary \(ordinaryReleases), persisted \(persisted))\n").utf8
            ))
        }
        return passed
    }

    /// A29 review (f7c83f65) major 2: a live re-arm that kept the block is a
    /// protected fault like the stricter block and the stopped Core, so it
    /// is latched and persisted; a persist failure is reported, not dropped.
    static func runGenericLiveReArmFaultPersistsSelfTest() -> Bool {
        struct WriteFailed: Error {}
        var recorded = 0
        let latched = latchesProtectedFault(.kept, liveSessionReArm: true)
            && latchesProtectedFault(.faultStricterBlock, liveSessionReArm: true)
            && latchesProtectedFault(.faultStopCore, liveSessionReArm: true)
            && !latchesProtectedFault(.kept, liveSessionReArm: false)
            && !latchesProtectedFault(.released, liveSessionReArm: false)
        let persisted = persistProtectedFault(record: { recorded += 1 }) == nil && recorded == 1
        let failureReported = persistProtectedFault(record: { throw WriteFailed() }) != nil
        let passed = latched && persisted && failureReported
        if !passed {
            FileHandle.standardError.write(Data(
                "self-test: a kept live re-arm is not latched and persisted as a protected fault\n".utf8
            ))
        }
        return passed
    }

    /// A29 review (f7c83f65) major 3: while the protected fault holds, a
    /// sleep or wake barrier that failed after its load keeps the block; the
    /// non-strict release is unchanged otherwise.
    static func runPowerTransitionKeepsProtectedFaultSelfTest() -> Bool {
        let passed = !powerTransitionFailureReleases(load: .acceptedOrUnknown, protectedFault: true)
            && powerTransitionFailureReleases(load: .acceptedOrUnknown, protectedFault: false)
            && !powerTransitionFailureReleases(load: .rejected, protectedFault: false)
        if !passed {
            FileHandle.standardError.write(Data(
                "self-test: a failed power barrier released the protected fault's block\n".utf8
            ))
        }
        return passed
    }

    static func runFailedBarrierSelectiveReleaseSelfTest() -> Bool {
        var intentPresent = true
        var events: [String] = []
        releaseInstalledBlock(
            recordDisposition: { _ in },
            release: {
                events.append("release")
                intentPresent = false
            },
            applySelectiveLayer: {
                events.append(intentPresent ? "applied-before-release" : "apply-ai-hold")
            },
            strictIntentActive: false
        )
        var strictEvents: [String] = []
        releaseInstalledBlock(
            recordDisposition: { _ in strictEvents.append("record") },
            release: { strictEvents.append("release") },
            applySelectiveLayer: { strictEvents.append("apply") },
            strictIntentActive: true
        )
        return events == ["release", "apply-ai-hold"] && strictEvents.isEmpty
    }

    static func runFailedBarrierUnreleasedSelfTest() -> Bool {
        struct ReleaseFailed: Error {}
        var applied = false
        releaseInstalledBlock(
            recordDisposition: { _ in },
            release: { throw ReleaseFailed() },
            applySelectiveLayer: { applied = true },
            strictIntentActive: false
        )
        return !applied
    }

    /// `/killswitch/health` disconnects the app without a release when `live`
    /// is false. An unread sample and a down-read that the next read does not
    /// confirm must not become that false.
    static func runUnprovenHealthSelfTest() -> Bool {
        struct Unreadable: Error {}
        var confirmed = false
        guard agreedFiltering(first: .success(true), confirmDown: {
            confirmed = true
            return false
        }) == true, !confirmed else { return false }
        guard agreedFiltering(first: .success(false), confirmDown: { false }) == false else {
            return false
        }
        guard agreedFiltering(first: .success(false), confirmDown: { true }) == true else {
            return false
        }
        guard agreedFiltering(first: .failure(Unreadable()), confirmDown: { false }) == nil else {
            return false
        }
        return agreedFiltering(first: .success(false), confirmDown: { throw Unreadable() }) == nil
    }

    /// H1-F5, decision 086 (owner's Option A). Armed without a tunnel, the
    /// control-plane permit is exactly the compiled relay endpoints, TCP, for
    /// the interactive user: no Cloudflare address (bundled, learned or
    /// resolved), no root. Connected, there is none. Moving off a ruleset that
    /// still permitted the API's Cloudflare addresses kills their states; the
    /// tunnel arm spares only a relay address the Core still dials as its exit.
    static func runControlRelayPermitSelfTest() -> Bool {
        var failures: [String] = []
        func check(_ name: String, _ ok: Bool) {
            if !ok { failures.append(name) }
        }
        let cloudflare = ["104.20.26.170", "172.66.162.98"]
        func state(tunnel: Bool, exit: String = "203.0.113.7") -> KillSwitchState {
            KillSwitchState(
                armed: true, tailscaleBootstrapEnabled: false,
                apiHosts: ["api.afk.ccwu.cc"], exitHints: [],
                tunnelInterfaces: tunnel ? ["utun199"] : [],
                // Bundled pins plus a learned one: none may be permitted.
                resolvedHosts: ["api.afk.ccwu.cc": cloudflare + ["104.20.27.170"]],
                pinnedHosts: ["api.afk.ccwu.cc": cloudflare],
                derpEndpoints: [], cachedDERPEndpoints: [],
                proxyTargets: [.init(host: exit, transport: "tcp", port: 443, addresses: [exit])],
                sessionDirectEndpoints: [], reviewedBundleDirectEnabled: false,
                allowLocalNetworkDevices: false
            )
        }
        let bootstrap = renderRules(state: state(tunnel: false), allowedUID: 501, physicalInterfaces: ["en0"])
        let relayRules = bootstrap.split(separator: "\n").filter { $0.contains("tono-api-relay") }
        check("relay-permit-is-exactly-the-compiled-relays", relayRules == [
            "pass out quick inet proto tcp to 179.253.244.3 port 2053 user 501 keep state (if-bound) label \"tono-api-relay\"",
            "pass out quick inet proto tcp to 179.255.154.17 port 2053 user 501 keep state (if-bound) label \"tono-api-relay\"",
        ])
        check("relays-match-the-app-list", ControlPlaneRelays.endpoints.map { "\($0.address):\($0.port)" }
              == ["179.253.244.3:2053", "179.255.154.17:2053"])
        check("no-cloudflare-address-permitted",
              !cloudflare.contains { bootstrap.contains($0) } && !bootstrap.contains("104.20.27.170"))
        check("no-tono-control-for-the-api-host", !bootstrap.contains("tono-control"))
        check("no-root-on-the-relay-permit", !relayRules.contains { $0.contains("user root") || $0.contains("{ 0") })
        check("relay-permit-precedes-block", {
            guard let relay = bootstrap.range(of: "tono-api-relay"),
                  let block = bootstrap.range(of: "block drop out quick all") else { return false }
            return relay.lowerBound < block.lowerBound
        }())
        let connected = renderRules(state: state(tunnel: true), allowedUID: 501, physicalInterfaces: ["en0"])
        check("connected-has-no-api-permit",
              !connected.contains("tono-api-relay") && !cloudflare.contains { connected.contains($0) })
        let noAPIHost = KillSwitchState(
            armed: true, tailscaleBootstrapEnabled: false, apiHosts: [], exitHints: [],
            tunnelInterfaces: [], resolvedHosts: [:], pinnedHosts: [:], derpEndpoints: [],
            cachedDERPEndpoints: [], proxyTargets: [], sessionDirectEndpoints: [],
            reviewedBundleDirectEnabled: false, allowLocalNetworkDevices: false
        )
        check("no-api-host-no-relay-permit", controlRelayPermitEndpoints(state: noAPIHost).isEmpty)

        // The transition from a ruleset that still permitted the API host's
        // Cloudflare addresses (every arm before decision 086) kills them.
        let newPass = passRules(in: bootstrap)
        let legacyPass = newPass
            .filter { !$0.contains("tono-api-relay") }
            .union(cloudflare.map {
                "pass out quick inet proto tcp to \($0) port 443 user { 0, 501 } keep state (if-bound) label \"tono-control\""
            })
        let fromLegacy = sparingSharedRelayHosts(
            stateDisposal(replacing: legacyPass, with: newPass),
            withdrawn: legacyPass.subtracting(newPass), remaining: newPass
        )
        check("legacy-cloudflare-states-killed", fromLegacy == .targeted(cloudflare.sorted()))

        // Tunnel arm: the relay permit goes and its states are killed, unless
        // the Core's exit is that relay node, whose exit states are spared.
        let toTunnel = passRules(in: connected)
        let tunnelDisposal = sparingSharedRelayHosts(
            stateDisposal(replacing: newPass, with: toTunnel),
            withdrawn: newPass.subtracting(toTunnel), remaining: toTunnel
        )
        check("tunnel-arm-kills-relay-states",
              tunnelDisposal == .targeted(["179.253.244.3", "179.255.154.17"]))
        let relayExitBootstrap = passRules(in: renderRules(
            state: state(tunnel: false, exit: "179.253.244.3"), allowedUID: 501, physicalInterfaces: ["en0"]
        ))
        let relayExitConnected = passRules(in: renderRules(
            state: state(tunnel: true, exit: "179.253.244.3"), allowedUID: 501, physicalInterfaces: ["en0"]
        ))
        let relayExitDisposal = sparingSharedRelayHosts(
            stateDisposal(replacing: relayExitBootstrap, with: relayExitConnected),
            withdrawn: relayExitBootstrap.subtracting(relayExitConnected), remaining: relayExitConnected
        )
        check("exit-on-a-relay-node-is-spared", relayExitDisposal == .targeted(["179.255.154.17"]))
        // An exit permit withdrawn from the same address is still killed.
        let exitMoved = sparingSharedRelayHosts(
            .targeted(["179.253.244.3"]),
            withdrawn: ["pass out quick inet proto tcp to 179.253.244.3 port 443 user root keep state (if-bound) label \"tono-exit\""],
            remaining: ["pass out quick inet proto tcp to 179.253.244.3 port 2053 user 501 keep state (if-bound) label \"tono-api-relay\""]
        )
        check("withdrawn-exit-still-killed", exitMoved == .targeted(["179.253.244.3"]))

        if !failures.isEmpty {
            FileHandle.standardError.write(Data(
                "control relay self-test failed: \(failures.joined(separator: ", "))\n".utf8
            ))
        }
        return failures.isEmpty
    }

    /// Wi-Fi switch: with no tunnel (the connect bootstrap, the preserve
    /// teardown, a re-assert, the emergency block) the Mac still has to get a
    /// DHCP lease and resolve neighbors on the new network. The broadcast
    /// DHCP passes and NDP render in a ruleset without a tunnel, ahead of the
    /// final block.
    static func runNoTunnelDHCPNDPSelfTest() -> Bool {
        func state(tunnel: [String]) -> KillSwitchState {
            KillSwitchState(
                armed: true, tailscaleBootstrapEnabled: false, apiHosts: [], exitHints: [],
                tunnelInterfaces: tunnel, resolvedHosts: [:], pinnedHosts: [:], derpEndpoints: [],
                cachedDERPEndpoints: [], proxyTargets: [], sessionDirectEndpoints: [],
                reviewedBundleDirectEnabled: false, allowLocalNetworkDevices: false
            )
        }
        let rules = renderRules(state: state(tunnel: []), allowedUID: 501, physicalInterfaces: ["en0"])
        let lines = rules.split(separator: "\n").map(String.init)
        let required = [
            "pass out quick inet proto udp from any port 68 to 255.255.255.255 port 67 keep state (if-bound) label \"tono-dhcp\"",
            "pass in quick inet proto udp from any port 67 to any port 68 no state label \"tono-dhcp\"",
            "pass out quick inet6 proto ipv6-icmp icmp6-type { 133, 134, 135, 136, 137 } no state label \"tono-ndp\"",
            "pass in quick inet6 proto ipv6-icmp icmp6-type { 133, 134, 135, 136, 137 } no state label \"tono-ndp\"",
        ]
        let block = lines.firstIndex(of: "block drop out quick all label \"tono-block\"")
        // Apple PF keys non-error ICMPv6 state without the type, so a state made
        // by an inbound type 134 could later admit an Echo Request. Without a
        // tunnel both NDP directions are stateless; each has its own pass.
        let ndpLines = lines.filter { $0.contains("label \"tono-ndp\"") }
        let ndpStateless = ndpLines.count == 2
            && ndpLines.allSatisfy { $0.contains(" no state ") && !$0.contains("keep state") }
        // The permit is DHCP and NDP only: nothing on a DNS port may pass
        // without a tunnel, so a lease cannot open a resolver path. Where the
        // physical-interface DNS block renders (a tunnel is up), it still does.
        let dnsPass = #"port (\{ )?([0-9]+, )*(53|853)\b"#
        let noDNSPass = !lines.contains { line in
            line.hasPrefix("pass") && line.range(of: dnsPass, options: .regularExpression) != nil
        }
        let tunneledLines = renderRules(
            state: state(tunnel: ["utun199"]), allowedUID: 501, physicalInterfaces: ["en0"]
        ).split(separator: "\n").map(String.init)
        let dnsBlockKept = tunneledLines.contains {
            $0.hasPrefix("block drop out quick on { en0 } inet proto { tcp, udp }")
                && $0.hasSuffix("port { 53, 853 } label \"tono-lan-dns\"")
        }
        // The stateless NDP pass giving way to the tunneled stateful one (every
        // tunnel arm) withdraws no state, so it must not become a machine flush.
        let ndpSwapKeepsStates = stateDisposal(replacing: Set(ndpLines), with: []) == .keep
        let holds = block != nil && ndpStateless && ndpSwapKeepsStates && noDNSPass && dnsBlockKept && required.allSatisfy { line in
            guard let at = lines.firstIndex(of: line), let block else { return false }
            return at < block
        }
        if !holds {
            FileHandle.standardError.write(Data(
                "self-test: no-tunnel-ruleset-passes-dhcp-and-ndp-before-the-block failed\n".utf8
            ))
        }
        return holds
    }

    static func runNetworkSelfTest() -> Bool {
        guard let endpoints = try? fetchDERPEndpoints() else { return false }
        return endpoints.count >= 2 &&
            endpoints.contains(where: { $0.transport == "tcp" && $0.port == 443 }) &&
            endpoints.contains(where: { $0.transport == "udp" && $0.port == 3478 })
    }
}

extension KillSwitchManager {
    static func runStrictLANLiveSelfTest() -> Bool {
        var state = aiHomeFixtureState(scoped: false, allowLAN: false)
        state.strictBlocking = true
        let rules = renderRules(state: state, allowedUID: 501, physicalInterfaces: ["en0"])
        let passed = rules.contains("label \"tono-lan\"") && rules.contains("100.64.0.0/10")
            && rules.contains("label \"tono-linklocal\"") && rules.contains("label \"tono-ssdp\"")
            && rules.contains("label \"tono-mdns\"") && rules.contains("block drop out quick all")
        print("strict-live-lan: \(passed ? "PASS" : "FAIL")")
        return passed
    }

    static func runStrictLANCoreDeathSelfTest() -> Bool {
        var previous = aiHomeFixtureState(scoped: false, allowLAN: false)
        previous.strictBlocking = true
        var held = emergencyState(preserving: previous)
        held.strictBlocking = true // The persisted root intent is reasserted by installRules.
        let rules = renderRules(state: held, allowedUID: 501, physicalInterfaces: ["en0"])
        let passed = held.tunnelInterfaces.isEmpty && rules.contains("label \"tono-lan\"")
            && rules.contains("label \"tono-linklocal\"") && rules.contains("label \"tono-ssdp\"")
            && rules.contains("block drop out quick all") && !rules.contains("user root")
        print("strict-core-death-lan: \(passed ? "PASS" : "FAIL")")
        return passed
    }

    static func runStrictLANDNSSelfTest() -> Bool {
        var state = emergencyState(preserving: nil)
        state.strictBlocking = true
        let lines = renderRules(state: state, allowedUID: 501, physicalInterfaces: ["en0"]).components(separatedBy: "\n")
        let dns = lines.firstIndex { $0.contains("inet proto { tcp, udp }") && $0.contains("port { 53, 853 }") && $0.contains("tono-lan-dns") }
        let pass = lines.firstIndex { $0.hasPrefix("pass out") && $0.contains("tono-lan\"") }
        let passed = dns != nil && pass != nil && dns! < pass!
            && ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16", "100.64.0.0/10"].allSatisfy { lines[dns!].contains($0) }
            && lines.contains { $0.contains("proto udp") && $0.contains("100.64.0.0/10") && $0.contains("fragment label \"tono-lan-fragment\"") }
        print("strict-lan-dns: \(passed ? "PASS" : "FAIL")")
        return passed
    }
}

extension KillSwitchManager {
    /// A session with every exception the whole-host ruleset can carry, so the
    /// AI Home rendering is seen to drop all of them.
    static func aiHomeFixtureState(scoped: Bool, allowLAN: Bool = true) -> KillSwitchState {
        KillSwitchState(
            armed: true,
            tailscaleBootstrapEnabled: true,
            apiHosts: ["api.example.com"],
            exitHints: [],
            tunnelInterfaces: ["utun199"],
            resolvedHosts: ["api.example.com": ["1.1.1.1"]],
            pinnedHosts: ["api.example.com": ["1.1.1.1"]],
            derpEndpoints: [.init(address: "203.0.113.9", transport: "tcp", port: 443)],
            cachedDERPEndpoints: [],
            proxyTargets: [],
            sessionDirectEndpoints: [.init(address: "223.5.5.5", transport: "tcp", port: 443)],
            reviewedBundleDirectEnabled: true,
            allowLocalNetworkDevices: allowLAN,
            aiHomeScoped: scoped
        )
    }

    static func runAIHomeCoreDeadLANSelfTest() -> Bool {
        let state = KillSwitchState(
            armed: true, tailscaleBootstrapEnabled: false,
            apiHosts: [], exitHints: [], tunnelInterfaces: [],
            resolvedHosts: [:], pinnedHosts: [:], derpEndpoints: [],
            cachedDERPEndpoints: [], proxyTargets: [], sessionDirectEndpoints: [],
            reviewedBundleDirectEnabled: false, allowLocalNetworkDevices: true,
            aiHomeScoped: true
        )
        let rules = renderRules(state: state, allowedUID: 501, physicalInterfaces: ["en0"])
        let passed = rules.contains("label \"tono-ai-home\"")
            && !rules.contains("tono-lan-dns")
            && !rules.contains("tono-lan-fragment")
            && !rules.contains("block drop out quick all")
        print("ai-home-core-dead-ordinary-dns: \(passed ? "PASS" : "FAIL")")
        return passed
    }

    /// Decision 130: AI Home holds the AI prefixes only. Strict intent and
    /// every other mode keep their rulesets.
    static func runAIHomeScopeSelfTests() -> Bool {
        var failures: [String] = []
        func check(_ name: String, _ ok: Bool) { if !ok { failures.append(name) } }
        let scoped = aiHomeFixtureState(scoped: true)
        let whole = aiHomeFixtureState(scoped: false)
        let held = ThreeTierRoutingContract.aiHomeHeldCIDRs
        check("held-cidrs-anthropic", held.contains("160.79.104.0/21"))
        if let graph = try? ThreeTierRoutingContract.graph(home: "Tono-Home-Residential",
                                                          physicalInterface: "en0", fakeRange: "198.18.176.0/20", variant: .aiHome),
           let rules = (graph["route"] as? [String: Any])?["rules"] as? [[String: Any]] {
            let homeCIDRs = Set(rules.filter { $0["outbound"] as? String == "Tono-Home-Residential" }
                .flatMap { $0["ip_cidr"] as? [String] ?? [] })
            check("held-cidrs-equal-graph-home-cidrs", Set(held) == homeCIDRs && held.count == homeCIDRs.count)
        } else {
            check("held-cidrs-graph", false)
        }

        let expected = [
            "# Managed by Tono AI Home — do not edit",
            "pass in quick on lo0 all keep state (if-bound) label \"tono-ai-home-loopback\"",
            "pass out quick on lo0 all no state label \"tono-ai-home-loopback\"",
            "pass in quick on utun199 all keep state (if-bound) label \"tono-ai-home-tunnel\"",
            "pass out quick on utun199 all keep state (if-bound) label \"tono-ai-home-tunnel\"",
            "block drop out quick inet to { 160.79.104.0/21 } label \"tono-ai-home\"",
        ].joined(separator: "\n") + "\n"
        let rendered = renderRules(state: scoped, allowedUID: 501, physicalInterfaces: ["en0"])
        check("ai-home-rules-exact", rendered == expected)
        check("ai-home-no-whole-host-block", !rendered.contains("block drop out quick all") && !rendered.contains(" user "))
        check("ai-home-core-dead-ordinary-dns", runAIHomeCoreDeadLANSelfTest())
        let wholeRules = renderRules(state: whole, allowedUID: 501, physicalInterfaces: ["en0"])
        check("whole-host-unchanged-by-flag", wholeRules.contains("block drop out quick all label \"tono-block\"")
            && !wholeRules.contains("tono-ai-home"))
        var strict = scoped
        strict.strictBlocking = true
        let strictRules = renderRules(state: strict, allowedUID: 501, physicalInterfaces: ["en0"])
        check("strict-overrides-ai-home", strictRules.hasPrefix("# Managed by Tono strict routing")
            && strictRules.contains("block drop out quick all") && !strictRules.contains("tono-ai-home"))

        check("persisted-only-when-on", persistentObject(scoped, allowedUID: 501)["aiHomeScoped"] as? Bool == true
            && persistentObject(whole, allowedUID: 501)["aiHomeScoped"] == nil)
        check("restorable-keeps-scope", restorableState(scoped, interfaceExists: { _ in true }).aiHomeScoped)
        let asleep = powerTransitionState(preserving: scoped)
        let asleepRules = renderRules(state: asleep, allowedUID: 501, physicalInterfaces: ["en0"])
        check("sleep-barrier-keeps-ai-home", asleep.aiHomeScoped && asleep.tunnelInterfaces.isEmpty
            && !asleepRules.contains("block drop out quick all") && asleepRules.contains("tono-ai-home")
            && !asleepRules.contains("utun199"))
        check("sleep-barrier-whole-host-otherwise", !powerTransitionState(preserving: whole).aiHomeScoped
            && renderRules(state: powerTransitionState(preserving: whole), allowedUID: 501, physicalInterfaces: ["en0"])
                .contains("block drop out quick all"))
        check("emergency-is-whole-host", !emergencyState(preserving: scoped).aiHomeScoped)

        // A switch in either direction flushes the states made under the
        // other scope; a re-arm in the same scope keeps them.
        let aiPasses = passRules(in: rendered)
        let wholePasses = passRules(in: wholeRules)
        check("ai-home-to-whole-host-flushes", stateDisposal(replacing: aiPasses, with: wholePasses) == .full)
        check("whole-host-to-ai-home-flushes", stateDisposal(replacing: wholePasses, with: aiPasses) == .full)
        check("ai-home-rearm-keeps", stateDisposal(replacing: aiPasses, with: aiPasses) == .keep)
        // The saved scope widens only after a committed load.
        check("first-ai-home-arm-saves-whole-host", !scopeBeforeCommit(next: scoped, previous: whole).aiHomeScoped
            && !scopeBeforeCommit(next: scoped, previous: nil).aiHomeScoped)
        check("ai-home-rearm-saves-scope", scopeBeforeCommit(next: scoped, previous: scoped).aiHomeScoped)
        check("tightening-saves-whole-host", !scopeBeforeCommit(next: whole, previous: scoped).aiHomeScoped)
        // A failed switch to AI Home whose load may have committed takes the
        // stricter block; one that never loaded keeps the whole-host rules.
        check("widening-loaded-is-tightening", aiHomeWideningMayBeLoaded(next: scoped, previous: whole, load: .acceptedOrUnknown, strictIntentActive: false)
            && aiHomeWideningMayBeLoaded(next: scoped, previous: nil, load: .acceptedOrUnknown, strictIntentActive: false)
            && !aiHomeWideningMayBeLoaded(next: scoped, previous: whole, load: .acceptedOrUnknown, strictIntentActive: true))
        check("widening-unloaded-keeps", !aiHomeWideningMayBeLoaded(next: scoped, previous: whole, load: .rejected, strictIntentActive: false)
            && !aiHomeWideningMayBeLoaded(next: scoped, previous: whole, load: .notIssued, strictIntentActive: false))
        check("same-scope-or-tightening-not-widening", !aiHomeWideningMayBeLoaded(next: scoped, previous: scoped, load: .acceptedOrUnknown, strictIntentActive: false)
            && !aiHomeWideningMayBeLoaded(next: whole, previous: scoped, load: .acceptedOrUnknown, strictIntentActive: false))
        var stricterInstalled = false
        var fault = false
        let tightening = failedArmTightening(localNetwork: false, next: scoped, previous: whole, load: .acceptedOrUnknown, strictIntentActive: false)
        check("widening-tightening-wiring", tightening.unconfirmed
            && !failedArmTightening(localNetwork: false, next: scoped, previous: whole, load: .rejected, strictIntentActive: false).unconfirmed
            && !failedArmTightening(localNetwork: false, next: scoped, previous: whole, load: .acceptedOrUnknown, strictIntentActive: true).unconfirmed
            && failedArmTightening(localNetwork: true, next: whole, previous: whole, load: .notIssued, strictIntentActive: false)
                == (true, "Allow local network devices off", false))
        let widened = failedArm(error: HelperFailure.system("verify"), load: .acceptedOrUnknown, liveSessionReArm: true,
                                tighteningUnconfirmed: tightening.unconfirmed, faultSubject: tightening.subject,
                                faultHeld: &fault, release: {}, installStricterBlock: { stricterInstalled = true }, persist: { nil })
        check("widening-failure-installs-stricter-block", stricterInstalled && fault
            && (widened.error as? HelperFailure)?.code == localNetworkFaultCode
            && (widened.error as? HelperFailure)?.message.hasPrefix("Could not apply AI Home protection:") == true)
        // A retry with the LAN baseline unknown is both a LAN tightening and
        // a widening: the widening's subject, and so the AI hold, wins.
        check("widening-wins-over-lan-tightening",
              failedArmTightening(localNetwork: true, next: scoped, previous: whole, load: .acceptedOrUnknown, strictIntentActive: false)
                == (true, aiHomeFaultSubject, true)
                && failedArmTightening(localNetwork: true, next: scoped, previous: whole, load: .acceptedOrUnknown, strictIntentActive: true)
                    == (true, "Allow local network devices off", false))
        let retry = failedArmTightening(localNetwork: true, next: scoped, previous: whole, load: .acceptedOrUnknown, strictIntentActive: false)
        var retryHeld = 0
        var retryFault = false
        let retried = failedArm(error: HelperFailure.system("verify"), load: .acceptedOrUnknown, liveSessionReArm: true,
                                tighteningUnconfirmed: retry.unconfirmed, faultSubject: retry.subject, faultHeld: &retryFault,
                                release: {}, installStricterBlock: {
                                    try installTighteningBarrier(holdingAI: retry.holdsAI,
                                                                 install: { throw HelperFailure.system("pf") },
                                                                 applyAIHold: { retryHeld += 1 })
                                }, persist: { nil })
        check("lan-and-widening-stop-core-holds-ai", retryHeld == 1 && retryFault
            && ((retried.error as? HelperFailure)?.message ?? "").contains("other traffic may not be blocked"))
        // When the stricter block cannot be installed either, the AI hold is
        // applied and the message does not claim the block.
        struct InstallFailed: Error {}
        var aiHeld = 0
        var stopFault = false
        let stopped = failedArm(error: HelperFailure.system("verify"), load: .acceptedOrUnknown, liveSessionReArm: true,
                                tighteningUnconfirmed: true, faultSubject: tightening.subject, faultHeld: &stopFault,
                                release: {}, installStricterBlock: {
                                    try installTighteningBarrier(holdingAI: true, install: { throw InstallFailed() },
                                                             applyAIHold: { aiHeld += 1 })
                                }, persist: { nil })
        let stoppedMessage = (stopped.error as? HelperFailure)?.message ?? ""
        check("widening-stop-core-holds-ai", aiHeld == 1 && stopFault
            && (stopped.error as? HelperFailure)?.code == localNetworkFaultStopCoreCode
            && stoppedMessage.contains("other traffic may not be blocked")
            && !stoppedMessage.contains("protection stays armed"))
        var lanHeld = 0
        _ = try? installTighteningBarrier(holdingAI: false, install: { throw InstallFailed() }, applyAIHold: { lanHeld += 1 })
        var okHeld = 0
        _ = try? installTighteningBarrier(holdingAI: true, install: {}, applyAIHold: { okHeld += 1 })
        check("stricter-block-ai-hold-only-on-ai-failure", lanHeld == 0 && okHeld == 0)
        // The update's bootstrap re-arm keeps the session's scope.
        let retain = UpdateRuntime.retainBootstrapRequest(previous: scoped)
        check("update-retain-keeps-scope", (try? aiHomeScopedField(retain["aiHomeScoped"])) == true
            && (try? validateKillSwitchArmFields(retain)) != nil
            && (try? aiHomeScopedField(UpdateRuntime.retainBootstrapRequest(previous: whole)["aiHomeScoped"])) == false)

        func field(_ json: String) -> Bool? {
            guard let object = try? JSONSerialization.jsonObject(with: Data(json.utf8)) as? [String: Any] else { return nil }
            return try? aiHomeScopedField(object["aiHomeScoped"])
        }
        check("field-boolean-only", field(#"{"aiHomeScoped":true}"#) == true && field(#"{"aiHomeScoped":false}"#) == false
            && field("{}") == false && field(#"{"aiHomeScoped":1}"#) == nil
            && field(#"{"aiHomeScoped":"true"}"#) == nil && field(#"{"aiHomeScoped":null}"#) == nil)
        check("field-admitted", (try? validateKillSwitchArmFields(["aiHomeScoped": true])) != nil)

        // `pfctl -sr` prints `to` with `from any`; the lifecycle self-test
        // checks this against the kernel's own text.
        check("anchor-detects-ai-home", anchorTextBlocks("block drop out quick inet from any to 160.79.104.0/21 label \"tono-ai-home\"\n"))
        check("anchor-detects-catch-all", anchorTextBlocks("block drop out quick all label \"tono-block\"\n"))
        check("anchor-ignores-passes", !anchorTextBlocks("pass out quick on lo0 all no state label \"tono-ai-home\"\n")
            && !anchorTextBlocks(""))

        if failures.isEmpty { return true }
        FileHandle.standardError.write(Data("AI Home scope self-test failed: \(failures.joined(separator: ", "))\n".utf8))
        return false
    }

    /// Root: the kernel takes the AI Home ruleset, and what it then shows is
    /// recognized as Tono's block without being the whole-host catch-all.
    static func runAIHomeScopeLifecycleSelfTest() -> Bool {
        let testAnchor = "tono.ai-home-test"
        guard geteuid() == 0 else { return false }
        let scratch = FileManager.default.temporaryDirectory.appendingPathComponent("tono-ai-home-test.conf").path
        defer {
            _ = try? run("/sbin/pfctl", ["-a", testAnchor, "-F", "all"])
            try? FileManager.default.removeItem(atPath: scratch)
        }
        let rules = renderRules(state: aiHomeFixtureState(scoped: true), allowedUID: 501, physicalInterfaces: ["en0"])
        guard (try? Data(rules.utf8).write(to: URL(fileURLWithPath: scratch))) != nil,
              let applied = try? run("/sbin/pfctl", ["-a", testAnchor, "-f", scratch]), applied.status == 0,
              let shown = try? run("/sbin/pfctl", ["-a", testAnchor, "-sr"]), shown.status == 0,
              let kernel = String(data: shown.output, encoding: .utf8) else {
            FileHandle.standardError.write(Data("AI Home lifecycle: pfctl refused the ruleset\n".utf8))
            return false
        }
        let passed = anchorTextBlocks(kernel) && !kernel.contains("block drop out quick all")
            && kernel.contains("160.79.104.0/21") && kernel.contains("utun199")
            && kernel.split(separator: "\n").filter { $0.hasPrefix("block ") }.count == 1
        if !passed {
            FileHandle.standardError.write(Data("AI Home lifecycle self-test failed; kernel holds:\n\(kernel)\n".utf8))
        }
        return passed
    }

    /// `--self-test` (non-root, isolated temp directory, no live PF/network):
    /// verifies `CoreManager.syncRecoveryEligible` transitions so a validated
    /// rollback `POST /core/sync` can recover after a forward sync stops the
    /// old Core and fails mid-launch, while stopped/ineligible sync stays refused
    /// and launch success, `stop()`, and `start()` clear eligibility.
    static func runCoreSyncRecoverySelfTests() -> Bool {
        var template = Array((FileManager.default.temporaryDirectory.path + "/tono-core-sync-test.XXXXXX").utf8CString)
        guard mkdtemp(&template) != nil else { return false }
        let root = String(cString: template)
        let runtimeDir = root + "/runtime"
        let configDir = root + "/config"
        defer { try? FileManager.default.removeItem(atPath: root) }
        do {
            try FileManager.default.createDirectory(atPath: runtimeDir, withIntermediateDirectories: true)
            try FileManager.default.createDirectory(atPath: configDir, withIntermediateDirectories: true)
        } catch {
            return false
        }

        let liveConfig = runtimeDir + "/live.json"
        let earlyExitConfig = runtimeDir + "/early-exit.json"
        let preflightFailConfig = runtimeDir + "/preflight-fail.json"
        let manager = CoreManager(
            environment: .init(
                runtimeDirectory: runtimeDir,
                pidPath: root + "/sing-box.pid",
                verifyBinary: {},
                snapshot: { _, sha in
                    switch sha {
                    case "live": return liveConfig
                    case "early-exit": return earlyExitConfig
                    case "preflight-fail": return preflightFailConfig
                    default: throw HelperFailure.invalid("Unexpected test digest.")
                    }
                },
                launchCommand: { configPath in
                    if configPath == earlyExitConfig {
                        return ("/usr/bin/false", [])
                    }
                    return ("/bin/sleep", ["30"])
                },
                preflight: { configPath in
                    if configPath == preflightFailConfig {
                        throw HelperFailure.coded(
                            code: CoreListenPreflight.portInUseCode,
                            message: "Port 53 (UDP) on 127.0.0.1 is already in use by test (PID 1)."
                        )
                    }
                }
            )
        )
        defer { try? manager.stop() }

        var failures: [String] = []
        func check(_ name: String, _ condition: Bool) {
            if !condition { failures.append(name) }
        }
        func expectNotRunningSyncRefusal(_ name: String) {
            do {
                _ = try manager.sync(configDirectory: configDir, configSHA256: "live")
                failures.append(name)
            } catch let failure as HelperFailure {
                check(name, failure.message == "sing-box is not running.")
            } catch {
                failures.append(name)
            }
        }

        // 1. Stopped and ineligible refuses sync.
        check("initially-not-eligible", !manager.isSyncRecoveryEligible && !manager.status().running)
        expectNotRunningSyncRefusal("stopped-ineligible-sync-refused")
        check("still-not-eligible-after-refusal", !manager.isSyncRecoveryEligible)

        // 2. Start succeeds; pre-stop snapshot/beforeStop errors leave running process and !syncRecoveryEligible.
        do {
            try manager.start(configDirectory: configDir, configSHA256: "live")
        } catch {
            failures.append("initial-start")
        }
        let pid1 = manager.status().pid
        check("initial-start-running", manager.status().running && pid1 != nil && !manager.isSyncRecoveryEligible)
        do {
            _ = try manager.sync(configDirectory: configDir, configSHA256: "bad")
            failures.append("bad-snapshot-sync-refused")
        } catch {}
        check("bad-snapshot-keeps-live-child",
              manager.status().running && manager.status().pid == pid1 && !manager.isSyncRecoveryEligible)
        do {
            _ = try manager.sync(configDirectory: configDir, configSHA256: "live",
                                 beforeStop: { throw HelperFailure.system("withhold failed") })
            failures.append("beforeStop-sync-refused")
        } catch {}
        check("beforeStop-failure-keeps-live-child",
              manager.status().running && manager.status().pid == pid1 && !manager.isSyncRecoveryEligible)

        // 3. Mid-launch failure via startAllowed == false after stopLocked sets syncRecoveryEligible.
        do {
            _ = try manager.sync(configDirectory: configDir, configSHA256: "live", startAllowed: { false })
            failures.append("mid-launch-sleep-refused")
        } catch {}
        check("mid-launch-sleep-sets-eligible",
              !manager.status().running && manager.status().pid == nil && manager.isSyncRecoveryEligible)

        // 4. Failed rollback validation/startAllowed keeps syncRecoveryEligible for another retry;
        //    successful rollback sync relaunches and clears syncRecoveryEligible.
        do {
            _ = try manager.sync(configDirectory: configDir, configSHA256: "bad")
            failures.append("invalid-rollback-refused")
        } catch {}
        check("invalid-rollback-keeps-eligible", manager.isSyncRecoveryEligible && !manager.status().running)
        do {
            _ = try manager.sync(configDirectory: configDir, configSHA256: "live", startAllowed: { false })
            failures.append("asleep-rollback-refused")
        } catch {}
        check("asleep-rollback-keeps-eligible", manager.isSyncRecoveryEligible && !manager.status().running)
        do {
            let recoveredPath = try manager.sync(configDirectory: configDir, configSHA256: "live")
            let pid2 = manager.status().pid
            check("rollback-sync-succeeds-and-clears-eligible",
                  recoveredPath == liveConfig && manager.status().running && pid2 != nil && pid2 != pid1
                    && !manager.isSyncRecoveryEligible)
        } catch {
            failures.append("rollback-sync-succeeds")
        }

        // 5. After sync success cleared eligibility, explicit stop() refuses future sync.
        do { try manager.stop() } catch { failures.append("stop-after-recovery") }
        check("stopped-and-ineligible-after-stop", !manager.status().running && !manager.isSyncRecoveryEligible)
        expectNotRunningSyncRefusal("sync-refused-after-stop")

        // 6. Mid-launch preflight failure sets syncRecoveryEligible, and explicit stop() clears it.
        do {
            try manager.start(configDirectory: configDir, configSHA256: "live")
            do {
                _ = try manager.sync(configDirectory: configDir, configSHA256: "preflight-fail")
                failures.append("mid-launch-preflight-refused")
            } catch {}
            check("mid-launch-preflight-sets-eligible",
                  !manager.status().running && manager.isSyncRecoveryEligible)
            try manager.stop()
            check("explicit-stop-clears-eligible", !manager.isSyncRecoveryEligible)
            expectNotRunningSyncRefusal("sync-refused-after-explicit-stop")
        } catch {
            failures.append("explicit-stop-clears-eligible-setup")
        }

        // 7. Mid-launch early-exit failure sets syncRecoveryEligible, and start() clears it
        //    (both when start fails and when start succeeds).
        do {
            try manager.start(configDirectory: configDir, configSHA256: "live")
            do {
                _ = try manager.sync(configDirectory: configDir, configSHA256: "early-exit")
                failures.append("mid-launch-early-exit-refused")
            } catch {}
            check("mid-launch-early-exit-sets-eligible",
                  !manager.status().running && manager.isSyncRecoveryEligible)
            do {
                try manager.start(configDirectory: configDir, configSHA256: "bad")
                failures.append("failing-start-refused")
            } catch {}
            check("failing-start-clears-eligible", !manager.isSyncRecoveryEligible)
            expectNotRunningSyncRefusal("sync-refused-after-failing-start")

            try manager.start(configDirectory: configDir, configSHA256: "live")
            do {
                _ = try manager.sync(configDirectory: configDir, configSHA256: "early-exit")
                failures.append("second-early-exit-refused")
            } catch {}
            check("second-early-exit-sets-eligible", manager.isSyncRecoveryEligible)
            try manager.start(configDirectory: configDir, configSHA256: "live")
            check("successful-start-clears-eligible",
                  manager.status().running && !manager.isSyncRecoveryEligible)
            try manager.stop()
        } catch {
            failures.append("start-clears-eligible-setup")
        }

        if !failures.isEmpty {
            FileHandle.standardError.write(Data(
                "self-test: core sync recovery failed: \(failures.joined(separator: ", "))\n".utf8
            ))
        }
        return failures.isEmpty
    }
}
