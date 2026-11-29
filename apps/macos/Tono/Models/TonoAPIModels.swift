import Foundation

// Wire models for the Tono v1 account API. Optional response fields deliberately
// tolerate additive server changes and partially populated suspended accounts.
nonisolated struct TonoUser: Codable, Identifiable, Sendable, Equatable {
    let id: String
    let email: String
    let name: String?
    let plan: String?
    let deviceLimit: Int?
    let quotaBytes: Int64?
    let usageBytes: Int64?
    let expiresAt: Date?
    let suspended: Bool?
}

nonisolated struct TonoDevice: Codable, Identifiable, Sendable, Equatable {
    let id: String
    let name: String
    let installationId: String?
    let createdAt: Date?
    let lastSeenAt: Date?
    let confirmedAt: Date?
    let current: Bool?
    let status: String?
    /// Tailscale Device API management id used for tag/delete (not status Self.ID).
    let tailscaleNodeId: String?
    /// Wire field is `stableNodeId` (status Self.ID), not the management id.
    let tailscaleStableId: String?
    let tailscaleApiNodeId: String?
    let tailscaleIPs: [String]?

    enum CodingKeys: String, CodingKey {
        case id, name, installationId, createdAt, lastSeenAt, confirmedAt, current, status
        case tailscaleNodeId
        case tailscaleStableId = "stableNodeId"
        case tailscaleApiNodeId, tailscaleIPs
    }
}

/// Local Tailscale identity collected from `tailscale status --json` for confirm.
nonisolated struct TonoNodeIdentity: Sendable, Equatable {
    /// status Self.ID — StableNodeID
    let stableNodeId: String
    /// Optional Device API nodeId if known (usually resolved server-side)
    let nodeId: String?
    /// status Self.PublicKey. Required because StableNodeID is a client-reported
    /// audit value; the Worker must bind confirm to a server-observed identity.
    let publicKey: String
    let tailscaleIPs: [String]
}

nonisolated struct TonoEnrollment: Codable, Sendable, Equatable {
    let id: String?
    let authKey: String?
    /// Server-issued unguessable label passed to `tailscale up --hostname`.
    /// The Worker requires the same label in inventory during confirm.
    let hostname: String?
    let expiresAt: Date?
    let state: String?
}

nonisolated struct TonoTokenResponse: Codable, Sendable {
    let accessToken: String
    let refreshToken: String
}

nonisolated struct TonoAuthResponse: Codable, Sendable {
    let accessToken: String
    let refreshToken: String?
    let user: TonoUser
    let device: TonoDevice?
    let enrollment: TonoEnrollment?
}

/// The worker may wrap authentication payloads as `{ auth: ... }`; accept both
/// that final envelope and the legacy unwrapped development response.
nonisolated struct TonoAuthEnvelope: Decodable, Sendable {
    let auth: TonoAuthResponse
    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        auth = try container.decodeIfPresent(TonoAuthResponse.self, forKey: .auth)
            ?? TonoAuthResponse(from: decoder)
    }
    private enum CodingKeys: String, CodingKey { case auth }
}

nonisolated struct TonoMeResponse: Codable, Sendable { let user: TonoUser }
nonisolated struct TonoDevicesResponse: Codable, Sendable { let devices: [TonoDevice] }
nonisolated struct TonoEnrollmentResponse: Codable, Sendable { let enrollment: TonoEnrollment }
nonisolated struct TonoConfirmResponse: Codable, Sendable { let device: TonoDevice }
/// Optional control-plane route pins. Older servers omit this object and keep
/// the pre-routing behavior.
nonisolated struct TonoExitCatalogHomeSocks5: Codable, Sendable, Equatable {
    let host: String
    let port: Int
    let username: String
    let password: String

    init(
        host: String,
        port: Int,
        username: String,
        password: String
    ) {
        self.host = host
        self.port = port
        self.username = username
        self.password = password
    }

    /// A present residential directive is an egress requirement. Malformed
    /// credentials cannot be decoded as an absent route and sent via cloud.
    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        host = try container.decode(String.self, forKey: .host)
        port = try container.decode(Int.self, forKey: .port)
        username = try container.decode(String.self, forKey: .username)
        password = try container.decode(String.self, forKey: .password)
    }

    private enum CodingKeys: String, CodingKey {
        case host, port, username, password
    }
}

