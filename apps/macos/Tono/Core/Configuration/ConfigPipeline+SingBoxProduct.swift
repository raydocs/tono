import Foundation
import CryptoKit

nonisolated extension ConfigPipeline {
    /// Product inputs have already passed account/catalog/policy ownership and
    /// freshness admission. Revalidate transport/route fields here; this value
    /// is not a Started or Connected receipt.
    struct OwnedSingBoxRuntime: CustomStringConvertible, CustomDebugStringConvertible, CustomReflectable {
        let runtimeJSON: Data
        let runtimeSHA256: String
        let dialEndpoints: [DialEndpoint]
        let directEndpoints: [DirectEndpoint]
        let unavailableNodes: [String: String]
        var description: String { "sing-box runtime sha256=\(runtimeSHA256) unavailable=\(unavailableNodes.count)" }
        var debugDescription: String { description }
        var customMirror: Mirror { Mirror(self, children: ["summary": description]) }
    }

    static func singBoxUnavailableReason(_ node: ProxyNode) -> String? {
        // A missing fingerprint is chrome. Any other value is not emitted:
        // Reality without chrome retries the handshake instead of connecting.
        if node.type == .vless {
            let raw = node.clientFingerprint?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            if !raw.isEmpty, raw != "chrome" {
                return "TONO_SINGBOX_UNSUPPORTED_FINGERPRINT"
            }
        }
        // sing-box pins the SPKI, not the leaf DER; never derive one from the other.
        if node.type == .hysteria2, canonicalSPKIPin(node.certificatePublicKeySHA256) == nil {
            return "TONO_SINGBOX_HY2_DER_PIN_UNSUPPORTED"
        }
        if node.type != .vless && node.type != .hysteria2 {
            return "TONO_SINGBOX_UNSUPPORTED_TRANSPORT"
        }
        return nil
    }

    /// Product fake-IP pool, in eight /20 slots. One Core process allocates
    /// from one of them: `fakeIPSlot` picks it, `SingBoxFakeIPRotation` owns
    /// the order. A slot is the size of the whole pool before the split, so a
    /// process wraps no sooner than it did.
    static let singBoxFakeIPPool = "198.18.128.0/17"
    static let singBoxFakeIPSlots = 8
    /// The pool before #1258. An address an app cached from a build that used
    /// it is refused like one from another slot.
    static let singBoxFormerFakeIPPool = "198.18.16.0/20"
    /// Destinations "Allow local network devices" off refuses in the Core:
    /// the private, link-local and ULA ranges PF's `tono-lan` /
    /// `tono-linklocal` pass when the setting is on, and CGNAT.
    static let localNetworkDeviceCIDRs = ThreeTierRoutingContract.lanIPv4CIDRs
        + ThreeTierRoutingContract.lanIPv6CIDRs

    /// Off: a flow a DIRECT rule matches by name or process (a web-direct
    /// suffix, a reviewed app's port rule, UDP 5353) is resolved where it is
    /// routed and refused when the answer is a local address, before the
    /// DIRECT rule can dial it; a name resolved later at dial time is
    /// therefore never dialed into the LAN. The resolver is the one the
    /// direct outbound would use. Rules that match the destination by
    /// address are covered by the leading reject, and the pinned web routes
    /// (logical rules) carry validated public addresses only.
    static func rejectingLocalNetworkAfterResolution(_ rules: [[String: Any]]) -> [[String: Any]] {
        let directOutbounds: Set<String> = ["DIRECT", appDirectGroupName, webDirectGroupName]
        var result: [[String: Any]] = []
        for rule in rules {
            guard let outbound = rule["outbound"] as? String, directOutbounds.contains(outbound),
                  rule["ip_cidr"] == nil, rule["type"] == nil else {
                result.append(rule)
                continue
            }
            var match = rule
            match["action"] = nil
            match["outbound"] = nil
            var resolve = match
            resolve["action"] = "resolve"
            resolve["strategy"] = "ipv4_only"
            if outbound != "DIRECT" { resolve["server"] = "Tono-China-DNS" }
            result.append(resolve)
            result.append(["type": "logical", "mode": "and",
                           "rules": [match, ["ip_cidr": localNetworkDeviceCIDRs]],
                           "action": "reject", "no_drop": true])
            result.append(rule)
        }
        return result
    }

    static func buildSingBoxRuntime(
        overlay: OverlayConfig,
        nodes inputNodes: [ProxyNode],
        directPlan: ManagedDirectRuntimePolicy?,
        requiredCapabilities: [String] = [],
        fakeIPSlot: Int = 0
    ) throws -> OwnedSingBoxRuntime {
        let known: Set<String> = ["reality-tcp", "hy2", "direct", "home", "dns-proxied", "tun", "clash-api"]
        guard Set(requiredCapabilities).isSubset(of: known) else { throw SingBoxError.unsupportedPolicy }
        let control = overlay.externalController.split(separator: ":")
        let base64Secret = Data(base64Encoded: overlay.secret)?.count == 32
        let hexSecret = overlay.secret.count == 64 && overlay.secret.allSatisfy { $0.isHexDigit }
        guard overlay.tunEnabled, !overlay.allowLan, overlay.mode == "rule",
              control.count == 2, control[0] == "127.0.0.1",
              let controllerPort = Int(control[1]), (1024...65535).contains(controllerPort),
              (1024...65535).contains(overlay.mixedPort), controllerPort != overlay.mixedPort,
              base64Secret || hexSecret else { throw SingBoxError.invalidControl }
        let nodes = try validatedOwnedNodes(inputNodes)
        let plan = try validatedManagedDirectPolicy(directPlan, excluding: Set(nodes.map(\.server)))
        let reserved: Set<String> = ["Tono-TUN", "Tono-DNS", "Tono-Mixed", "Tono-FakeIP", "Tono-DoH", "Tono-DoH-Backup", "Tono-Hosts", "Tono-China-DNS"]
        guard nodes.allSatisfy({ !reserved.contains($0.name) }) else { throw SingBoxError.invalidNode }
        let unavailable = Dictionary(uniqueKeysWithValues: nodes.compactMap { node in
            singBoxUnavailableReason(node).map { (node.name, $0) }
        })
        let usable = nodes.filter { unavailable[$0.name] == nil }
        let selected = overlay.selectedNodeName
        if let reason = unavailable[selected] {
            if reason == "TONO_SINGBOX_UNSUPPORTED_FINGERPRINT" {
                throw SingBoxError.unsupportedFingerprint
            }
            throw SingBoxError.unsupportedTransport
        }
        if requiredCapabilities.contains("hy2"), !usable.contains(where: { $0.type == .hysteria2 }) {
            throw SingBoxError.unsupportedTransport
        }
        let transport = overlay.tonoTransport
        if let transport {
            guard transport.host == "127.0.0.1", transport.port != 0 else { throw SingBoxError.unsupportedHomeRoute }
        }
        guard usable.contains(where: { $0.name == selected }) || (selected == homeNodeName && transport != nil) else {
            throw SingBoxError.invalidNode
        }
        let homeTunnel = validatedHomeTunnel(overlay.claudeHomeTunnel, nodes: nodes) != nil
            ? validatedHomeTunnel(overlay.claudeHomeTunnel, nodes: usable)
            : nil
        let rawSocksValid = overlay.claudeHomeSocks5 == nil || validatedHomeSocks5(overlay.claudeHomeSocks5) != nil
        let homeSocks = homeTunnel == nil ? validatedHomeSocks5(overlay.claudeHomeSocks5) : nil
        let home = admittedResidentialTerminal(overlay: overlay, validatedOwnedNodes: usable)
        guard overlay.claudeHomeTunnel == nil || homeTunnel != nil,
              rawSocksValid,
              homeTunnel != nil || homeSocks != nil || overlay.claudeHomeNodeName == nil || home != nil else {
            throw SingBoxError.unsupportedHomeRoute
        }
        if requiredCapabilities.contains("home"), home == nil, transport == nil { throw SingBoxError.unsupportedHomeRoute }
        if requiredCapabilities.contains("direct"), plan == nil { throw SingBoxError.unsupportedPolicy }

        var outbounds: [[String: Any]] = try usable.map { node in
            switch node.type {
            case .vless:
                guard let uuid = node.uuid, let sni = node.sni,
                      let key = node.realityPublicKey, let shortID = node.realityShortId else {
                    throw SingBoxError.unsupportedTransport
                }
                let rawFingerprint = node.clientFingerprint?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
                guard rawFingerprint.isEmpty || rawFingerprint == "chrome" else {
                    throw SingBoxError.unsupportedFingerprint
                }
                var outbound: [String: Any] = [
                    "type": "vless", "tag": node.name, "server": node.server, "server_port": node.port,
                    "uuid": uuid, "tls": ["enabled": true, "server_name": sni,
                        "utls": ["enabled": true, "fingerprint": "chrome"],
                        "reality": ["enabled": true, "public_key": key, "short_id": shortID]],
                ]
                if let flow = node.flow { outbound["flow"] = flow }
                return outbound
            case .hysteria2:
                guard let password = node.password, !password.isEmpty,
                      let pin = canonicalSPKIPin(node.certificatePublicKeySHA256) else {
                    throw SingBoxError.unsupportedTransport
                }
                let serverName = node.sni ?? node.server
                // 5s stays under quic-go's half-of-30s cap. Do not set
                // idle_timeout: Chrome parrot forces 30s and a shorter idle
                // drops the session sooner. Do not disable the parrot.
                var outbound: [String: Any] = [
                    "type": "hysteria2",
                    "tag": node.name,
                    "server": node.server,
                    "server_port": node.port,
                    "password": password,
                    "keep_alive_period": Hy2IdleSupport.singBoxKeepAlivePeriod,
                    "tls": [
                        "enabled": true,
                        "server_name": serverName,
                        "certificate_public_key_sha256": [pin],
                    ],
                ]
                if let downMbps = canonicalHy2DownMbps(node.hy2DownMbps) {
                    outbound["down_mbps"] = downMbps
                }
                return outbound
            default:
                throw SingBoxError.unsupportedTransport
            }
        }
        if let transport {
            var outbound: [String: Any] = ["type": "socks", "tag": homeNodeName,
                "server": "127.0.0.1", "server_port": transport.port, "version": "5", "network": "tcp"]
            if let username = transport.username { outbound["username"] = username }
            if let password = transport.password { outbound["password"] = password }
            outbounds.append(outbound)
        }
        let choices = (transport == nil ? [] : [homeNodeName]) + usable.map(\.name)
        outbounds.append(["type": "selector", "tag": exitGroupName, "default": selected,
                          "outbounds": [selected] + choices.filter { $0 != selected }, "interrupt_exist_connections": true])
        outbounds.append(["type": "direct", "tag": "DIRECT"])
        let activeHomeTunnelExit: ProxyNode?
        if let homeTunnel {
            var homeChoices: [String] = []
            for base in homeTunnel.exitBaseNames {
                guard let exitNode = usable.first(where: {
                    $0.type == .vless && $0.catalogWireName.utf8.elementsEqual(base.utf8)
                }),
                      let sni = exitNode.sni,
                      let key = exitNode.realityPublicKey,
                      let shortID = exitNode.realityShortId else {
                    throw SingBoxError.unsupportedHomeRoute
                }
                let tag = "\(homeTunnelOutboundPrefix)\(exitNode.name)"
                var outbound: [String: Any] = [
                    "type": "vless", "tag": tag, "server": exitNode.server, "server_port": exitNode.port,
                    "uuid": homeTunnel.clientUuid, "network": "tcp",
                    "tls": ["enabled": true, "server_name": sni,
                            "utls": ["enabled": true, "fingerprint": "chrome"],
                            "reality": ["enabled": true, "public_key": key, "short_id": shortID]],
                ]
                if let flow = exitNode.flow { outbound["flow"] = flow }
                outbounds.append(outbound)
                homeChoices.append(tag)
            }
            activeHomeTunnelExit = selectedHomeTunnelExit(
                selectedNodeName: selected,
                tunnel: homeTunnel,
                nodes: usable
            )
            guard let defaultExit = activeHomeTunnelExit, !homeChoices.isEmpty else {
                throw SingBoxError.unsupportedHomeRoute
            }
            let defaultTag = "\(homeTunnelOutboundPrefix)\(defaultExit.name)"
            outbounds.append([
                "type": "selector", "tag": homeResidentialProxyName,
                "default": defaultTag,
                "outbounds": [defaultTag] + homeChoices.filter { $0 != defaultTag },
                "interrupt_exist_connections": true,
            ])
        } else {
            activeHomeTunnelExit = nil
            if let homeSocks {
                outbounds.append(["type": "socks", "tag": homeResidentialProxyName, "version": "5",
                                  "server": homeSocks.host, "server_port": homeSocks.port,
                                  "username": homeSocks.username, "password": homeSocks.password,
                                  "network": "tcp", "detour": exitGroupName])
            }
        }
        if let home {
            outbounds.append(["type": "selector", "tag": claudeHomeGroupName, "outbounds": [home], "default": home])
        }
        if let plan {
            // No automatic direct-to-exit fallback or request replay.
            for tag in [directProxyName, webDirectProxyName] {
                outbounds.append(["type": "direct", "tag": tag, "bind_interface": plan.physicalInterface,
                    "domain_resolver": ["server": "Tono-China-DNS", "strategy": "ipv4_only"]])
            }
            outbounds.append(["type": "selector", "tag": appDirectGroupName, "outbounds": [directProxyName], "default": directProxyName])
            outbounds.append(["type": "selector", "tag": webDirectGroupName, "outbounds": [webDirectProxyName], "default": webDirectProxyName])
        }
        var dnsServers: [[String: Any]] = [
            ["type": "fakeip", "tag": "Tono-FakeIP",
             "inet4_range": "198.18.\(128 + 16 * (fakeIPSlot % singBoxFakeIPSlots)).0/20"],
            ["type": "https", "tag": "Tono-DoH", "server": "1.1.1.1", "server_port": 443,
             "path": "/dns-query", "tls": ["enabled": true, "server_name": "1.1.1.1", "alpn": ["h2"]],
             "detour": exitGroupName],
            ["type": "https", "tag": "Tono-DoH-Backup", "server": "8.8.8.8", "server_port": 443,
             "path": "/dns-query", "tls": ["enabled": true, "server_name": "dns.google", "alpn": ["h2"]],
             "detour": exitGroupName],
        ]
        var dnsRules: [[String: Any]] = [["query_type": ["AAAA"], "action": "predefined", "rcode": "NOERROR"]]
        // HTTPS (65) and SVCB (64) must not return real addresses or h3 hints to
        // protected listeners. Outbound dial resolution does not arrive on these inbounds.
        dnsRules.append(["inbound": ["Tono-DNS", "Tono-TUN", "Tono-Mixed"], "query_type": ["HTTPS", "SVCB"],
            "action": "predefined", "rcode": "NOERROR"])
        // Preserve hostname identity for protected listeners before the broad
        // Alibaba China-DNS rule; outbound lookups still use tunnelled real DNS.
        dnsRules.append(["inbound": ["Tono-DNS", "Tono-TUN", "Tono-Mixed"], "query_type": ["A"],
            "domain_suffix": dedicatedModelAPISuffixes, "action": "route", "server": "Tono-FakeIP", "rewrite_ttl": 30])
        dnsRules.append(["domain_suffix": dedicatedModelAPISuffixes, "action": "evaluate", "server": "Tono-DoH", "tag": "model-api-primary"])
        dnsRules.append(["match_response": "model-api-primary", "response_rcode": "NOERROR", "action": "respond"])
        dnsRules.append(["domain_suffix": dedicatedModelAPISuffixes, "action": "evaluate", "server": "Tono-DoH-Backup", "tag": "model-api-backup"])
        dnsRules.append(["match_response": "model-api-backup", "action": "respond"])
        // Failed evaluations have no named response. Never let both failures
        // fall through to the broad Alibaba DIRECT DNS rule below.
        dnsRules.append(["domain_suffix": dedicatedModelAPISuffixes, "action": "reject"])
        var rules: [[String: Any]] = [
            ["inbound": ["Tono-DNS"], "action": "hijack-dns"],
            ["port": [53], "action": "hijack-dns"],
            ["port": encryptedDNSPorts, "action": "reject"],
            ["network": ["udp", "icmp"], "port": stunUDPPorts, "action": "reject"],
            ["network": ["udp", "icmp"], "domain_suffix": publicStunSuffixes, "action": "reject"],
            ["network": ["udp", "icmp"], "ip_cidr": overseasUDPRejectIPv4CIDRs, "action": "reject"],
            ["ip_version": 6, "network": ["udp", "icmp"], "ip_cidr": overseasUDPRejectIPv6CIDRs, "action": "reject"],
            // #1258: an address cached from a replaced Core is outside this
            // document's fake-IP slot, so it arrives as a plain IP. Refuse it
            // before a home, DIRECT or exit rule dials it. A destination the
            // fake-IP table turned into a name does not match ip_cidr.
            // `no_drop`: sing-box turns a reject into a drop after 50 in 30 s.
            ["ip_cidr": [singBoxFakeIPPool, singBoxFormerFakeIPPool], "action": "reject", "no_drop": true],
        ]
        if !overlay.allowLocalNetworkDevices {
            // D7 (A29), "Allow local network devices" off: nothing the Core
            // carries (TUN packets, the loopback mixed proxy, a reviewed app's
            // or web-direct route) is dialed DIRECT to the private, link-local
            // or ULA ranges. Ahead of every DIRECT rule. PF's off ruleset
            // drops root's packets there too, so a Core still running an
            // older document fails closed. Loopback, multicast and mDNS keep
            // the rules below. On adds nothing.
            rules.append(["ip_cidr": localNetworkDeviceCIDRs, "action": "reject", "no_drop": true])
        }
        let assistant = home == nil ? exitGroupName : claudeHomeGroupName
        // Specific video/API exceptions win over Google parents and every
        // Home/DIRECT process fallback. UDP retries must remain on TCP.
        rules.append(["network": "tcp", "domain_suffix": cloudVideoDomainSuffixes, "action": "route", "outbound": exitGroupName])
        rules.append(["network": "udp", "domain_suffix": cloudVideoDomainSuffixes, "action": "reject"])
        // Always, including when no residential hop is bound. Later reviewed-bundle
        // and suffix rules are first-match DIRECT; without these rows a WeChat
        // (or other reviewed) process reaches claude.ai and 160.79.104.0/21 on
        // the physical interface. MATCH would only have caught what those
        // exceptions did not. The suffix list includes dedicated model API
        // hosts, so those children still precede Alibaba DIRECT. UDP exceptions
        // sit above the terminal UDP reject, so assistant UDP is rejected here
        // and falls back to the TCP route.
        rules.append(["network": "tcp", "domain_suffix": assistantHomeDomainSuffixes, "action": "route", "outbound": assistant])
        rules.append(["network": "tcp", "ip_cidr": assistantHomeIPv4Cidrs, "action": "route", "outbound": assistant])
        rules.append(["network": "udp", "domain_suffix": assistantHomeDomainSuffixes, "action": "reject"])
        rules.append(["network": "udp", "ip_cidr": assistantHomeIPv4Cidrs, "action": "reject"])
        // Auxiliary Anthropic/auth hosts follow Home. X suffixes follow the exit, after Home,
        // so grok.x.com (a Home suffix) is not swallowed by x.com.
        let cloudExitSuffixes = xCloudSuffixes + overseasCloudSuffixes + publicStunSuffixes
        rules.append(["network": "tcp", "domain_suffix": mobileHomeAuxSuffixes, "action": "route", "outbound": assistant])
        rules.append(["network": "udp", "domain_suffix": mobileHomeAuxSuffixes, "action": "reject"])
        rules.append(["network": "tcp", "domain_suffix": cloudExitSuffixes, "action": "route", "outbound": exitGroupName])
        rules.append(["network": "udp", "domain_suffix": cloudExitSuffixes, "action": "reject"])
        rules.append(["network": "tcp", "ip_cidr": cloudIPv4CIDRs + cloudIPv6CIDRs, "action": "route", "outbound": exitGroupName])
        rules.append(["network": "udp", "ip_cidr": cloudIPv4CIDRs + cloudIPv6CIDRs, "action": "reject"])
        rules.append(["network": "tcp", "process_name": assistantHomeProcessNames, "action": "route", "outbound": assistant])
        rules.append(["network": "tcp", "process_path_regex": assistantHomeProcessPathRegexes, "action": "route", "outbound": assistant])
        if let plan {
            // sing-box 1.15.0-alpha.3 (93fff595) walks DNS rules in order and
            // restores a domain only from the fake-ip store. reverse_mapping
            // stays off: that tree documents it as unreliable where macOS
            // caches DNS, and a shared real address could be labeled as a
            // web-direct name. Client A queries for web-direct names therefore
            // get a fake IP before hosts or China DNS. The pin `resolve`
            // action and the direct outbound's domain_resolver name their
            // transport, so those lookups skip this table and still return
            // the pinned or China answer at dial time.
            let clientListeners = ["Tono-DNS", "Tono-TUN", "Tono-Mixed"]
            let webPinHosts = plan.staticWebDomainPins.map(\.host).sorted()
            if !webPinHosts.isEmpty {
                dnsRules.append(["inbound": clientListeners, "query_type": ["A"], "domain": webPinHosts,
                    "action": "route", "server": "Tono-FakeIP", "rewrite_ttl": 30])
            }
            let webSuffixHosts = plan.effectiveWebDomainSuffixes.map(\.host).sorted()
            if !webSuffixHosts.isEmpty {
                dnsRules.append(["inbound": clientListeners, "query_type": ["A"], "domain_suffix": webSuffixHosts,
                    "action": "route", "server": "Tono-FakeIP", "rewrite_ttl": 30])
            }
            var hosts: [String: [String]] = [:]
            for pin in plan.domainPins + plan.staticWebDomainPins { hosts[pin.host] = pin.addresses }
            if !hosts.isEmpty {
                dnsServers.append(["type": "hosts", "tag": "Tono-Hosts", "predefined": hosts])
                dnsRules.append(["inbound": clientListeners,
                    "domain": hosts.keys.sorted(), "action": "route", "server": "Tono-Hosts"])
            }
            dnsServers.append(["type": "https", "tag": "Tono-China-DNS", "server": "223.5.5.5", "server_port": 443,
                "path": "/dns-query", "tls": ["enabled": true, "server_name": "223.5.5.5"], "detour": directProxyName])
            if !plan.directResolverHosts.isEmpty {
                dnsRules.append(["domain": plan.directResolverHosts, "action": "route", "server": "Tono-China-DNS"])
            }
            let suffixes = plan.effectiveWebDomainSuffixes
            // Sampled once. Empty when no reviewed bundle passes its signature
            // check; an empty process_path_regex would match every process.
            let appRegexes = plan.nativeAppDirect ? managedDirectProcessPathRegexes : []
            let resolverSuffixes = Array(Set(suffixes.map(\.host) + (appRegexes.isEmpty ? [] : wechatDirectDNSSuffixes))).sorted()
            if !resolverSuffixes.isEmpty {
                dnsRules.append(["domain_suffix": resolverSuffixes, "action": "route", "server": "Tono-China-DNS"])
            }
            if !appRegexes.isEmpty {
                // These are the helper's existing reviewed-bundle ports.
                // Exact policy tuples below can authorize additional ports.
                rules.append(["process_path_regex": appRegexes,
                    "network": ["tcp", "udp"], "port": [80, 443, 8000, 8080], "action": "route", "outbound": appDirectGroupName])
                for endpoint in plan.sessionEndpoints {
                    rules.append(["process_path_regex": appRegexes,
                        "ip_cidr": ["\(endpoint.address)/32"], "network": endpoint.transport,
                        "port": [Int(endpoint.port)], "action": "route", "outbound": appDirectGroupName])
                }
                rules.append(["process_path_regex": appRegexes, "action": "reject"])
            }
            for pin in plan.staticWebDomainPins {
                rules.append(["domain": [pin.host], "action": "resolve", "server": "Tono-Hosts", "strategy": "ipv4_only"])
                rules.append(["type": "logical", "mode": "and", "rules": [
                    ["domain": [pin.host]], ["ip_cidr": pin.addresses.map { "\($0)/32" }],
                    ["network": "tcp", "port": pin.ports.map(Int.init)]
                ], "action": "route", "outbound": webDirectGroupName])
            }
            for suffix in suffixes {
                rules.append(["domain_suffix": [suffix.host], "port": suffix.ports.map(Int.init),
                    "network": ["tcp", "udp"], "action": "route", "outbound": webDirectGroupName])
            }
            for endpoint in plan.tcpEndpoints {
                rules.append([
                    "network": "tcp",
                    "ip_cidr": ["\(endpoint.address)/32"],
                    "port": [Int(endpoint.port)],
                    "action": "route",
                    "outbound": directProxyName,
                ])
            }
            for address in plan.tcpDirectAddresses {
                rules.append([
                    "network": "tcp",
                    "ip_cidr": ["\(address)/32"],
                    "action": "route",
                    "outbound": directProxyName,
                ])
            }
        }
        // Controller /dns/query and outbound resolution need real answers.
        // Only packets arriving from the protected client listeners get fake IP.
        // rewrite_ttl is the fake-IP TTL: the server itself has no TTL field and
        // would answer for 600 seconds. Backup DoH runs only after the primary
        // answer is not NOERROR. It is https through the exit, never plaintext.
        dnsRules.append(["inbound": ["Tono-DNS", "Tono-TUN", "Tono-Mixed"], "query_type": ["A"],
            "action": "route", "server": "Tono-FakeIP", "rewrite_ttl": 30])
        dnsRules.append(["action": "evaluate", "server": "Tono-DoH", "tag": "primary"])
        dnsRules.append(["match_response": "primary", "response_rcode": "NOERROR", "action": "respond"])
        dnsRules.append(["action": "evaluate", "server": "Tono-DoH-Backup", "tag": "backup"])
        dnsRules.append(["match_response": "backup", "action": "respond"])
        rules.append(["ip_cidr": localNetworkDeviceCIDRs + ["224.0.0.0/4", "255.255.255.255/32", "ff00::/8", "127.0.0.0/8", "::1/128"], "action": "route", "outbound": "DIRECT"])
        rules.append(["network": "udp", "port": [5353], "action": "route", "outbound": "DIRECT"])
        rules.append(["ip_version": 6, "action": "reject"])
        rules.append(["network": ["udp", "icmp"], "action": "reject"])
        if !overlay.allowLocalNetworkDevices {
            rules = rejectingLocalNetworkAfterResolution(rules)
        }
        let exclusions = Array(Set(usable.map(\.server))).sorted().map { "\($0)/32" } + tunRouteExcludeCIDRs
        let runtime: [String: Any] = [
            "log": ["level": overlay.logLevel == "warning" ? "warn" : overlay.logLevel],
            "dns": ["servers": dnsServers, "rules": dnsRules, "final": "Tono-DoH", "strategy": "ipv4_only"],
            "inbounds": [
                ["type": "tun", "tag": "Tono-TUN", "interface_name": tonoTunInterface,
                 "address": ["198.18.0.1/30"], "dns_address": ["198.18.0.2"], "dns_mode": "disabled",
                 "auto_route": true, "strict_route": false, "mtu": 1500, "multi_queue": false, "route_exclude_address": exclusions],
                ["type": "direct", "tag": "Tono-DNS", "listen": "127.0.0.1", "listen_port": 53],
                ["type": "mixed", "tag": "Tono-Mixed", "listen": "127.0.0.1", "listen_port": overlay.mixedPort],
            ],
            "outbounds": outbounds,
            "route": ["auto_detect_interface": true, "rules": rules, "final": exitGroupName,
                      "default_domain_resolver": ["server": "Tono-DoH", "strategy": "ipv4_only"]],
            "experimental": ["cache_file": ["enabled": false], "clash_api": [
                "external_controller": overlay.externalController, "secret": overlay.secret, "default_mode": "rule",
                "access_control_allow_origin": [String](), "access_control_allow_private_network": false]],
        ]
        let data = try JSONSerialization.data(withJSONObject: runtime, options: [.sortedKeys])
        guard data.count <= 8 * 1024 * 1024 else { throw SingBoxError.invalidNode }
        let endpoints = try uniqueDialEndpoints(
            dialEndpoints(for: usable.first { $0.name == selected })
                + dialEndpoints(for: usable.first { $0.name == home })
                + dialEndpoints(for: activeHomeTunnelExit)
        )
        return OwnedSingBoxRuntime(runtimeJSON: data,
            runtimeSHA256: SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined(),
            dialEndpoints: endpoints,
            directEndpoints: Array(Set((plan?.sessionEndpoints ?? []) + (plan == nil ? [] : managedDirectResolverEndpoints))),
            unavailableNodes: unavailable)
    }
}
