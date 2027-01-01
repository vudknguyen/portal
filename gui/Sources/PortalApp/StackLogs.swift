// A Compose stack's output in one place, as `docker compose logs -f` shows
// it: every service's lines, each led by the service's name in its own
// colour, in the order they were written.

import AppKit
import SwiftUI

/// The lines of a stack's services, fetched and followed.
///
/// History first: each service's latest lines, with their times, merged in
/// time order. Then each service is followed from just after its last line
/// (`since`), so nothing shows twice; a service that stops and starts again
/// is followed again from there.
final class StackLogFeed {
    struct Line {
        /// RFC 3339 with nanoseconds, as Docker writes it: sorts as text.
        let time: String
        let service: Int
        let text: String
    }

    /// Lines kept per stack: the pane shows the latest.
    static let kept = 20_000
    /// Lines of history fetched per service.
    static let history = 2_000

    private final class Member {
        let id: String
        let service: Int
        var last = ""
        var following = false
        var running = false
        var connection: Connection?
        init(id: String, service: Int) {
            self.id = id
            self.service = service
        }
    }

    private let docker: Docker
    private let lock = NSLock()
    private var members: [String: Member] = [:]
    private var waiting: [Line] = []
    private var flushScheduled = false
    private var loaded = false
    private var stopped = false
    /// Every line kept, oldest first (main thread).
    private(set) var lines: [Line] = []
    /// New lines, on the main thread, in batches; `reset` when all lines
    /// should be drawn again.
    var onLines: (([Line], _ reset: Bool) -> Void)?

    init(docker: Docker) { self.docker = docker }

    /// Start with these containers (id, its index among the services).
    func start(_ containers: [(id: String, service: Int, running: Bool)]) {
        let group = DispatchGroup()
        var history: [[Line]] = Array(repeating: [], count: containers.count)
        for (n, c) in containers.enumerated() {
            let member = Member(id: c.id, service: c.service)
            member.running = c.running
            lock.lock()
            members[c.id] = member
            lock.unlock()
            group.enter()
            Thread { [self] in
                let found = fetch(
                    member, path: "/containers/\(c.id)/logs?stdout=1&stderr=1&timestamps=1&tail=\(Self.history)")
                lock.lock()
                history[n] = found
                lock.unlock()
                group.leave()
            }.start()
        }
        group.notify(queue: .main) { [self] in
            guard !stopped else { return }
            lock.lock()
            let history = history
            lock.unlock()
            // Merged by time; a stable sort keeps each service's own order.
            let merged = history.enumerated()
                .flatMap { n, lines in lines.enumerated().map { (n, $0.offset, $0.element) } }
                .sorted { ($0.2.time, $0.0, $0.1) < ($1.2.time, $1.0, $1.1) }
                .map(\.2)
            lines = Array(merged.suffix(Self.kept))
            onLines?(lines, true)
            lock.lock()
            loaded = true
            let all = Array(members.values)
            lock.unlock()
            for member in all { follow(member) }
        }
    }

    /// The stack's containers now: one that has started again is followed
    /// again.
    func update(_ containers: [(id: String, service: Int, running: Bool)]) {
        lock.lock()
        guard loaded, !stopped else {
            lock.unlock()
            return
        }
        var started: [Member] = []
        for c in containers {
            let member =
                members[c.id]
                ?? {
                    let new = Member(id: c.id, service: c.service)
                    members[c.id] = new
                    return new
                }()
            if c.running && !member.running { started.append(member) }
            member.running = c.running
        }
        lock.unlock()
        for member in started { follow(member) }
    }

    private func follow(_ member: Member) {
        lock.lock()
        guard !member.following, !stopped else {
            lock.unlock()
            return
        }
        member.following = true
        let since = member.last.isEmpty ? "" : "&since=" + Self.justAfter(member.last)
        lock.unlock()
        Thread { [self] in
            _ = fetch(
                member, path: "/containers/\(member.id)/logs?stdout=1&stderr=1&timestamps=1&follow=1" + since,
                live: true)
            lock.lock()
            member.following = false
            member.connection = nil
            lock.unlock()
        }.start()
    }