nonisolated struct TonoExitCatalogHomeTunnel: Codable, Sendable, Equatable {
    let homeExitId: String
    let clientUuid: String
    let exitBaseNames: [String]

    init(
        homeExitId: String,
        clientUuid: String,
        exitBaseNames: [String]
    ) {
        self.homeExitId = homeExitId
        self.clientUuid = clientUuid
        self.exitBaseNames = exitBaseNames
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        homeExitId = try container.decode(String.self, forKey: .homeExitId)
        clientUuid = try container.decode(String.self, forKey: .clientUuid)
        exitBaseNames = try container.decode([String].self, forKey: .exitBaseNames)
    }

    private enum CodingKeys: String, CodingKey {
        case homeExitId, clientUuid, exitBaseNames
    }
}

nonisolated struct TonoExitCatalogRouting: Codable, Sendable, Equatable {
    let homeProxy: String?
    let defaultProxy: String?
    let homeSocks5: TonoExitCatalogHomeSocks5?
    let homeTunnel: TonoExitCatalogHomeTunnel?

    var hasResidentialHome: Bool {
        homeTunnel != nil || homeSocks5 != nil
    }

    init(
        homeProxy: String? = nil,
        defaultProxy: String? = nil,
        homeSocks5: TonoExitCatalogHomeSocks5? = nil,
        homeTunnel: TonoExitCatalogHomeTunnel? = nil
    ) {
        self.homeProxy = homeProxy
        self.defaultProxy = defaultProxy
        self.homeSocks5 = homeSocks5
        self.homeTunnel = homeTunnel
    }

    /// An invalid default selection hint may be ignored; an invalid declared
    /// home route may not. Absence still supports ordinary cloud-only users.
    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        homeProxy = try container.decodeIfPresent(String.self, forKey: .homeProxy)
        defaultProxy = try? container.decodeIfPresent(String.self, forKey: .defaultProxy)
        homeSocks5 = try container.decodeIfPresent(
            TonoExitCatalogHomeSocks5.self,
            forKey: .homeSocks5
        )
        homeTunnel = try container.decodeIfPresent(
            TonoExitCatalogHomeTunnel.self,
            forKey: .homeTunnel
        )
    }

    private enum CodingKeys: String, CodingKey {
        case homeProxy, defaultProxy, homeSocks5, homeTunnel
    }
}
nonisolated struct TonoExitCatalogResponse: Codable, Sendable, Equatable {
    let revision: Int
    let yaml: String
    let sha256: String
    let updatedAt: Int?
    let routing: TonoExitCatalogRouting?
    let routingDigestVersion: Int?
    let routingSha256: String?
    /// A18/A17: permission to fall back on our own from a node's Reality
    /// block to its ` · hy2` block. Outside `sha256`/`routingSha256`, read on
    /// every 200. Missing or not a boolean means false; it never rejects the
    /// catalog.
    let hy2AutoSwitch: Bool

    init(
        revision: Int,
        yaml: String,
        sha256: String,
        updatedAt: Int? = nil,
        routing: TonoExitCatalogRouting? = nil,
        routingDigestVersion: Int? = nil,
        routingSha256: String? = nil,
        hy2AutoSwitch: Bool = false
    ) {
        self.revision = revision
        self.yaml = yaml
        self.sha256 = sha256
        self.updatedAt = updatedAt
        self.routing = routing
        self.routingDigestVersion = routingDigestVersion
        self.routingSha256 = routingSha256
        self.hy2AutoSwitch = hy2AutoSwitch
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        revision = try container.decode(Int.self, forKey: .revision)
        yaml = try container.decode(String.self, forKey: .yaml)
        sha256 = try container.decode(String.self, forKey: .sha256)
        updatedAt = try container.decodeIfPresent(Int.self, forKey: .updatedAt)
        routing = try container.decodeIfPresent(
            TonoExitCatalogRouting.self,
            forKey: .routing
        )
        routingDigestVersion = try container.decodeIfPresent(
            Int.self,
            forKey: .routingDigestVersion
        )
        routingSha256 = try container.decodeIfPresent(
            String.self,
            forKey: .routingSha256
        )
        hy2AutoSwitch = (try? container.decodeIfPresent(Bool.self, forKey: .hy2AutoSwitch)) ?? false
    }

    private enum CodingKeys: String, CodingKey {
        case revision, yaml, sha256, updatedAt, routing, routingDigestVersion, routingSha256, hy2AutoSwitch
    }
}
nonisolated struct TonoTrafficPolicyResponse: Codable, Sendable, Equatable {
    let revision: Int
    let json: String
    let sha256: String
    let updatedAt: Int?
    /// Ed25519 signature, standard base64, over
    /// `"tono-traffic-policy-v1\n" + json`, made offline by the holder of the
    /// policy signing key. Optional because every policy published before this
    /// existed is unsigned, and those must keep working: absent means validate
    /// against the compiled-in allowlist, which is what this build did before.
    /// Present and valid means the document's author is known, and hosts this
    /// build has never heard of may be honoured — that is what makes adding a
    /// domain a change to the server alone.
    let signature: String?
}
nonisolated struct TonoTrafficPolicy: Codable, Sendable, Equatable {
    let version: Int
    let domains: [TonoTrafficPolicyDomain]
    let mediaEndpoints: [TonoTrafficPolicyMediaEndpoint]
    /// Exact reviewed TCP IPv4 endpoints used by native WeChat HTTPDNS.
    /// These remain separate from UDP media endpoints so TCP IP routes can
    /// receive per-endpoint health fallbacks without widening UDP rules.
    let tcpEndpoints: [TonoTrafficPolicyMediaEndpoint]
    let webDomains: [TonoTrafficPolicyDomain]
    /// Version-3 suffix-level TCP direct rules. These deliberately do not
    /// resolve or pin IPs; the runtime emits exact allowlisted
    /// DOMAIN-SUFFIX rules instead.
    let directSuffixes: [TonoTrafficPolicyDomain]
    /// Version-5 signed public IPv4 literals permitted across all non-DNS TCP
    /// ports (`1...52`, `54...852`, `854...65535`). Signature-only; never
    /// admitted from unsigned policies or compiled-in allowlists.
    let tcpDirectAddresses: [String]
    /// Runtime-only authorship state. This is deliberately not part of the
    /// server JSON: it becomes true only after the detached Ed25519 signature
    /// over those exact bytes verifies locally. Carrying it with the sanitized
    /// policy prevents later runtime validation from accidentally applying the
    /// unsigned, compiled-in allowlist a second time.
    let trusted: Bool

    init(
        version: Int,
        domains: [TonoTrafficPolicyDomain],
        mediaEndpoints: [TonoTrafficPolicyMediaEndpoint],
        tcpEndpoints: [TonoTrafficPolicyMediaEndpoint] = [],
        webDomains: [TonoTrafficPolicyDomain] = [],
        directSuffixes: [TonoTrafficPolicyDomain] = [],
        tcpDirectAddresses: [String] = [],
        trusted: Bool = false
    ) {
        self.version = version
        self.domains = domains
        self.mediaEndpoints = mediaEndpoints
        self.tcpEndpoints = tcpEndpoints
        self.webDomains = webDomains
        self.directSuffixes = directSuffixes
        self.tcpDirectAddresses = tcpDirectAddresses
        self.trusted = trusted
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        version = try container.decode(Int.self, forKey: .version)
        domains = try container.decode(
            [TonoTrafficPolicyDomain].self,
            forKey: .domains
        )
        mediaEndpoints = try container.decode(
            [TonoTrafficPolicyMediaEndpoint].self,
            forKey: .mediaEndpoints
        )
        tcpEndpoints = try container.decodeIfPresent(
            [TonoTrafficPolicyMediaEndpoint].self,
            forKey: .tcpEndpoints
        ) ?? []
        webDomains = try container.decodeIfPresent(
            [TonoTrafficPolicyDomain].self,
            forKey: .webDomains
        ) ?? []
        directSuffixes = try container.decodeIfPresent(
            [TonoTrafficPolicyDomain].self,
            forKey: .directSuffixes
        ) ?? []
        tcpDirectAddresses = try container.decodeIfPresent(
            [String].self,
            forKey: .tcpDirectAddresses
        ) ?? []
        // Trust is never accepted from the document itself. The processor sets
        // it only after verifying the detached signature over the source JSON.
        trusted = false
    }

    private enum CodingKeys: String, CodingKey {
        case version, domains, mediaEndpoints, tcpEndpoints, webDomains,
             directSuffixes, tcpDirectAddresses
    }
}
nonisolated struct TonoTrafficPolicyDomain: Codable, Sendable, Equatable {
    let host: String
    let ports: [Int]
}
nonisolated struct TonoTrafficPolicyMediaEndpoint: Codable, Sendable, Equatable {
    let address: String
    let ports: [Int]
}
nonisolated struct TonoEmptyResponse: Codable, Sendable {}
nonisolated struct TonoAppRoutingResearchResponse: Codable, Sendable {
    let snapshotId: String
    let receivedAt: Int
}

