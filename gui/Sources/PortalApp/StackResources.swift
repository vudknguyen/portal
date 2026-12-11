// What a Compose stack uses: its VM as a whole (memory, CPUs, whether it
// sleeps) and each service's share, followed live while it is shown.

import AppKit
import Observation
import SwiftUI

/// One reading, turned from running totals into rates.
struct Usage {
    /// Percent of one CPU, as `docker stats` gives it.
    var cpu: Double = 0
    var memory: Double = 0
    var limit: Double = 0
    var cpus = 0
    var pids = 0
    /// Bytes a second.
    var received: Double = 0
    var sent: Double = 0
    var read: Double = 0
    var written: Double = 0
    /// Processes its kernel killed for want of memory.
    var oomKills = 0
    /// What an elastic VM holds of the Mac's memory now.
    var held: Double = 0
}

/// A stack VM's memory ceiling: what it booted with, and what it would
/// get if it started now, in MB, each with where it came from.
struct Ceiling: Equatable {
    var mb = 0
    var source = ""
    var next = 0
    var nextSource = ""
}

/// Stats streams for a stack's VM and each of its containers, a sample a
/// second each, kept while the view is up.
@Observable
final class StackUsage {
    private(set) var vm: Usage?
    private(set) var asleep = false
    private(set) var ceiling: Ceiling?
    /// The containers that share the stack's VM.
    private(set) var cells: Set<String> = []
    private(set) var services: [String: Usage] = [:]
    /// The last minute of CPU use, per container and for the VM ("").
    private(set) var history: [String: [Double]] = [:]

    @ObservationIgnored private let docker: Docker
    @ObservationIgnored private let stack: String
    @ObservationIgnored private var streams: [String: Connection] = [:]
    @ObservationIgnored private var followed: Set<String> = []
    @ObservationIgnored private let lock = NSLock()
    @ObservationIgnored private var stopped = false

    init(docker: Docker, stack: String) {
        self.docker = docker
        self.stack = stack
    }

    /// Follow the VM, and each container not followed yet.
    func follow(_ ids: [String]) {
        if !followed.contains("") {
            followed.insert("")
            let name = stack.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? stack
            read("", path: "/portal/stacks/\(name)/stats")
        }
        for id in ids where !followed.contains(id) {
            followed.insert(id)
            read(id, path: "/containers/\(id)/stats")
        }
    }

    private func read(_ key: String, path: String) {
        Thread { [self] in
            guard let stream = try? docker.open(path) else { return }
            lock.lock()
            if stopped {
                lock.unlock()
                stream.cancel()
                return
            }
            streams[key] = stream
            lock.unlock()
            var pending = Data()
            var last: (totals: [Double], at: Date)?
            while let data = stream.next() {
                pending.append(data)
                while let end = pending.firstIndex(of: 10) {
                    let line = pending[pending.startIndex..<end]
                    pending.removeSubrange(pending.startIndex...end)
                    guard let sample = try? JSONSerialization.jsonObject(with: line) as? [String: Any] else { continue }
                    let now = Date()
                    let totals = Self.totals(sample)
                    var usage = Self.usage(sample)
                    if let last, totals.count == 4 {
                        let seconds = max(now.timeIntervalSince(last.at), 0.1)
                        let rate = { (n: Int) in max(totals[n] - last.totals[n], 0) / seconds }
                        (usage.received, usage.sent, usage.read, usage.written) = (rate(0), rate(1), rate(2), rate(3))
                    }
                    last = (totals, now)
                    let asleep = sample["Asleep"] as? Bool
                    let cells = sample["Cells"] as? [String]
                    let ceiling = (sample["Ceiling"] as? [String: Any]).map { c in
                        Ceiling(
                            mb: (c["MB"] as? NSNumber)?.intValue ?? 0, source: c["Source"] as? String ?? "",
                            next: (c["NextMB"] as? NSNumber)?.intValue ?? 0,
                            nextSource: c["NextSource"] as? String ?? "")
                    }
                    DispatchQueue.main.async { [self] in
                        guard !stopped else { return }
                        if key.isEmpty {
                            vm = usage
                            self.asleep = asleep ?? false
                            self.cells = Set(cells ?? [])
                            if self.ceiling != ceiling { self.ceiling = ceiling }
                        } else {
                            services[key] = usage
                        }
                        history[key, default: []].append(usage.cpu)
                        if history[key]!.count > 60 { history[key]!.removeFirst() }
                    }
                }
            }
        }.start()
    }