    /// Read a log request to its end: its lines, or (live) each line handed
    /// to the pane as it comes.
    private func fetch(_ member: Member, path: String, live: Bool = false) -> [Line] {
        let terminal =
            ((try? docker.object("/containers/\(member.id)/json"))?["Config"] as? [String: Any])?["Tty"] as? Bool
            ?? false
        guard let stream = try? docker.open(path) else { return [] }
        lock.lock()
        if stopped {
            lock.unlock()
            stream.cancel()
            return []
        }
        if live { member.connection = stream }
        lock.unlock()
        var decoder = LogDecoder(raw: terminal)
        var partial = ""
        var found: [Line] = []
        while let data = stream.next() {
            partial += decoder.feed(data)
            var batch: [Line] = []
            while let end = partial.firstIndex(of: "\n") {
                let raw = String(partial[..<end])
                partial = String(partial[partial.index(after: end)...])
                batch.append(Self.line(raw, service: member.service))
            }
            guard let latest = batch.last else { continue }
            lock.lock()
            member.last = max(member.last, latest.time)
            lock.unlock()
            if live { deliver(batch) } else { found += batch }
        }
        return found
    }

    /// "TIME text" → a line, its terminal colours and carriage returns gone.
    private static func line(_ raw: String, service: Int) -> Line {
        let (time, text) =
            raw.firstIndex(of: " ").map { (String(raw[..<$0]), String(raw[raw.index(after: $0)...])) } ?? ("", raw)
        let clean = LogStream.escapes.stringByReplacingMatches(
            in: text, range: NSRange(text.startIndex..., in: text), withTemplate: "")
        return Line(time: time, service: service, text: clean.replacingOccurrences(of: "\r", with: ""))
    }

    /// Docker's `since` for one nanosecond after `time`: seconds since 1970
    /// with nine digits of fraction.
    static func justAfter(_ time: String) -> String {
        guard time.count >= 20, let date = ISO8601DateFormatter().date(from: time.prefix(19) + "Z") else { return "0" }
        var seconds = Int(date.timeIntervalSince1970)
        let digits = time.dropFirst(20).prefix { $0.isNumber }
        var nanos = (Int(String(digits).padding(toLength: 9, withPad: "0", startingAt: 0)) ?? 0) + 1
        if nanos >= 1_000_000_000 {
            seconds += 1
            nanos -= 1_000_000_000
        }
        return "\(seconds).\(String(format: "%09d", nanos))"
    }

    private func deliver(_ batch: [Line]) {
        lock.lock()
        waiting += batch
        if waiting.count > Self.kept { waiting.removeFirst(waiting.count - Self.kept) }
        let schedule = !flushScheduled
        flushScheduled = true
        lock.unlock()
        guard schedule else { return }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.08) { [self] in
            lock.lock()
            let new = waiting
            waiting = []
            flushScheduled = false
            lock.unlock()
            guard !stopped else { return }
            lines += new
            if lines.count > Self.kept { lines.removeFirst(lines.count - Self.kept) }
            onLines?(new, false)
        }
    }

    func stop() {
        lock.lock()
        stopped = true
        for member in members.values { member.connection?.cancel() }
        lock.unlock()
        onLines = nil
    }
}

/// The stack's logs, with a chip per service to hide or show its lines.
struct StackLogs: View {
    let docker: Docker
    let members: [ContainerItem]
    @State private var hidden: Set<Int> = []
    @State private var times = false

    /// Its services in a fixed order, so each keeps its colour.
    private var services: [String] {
        Array(Set(members.map { $0.service ?? $0.name })).sorted()
    }

    var body: some View {
        let services = services
        VStack(spacing: 0) {
            HStack(spacing: 6) {
                ForEach(Array(services.enumerated()), id: \.offset) { n, name in
                    let shown = !hidden.contains(n)
                    Button {
                        hidden.formSymmetricDifference([n])
                    } label: {
                        HStack(spacing: 4) {
                            Circle().fill(Color(nsColor: StackLogPane.colour(n))).frame(width: 7, height: 7)
                            Text(name)
                        }
                        .font(.caption)
                        .padding(.horizontal, 7)
                        .padding(.vertical, 3)
                        .background(Capsule().fill(shown ? Color.secondary.opacity(0.15) : Color.clear))
                        .overlay(Capsule().stroke(Color.secondary.opacity(0.3), lineWidth: 0.5))
                        .opacity(shown ? 1 : 0.45)
                    }
                    .buttonStyle(.plain)
                    .help(shown ? "Hide \(name)'s lines" : "Show \(name)'s lines")
                }
                Spacer(minLength: 8)
                Toggle("Times", isOn: $times)
                    .toggleStyle(.checkbox)
                    .font(.caption)
                    .help("Show when each line was written")
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            Divider()
            StackLogPane(docker: docker, members: members, services: services, hidden: hidden, times: times)
                .id(services.joined(separator: "\u{0}"))
        }
    }
}

struct StackLogPane: NSViewRepresentable {
    let docker: Docker
    let members: [ContainerItem]
    let services: [String]
    let hidden: Set<Int>
    let times: Bool