/// HTTP 200 can acknowledge a stored replay OR decline storage. Only the former
/// may advance the uploader's cursor. Older stored receipts omit `stored`.
nonisolated struct TonoDiagnosticsLogSegmentResponse: Codable, Sendable {
    nonisolated struct Segment: Codable, Sendable {
        let id: String
        let receivedAt: Int
    }
    let segment: Segment
    let stored: Bool?

    var wasStored: Bool {
        stored != false && !segment.id.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && segment.id != "not-stored"
    }
}

/// Periodic ops heartbeat. Same wire shape as Windows `telemetry/windows`.
nonisolated struct TonoTelemetryWindowReport: Encodable, Sendable {
    let schemaVersion: Int
    let kind: String
    let windowStartMs: Int64
    let windowEndMs: Int64
    let appVersion: String
    let osVersion: String
    let osArch: String
    let uiState: String
    let accountState: String
    let selectedServer: String?
    let catalogRevision: Int?
    let killSwitchMode: String?
    let killSwitchWanted: Bool?
    let killSwitchLive: Bool?
    let dnsEnabled: Bool?
    var exitDelayMs: Int64? = nil
    var tcpDelayMs: Int64? = nil
    var exitDelayAtMs: Int64? = nil
    var tcpDelayAtMs: Int64? = nil
    /// Named rather than guessed from `osVersion` on the Worker: the guess is for clients that predate the field.
    var platform: String? = "macos"
    /// Bytes attributed to each route over this window — a delta since the
    /// window that was last accepted, not a lifetime total.
    var bytesByRoute: TonoBytesByRoute? = nil
    var routeBytesInterval: TonoRouteBytesInterval? = nil
    let eventCount: Int
    let eventsDropped: Int
    let events: [TonoTelemetryEvent]

    enum CodingKeys: String, CodingKey {
        case schemaVersion, kind, windowStartMs, windowEndMs, appVersion, osVersion
        case osArch, uiState, accountState, selectedServer, catalogRevision
        case killSwitchMode, killSwitchWanted, killSwitchLive, dnsEnabled
        case exitDelayMs, tcpDelayMs, exitDelayAtMs, tcpDelayAtMs, platform
        case bytesByRoute, routeBytesInterval
        case eventCount, eventsDropped, events
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(schemaVersion, forKey: .schemaVersion)
        try container.encode(kind, forKey: .kind)
        try container.encode(windowStartMs, forKey: .windowStartMs)
        try container.encode(windowEndMs, forKey: .windowEndMs)
        try container.encode(appVersion, forKey: .appVersion)
        try container.encode(osVersion, forKey: .osVersion)
        try container.encode(osArch, forKey: .osArch)
        try container.encode(uiState, forKey: .uiState)
        try container.encode(accountState, forKey: .accountState)
        if let selectedServer { try container.encode(selectedServer, forKey: .selectedServer) }
        if let catalogRevision { try container.encode(catalogRevision, forKey: .catalogRevision) }
        if let killSwitchMode { try container.encode(killSwitchMode, forKey: .killSwitchMode) }
        if let killSwitchWanted { try container.encode(killSwitchWanted, forKey: .killSwitchWanted) }
        if let killSwitchLive { try container.encode(killSwitchLive, forKey: .killSwitchLive) }
        if let dnsEnabled { try container.encode(dnsEnabled, forKey: .dnsEnabled) }
        if let exitDelayMs { try container.encode(exitDelayMs, forKey: .exitDelayMs) }
        if let tcpDelayMs { try container.encode(tcpDelayMs, forKey: .tcpDelayMs) }
        if let exitDelayAtMs { try container.encode(exitDelayAtMs, forKey: .exitDelayAtMs) }
        if let tcpDelayAtMs { try container.encode(tcpDelayAtMs, forKey: .tcpDelayAtMs) }
        if let platform { try container.encode(platform, forKey: .platform) }
        if let bytesByRoute { try container.encode(bytesByRoute, forKey: .bytesByRoute) }
        if let routeBytesInterval { try container.encode(routeBytesInterval, forKey: .routeBytesInterval) }
        try container.encode(eventCount, forKey: .eventCount)
        try container.encode(eventsDropped, forKey: .eventsDropped)
        try container.encode(events, forKey: .events)
    }
}

