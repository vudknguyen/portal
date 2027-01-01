import AppKit
import SwiftUI

struct ContainersView: View {
    @Environment(Store.self) private var store
    @State private var selection: String?
    @State private var search = ""
    @State private var runningOnly = false
    /// Only what agents started and then left running.
    @State private var leftBehindOnly = false
    /// Stacks whose containers are folded away.
    @State private var collapsed: Set<String> = []

    private var shown: [ContainerItem] {
        store.containers.filter { c in
            (!runningOnly || c.running)
                && (!leftBehindOnly || c.leftBehind)
                && (search.isEmpty || c.name.localizedCaseInsensitiveContains(search)
                    || c.image.localizedCaseInsensitiveContains(search))
        }
    }

    /// Compose stacks first, each as a group; the rest under one heading.
    private var groups: [(stack: String?, items: [ContainerItem])] {
        let byProject = Dictionary(grouping: shown) { $0.project ?? "" }
        return byProject.keys.sorted { ($0.isEmpty ? 1 : 0, $0) < ($1.isEmpty ? 1 : 0, $1) }.map { key in
            (key.isEmpty ? nil : key, byProject[key]!)
        }
    }

    /// A stack is selected under this name, a container under its ID.
    static func key(stack: String) -> String { "stack:" + stack }