    private static func number(_ sample: [String: Any], _ path: String...) -> Double {
        var value: Any? = sample
        for key in path { value = (value as? [String: Any])?[key] }
        return (value as? NSNumber)?.doubleValue ?? 0
    }

    private static func usage(_ sample: [String: Any]) -> Usage {
        var usage = Usage()
        let busy =
            number(sample, "cpu_stats", "cpu_usage", "total_usage")
            - number(sample, "precpu_stats", "cpu_usage", "total_usage")
        let all = number(sample, "cpu_stats", "system_cpu_usage") - number(sample, "precpu_stats", "system_cpu_usage")
        usage.cpus = Int(number(sample, "cpu_stats", "online_cpus"))
        if all > 0 && number(sample, "precpu_stats", "system_cpu_usage") > 0 {
            usage.cpu = max(busy / all * Double(usage.cpus) * 100, 0)
        }
        usage.memory = number(sample, "memory_stats", "usage")
        usage.limit = number(sample, "memory_stats", "limit")
        usage.pids = Int(number(sample, "pids_stats", "current"))
        usage.oomKills = Int(number(sample, "memory_stats", "oom_kills"))
        usage.held = number(sample, "memory_stats", "held")
        return usage
    }

    /// Bytes received, sent, read and written so far.
    private static func totals(_ sample: [String: Any]) -> [Double] {
        let networks = (sample["networks"] as? [String: [String: Any]] ?? [:]).values
        let received = networks.reduce(0) { $0 + (($1["rx_bytes"] as? NSNumber)?.doubleValue ?? 0) }
        let sent = networks.reduce(0) { $0 + (($1["tx_bytes"] as? NSNumber)?.doubleValue ?? 0) }
        let disks = ((sample["blkio_stats"] as? [String: Any])?["io_service_bytes_recursive"] as? [[String: Any]]) ?? []
        let sum = { (op: String) in
            disks.filter { $0["op"] as? String == op }.reduce(0) { $0 + (($1["value"] as? NSNumber)?.doubleValue ?? 0) }
        }
        return [received, sent, sum("read"), sum("write")]
    }

    func stop() {
        lock.lock()
        stopped = true
        for stream in streams.values { stream.cancel() }
        lock.unlock()
    }
}

struct StackResources: View {
    @Environment(Store.self) private var store
    let stack: String
    let members: [ContainerItem]
    @State private var usage: StackUsage?
    @State private var changing = false