nonisolated struct TonoTelemetryEvent: Encodable, Sendable {
    let ts: Int64
    let kind: String
    var stage: String? = nil
    var error: String? = nil
    var node: String? = nil
    var action: String? = nil
    var reason: String? = nil
    var probe: String? = nil
    var from: String? = nil
    var to: String? = nil
    var mode: String? = nil
    var reference: String? = nil
    var elapsedMs: Int64? = nil
    var delayMs: Int64? = nil
    var counter: Int64? = nil
    var restartCount: Int64? = nil
    var oldPid: Int64? = nil
    var newPid: Int64? = nil
    var revision: Int64? = nil
    var domains: Int64? = nil
    var media: Int64? = nil
    var webDomains: Int64? = nil
    var wechatTcp: Int64? = nil
    var webTcp: Int64? = nil
    var udp: Int64? = nil
    var endpoints: Int64? = nil
    var eventCount: Int64? = nil
    var bytes: Int64? = nil
    /// Session totals in each direction at the moment a connection closed.
    /// Separate from `bytes`, which counts one thing on other event kinds.
    var bytesUp: Int64? = nil
    var bytesDown: Int64? = nil
    var wanted: Bool? = nil
    var live: Bool? = nil
    var generation: Int64? = nil
    var outcome: String? = nil
    var code: String? = nil
    var updateResume: Bool? = nil
    var transport: String? = nil

    enum CodingKeys: String, CodingKey {
        case ts, kind, stage, error, node, action, reason, probe, from, to, mode
        case reference, elapsedMs, delayMs, counter, restartCount, oldPid, newPid
        case revision, domains, media, webDomains, wechatTcp, webTcp, udp
        case endpoints, eventCount, bytes, bytesUp, bytesDown
        case wanted, live, generation, outcome
        case code, updateResume, transport
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(ts, forKey: .ts)
        try container.encode(kind, forKey: .kind)
        try container.encodeIfPresent(stage, forKey: .stage)
        try container.encodeIfPresent(error, forKey: .error)
        try container.encodeIfPresent(node, forKey: .node)
        try container.encodeIfPresent(action, forKey: .action)
        try container.encodeIfPresent(reason, forKey: .reason)
        try container.encodeIfPresent(probe, forKey: .probe)
        try container.encodeIfPresent(from, forKey: .from)
        try container.encodeIfPresent(to, forKey: .to)
        try container.encodeIfPresent(mode, forKey: .mode)
        try container.encodeIfPresent(reference, forKey: .reference)
        try container.encodeIfPresent(elapsedMs, forKey: .elapsedMs)
        try container.encodeIfPresent(delayMs, forKey: .delayMs)
        try container.encodeIfPresent(counter, forKey: .counter)
        try container.encodeIfPresent(restartCount, forKey: .restartCount)
        try container.encodeIfPresent(oldPid, forKey: .oldPid)
        try container.encodeIfPresent(newPid, forKey: .newPid)
        try container.encodeIfPresent(revision, forKey: .revision)
        try container.encodeIfPresent(domains, forKey: .domains)
        try container.encodeIfPresent(media, forKey: .media)
        try container.encodeIfPresent(webDomains, forKey: .webDomains)
        try container.encodeIfPresent(wechatTcp, forKey: .wechatTcp)
        try container.encodeIfPresent(webTcp, forKey: .webTcp)
        try container.encodeIfPresent(udp, forKey: .udp)
        try container.encodeIfPresent(endpoints, forKey: .endpoints)
        try container.encodeIfPresent(eventCount, forKey: .eventCount)
        try container.encodeIfPresent(bytes, forKey: .bytes)
        try container.encodeIfPresent(bytesUp, forKey: .bytesUp)
        try container.encodeIfPresent(bytesDown, forKey: .bytesDown)
        try container.encodeIfPresent(wanted, forKey: .wanted)
        try container.encodeIfPresent(live, forKey: .live)
        try container.encodeIfPresent(generation, forKey: .generation)
        try container.encodeIfPresent(outcome, forKey: .outcome)
        try container.encodeIfPresent(code, forKey: .code)
        try container.encodeIfPresent(updateResume, forKey: .updateResume)
        try container.encodeIfPresent(transport, forKey: .transport)
    }
}