    var body: some View {
        HSplitView {
            list.frame(minWidth: 340, idealWidth: 430, maxWidth: .infinity, maxHeight: .infinity)
            if let selected = store.containers.first(where: { $0.id == selection }) {
                ContainerDetail(container: selected, select: { selection = $0 })
                    .id(selected.id)
                    .frame(minWidth: 380, idealWidth: 560, maxWidth: .infinity, maxHeight: .infinity)
            } else if let stack = store.containers.compactMap(\.project).first(where: {
                ContainersView.key(stack: $0) == selection
            }) {
                StackDetail(stack: stack, select: { selection = $0 })
                    .frame(minWidth: 380, idealWidth: 560, maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .searchable(text: $search, placement: .toolbar, prompt: "Name or image")
        .toolbar {
            ToolbarItem {
                Toggle(isOn: $leftBehindOnly) {
                    Label("Left by agents", systemImage: "person.crop.circle.badge.questionmark")
                }
                .help("Show only what coding agents started and left running")
            }
            ToolbarItem {
                Toggle(isOn: $runningOnly) { Label("Running only", systemImage: "play.circle") }
                    .help("Show running containers only")
            }
        }
        .onChange(of: store.containers.count) {
            // Debugging aid, with PORTAL_SNAPSHOT: open this container.
            if let name = ProcessInfo.processInfo.environment["PORTAL_SELECT"], selection == nil {
                selection =
                    store.containers.first { $0.name == name }?.id
                    ?? (store.containers.contains { $0.project == name } ? ContainersView.key(stack: name) : nil)
            }
        }
        .navigationTitle("Containers")
        .navigationSubtitle("\(store.containers.filter(\.running).count) of \(store.containers.count) running")
    }

    @ViewBuilder private var list: some View {
        if store.containers.isEmpty {
            ContentUnavailableView {
                Label("No containers", systemImage: "shippingbox")
            } description: {
                Text("Start one from a terminal:")
                Text(
                    store.defaultDocker
                        ? "docker run -d -p 8080:80 nginx" : "docker --context portal run -d -p 8080:80 nginx"
                )
                .font(.system(.callout, design: .monospaced))
                .textSelection(.enabled)
            }
        } else if shown.isEmpty {
            ContentUnavailableView.search(text: search)
        } else {
            List(selection: $selection) {
                ForEach(groups, id: \.stack) { group in
                    if let stack = group.stack {
                        // The stack's own row: select it for its network map.
                        StackRow(
                            stack: stack, members: store.containers.filter { $0.project == stack },
                            collapsed: collapsed.contains(stack)
                        ) {
                            collapsed.formSymmetricDifference([stack])
                        }
                        .tag(ContainersView.key(stack: stack))
                        if !collapsed.contains(stack) {
                            ForEach(group.items) { container in
                                ContainerRow(container: container).padding(.leading, 18).tag(container.id)
                            }
                        }
                    } else {
                        SwiftUI.Section(groups.count > 1 ? "Other containers" : "Containers") {
                            ForEach(group.items) { container in
                                ContainerRow(container: container).tag(container.id)
                            }
                        }
                    }
                }
            }
            .listStyle(.inset)
        }
    }
}

struct StatusDot: View {
    let container: ContainerItem

    var body: some View {
        Circle()
            .fill(
                container.paused
                    ? Color.orange
                    : container.running ? Color.green : container.failed ? Color.red : Color.secondary.opacity(0.4)
            )
            .frame(width: 9, height: 9)
            .help(container.status)
    }
}

/// Which coding agent started something, and a mark when that agent has
/// since ended and left it running.
struct AgentBadge: View {
    let agent: String
    var gone = false

    var body: some View {
        HStack(spacing: 3) {
            Image(systemName: "sparkles")
            Text(agent)
            if gone {
                Text("· gone").foregroundStyle(.orange)
            }
        }
        .font(.caption)
        .foregroundStyle(.secondary)
        .lineLimit(1)
        .help(gone ? "Started by \(agent), which has since ended; Clean-up rules may stop it" : "Started by \(agent)")
    }
}

/// An image built for another processor (amd64), which runs with Rosetta.
struct ArchBadge: View {
    let arch: String

    var body: some View {
        Text(arch)
            .font(.caption2.weight(.medium))
            .padding(.horizontal, 4)
            .padding(.vertical, 1)
            .overlay(RoundedRectangle(cornerRadius: 3).stroke(.secondary.opacity(0.6), lineWidth: 0.5))
            .foregroundStyle(.secondary)
            .fixedSize()
            .help("An \(arch) (Intel) image: it runs with Rosetta, slower than an arm64 one")
    }
}

/// A Compose stack in the list: how much of it runs, and all of it started
/// or stopped at once.
struct StackRow: View {
    @Environment(Store.self) private var store
    let stack: String
    let members: [ContainerItem]
    let collapsed: Bool
    let toggle: () -> Void

    var body: some View {
        let running = members.filter(\.running).count
        let sleeping = members.contains(where: \.sleeping)
        // Who the stack is running for, or who started it last when it is
        // stopped; one left behind by its agent first, as that wants notice.
        let agentMember =
            members.first { $0.leftBehind } ?? members.first { $0.agent != nil && $0.running }
            ?? (running == 0 ? StackOrigin.latest(members) : nil)
        HStack(spacing: 8) {
            Button(action: toggle) {
                Image(systemName: collapsed ? "chevron.right" : "chevron.down").font(.caption.weight(.semibold)).frame(
                    width: 12)
            }
            .buttonStyle(.borderless)
            .help(collapsed ? "Show its containers" : "Hide its containers")
            Image(systemName: "square.stack.3d.up").foregroundStyle(.secondary)
            Text(stack).fontWeight(.semibold).lineLimit(1)
            if let agentMember, let agent = agentMember.agent {
                AgentBadge(agent: agent, gone: agentMember.leftBehind)
            }
            Spacer(minLength: 8)
            if sleeping {
                Image(systemName: "moon.zzz.fill").foregroundStyle(.indigo)
                    .help("Asleep: it uses no CPU, and wakes by itself when one of its ports or containers is used")
            }
            Text(sleeping ? "asleep" : "\(running) of \(members.count) running").font(.caption).foregroundStyle(
                .secondary
            ).lineLimit(1)
            if members.contains(where: { store.busy.contains($0.id) }) {
                ProgressView().controlSize(.small).frame(width: 44)
            } else {
                HStack(spacing: 6) {
                    Button {
                        store.perform("start", onStack: members)
                    } label: {
                        Image(systemName: "play.fill")
                    }
                    .help("Start the stack")
                    .disabled(running == members.count)
                    Button {
                        store.perform("stop", onStack: members)
                    } label: {
                        Image(systemName: "stop.fill")
                    }
                    .help("Stop the stack")
                    .disabled(running == 0)
                }
                .buttonStyle(.borderless)
                .frame(width: 44)
            }
        }
        .padding(.vertical, 4)
        .contextMenu {
            Button("Start All") { store.perform("start", onStack: members) }.disabled(running == members.count)
            Button("Stop All") { store.perform("stop", onStack: members) }.disabled(running == 0)
            Divider()
            if sleeping {
                Button("Wake") { store.sleep(stack: stack, false) }
            } else {
                Button("Sleep") { store.sleep(stack: stack, true) }.disabled(running == 0)
            }
        }
    }
}

/// A heading in a detail pane.
struct Heading: View {
    let title: String
    var note = ""

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Text(title).font(.headline)
            Text(note).font(.callout.monospacedDigit()).foregroundStyle(.secondary).textSelection(.enabled)
        }
    }
}

/// Another container, as a line that opens it.
struct PeerRow: View {
    let peer: ContainerItem
    let address: String
    let select: (String) -> Void

