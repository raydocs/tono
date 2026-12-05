import CryptoKit
import Foundation

nonisolated extension ConfigPipeline {
    /// Compiling a graph is not session readiness: the Helper independently
    /// binds its digest and admits physical grants under the release generation.
    static func buildThreeTierSingBoxRuntime(
        overlay: OverlayConfig,
        nodes: [ProxyNode],
        physicalInterface: String,
        fakeIPSlot: Int = 0,
        variant: ThreeTierRoutingContract.Variant = .threeTier
    ) throws -> OwnedSingBoxRuntime {
        guard overlay.claudeHomeSocks5 != nil, overlay.tonoTransport == nil else { throw SingBoxError.unsupportedPolicy }
        let graphNodes: [ProxyNode]
        if variant == .threeTier {
            graphNodes = nodes.filter { $0.type == .vless }
            guard !graphNodes.isEmpty else { throw SingBoxError.unsupportedPolicy }
        } else {
            graphNodes = nodes
        }
        let compiled = try buildSingBoxRuntime(overlay: overlay, nodes: graphNodes, directPlan: nil, fakeIPSlot: fakeIPSlot)
        guard var runtime = try JSONSerialization.jsonObject(with: compiled.runtimeJSON) as? [String: Any],
              var outbounds = runtime["outbounds"] as? [[String: Any]],
              let dns = runtime["dns"] as? [String: Any], let servers = dns["servers"] as? [[String: Any]],
              let fakeRange = servers.first?["inet4_range"] as? String else { throw SingBoxError.unsupportedPolicy }
        let graph = try ThreeTierRoutingContract.graph(home: homeResidentialProxyName,
            physicalInterface: physicalInterface, fakeRange: fakeRange, variant: variant)
        let directTag = variant == .threeTier ? ThreeTierRoutingContract.direct : ThreeTierRoutingContract.aiHomeDirect
        // Only the selected cloud selector survives. In particular, do not
        // carry stable LAN/direct or a Home alias into a different graph.
        outbounds.removeAll { $0["type"] as? String == "direct"
            || ($0["type"] as? String == "selector" && $0["tag"] as? String != exitGroupName) }
        guard !outbounds.contains(where: { $0["tag"] as? String == directTag }),
              let direct = graph["direct_outbound"] as? [String: Any] else { throw SingBoxError.unsupportedPolicy }
        outbounds.append(direct)
        runtime["outbounds"] = outbounds
        runtime["route"] = graph["route"]
        runtime["dns"] = graph["dns"]
        guard variant == .threeTier ? ThreeTierRoutingContract.admits(runtime)
                : ThreeTierRoutingContract.admitsAIHome(runtime) else { throw SingBoxError.unsupportedPolicy }
        let data = try JSONSerialization.data(withJSONObject: runtime, options: [.sortedKeys])
        guard data.count <= 8 * 1024 * 1024 else { throw SingBoxError.unsupportedPolicy }
        return OwnedSingBoxRuntime(runtimeJSON: data,
            runtimeSHA256: SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined(),
            dialEndpoints: compiled.dialEndpoints,
            directEndpoints: [.init(address: "223.5.5.5", port: 443, transport: "tcp")],
            unavailableNodes: compiled.unavailableNodes)
    }
}