nonisolated struct TonoTelemetryWindowRequest: Encodable, Sendable {
    let window: TonoTelemetryWindowReport
}

/// One failed connect attempt, sent the moment it happens, in the shape
/// `telemetry/failures` accepts. The window would carry the same event twenty
/// minutes later; the operator asking "why can't this person connect" needs it
/// now. Nothing here is typed by a person, and the Worker bounds every field.
nonisolated struct TonoConnectFailureReport: Encodable, Sendable {
    let ts: Int64
    let stage: String
    let code: String
    var error: String? = nil
    let node: String
    let appVersion: String
    let osVersion: String
    let osArch: String
    var platform: String = "macos"
    var coreErrors: [String]? = nil
    var tcpDelayMs: Int64? = nil
    var exitDelayMs: Int64? = nil
    var transport: String? = nil
}

nonisolated struct TonoConnectFailureReceipt: Decodable, Sendable {
    let accepted: Bool
}

nonisolated struct TonoPathLatency: Sendable {
    var exitDelayMs: Int64? = nil
    var tcpDelayMs: Int64? = nil
    var exitDelayAtMs: Int64? = nil
    var tcpDelayAtMs: Int64? = nil
}

nonisolated struct TonoTelemetryWindowReceipt: Decodable, Sendable {
    let id: String
    let receivedAt: Int?
    let routeBytesIntervalVersion: Int?
}