    var body: some View {
        Button {
            select(peer.id)
        } label: {
            HStack(spacing: 8) {
                StatusDot(container: peer)
                Text(peer.service ?? peer.name).lineLimit(1)
                if peer.service != nil {
                    Text(peer.name).foregroundStyle(.secondary).lineLimit(1)
                }
                Spacer(minLength: 8)
                Text(address).font(.callout.monospacedDigit()).foregroundStyle(.secondary)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .opacity(peer.running ? 1 : 0.55)
        .help(peer.running ? "Show \(peer.name)" : "\(peer.name) is not running")
    }
}

/// Who a container can talk to: the containers that share a network with
/// it, by the names they answer to there, and the ports open on this Mac.
struct ConnectionsView: View {
    @Environment(Store.self) private var store
    let container: ContainerItem
    let select: (String) -> Void

    var body: some View {
        let reachable = Set(container.networks.flatMap { store.peers(of: container, on: $0.network) }.map(\.id))
        let apart = store.containers.filter {
            $0.id != container.id && $0.project != nil && $0.project == container.project && !reachable.contains($0.id)
        }
        ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                if !container.ports.isEmpty {
                    VStack(alignment: .leading, spacing: 6) {
                        Heading(title: "From this Mac")
                        ForEach(container.ports, id: \.self) { port in
                            HStack(spacing: 6) {
                                Link(
                                    "localhost:\(String(port.host))",
                                    destination: URL(string: "http://localhost:\(port.host)")!)
                                Text("→ port \(String(port.container)) in the container").foregroundStyle(.secondary)
                            }
                            .font(.callout.monospacedDigit())
                        }
                    }
                }
                if container.networks.isEmpty {
                    Text("This container is on no network.").foregroundStyle(.secondary)
                }
                ForEach(container.networks, id: \.self) { attachment in
                    let peers = store.peers(of: container, on: attachment.network)
                    VStack(alignment: .leading, spacing: 6) {
                        Heading(title: attachment.network, note: attachment.address)
                        if peers.isEmpty {
                            Text("No other container is on this network.").font(.callout).foregroundStyle(.secondary)
                        }
                        ForEach(peers) { peer in
                            PeerRow(
                                peer: peer,
                                address: peer.networks.first { $0.network == attachment.network }?.address ?? "",
                                select: select)
                        }
                    }
                }
                if !apart.isEmpty {
                    VStack(alignment: .leading, spacing: 6) {
                        Heading(title: "Out of reach")
                        ForEach(apart) { peer in
                            PeerRow(
                                peer: peer, address: peer.networks.map(\.network).joined(separator: ", "),
                                select: select)
                        }
                    }
                }
            }
            .padding(14)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .background(Color(nsColor: .textBackgroundColor))
    }
}

/// Lays views out in a row, moving on to a new row when one is full.
struct Flow: Layout {
    var spacing: CGFloat = 6

    private func rows(_ subviews: Subviews, width: CGFloat) -> (size: CGSize, origins: [CGPoint]) {
        var (x, y, height, widest): (CGFloat, CGFloat, CGFloat, CGFloat) = (0, 0, 0, 0)
        var origins: [CGPoint] = []
        for view in subviews {
            let size = view.sizeThatFits(.unspecified)
            if x > 0 && x + size.width > width {
                (x, y, height) = (0, y + height + spacing, 0)
            }
            origins.append(CGPoint(x: x, y: y))
            x += size.width + spacing
            (height, widest) = (max(height, size.height), max(widest, x - spacing))
        }
        return (CGSize(width: widest, height: y + height), origins)
    }

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        rows(subviews, width: proposal.width ?? .infinity).size
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        for (view, origin) in zip(subviews, rows(subviews, width: bounds.width).origins) {
            view.place(at: CGPoint(x: bounds.minX + origin.x, y: bounds.minY + origin.y), proposal: .unspecified)
        }
    }
}

/// The colours networks are told apart by, in the order of their names.
enum NetworkColor {
    static let all: [Color] = [.blue, .orange, .green, .purple, .pink, .teal, .yellow, .red]
    static func of(_ network: String, in networks: [String]) -> Color {
        all[(networks.firstIndex(of: network) ?? 0) % all.count]
    }
}

/// A container as a small label: its service name inside its own stack,
/// its full name, in italics, outside it.
struct Chip: View {
    let node: ContainerItem
    let stack: String
    var chosen = false
    /// Networks to mark it with, as dots.
    var dots: [Color] = []
    let action: () -> Void
    /// Text on the chosen chip, which is filled with the text colour.
    private let ink = Color(nsColor: .textBackgroundColor)

    var body: some View {
        Button(action: action) {
            HStack(spacing: 5) {
                if node.project == stack {
                    Text(node.service ?? node.name)
                } else {
                    Text(node.name).italic()
                }
                if let port = node.ports.first {
                    Text(":\(String(port.host))").font(.caption.monospacedDigit()).foregroundStyle(
                        chosen ? ink : Color.secondary)
                }
                ForEach(Array(dots.enumerated()), id: \.offset) { Circle().fill($0.element).frame(width: 7, height: 7) }
            }
            .fontWeight(chosen ? .semibold : .regular)
            .foregroundStyle(chosen ? ink : Color.primary)
            .lineLimit(1)
            .padding(.horizontal, 9)
            .padding(.vertical, 5)
            .background(chosen ? Color.primary : Color.secondary.opacity(0.22), in: RoundedRectangle(cornerRadius: 6))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .opacity(node.running || chosen ? 1 : 0.55)
        .help(
            ([node.name + (node.running ? "" : " (not running)")] + node.networks.map { "\($0.network)  \($0.address)" })
                .joined(separator: "\n"))
    }
}

/// By network: a card for each network with the containers on it. A dot on
/// a container marks another network it is also on.
struct NetworkCards: View {
    @Environment(Store.self) private var store
    let nodes: [ContainerItem]
    let networks: [String]
    let stack: String
    let short: (String) -> String
    let pick: (ContainerItem) -> Void