    /// Its services in the order (and so the colours) of the Logs view.
    private var services: [String] { Array(Set(members.map { $0.service ?? $0.name })).sorted() }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                if let usage {
                    vmSection(usage)
                    table(usage)
                } else {
                    ProgressView().frame(maxWidth: .infinity)
                }
            }
            .padding(14)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .background(Color(nsColor: .textBackgroundColor))
        .onAppear {
            let model = StackUsage(docker: store.docker, stack: stack)
            model.follow(members.map(\.id))
            usage = model
            store.loadSettings()
        }
        .onChange(of: members.map(\.id)) { usage?.follow(members.map(\.id)) }
        .onDisappear { usage?.stop() }
    }

    private func colour(_ c: ContainerItem) -> Color {
        Color(nsColor: StackLogPane.colour(services.firstIndex(of: c.service ?? c.name) ?? 0))
    }

    // MARK: The VM

    /// The stack's VM as a whole: a line for memory against its ceiling, a
    /// line for CPU, and what needs attention under them.
    private func vmSection(_ usage: StackUsage) -> some View {
        let vm = usage.vm.flatMap { $0.limit > 0 ? $0 : nil }
        // The ceiling as it booted; the kernel's own count is a little less.
        let ceiling = usage.ceiling.flatMap { $0.mb > 0 ? Double($0.mb) * 1_048_576 : nil } ?? vm?.limit ?? 0
        return VStack(alignment: .leading, spacing: 12) {
            Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 14, verticalSpacing: 12) {
                GridRow {
                    rowLabel("Memory")
                    VStack(alignment: .leading, spacing: 5) {
                        HStack(spacing: 12) {
                            if let vm, !usage.asleep {
                                memoryBar(vm: vm, ceiling: ceiling, usage: usage)
                                Text("\(bytes(vm.memory)) in use of up to \(bytes(ceiling))")
                                    .monospacedDigit()
                                    .fixedSize()
                            } else {
                                Text(ceiling > 0 ? "Up to \(bytes(ceiling))" : "—").monospacedDigit()
                                Spacer()
                            }
                            Button("Change…") { changing = true }
                                .controlSize(.small)
                                .disabled(usage.ceiling == nil)
                        }
                        if let vm, !usage.asleep, vm.held > 0 {
                            Text(
                                "Taking \(bytes(max(vm.held, vm.memory))) from your Mac; it takes more only as its programs need it."
                            )
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        }
                    }
                }
                GridRow {
                    rowLabel("CPU")
                    if usage.asleep {
                        HStack(spacing: 8) {
                            Label("Asleep", systemImage: "moon.zzz.fill").foregroundStyle(.indigo)
                            Text("It uses no CPU, and wakes when one of its ports or containers is used.")
                                .foregroundStyle(.secondary)
                            Spacer()
                            Button("Wake") { store.sleep(stack: stack, false) }.controlSize(.small)
                        }
                    } else if let vm {
                        HStack(spacing: 10) {
                            Sparkline(
                                values: (usage.history[""] ?? []).map { $0 / Double(max(vm.cpus, 1)) },
                                colour: .accentColor
                            )
                            .frame(width: 120, height: 16)
                            // Of the whole VM, not of one CPU.
                            Text("\(percent(vm.cpu / Double(max(vm.cpus, 1)))) of \(vm.cpus) CPUs")
                                .monospacedDigit()
                                .help("How busy the VM's CPUs are, all together")
                        }
                    } else {
                        Text("Not running.").foregroundStyle(.secondary)
                    }
                }
            }
            notices(usage, vm: vm, ceiling: ceiling)
        }
        .padding(12)
        .background(RoundedRectangle(cornerRadius: 8).fill(Color.secondary.opacity(0.06)))
        .sheet(isPresented: $changing) {
            StackMemorySheet(
                stack: stack, current: usage.ceiling?.mb ?? Int(ceiling / 1_048_576), chosen: store.stackMemory(stack)
            )
            .environment(store)
        }
    }

    private func rowLabel(_ text: String) -> some View {
        Text(text)
            .font(.callout.weight(.medium))
            .foregroundStyle(.secondary)
            .frame(width: 58, alignment: .leading)
    }

    /// Against the ceiling: each service's memory in its colour, the
    /// system's in grey, then what the VM holds of the Mac's memory but
    /// does not use, then the rest it could still take.
    private func memoryBar(vm: Usage, ceiling: Double, usage: StackUsage) -> some View {
        let parts = shared(usage).compactMap { c in usage.services[c.id].map { (c, $0.memory) } }.filter { $0.1 > 0 }
            .sorted { $0.1 > $1.1 }
        let system = max(vm.memory - parts.reduce(0) { $0 + $1.1 }, 0)
        let idle = max(vm.held - vm.memory, 0)
        let fraction = { (bytes: Double) in CGFloat(min(bytes / max(ceiling, 1), 1)) }
        return GeometryReader { geometry in
            let width = { (bytes: Double) in max(geometry.size.width * fraction(bytes) - 1, 0) }
            HStack(spacing: 1) {
                ForEach(parts, id: \.0.id) { c, bytes in
                    Rectangle().fill(colour(c)).frame(width: max(width(bytes), 1))
                        .help("\(c.service ?? c.name): \(self.bytes(bytes))")
                }
                Rectangle().fill(Color.secondary.opacity(0.55)).frame(width: width(system))
                    .help("System (the VM's kernel and Portal's agent): \(self.bytes(system))")
                Rectangle().fill(Color.secondary.opacity(0.22)).frame(width: width(idle))
                    .help("Held from your Mac, for room to grow: \(self.bytes(idle))")
                Spacer(minLength: 0)
            }
        }
        .frame(minWidth: 160, maxWidth: .infinity)
        .frame(height: 10)
        .background(Color.secondary.opacity(0.1))
        .clipShape(RoundedRectangle(cornerRadius: 3))
    }

    /// Out-of-memory kills, memory near the ceiling, and a ceiling that
    /// waits for a restart.
    @ViewBuilder
    private func notices(_ usage: StackUsage, vm: Usage?, ceiling: Double) -> some View {
        // Kills of a service at its own limit are its own; the rest are
        // the VM's, at the ceiling.
        let own = shared(usage).compactMap { usage.services[$0.id] }.filter {
            $0.limit > 0 && $0.limit < (vm?.limit ?? 0) * 0.98
        }.reduce(0) { $0 + $1.oomKills }
        if let vm, !usage.asleep, vm.oomKills > own {
            notice(
                "exclamationmark.octagon.fill", .red,
                "The VM ran out of memory: its kernel stopped \(plural(vm.oomKills - own, "process", "processes")) to free some. Give the stack a higher ceiling.",
                action: ("Change…", { changing = true }))
        } else if let vm, !usage.asleep, ceiling > 0, vm.memory / ceiling >= 0.85 {
            notice(
                "exclamationmark.triangle.fill", .orange,
                "Using \(percent(vm.memory / ceiling * 100)) of its ceiling. If it runs out, the kernel stops a process to free memory.",
                action: ("Change…", { changing = true }))
        }
        if let c = usage.ceiling, c.mb > 0, c.next > 0, c.next != c.mb {
            if store.restarting.contains(stack) {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Restarting the stack…").foregroundStyle(.secondary)
                }
                .font(.callout)
            } else {
                notice(
                    "arrow.clockwise.circle.fill", .blue,
                    "It gets \(memoryText(c.next)) (\(ceilingSource(c.nextSource))) when it starts again.",
                    action: ("Restart Now", { store.restart(stack: stack) }))
            }
        }
    }

    private func notice(_ symbol: String, _ tint: Color, _ text: String, action: (String, () -> Void)) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: symbol).foregroundStyle(tint)
            Text(text).fixedSize(horizontal: false, vertical: true)
            Spacer()
            Button(action.0, action: action.1).controlSize(.small)
        }
        .font(.callout)
        .padding(.horizontal, 10)
        .padding(.vertical, 7)
        .background(RoundedRectangle(cornerRadius: 6).fill(tint.opacity(0.1)))
    }

    /// The containers in the stack's VM, not in VMs of their own.
    private func shared(_ usage: StackUsage) -> [ContainerItem] {
        members.filter { usage.cells.contains($0.id) }
    }

    private func plural(_ n: Int, _ one: String, _ many: String) -> String {
        n == 1 ? "a \(one)" : "\(n) \(many)"
    }

    // MARK: The services

    private func table(_ usage: StackUsage) -> some View {
        Grid(alignment: .leading, horizontalSpacing: 18, verticalSpacing: 8) {
            GridRow {
                Text("Service")
                Text("CPU").help("Percent of one CPU, as docker stats gives it: 200% is two CPUs' worth")
                Text("Memory")
                Text("Processes")
                Text("Network")
                Text("Disk")
            }
            .font(.caption.weight(.semibold))
            .foregroundStyle(.secondary)
            Divider()
            ForEach(members.sorted { ($0.service ?? $0.name) < ($1.service ?? $1.name) }) { c in
                GridRow {
                    HStack(spacing: 6) {
                        Circle().fill(colour(c)).frame(width: 8, height: 8)
                        Text(c.service ?? c.name).fontWeight(.medium)
                        if !usage.cells.isEmpty && !usage.cells.contains(c.id) && c.running {
                            Text("own VM").font(.caption2).foregroundStyle(.secondary)
                                .help(
                                    "It has a VM of its own (it asked for something a shared VM cannot give), so the stack's VM figures leave it out"
                                )
                        }
                        if let u = usage.services[c.id], c.running, u.oomKills > 0 {
                            let own = u.limit > 0 && u.limit < (usage.vm?.limit ?? 0) * 0.98
                            Label("\(u.oomKills) killed", systemImage: "exclamationmark.octagon.fill")
                                .font(.caption2)
                                .foregroundStyle(.red)
                                .help(
                                    own
                                        ? "The kernel stopped \(plural(u.oomKills, "process", "processes")) of it at its memory limit (\(bytes(u.limit))). Raise its mem_limit."
                                        : "The kernel stopped \(plural(u.oomKills, "process", "processes")) of it when the VM ran out of memory. Give the stack a higher ceiling."
                                )
                        }
                    }
                    if let u = usage.services[c.id], c.running, !usage.asleep {
                        HStack(spacing: 6) {
                            Text(percent(u.cpu)).monospacedDigit().frame(width: 48, alignment: .trailing)
                            Sparkline(values: usage.history[c.id] ?? [], colour: colour(c)).frame(width: 60, height: 14)
                        }
                        HStack(spacing: 6) {
                            Text(bytes(u.memory)).monospacedDigit().frame(width: 64, alignment: .trailing)
                            if let vm = usage.vm, vm.limit > 0 {
                                ProgressView(value: min(u.memory / vm.limit, 1)).frame(width: 50).tint(colour(c))
                                    .help("\(percent(u.memory / vm.limit * 100)) of the VM's memory")
                            }
                        }
                        Text("\(u.pids)").monospacedDigit()
                        Text("↓ \(rate(u.received))  ↑ \(rate(u.sent))").monospacedDigit()
                        Text("R \(rate(u.read))  W \(rate(u.written))").monospacedDigit()
                    } else if c.oomKilled && !c.running {
                        Label("Stopped: out of memory", systemImage: "exclamationmark.octagon.fill")
                            .foregroundStyle(.red)
                            .help(
                                "The kernel killed it for want of memory. Raise its memory limit (mem_limit), or the stack's ceiling."
                            )
                            .gridCellColumns(5)
                    } else {
                        Text(usage.asleep && c.running ? "asleep" : "not running")
                            .foregroundStyle(.secondary)
                            .gridCellColumns(5)
                    }
                }
                .font(.callout)
            }
            if let vm = usage.vm, vm.limit > 0, !usage.asleep {
                systemRow(vm: vm, usage: usage)
            }
        }
    }

    /// What the VM uses beyond its services: its kernel, Portal's agent.
    private func systemRow(vm: Usage, usage: StackUsage) -> some View {
        let services = shared(usage).compactMap { usage.services[$0.id] }
        let cpu = max(vm.cpu - services.reduce(0) { $0 + $1.cpu }, 0)
        let memory = max(vm.memory - services.reduce(0) { $0 + $1.memory }, 0)
        return GridRow {
            HStack(spacing: 6) {
                Circle().fill(Color.secondary.opacity(0.55)).frame(width: 8, height: 8)
                Text("System").foregroundStyle(.secondary)
            }
            .help("The VM's kernel and Portal's agent")
            Text(percent(cpu)).monospacedDigit().frame(width: 48, alignment: .trailing)
            Text(bytes(memory)).monospacedDigit().frame(width: 64, alignment: .trailing)
            Text("")
            Text("")
            Text("")
        }
        .font(.callout)
        .foregroundStyle(.secondary)
    }

    // MARK: Formats

    private func bytes(_ n: Double) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(n), countStyle: .memory)
    }

    private func rate(_ n: Double) -> String {
        n < 1 ? "0" : ByteCountFormatter.string(fromByteCount: Int64(n), countStyle: .file) + "/s"
    }

    private func percent(_ n: Double) -> String {
        n < 10 ? String(format: "%.1f%%", n) : String(format: "%.0f%%", n)
    }
}

/// The last minute of a figure, as a line; a flat line along the bottom
/// when it was all near zero.
struct Sparkline: View {
    let values: [Double]
    let colour: Color

    var body: some View {
        Canvas { context, size in
            guard values.count > 1 else { return }
            let top = max(values.max() ?? 0, 5)
            var path = Path()
            for (n, value) in values.enumerated() {
                let point = CGPoint(
                    x: size.width * CGFloat(n) / CGFloat(59),
                    y: size.height - size.height * CGFloat(value / top))
                if n == 0 { path.move(to: point) } else { path.addLine(to: point) }
            }
            context.stroke(path, with: .color(colour), lineWidth: 1.2)
        }
    }
}