nonisolated enum TonoDeviceActionName: String, Codable, Sendable {
    case diagnosticSnapshot = "diagnostic_snapshot"
    case claudeTrafficSnapshot = "claude_traffic_snapshot"
    case refreshCatalog = "refresh_catalog"
    case retryProtection = "retry_protection"
}
nonisolated struct TonoDeviceAction: Codable, Identifiable, Sendable {
    let id: String
    let action: TonoDeviceActionName
    let expiresAt: Int
}
nonisolated struct TonoDeviceActionsResponse: Codable, Sendable { let actions: [TonoDeviceAction] }
nonisolated struct TonoDiagnosticSnapshot: Codable, Sendable {
    let appVersion: String
    let build: String
    let connected: Bool
    let connecting: Bool
    let disconnecting: Bool
    let protectionBlocked: Bool
    let killSwitchArmed: Bool
    let utunPresent: Bool
    let protectedDNSConfigured: Bool
    let selectedExit: String
    let connectionStage: String
    let reconnectAttempt: Int
    let lastErrorCategory: String?
    /// Fixed label from `CrashSummary.labels` when the previous run of this
    /// session crashed. The control plane whitelists the same set.
    let lastCrashLabel: String?
    /// Revision of the managed exit catalog this client is actually running,
    /// or nil before one has been installed.
    ///
    /// The control plane has accepted this field all along and the periodic
    /// telemetry window sent a hardcoded nil, so operations could not answer
    /// "have clients picked up the catalog I just published" — the question that
    /// matters immediately after every publish, and the one that was guessed at
    /// wrongly during an incident because the only values in the database were
    /// stale leftovers from a reporting path that no longer runs.
    let catalogRevision: Int?
}
nonisolated struct TonoClaudeTrafficResearchEntry: Codable, Sendable {
    let service: String
    let client: String
    let host: String
    let network: String
    let port: Int
    let route: String
    let connections: Int
    let upBytes: Int64
    let downBytes: Int64
}
nonisolated struct TonoClaudeTrafficResearchSnapshot: Codable, Sendable {
    let observedSince: Int
    let droppedEndpointCount: Int
    let observedConnectionCount: Int
    let identifiedProcessConnectionCount: Int
    let proxiedConnectionCount: Int
    /// Official Claude/Anthropic connections whose live chain explicitly
    /// contained the residential outbound. Kept separate from generic proxy.
    let residentialConnectionCount: Int
    let directConnectionCount: Int
    let blockedConnectionCount: Int
    let directRouteAttemptCount: Int
    let managedDirectRouteCount: Int
    let unclassifiedRouteCount: Int
    let unsafeProtectionObservationCount: Int
    let webManagedDirectConnectionCount: Int
    let weChatConnectionCount: Int
    let weChatManagedDirectConnectionCount: Int
    let weChatProxiedConnectionCount: Int
    let weChatBlockedConnectionCount: Int
    let weChatEndpointUnknownProcessConnectionCount: Int
    let unknownManagedDirectConnectionCount: Int
    let otherManagedDirectConnectionCount: Int
    let protectedDirectConnectionCount: Int
    let connectionLimitReached: Bool
    let connected: Bool
    let killSwitchArmed: Bool
    let tunPresent: Bool
    let protectedDNSConfigured: Bool
    let exitIdentityConsistency: String
    let physicalBypassProbe: String
    let entries: [TonoClaudeTrafficResearchEntry]
}
nonisolated struct TonoDeviceActionResult: Codable, Sendable {
    let outcome: String
    let message: String?
    let snapshot: TonoDiagnosticSnapshot?
    let trafficResearch: TonoClaudeTrafficResearchSnapshot?
}
nonisolated struct TonoDeviceActionResultResponse: Codable, Sendable { let action: TonoDeviceAction }