    var body: some View {
        LazyVGrid(
            columns: [GridItem(.adaptive(minimum: 250), spacing: 12, alignment: .top)], alignment: .leading, spacing: 12
        ) {
            ForEach(networks, id: \.self) { network in
                let color = NetworkColor.of(network, in: networks)
                VStack(alignment: .leading, spacing: 9) {
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Text(short(network)).fontWeight(.semibold).foregroundStyle(color).lineLimit(1).help(network)
                        Text(store.networks.first { $0.name == network }?.subnet ?? "").font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                    Flow {
                        ForEach(nodes.filter { $0.networks.contains { $0.network == network } }) { node in
                            let others = node.networks.map(\.network).filter { $0 != network && networks.contains($0) }
                            Chip(node: node, stack: stack, dots: others.map { NetworkColor.of($0, in: networks) }) {
                                pick(node)
                            }
                        }
                    }
                }
                .padding(11)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(.quaternary.opacity(0.35), in: RoundedRectangle(cornerRadius: 8))
                .overlay(alignment: .top) {
                    UnevenRoundedRectangle(topLeadingRadius: 8, topTrailingRadius: 8).fill(color).frame(height: 3)
                }
            }
        }
    }
}

/// Where the lines in `ServiceReach` join: the card (under ""), each
/// network's name (under the network), and its containers (under "to " and the network).
struct Joints: PreferenceKey {
    static var defaultValue: [String: Anchor<CGRect>] = [:]
    static func reduce(value: inout [String: Anchor<CGRect>], nextValue: () -> [String: Anchor<CGRect>]) {
        value.merge(nextValue()) { $1 }
    }
}

/// By service: one container, and for each network it is on the containers
/// it reaches there; then its ports on this Mac.
struct ServiceReach: View {
    let nodes: [ContainerItem]
    let networks: [String]
    let stack: String
    let short: (String) -> String
    @Binding var focus: String?
    let open: (String) -> Void