    static func colour(_ n: Int) -> NSColor {
        let colours: [NSColor] = [
            .systemBlue, .systemGreen, .systemOrange, .systemPink, .systemPurple, .systemTeal, .systemYellow,
            .systemRed, .systemIndigo, .systemBrown, .systemMint, .systemCyan,
        ]
        return colours[n % colours.count]
    }

    final class Coordinator {
        var feed: StackLogFeed?
        var hidden: Set<Int> = []
        var times = false
        var services: [String] = []
    }

    func makeCoordinator() -> Coordinator { Coordinator() }

    private func containers() -> [(id: String, service: Int, running: Bool)] {
        members.map { c in (c.id, services.firstIndex(of: c.service ?? c.name) ?? 0, c.running) }
    }

    func makeNSView(context: Context) -> TextPaneView {
        let view = TextPaneView()
        let coordinator = context.coordinator
        coordinator.hidden = hidden
        coordinator.times = times
        coordinator.services = services
        let feed = StackLogFeed(docker: docker)
        feed.onLines = { [weak view, weak coordinator] lines, reset in
            guard let view, let coordinator else { return }
            let text = Self.render(lines, coordinator)
            if reset { view.setAttributed(text) } else { view.appendAttributed(text) }
        }
        feed.start(containers())
        coordinator.feed = feed
        return view
    }

    func updateNSView(_ view: TextPaneView, context: Context) {
        let coordinator = context.coordinator
        coordinator.feed?.update(containers())
        if coordinator.hidden != hidden || coordinator.times != times {
            coordinator.hidden = hidden
            coordinator.times = times
            view.setAttributed(Self.render(coordinator.feed?.lines ?? [], coordinator))
        }
    }

    static func dismantleNSView(_ view: TextPaneView, coordinator: Coordinator) {
        coordinator.feed?.stop()
    }

    private static let parse = ISO8601DateFormatter()
    private static let format: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "HH:mm:ss.SSS"
        return f
    }()

    /// Docker's UTC time as the Mac's clock reads it, to the millisecond.
    private static func local(_ time: String) -> String {
        guard time.count >= 20, let date = parse.date(from: time.prefix(19) + "Z") else { return time }
        let millis =
            Double(String(time.dropFirst(20).prefix(3)).padding(toLength: 3, withPad: "0", startingAt: 0)).map {
                $0 / 1000
            } ?? 0
        return format.string(from: date.addingTimeInterval(millis))
    }

    /// Lines as the pane shows them: "web | text", the name coloured and
    /// padded so the text lines up; the time between them if asked.
    private static func render(_ lines: [StackLogFeed.Line], _ coordinator: Coordinator) -> NSAttributedString {
        let font = NSFont.monospacedSystemFont(ofSize: 11.5, weight: .regular)
        let bold = NSFont.monospacedSystemFont(ofSize: 11.5, weight: .semibold)
        let width = coordinator.services.map(\.count).max() ?? 0
        let out = NSMutableAttributedString()
        for line in lines where !coordinator.hidden.contains(line.service) {
            let name = line.service < coordinator.services.count ? coordinator.services[line.service] : "?"
            out.append(
                NSAttributedString(
                    string: name.padding(toLength: width, withPad: " ", startingAt: 0) + " | ",
                    attributes: [.font: bold, .foregroundColor: colour(line.service)]))
            if coordinator.times {
                let shown = local(line.time)
                out.append(
                    NSAttributedString(
                        string: shown + "  ", attributes: [.font: font, .foregroundColor: NSColor.secondaryLabelColor]))
            }
            out.append(
                NSAttributedString(
                    string: line.text + "\n", attributes: [.font: font, .foregroundColor: NSColor.labelColor]))
        }
        return out
    }
}