nonisolated struct TonoAuthMethod: Codable, Sendable, Equatable {
    let enabled: Bool
    let clientId: String?
    /// Email only, global and never about one address (decision 138): the
    /// registration mode (false is invite-only), open registration paused
    /// because today's new-address budget is spent, and a recent failure of
    /// the mail provider. Absent from older control planes.
    var publicSignup: Bool? = nil
    var signupPaused: Bool? = nil
    var deliveryDegraded: Bool? = nil
}

nonisolated struct TonoAuthMethodsResponse: Codable, Sendable, Equatable {
    let email: TonoAuthMethod
    let apple: TonoAuthMethod
    let google: TonoAuthMethod
}

nonisolated struct TonoEmailStartRequest: Codable, Sendable {
    let email: String
    let deviceName: String
    let installationId: String
}

nonisolated struct TonoEmailChallengeResponse: Codable, Sendable, Equatable {
    let challengeId: String
    let expiresIn: Int
    let message: String
    /// The same global values as `auth/methods`, read after this request.
    var publicSignup: Bool? = nil
    var signupPaused: Bool? = nil
}

nonisolated struct TonoEmailVerifyRequest: Codable, Sendable {
    let challengeId: String
    let code: String
}

nonisolated struct TonoOIDCChallengeRequest: Codable, Sendable {
    let provider: String
    let deviceName: String
    let installationId: String
}

nonisolated struct TonoOIDCChallengeResponse: Codable, Sendable, Equatable {
    let challengeId: String
    let nonce: String
    let expiresIn: Int
    let audience: String
}

nonisolated struct TonoOIDCVerifyRequest: Codable, Sendable {
    let provider: String
    let challengeId: String
    let idToken: String
}

nonisolated struct TonoRefreshRequest: Codable, Sendable { let refreshToken: String }
nonisolated struct TonoLogoutRequest: Codable, Sendable { let refreshToken: String? }
nonisolated struct TonoEnrollmentRequest: Codable, Sendable { let installationId: String }
/// Confirm body uses the three distinct Tailscale identities:
/// - stableNodeId: status Self.ID (stable)
/// - nodeId: Device API nodeId when known (optional on client)
/// - publicKey: status Self.PublicKey for inventory disambiguation
/// Worker resolves the management device id from the tailnet inventory.
nonisolated struct TonoConfirmRequest: Codable, Sendable {
    let stableNodeId: String
    let nodeId: String?
    let publicKey: String
    let tailscaleIPs: [String]
}

nonisolated enum TonoCoding {
    nonisolated static func decoder() -> JSONDecoder {
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .custom { decoder in
            let container = try decoder.singleValueContainer()
            if let seconds = try? container.decode(Double.self) {
                return Date(timeIntervalSince1970: seconds)
            }
            let value = try container.decode(String.self)
            let fractional = ISO8601DateFormatter()
            fractional.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
            if let date = fractional.date(from: value) ?? ISO8601DateFormatter().date(from: value) {
                return date
            }
            throw DecodingError.dataCorruptedError(in: container, debugDescription: "Invalid Tono date")
        }
        return decoder
    }

    nonisolated static func encoder() -> JSONEncoder {
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        return encoder
    }
}