    var body: some View {
        let chosen = nodes.first { $0.id == focus } ?? nodes.first
        VStack(alignment: .leading, spacing: 16) {
            Flow {
                ForEach(nodes) { node in
                    Chip(node: node, stack: stack, chosen: node.id == chosen?.id) { focus = node.id }
                }
            }
            if let chosen {
                let mine = chosen.networks.map(\.network).filter { networks.contains($0) }
                HStack(alignment: .center, spacing: 0) {
                    Button {
                        open(chosen.id)
                    } label: {
                        VStack(alignment: .leading, spacing: 4) {
                            HStack(spacing: 7) {
                                StatusDot(container: chosen)
                                Text(chosen.project == stack ? chosen.service ?? chosen.name : chosen.name).font(
                                    .headline
                                ).lineLimit(1)
                            }
                            Text(chosen.name).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                        }
                        .padding(12)
                        .frame(width: 150, alignment: .leading)
                        .background(.quaternary.opacity(0.35), in: RoundedRectangle(cornerRadius: 9))
                        .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(.secondary.opacity(0.5)))
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help("Show \(chosen.name)")
                    .anchorPreference(key: Joints.self, value: .bounds) { ["": $0] }
                    // Room for the curves from the card to each network.
                    Color.clear.frame(width: 56, height: 1)
                    Grid(alignment: .leading, horizontalSpacing: 26, verticalSpacing: 12) {
                        ForEach(mine, id: \.self) { network in
                            let color = NetworkColor.of(network, in: networks)
                            let peers = nodes.filter { node in
                                node.id != chosen.id && node.networks.contains { $0.network == network }
                            }
                            GridRow(alignment: .center) {
                                Text(short(network))
                                    .font(.callout.weight(.semibold))
                                    .foregroundStyle(color)
                                    .lineLimit(1)
                                    .fixedSize()
                                    .padding(.horizontal, 10)
                                    .padding(.vertical, 5)
                                    .background(color.opacity(0.2), in: Capsule())
                                    .help(network)
                                    .anchorPreference(key: Joints.self, value: .bounds) { [network: $0] }
                                if peers.isEmpty {
                                    Text("nobody else").foregroundStyle(.secondary)
                                } else {
                                    Flow {
                                        ForEach(peers) { peer in
                                            Chip(node: peer, stack: stack) { focus = peer.id }
                                        }
                                    }
                                    .anchorPreference(key: Joints.self, value: .bounds) { ["to " + network: $0] }
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                }
                            }
                        }
                        if mine.isEmpty {
                            Text("On no network.").foregroundStyle(.secondary)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                // A curve from the card to each network's name, fanning out from the card's edge.
                .backgroundPreferenceValue(Joints.self) { joints in
                    GeometryReader { proxy in
                        if let card = joints[""].map({ proxy[$0] }) {
                            ForEach(Array(mine.enumerated()), id: \.element) { n, network in
                                if let name = joints[network].map({ proxy[$0] }) {
                                    let from = CGPoint(
                                        x: card.maxX,
                                        y: card.midY + (CGFloat(n) - CGFloat(mine.count - 1) / 2)
                                            * min(9, (card.height - 24) / CGFloat(max(mine.count, 1))))
                                    let to = CGPoint(x: name.minX, y: name.midY)
                                    Path { path in
                                        path.move(to: from)
                                        path.addCurve(
                                            to: to, control1: CGPoint(x: from.x + (to.x - from.x) * 0.55, y: from.y),
                                            control2: CGPoint(x: to.x - (to.x - from.x) * 0.55, y: to.y))
                                    }
                                    .stroke(
                                        NetworkColor.of(network, in: networks),
                                        style: StrokeStyle(lineWidth: 2, lineCap: .round))
                                    Circle().fill(NetworkColor.of(network, in: networks)).frame(width: 7, height: 7)
                                        .position(from)
                                    // On from the name to its containers; a bar gathers them when they fill several rows.
                                    if let group = joints["to " + network].map({ proxy[$0] }) {
                                        Path { path in
                                            path.move(to: CGPoint(x: name.maxX, y: name.midY))
                                            if group.height > name.height * 1.5 {
                                                path.addLine(to: CGPoint(x: group.minX - 8, y: name.midY))
                                                path.move(to: CGPoint(x: group.minX - 8, y: group.minY + 6))
                                                path.addLine(to: CGPoint(x: group.minX - 8, y: group.maxY - 6))
                                            } else {
                                                path.addLine(to: CGPoint(x: group.minX - 3, y: name.midY))
                                            }
                                        }
                                        .stroke(
                                            NetworkColor.of(network, in: networks),
                                            style: StrokeStyle(lineWidth: 2, lineCap: .round))
                                    }
                                }
                            }
                        }
                    }
                }
                Divider()
                VStack(alignment: .leading, spacing: 7) {
                    Text("From this Mac").font(.callout.weight(.semibold)).foregroundStyle(.secondary)
                    if chosen.ports.isEmpty {
                        Text("No port is published.").font(.callout).foregroundStyle(.secondary)
                    }
                    ForEach(chosen.ports, id: \.self) { port in
                        HStack(spacing: 6) {
                            Link(
                                "localhost:\(String(port.host))",
                                destination: URL(string: "http://localhost:\(port.host)")!)
                            Text("→ port \(String(port.container))").foregroundStyle(.secondary)
                        }
                        .font(.callout.monospacedDigit())
                    }
                }
            }
        }
    }
}

/// A Compose stack: how much of it runs, and its network map.
struct StackDetail: View {
    @Environment(Store.self) private var store
    let stack: String
    let select: (String) -> Void
    /// The stack's tab: network, logs or resources. PORTAL_TAB opens one
    /// first, for snapshots (service: the network tab, by service).
    @State private var tab =
        ProcessInfo.processInfo.environment["PORTAL_TAB"].flatMap { ["logs", "resources"].contains($0) ? $0 : nil }
        ?? "network"
    /// In the network tab: by network, or by service.
    @State private var view = ProcessInfo.processInfo.environment["PORTAL_TAB"] == "service" ? "service" : "network"
    /// The container "By service" is about.
    @State private var focus: String?

    var body: some View {
        let members = store.containers.filter { $0.project == stack }
        let networks = Array(Set(members.flatMap { $0.networks.map(\.network) })).sorted()
        // Compose names a stack's networks <stack>_<name>; the short name reads better.
        let short = { (network: String) in
            network.hasPrefix(stack + "_") ? String(network.dropFirst(stack.count + 1)) : network
        }
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                Image(systemName: "square.stack.3d.up").foregroundStyle(.secondary)
                Text(stack).font(.headline).lineLimit(1)
                Text(
                    "\(members.filter(\.running).count) of \(members.count) running · \(counted(networks.count, "network"))"
                )
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(1)
                Spacer()
                Picker("", selection: $tab) {
                    Text("Network").tag("network")
                    Text("Logs").tag("logs")
                    Text("Resources").tag("resources")
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 10)
            Divider()
            StackOrigin(members: members)
            if tab == "logs" {
                StackLogs(docker: store.docker, members: members)
            } else if tab == "resources" {
                StackResources(stack: stack, members: members)
                    .id(stack)
            } else {
                // Two ways to look at the same networks.
                HStack {
                    Picker("", selection: $view) {
                        Text("By network").tag("network")
                        Text("By service").tag("service")
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .controlSize(.small)
                    .fixedSize()
                    .help(
                        "By network: each network and who is on it. By service: what one service can reach, and what reaches it"
                    )
                    Spacer()
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 6)
                Divider()
                ScrollView {
                    VStack(alignment: .leading, spacing: 18) {
                        // Containers from outside the stack that sit on its networks belong in the picture.
                        let nodes =
                            members
                            + store.containers.filter { c in
                                c.project != stack && c.networks.contains { networks.contains($0.network) }
                            }
                        if view == "network" {
                            NetworkCards(nodes: nodes, networks: networks, stack: stack, short: short) { node in
                                focus = node.id
                                view = "service"
                            }
                        } else {
                            ServiceReach(
                                nodes: nodes, networks: networks, stack: stack, short: short, focus: $focus,
                                open: select)
                        }
                    }
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                .background(Color(nsColor: .textBackgroundColor))
            }
        }
        // For the networks' address ranges.
        .onAppear { store.loadNetworks() }
    }
}

/// Who started a stack: the agent or app, the command and the folder, for
/// each different "who" among its services, the latest first. Usually that
/// is one line (`docker compose up`); a service restarted from elsewhere
/// adds one naming it. Who created the stack is added when that was
/// someone else.
struct StackOrigin: View {
    let members: [ContainerItem]

    /// The service started last that has a record of who did it.
    static func latest(_ members: [ContainerItem]) -> ContainerItem? {
        members.filter { $0.startedBy != nil }.max { ($0.startedAt ?? "") < ($1.startedAt ?? "") }
    }

    private struct Group: Identifiable {
        let id: String
        let members: [ContainerItem]
        var first: ContainerItem { members[0] }
        var when: String { members.compactMap(\.startedAt).max() ?? "" }
    }

    var body: some View {
        let groups = Dictionary(grouping: members.filter { $0.startedBy != nil }) {
            "\($0.startedBy ?? "")\u{0}\($0.folder ?? "")\u{0}\($0.session ?? "")"
        }
        .map { Group(id: $0.key, members: $0.value.sorted { ($0.service ?? $0.name) < ($1.service ?? $1.name) }) }
        .sorted { $0.when > $1.when }
        let starters = Set(members.compactMap(\.startedBy))
        let creators = Set(members.compactMap(\.createdBy)).subtracting(starters).sorted()
        if !groups.isEmpty || !creators.isEmpty {
            VStack(alignment: .leading, spacing: 8) {
                ForEach(groups) { group in
                    line(group, of: groups.count)
                }
                ForEach(creators, id: \.self) { creator in
                    let (who, command) = Self.split(creator)
                    HStack(spacing: 6) {
                        Text("Created by").foregroundStyle(.secondary)
                        Text(who)
                        Text(command).font(.caption.monospaced()).foregroundStyle(.secondary).textSelection(.enabled)
                    }
                    .font(.caption)
                    .lineLimit(1)
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .frame(maxWidth: .infinity, alignment: .leading)
            Divider()
        }
    }

    private func line(_ group: Group, of count: Int) -> some View {
        let c = group.first
        let (who, command) = Self.split(c.startedBy ?? "")
        let running = group.members.contains(where: \.running)
        return VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 6) {
                Image(systemName: c.agent != nil ? "sparkles" : "terminal").foregroundStyle(.secondary)
                Text(
                    count == 1
                        ? "Started by"
                        : "\(group.members.map { $0.service ?? $0.name }.joined(separator: ", ")) started by"
                )
                .foregroundStyle(.secondary)
                .lineLimit(1)
                Text(who).fontWeight(.medium).lineLimit(1)
                if c.agent != nil {
                    // Whether that run of the agent still goes.
                    Text(c.agentRunning ? "· running" : (running ? "· gone, left it running" : "· ended"))
                        .foregroundStyle(c.agentRunning || !running ? Color.secondary : Color.orange)
                        .help(
                            c.agentRunning
                                ? "That run of \(c.agent ?? "") is still going"
                                : "That run of \(c.agent ?? "") has ended")
                }
                Spacer(minLength: 8)
                if let when = Self.ago(group.when) {
                    Text(when).foregroundStyle(.secondary).help(group.when)
                }
            }
            HStack(spacing: 10) {
                // The app itself (Portal) names no command but itself.
                if command != who {
                    Text(command).font(.caption.monospaced()).textSelection(.enabled).lineLimit(1).truncationMode(
                        .middle)
                }
                // An app's own folder (/) says nothing.
                if let folder = c.folder, !folder.isEmpty, folder != "/" {
                    Button {
                        NSWorkspace.shared.selectFile(nil, inFileViewerRootedAtPath: folder)
                    } label: {
                        Label((folder as NSString).abbreviatingWithTildeInPath, systemImage: "folder")
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                    .buttonStyle(.link)
                    .help("Show \(folder) in the Finder")
                }
                if let session = c.session {
                    Button {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(session, forType: .string)
                    } label: {
                        Label("session " + session.prefix(8), systemImage: "doc.on.doc")
                    }
                    .buttonStyle(.link)
                    .help("Copy the session ID, \(session): `claude --resume \(session)` returns to it")
                }
            }
            .font(.caption)
            .foregroundStyle(.secondary)
            .padding(.leading, 22)
        }
        .font(.callout)
    }

    /// "Claude Code in Terminal: docker compose up -d" → who, and the command.
    static func split(_ startedBy: String) -> (String, String) {
        guard let colon = startedBy.range(of: ": ") else { return (startedBy, "") }
        return (String(startedBy[..<colon.lowerBound]), String(startedBy[colon.upperBound...]))
    }

    /// "2 hours ago", from Docker's time (fractions of a second left out).
    static func ago(_ time: String) -> String? {
        guard time.count >= 19, let date = ISO8601DateFormatter().date(from: time.prefix(19) + "Z") else { return nil }
        return RelativeDateTimeFormatter().localizedString(for: date, relativeTo: Date())
    }
}

struct ContainerRow: View {
    @Environment(Store.self) private var store
    let container: ContainerItem
    @State private var confirmingRemoval = false

    var body: some View {
        HStack(spacing: 10) {
            StatusDot(container: container)
            VStack(alignment: .leading, spacing: 2) {
                Text(container.name).fontWeight(.medium).lineLimit(1)
                HStack(spacing: 6) {
                    Text(container.image).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                    if let arch = container.arch {
                        ArchBadge(arch: arch)
                    }
                    // In a stack, its row already says.
                    if let agent = container.agent, container.project == nil {
                        AgentBadge(agent: agent, gone: container.leftBehind)
                    }
                }
            }
            Spacer(minLength: 8)
            ForEach(container.ports.prefix(2), id: \.self) { port in
                Link(String(port.host), destination: URL(string: "http://localhost:\(port.host)")!)
                    .font(.caption.monospacedDigit())
                    .help("Open localhost:\(port.host) (container port \(port.container))")
            }
            Text(container.status)
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .frame(minWidth: 70, alignment: .trailing)
            if store.busy.contains(container.id) {
                ProgressView().controlSize(.small).frame(width: 44)
            } else {
                HStack(spacing: 6) {
                    Button {
                        store.perform(container.running ? "stop" : "start", on: container)
                    } label: {
                        Image(systemName: container.running ? "stop.fill" : "play.fill")
                    }
                    .help(container.running ? "Stop" : "Start")
                    Button {
                        confirmingRemoval = true
                    } label: {
                        Image(systemName: "trash")
                    }
                    .help("Delete")
                }
                .buttonStyle(.borderless)
                .frame(width: 44)
            }
        }
        .padding(.vertical, 3)
        .contextMenu {
            Button(container.running ? "Stop" : "Start") {
                store.perform(container.running ? "stop" : "start", on: container)
            }
            Button("Restart") { store.perform("restart", on: container) }.disabled(!container.running)
            Button(container.paused ? "Resume" : "Pause") {
                store.perform(container.paused ? "unpause" : "pause", on: container)
            }.disabled(!container.running)
            Button("Terminal") { store.openTerminal(container) }.disabled(!container.running || container.paused)
            Button("Copy ID") {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(container.id, forType: .string)
            }
            Divider()
            Button("Delete…", role: .destructive) { confirmingRemoval = true }
        }
        .confirmationDialog("Delete \(container.name)?", isPresented: $confirmingRemoval) {
            Button("Delete", role: .destructive) { store.remove(container) }
        } message: {
            Text(
                container.running
                    ? "The container is running and will be stopped. Its files and log will be deleted."
                    : "The container's files and log will be deleted.")
        }
    }
}

struct ContainerDetail: View {
    @Environment(Store.self) private var store
    let container: ContainerItem
    /// Shows another container in place of this one.
    var select: (String) -> Void = { _ in }
    /// PORTAL_TAB opens another tab first, for snapshots (see PORTAL_SNAPSHOT).
    @State private var tab = ProcessInfo.processInfo.environment["PORTAL_TAB"] ?? "Logs"
    @State private var details = ""
    @State private var processes = ""
    @State private var usage = ""
    @State private var usageStream: UsageStream?

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                StatusDot(container: container)
                Text(container.name).font(.headline).lineLimit(1)
                Spacer()
                Button {
                    store.perform("restart", on: container)
                } label: {
                    Image(systemName: "arrow.clockwise")
                }
                .help("Restart")
                .disabled(!container.running)
                Button {
                    store.openTerminal(container)
                } label: {
                    Image(systemName: "terminal")
                }
                .help("Open a shell in Terminal")
                .disabled(!container.running)
            }
            .padding(.horizontal, 12)
            .padding(.top, 8)
            // A line of its own: beside the buttons it had no room.
            HStack(spacing: 0) {
                Text("\(container.image) · \(container.shortID) · \(container.status)")
                    .lineLimit(1)
                    .textSelection(.enabled)
                if let arch = container.arch {
                    ArchBadge(arch: arch).padding(.leading, 6)
                }
                Spacer(minLength: 12)
                Text(usage).monospacedDigit().lineLimit(1).layoutPriority(1)
            }
            .font(.caption)
            .foregroundStyle(.secondary)
            .padding(.horizontal, 12)
            .padding(.top, 4)
            if let startedBy = container.startedBy {
                HStack(spacing: 5) {
                    Image(systemName: container.agent == nil ? "person" : "sparkles")
                    Text(startedBy).lineLimit(1).truncationMode(.middle).textSelection(.enabled)
                    if container.leftBehind {
                        Text("· agent gone").foregroundStyle(.orange).fixedSize()
                    }
                    Spacer(minLength: 0)
                }
                .font(.caption)
                .foregroundStyle(.secondary)
                .padding(.horizontal, 12)
                .padding(.top, 3)
                .help([startedBy, container.folder.map { "in " + $0 }].compactMap { $0 }.joined(separator: "\n"))
            }
            Picker("", selection: $tab) {
                Text("Logs").tag("Logs")
                Text("Processes").tag("Processes")
                Text("Network").tag("Network")
                Text("Details").tag("Details")
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .fixedSize()
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            Divider()
            if tab == "Logs" {
                LogPane(docker: store.docker, container: container.id, name: container.name)
            } else if tab == "Network" {
                ConnectionsView(container: container, select: select)
            } else if tab == "Processes" {
                TextPane(text: container.running ? processes : "The container is not running.")
                    .task(id: container.running) {
                        // Current while it is looked at.
                        while container.running && !Task.isCancelled {
                            store.processes(container) { processes = $0 }
                            try? await Task.sleep(for: .seconds(3))
                        }
                    }
            } else {
                TextPane(text: details)
                    .onAppear { store.inspect(container) { details = $0 } }
            }
        }
        .onAppear { follow(container.running) }
        .onChange(of: container.running) { follow(container.running) }
        .onDisappear { follow(false) }
    }

    /// CPU and memory in the heading, while the container runs and is shown.
    private func follow(_ on: Bool) {
        usageStream?.stop()
        usageStream = nil
        usage = ""
        guard on else { return }
        let stream = UsageStream()
        stream.onUsage = { usage = $0 }
        stream.start(store.docker, container: container.id)
        usageStream = stream
    }
}

/// A read-only text area that stays fast with a lot of text, which SwiftUI's
/// own Text does not.
final class TextPaneView: NSScrollView {
    let text = NSTextView()

    init() {
        super.init(frame: .zero)
        text.isEditable = false
        text.isRichText = false
        text.font = .monospacedSystemFont(ofSize: 11.5, weight: .regular)
        text.textColor = .labelColor
        text.backgroundColor = .textBackgroundColor
        text.textContainerInset = NSSize(width: 8, height: 8)
        text.autoresizingMask = [.width]
        text.isVerticallyResizable = true
        text.textContainer?.widthTracksTextView = true
        // ⌘F searches what it shows.
        text.usesFindBar = true
        text.isIncrementalSearchingEnabled = true
        documentView = text
        hasVerticalScroller = true
        drawsBackground = true
    }

    required init?(coder: NSCoder) { fatalError("not used") }

    private var attributes: [NSAttributedString.Key: Any] {
        [.font: text.font as Any, .foregroundColor: NSColor.labelColor]
    }

    /// Coloured text, shown from the end (the latest lines).
    func setAttributed(_ string: NSAttributedString) {
        text.textStorage?.setAttributedString(string)
        text.scrollToEndOfDocument(nil)
    }

    /// Coloured text added at the end; see `append`.
    func appendAttributed(_ string: NSAttributedString) {
        guard let storage = text.textStorage else { return }
        let atEnd = contentView.bounds.maxY >= text.frame.height - 40
        storage.append(string)
        let limit = 1_500_000
        if storage.length > limit {
            storage.deleteCharacters(in: NSRange(location: 0, length: storage.length - limit * 2 / 3))
        }
        if atEnd { text.scrollToEndOfDocument(nil) }
    }

    func set(_ string: String) {
        text.textStorage?.setAttributedString(NSAttributedString(string: string, attributes: attributes))
    }

    /// Appends output. The view keeps following the end if it was already
    /// there, and the oldest text is dropped once the buffer passes its limit.
    func append(_ string: String) {
        guard let storage = text.textStorage else { return }
        let atEnd = contentView.bounds.maxY >= text.frame.height - 40
        storage.append(NSAttributedString(string: string, attributes: attributes))
        let limit = 1_500_000
        if storage.length > limit {
            storage.deleteCharacters(in: NSRange(location: 0, length: storage.length - limit * 2 / 3))
        }
        if atEnd { text.scrollToEndOfDocument(nil) }
    }
}

struct TextPane: NSViewRepresentable {
    let text: String

    func makeNSView(context: Context) -> TextPaneView { TextPaneView() }

    func updateNSView(_ view: TextPaneView, context: Context) {
        if view.text.string != text { view.set(text) }
    }
}

/// A container's log, latest lines first in mind: a note above it says when
/// there is earlier output than the pane holds.
struct LogPane: View {
    let docker: Docker
    let container: String
    let name: String
    @State private var earlier = false

    var body: some View {
        VStack(spacing: 0) {
            if earlier {
                Text("Showing the latest \(LogStream.shown.formatted()) lines. Earlier output: docker logs \(name)")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 5)
                Divider()
            }
            LogView(docker: docker, container: container) { earlier = $0 }
                .id(container)
        }
        .onChange(of: container) { earlier = false }
    }
}

struct LogView: NSViewRepresentable {
    let docker: Docker
    let container: String
    var onEarlier: (Bool) -> Void = { _ in }

    func makeCoordinator() -> LogStream { LogStream() }

    func makeNSView(context: Context) -> TextPaneView {
        let view = TextPaneView()
        context.coordinator.onText = { [weak view] in view?.append($0) }
        context.coordinator.onEarlier = onEarlier
        context.coordinator.start(docker, container: container)
        return view
    }

    func updateNSView(_ view: TextPaneView, context: Context) {}

    static func dismantleNSView(_ view: TextPaneView, coordinator: LogStream) {
        coordinator.stop()
    }
}
