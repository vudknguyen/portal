// What the windows show, kept current by Portal's event stream rather than
// by polling: the app does nothing while nothing changes.

import AppKit
import Foundation
import Observation

struct PortBinding: Hashable {
    let host: Int
    let container: Int
}

/// A container's place on one network.
struct Attachment: Hashable {
    let network: String
    let address: String
}

struct ContainerItem: Identifiable, Hashable {
    let id: String
    let name: String
    let image: String
    let state: String
    let status: String
    let ports: [PortBinding]
    let project: String?
    let command: String
    /// Its Compose service, which is also a name others reach it by.
    let service: String?
    /// The services Compose starts before this one.
    let dependsOn: [String]
    let networks: [Attachment]
    /// The ID of the image it was made from.
    let imageID: String
    /// The named volumes it mounts.
    let volumes: [String]
    /// Who started it last: `Claude Code in Terminal: docker compose up -d`.
    var startedBy: String? = nil
    /// The coding agent that did, and whether that run of it still goes.
    var agent: String? = nil
    var agentRunning = true
    /// That agent's session, when Portal could tell (`claude --resume <id>`).
    var session: String? = nil
    /// When it was last started, as Docker writes it (sorts as text).
    var startedAt: String? = nil
    /// Who created it, in the same form as `startedBy`.
    var createdBy: String? = nil
    /// The folder it was started from.
    var folder: String? = nil
    /// Set when the image is not arm64 (amd64, run with Rosetta).
    var arch: String? = nil
    /// Its kernel ran out of memory and killed one of its processes, in
    /// its last run.
    var oomKilled = false

    /// An agent started it and has since ended: likely forgotten.
    var leftBehind: Bool { agent != nil && !agentRunning && running }
    /// Its stack's VM is asleep (see the daemon's sleep on idle).
    var sleeping: Bool { status.hasSuffix("(sleeping)") }

    /// Its VM exists: running, or standing still while paused.
    var running: Bool { state == "running" || paused }
    var paused: Bool { state == "paused" }
    var failed: Bool { state == "exited" && !status.hasPrefix("Exited (0)") }
    var shortID: String { String(id.prefix(12)) }
}

struct ImageItem: Identifiable, Hashable {
    let id: String
    let name: String
    /// The image itself; several names may share one.
    let imageID: String
    let size: Int64
    let created: Date

    var shortID: String { String(imageID.replacingOccurrences(of: "sha256:", with: "").prefix(12)) }
}

struct VolumeItem: Identifiable, Hashable {
    var id: String { name }
    let name: String
    let created: String
    let path: String
    /// What it takes on the Mac's disk.
    let size: Int64
}

struct NetworkItem: Identifiable, Hashable {
    let id: String
    let name: String
    let driver: String
    let subnet: String
    var builtin: Bool { ["bridge", "host", "none"].contains(name) }
}

@Observable
final class Store {
    private(set) var connected = false
    /// Starting or stopping Portal itself.
    private(set) var switching = false
    private(set) var containers: [ContainerItem] = []
    /// nil until asked for: listing images wakes the image engine's VM.
    private(set) var images: [ImageItem]?
    private(set) var loadingImages = false
    /// The latest word on an image being pulled; nil when none is.
    private(set) var pulling: String?
    private(set) var volumes: [VolumeItem] = []
    private(set) var networks: [NetworkItem] = []
    /// Containers with an action in flight.
    private(set) var busy: Set<String> = []
    var problem: String?
    /// Whether Portal is the current Docker context while it runs, so that
    /// `docker` and Compose use it without `DOCKER_HOST`. Remembered across
    /// launches; `portal docker down` always gives the context back.
    private(set) var defaultDocker = UserDefaults.standard.bool(forKey: "defaultDocker")

    let docker = Docker()
    private let work = DispatchQueue(label: "portal.work", attributes: .concurrent)
    private var refreshPending = false
    private var ticker: Timer?

    init() {
        let monitor = Thread { [weak self] in self?.monitor() }
        monitor.name = "portal.events"
        monitor.start()
        // "Up 3 minutes" goes stale without an event; a slow tick fixes it.
        ticker = Timer.scheduledTimer(withTimeInterval: 30, repeats: true) { [weak self] _ in
            guard let self, self.connected, NSApp.windows.contains(where: { $0.isVisible && !$0.isMiniaturized }) else {
                return
            }
            self.refresh()
        }
    }

    // MARK: Keeping current

    /// Follows the event stream for as long as Portal is up; looks for
    /// Portal every two seconds while it is not.
    private func monitor() {
        while true {
            if let events = try? docker.open("/events") {
                DispatchQueue.main.async {
                    self.connected = true
                    self.refresh()
                }
                while events.next() != nil {
                    DispatchQueue.main.async { self.refresh() }
                }
                DispatchQueue.main.async {
                    self.connected = false
                    self.containers = []
                    self.images = nil
                    self.volumes = []
                    self.networks = []
                }
            }
            Thread.sleep(forTimeInterval: 2)
        }
    }

    /// Reload containers, a moment from now, so a burst of events costs one
    /// reload.
    func refresh() {
        guard !refreshPending else { return }
        refreshPending = true
        work.asyncAfter(deadline: .now() + 0.12) {
            let loaded = try? self.docker.list("/containers/json?all=1").map(Store.container)
            DispatchQueue.main.async {
                self.refreshPending = false
                if let loaded {
                    self.containers = loaded.sorted { ($0.project ?? "", $0.name) < ($1.project ?? "", $1.name) }
                }
            }
        }
    }

    private static func container(_ c: [String: Any]) -> ContainerItem {
        let labels = c["Labels"] as? [String: String] ?? [:]
        let ports = (c["Ports"] as? [[String: Any]] ?? []).compactMap { p -> PortBinding? in
            guard let host = p["PublicPort"] as? Int, let inside = p["PrivatePort"] as? Int, host > 0 else {
                return nil
            }
            return PortBinding(host: host, container: inside)
        }
        let attached = (c["NetworkSettings"] as? [String: Any])?["Networks"] as? [String: [String: Any]] ?? [:]
        let name = (c["Names"] as? [String])?.first.map { String($0.drop(while: { $0 == "/" })) } ?? ""
        return ContainerItem(
            id: c["Id"] as? String ?? "",
            name: name,
            image: c["Image"] as? String ?? "",
            state: c["State"] as? String ?? "",
            status: c["Status"] as? String ?? "",
            ports: Array(Set(ports)).sorted { $0.host < $1.host },
            project: labels["com.docker.compose.project"],
            command: c["Command"] as? String ?? "",
            service: labels["com.docker.compose.service"],
            dependsOn: (labels["com.docker.compose.depends_on"] ?? "").split(separator: ",").compactMap {
                $0.split(separator: ":").first.map(String.init)
            },
            networks: attached.map { Attachment(network: $0.key, address: $0.value["IPAddress"] as? String ?? "") }
                .sorted { $0.network < $1.network },
            imageID: c["ImageID"] as? String ?? "",
            volumes: (c["Mounts"] as? [[String: Any]] ?? []).filter { $0["Type"] as? String == "volume" }.compactMap {
                $0["Name"] as? String
            },
            startedBy: labels["dev.portal.started-by"],
            agent: labels["dev.portal.agent"],
            agentRunning: labels["dev.portal.agent-running"] != "false",
            session: labels["dev.portal.agent-session"],
            startedAt: labels["dev.portal.started-at"],
            createdBy: labels["dev.portal.created-by"],
            folder: labels["dev.portal.cwd"],
            arch: labels["dev.portal.arch"],
            oomKilled: labels["dev.portal.oom-killed"] == "true"
        )
    }

    func loadImages() {
        guard connected, !loadingImages else { return }
        loadingImages = true
        run(
            {
                try self.docker.list("/images/json").flatMap { image -> [ImageItem] in
                    let id = image["Id"] as? String ?? ""
                    let tags = (image["RepoTags"] as? [String] ?? []).filter { $0 != "<none>:<none>" }
                    let size = (image["Size"] as? NSNumber)?.int64Value ?? 0
                    let created = Date(timeIntervalSince1970: (image["Created"] as? NSNumber)?.doubleValue ?? 0)
                    return (tags.isEmpty ? ["<untagged>"] : tags).map {
                        ImageItem(id: id + $0, name: $0, imageID: id, size: size, created: created)
                    }
                }
            },
            then: { images in
                self.loadingImages = false
                if let images { self.images = images.sorted { $0.name < $1.name } }
            })
    }

    func loadVolumes() {
        run(
            {
                let volumes = try self.docker.object("/volumes")["Volumes"] as? [[String: Any]] ?? []
                return volumes.map {
                    VolumeItem(
                        name: $0["Name"] as? String ?? "",
                        created: String(($0["CreatedAt"] as? String ?? "").prefix(10)),
                        path: $0["Mountpoint"] as? String ?? "",
                        size: (($0["UsageData"] as? [String: Any])?["Size"] as? NSNumber)?.int64Value ?? 0
                    )
                }
            }, then: { if let volumes = $0 { self.volumes = volumes.sorted { $0.name < $1.name } } })
    }

    func loadNetworks() {
        run(
            {
                try self.docker.list("/networks").map { n in
                    let ipam = (n["IPAM"] as? [String: Any])?["Config"] as? [[String: Any]]
                    return NetworkItem(
                        id: n["Id"] as? String ?? "", name: n["Name"] as? String ?? "",
                        driver: n["Driver"] as? String ?? "", subnet: ipam?.first?["Subnet"] as? String ?? "")
                }
            },
            then: {
                if let networks = $0 {
                    self.networks = networks.sorted { ($0.builtin ? 0 : 1, $0.name) < ($1.builtin ? 0 : 1, $1.name) }
                }
            })
    }

    /// Do `job` off the main thread; hand its result (nil if it failed, with
    /// the reason in `problem`) back on the main thread.
    private func run<T>(_ job: @escaping () throws -> T, then: @escaping (T?) -> Void) {
        work.async {
            let result = Result { try job() }
            DispatchQueue.main.async {
                switch result {
                case .success(let value):
                    then(value)
                case .failure(let error):
                    self.problem = error.localizedDescription
                    then(nil)
                }
            }
        }
    }

    // MARK: Actions

    /// start, stop or restart.
    func perform(_ verb: String, on container: ContainerItem) {
        busy.insert(container.id)
        let query = verb == "start" ? "" : "?t=5"
        run(
            { try self.docker.call("POST", "/containers/\(container.id)/\(verb)\(query)") },
            then: { _ in
                self.busy.remove(container.id)
                self.refresh()
            })
    }

    /// Start or stop a Compose stack, one container after another: started
    /// in the order of what depends on what, stopped in the reverse.
    func perform(_ verb: String, onStack members: [ContainerItem]) {
        var ordered: [ContainerItem] = []
        var left = members.filter { $0.running != (verb == "start") }
        while !left.isEmpty {
            let waiting = Set(left.compactMap(\.service))
            // Whatever waits on nothing still to come; all of it, should the
            // services depend on each other in a circle.
            let ready = left.filter { $0.dependsOn.allSatisfy { !waiting.contains($0) } }
            let next = ready.isEmpty ? left : ready
            ordered += next
            left.removeAll { next.contains($0) }
        }
        if verb == "stop" { ordered.reverse() }
        busy.formUnion(ordered.map(\.id))
        let query = verb == "start" ? "" : "?t=5"
        work.async {
            var failure: String?
            for container in ordered {
                do {
                    try self.docker.call("POST", "/containers/\(container.id)/\(verb)\(query)")
                } catch {
                    failure = failure ?? "\(container.name): \(error.localizedDescription)"
                }
                DispatchQueue.main.async {
                    self.busy.remove(container.id)
                    self.refresh()
                }
            }
            if let failure { DispatchQueue.main.async { self.problem = failure } }
        }
    }

    /// The other containers on a network.
    func peers(of container: ContainerItem, on network: String) -> [ContainerItem] {
        containers.filter { $0.id != container.id && $0.networks.contains { $0.network == network } }
    }

    func remove(_ container: ContainerItem) {
        busy.insert(container.id)
        run(
            { try self.docker.call("DELETE", "/containers/\(container.id)?force=1") },
            then: { _ in
                self.busy.remove(container.id)
                self.refresh()
            })
    }

    func remove(_ image: ImageItem) {
        // An image without a name goes by its ID.
        let named = image.name == "<untagged>" ? image.imageID : image.name
        let name = named.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? named
        run(
            { try self.docker.call("DELETE", "/images/\(name)") },
            then: { _ in
                self.loadingImages = false
                self.loadImages()
            })
    }

    /// Pull an image by name, reporting progress in `pulling`.
    func pull(_ reference: String) {
        guard pulling == nil else { return }
        let name = reference.trimmingCharacters(in: .whitespaces)
        // Without a tag Docker would fetch every tag of the image.
        let tagged =
            name.split(separator: "/").last?.contains(":") == true || name.contains("@") ? name : name + ":latest"
        pulling = "Pulling \(tagged)…"
        work.async {
            var failure: String?
            do {
                let query = tagged.addingPercentEncoding(withAllowedCharacters: .alphanumerics) ?? tagged
                let stream = try self.docker.open("/images/create?fromImage=\(query)", method: "POST")
                var pending = Data()
                while let data = stream.next() {
                    pending.append(data)
                    while let end = pending.firstIndex(of: 10) {
                        let line = pending[pending.startIndex..<end]
                        pending.removeSubrange(pending.startIndex...end)
                        guard let said = try? JSONSerialization.jsonObject(with: line) as? [String: Any] else {
                            continue
                        }
                        if let error = said["error"] as? String { failure = error }
                        if let status = said["status"] as? String {
                            let progress = (said["progress"] as? String).map { " " + $0 } ?? ""
                            DispatchQueue.main.async { self.pulling = "\(tagged): \(status)\(progress)" }
                        }
                    }
                }
            } catch {
                failure = error.localizedDescription
            }
            DispatchQueue.main.async {
                self.pulling = nil
                if let failure { self.problem = "Could not pull \(tagged): \(failure)" }
                self.loadingImages = false
                self.loadImages()
            }
        }
    }

    /// A new container from an image, started with the image's own command.
    func run(_ image: ImageItem) {
        run(
            {
                let made =
                    try JSONSerialization.jsonObject(
                        with: self.docker.call(
                            "POST", "/containers/create", body: ["Image": image.name, "Tty": true, "OpenStdin": true]))
                    as? [String: Any]
                guard let id = made?["Id"] as? String else {
                    throw DockerError(message: "Portal did not create the container")
                }
                try self.docker.call("POST", "/containers/\(id)/start")
            }, then: { _ in self.refresh() })
    }

    /// Remove what nothing uses: "images", "volumes" or "networks".
    func prune(_ kind: String) {
        let filters = ["images": "{\"dangling\":[\"false\"]}", "volumes": "{\"all\":[\"true\"]}"][kind]
        let query =
            filters.flatMap { $0.addingPercentEncoding(withAllowedCharacters: .alphanumerics) }.map { "?filters=" + $0 }
            ?? ""
        run(
            { try self.docker.call("POST", "/\(kind)/prune\(query)") },
            then: { _ in
                switch kind {
                case "images":
                    self.loadingImages = false
                    self.loadImages()
                case "volumes": self.loadVolumes()
                default: self.loadNetworks()
                }
            })
    }

    func createVolume(_ name: String) {
        run(
            { try self.docker.call("POST", "/volumes/create", body: ["Name": name]) }, then: { _ in self.loadVolumes() }
        )
    }

    func createNetwork(_ name: String) {
        run(
            { try self.docker.call("POST", "/networks/create", body: ["Name": name]) },
            then: { _ in self.loadNetworks() })
    }

    func remove(_ volume: VolumeItem) {
        run({ try self.docker.call("DELETE", "/volumes/\(volume.name)") }, then: { _ in self.loadVolumes() })
    }

    func remove(_ network: NetworkItem) {
        run({ try self.docker.call("DELETE", "/networks/\(network.id)") }, then: { _ in self.loadNetworks() })
    }

    func inspect(_ container: ContainerItem, then: @escaping (String) -> Void) {
        run(
            {
                let object = try JSONSerialization.jsonObject(
                    with: self.docker.call("GET", "/containers/\(container.id)/json"))
                let pretty = try JSONSerialization.data(
                    withJSONObject: object, options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes])
                return String(decoding: pretty, as: UTF8.self)
            }, then: { then($0 ?? "") })
    }

    /// The container's processes as a table, the way `docker top` prints it.
    func processes(_ container: ContainerItem, then: @escaping (String) -> Void) {
        work.async {
            let top = try? self.docker.object("/containers/\(container.id)/top")
            let rows = [top?["Titles"] as? [String] ?? []] + (top?["Processes"] as? [[String]] ?? [])
            let columns = rows.map(\.count).max() ?? 0
            let widths = (0..<columns).map { column in rows.map { $0.count > column ? $0[column].count : 0 }.max() ?? 0
            }
            let text = rows.map { row in
                // The last column, the command, is as long as it is.
                row.enumerated().map {
                    $0.offset == columns - 1
                        ? $0.element : $0.element.padding(toLength: widths[$0.offset] + 2, withPad: " ", startingAt: 0)
                }.joined()
            }.joined(separator: "\n")
            DispatchQueue.main.async { then(top == nil ? "" : text) }
        }
    }

    // MARK: Clean-up

    /// The rules as Portal has them (see the daemon's `rules`), kept as JSON
    /// so that what this app does not show survives an edit.
    private(set) var rules: [String: Any]?
    /// What the rules would do now, and whether images were looked at.
    private(set) var cleanupPlan: [[String: Any]] = []
    private(set) var cleanupImagesChecked = false
    private(set) var cleanupLog: [[String: Any]] = []
    private(set) var cleaning = false

    func loadCleanup(images: Bool = false) {
        run(
            {
                let rules = try self.docker.object("/portal/rules")
                let plan = try self.docker.object("/portal/cleanup" + (images ? "?images=1" : ""))
                let log = try self.docker.list("/portal/cleanup/log")
                return (rules, plan, log)
            },
            then: { loaded in
                guard let (rules, plan, log) = loaded else { return }
                self.rules = rules
                self.cleanupPlan = plan["Steps"] as? [[String: Any]] ?? []
                self.cleanupImagesChecked = plan["ImagesChecked"] as? Bool ?? false
                self.cleanupLog = log.reversed()
            })
    }

    /// Replace the rules; Portal refuses rules that make no sense, and the
    /// ones it has stay.
    func saveRules(_ rules: [String: Any]) {
        self.rules = rules
        run({ try self.docker.call("PUT", "/portal/rules", body: rules) }, then: { _ in self.loadCleanup() })
    }

    func cleanNow(images: Bool) {
        guard !cleaning else { return }
        cleaning = true
        run(
            { try self.docker.call("POST", "/portal/cleanup" + (images ? "?images=1" : "")) },
            then: { _ in
                self.cleaning = false
                self.loadCleanup(images: images)
                self.refresh()
            })
    }

    /// Put a stack's VM to sleep, or wake it.
    func sleep(stack: String, _ asleep: Bool) {
        let name = stack.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? stack
        run(
            { try self.docker.call("POST", "/portal/stacks/\(name)/\(asleep ? "sleep" : "wake")") },
            then: { _ in self.refresh() })
    }

    // MARK: Settings

    /// Portal's settings as it keeps them (see the daemon's `settings`).
    private(set) var settings: [String: Any] = [:]
    /// Stacks restarting now, for a new VM.
    private(set) var restarting: Set<String> = []

    /// The memory ceiling a stack's VM gets unless set otherwise, in MB;
    /// nil while Portal's own default stands.
    var stackMemoryDefault: Int? { (settings["StackMemoryMB"] as? NSNumber)?.intValue }
    var builtinStackMemory: Int { (settings["DefaultStackMemoryMB"] as? NSNumber)?.intValue ?? 4096 }
    var macMemory: Int { (settings["MacMemoryMB"] as? NSNumber)?.intValue ?? 16384 }
    /// The ceiling set in this app for one stack, in MB.
    func stackMemory(_ stack: String) -> Int? {
        (((settings["Stacks"] as? [String: Any])?[stack] as? [String: Any])?["MemoryMB"] as? NSNumber)?.intValue
    }

    func loadSettings() {
        run({ try self.docker.object("/portal/settings") }, then: { if let saved = $0 { self.settings = saved } })
    }

    /// Change the default ceiling; nil goes back to Portal's own.
    func setStackMemoryDefault(_ mb: Int?) {
        run(
            {
                try self.docker.object(
                    "/portal/settings", method: "PUT", body: ["StackMemoryMB": mb as Any? ?? NSNull()])
            },
            then: { if let saved = $0 { self.settings = saved } })
    }

    /// Change one stack's ceiling (nil: as the stack's label or the default
    /// says), and restart the stack for it, when asked.
    func setStackMemory(_ stack: String, _ mb: Int?, restart: Bool) {
        let name = stack.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? stack
        run(
            {
                try self.docker.object(
                    "/portal/stacks/\(name)/settings", method: "PUT", body: ["MemoryMB": mb as Any? ?? NSNull()])
            },
            then: { saved in
                if let saved { self.settings = saved }
                if restart && saved != nil { self.restart(stack: stack) }
            })
    }

    /// Stop a stack's containers and start them again, in a new VM.
    func restart(stack: String) {
        guard !restarting.contains(stack) else { return }
        restarting.insert(stack)
        let name = stack.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? stack
        run(
            { try self.docker.call("POST", "/portal/stacks/\(name)/restart") },
            then: { _ in
                self.restarting.remove(stack)
                self.refresh()
            })
        DispatchQueue.main.asyncAfter(deadline: .now() + 1) { self.refresh() }
    }

    // MARK: Portal itself

    /// The `portal` command: beside the app when bundled, else on the PATH.
    static var portalBinary: String? {
        var places = [Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/portal").path]
        if let named = ProcessInfo.processInfo.environment["PORTAL_BIN"] { places.insert(named, at: 0) }
        let path = ProcessInfo.processInfo.environment["PATH"] ?? ""
        places += (path.split(separator: ":").map(String.init) + ["/usr/local/bin", "/opt/homebrew/bin"]).map {
            $0 + "/portal"
        }
        return places.first { FileManager.default.isExecutableFile(atPath: $0) }
    }

    /// Run the `portal` command to completion; its error output is the
    /// failure message.
    private func portal(_ arguments: [String]) throws {
        guard let binary = Store.portalBinary else {
            throw DockerError(message: "Cannot find the portal command. Put it on your PATH or set PORTAL_BIN.")
        }
        let process = Process()
        process.executableURL = URL(fileURLWithPath: binary)
        process.arguments = arguments
        let errors = Pipe()
        process.standardOutput = FileHandle.nullDevice
        process.standardError = errors
        try process.run()
        let said = errors.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        if process.terminationStatus != 0 {
            throw DockerError(
                message: String(decoding: said, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines))
        }
    }

    /// `portal docker up` or `portal docker down`.
    func power(on: Bool) {
        guard !switching else { return }
        switching = true
        let arguments = ["docker"] + (on ? (defaultDocker ? ["up", "--activate"] : ["up"]) : ["down"])
        run({ try self.portal(arguments) }, then: { _ in self.switching = false })
    }

    /// Turn the default-Docker setting on or off. It applies at once if
    /// Portal is running, otherwise at the next start.
    func setDefaultDocker(_ on: Bool) {
        defaultDocker = on
        UserDefaults.standard.set(on, forKey: "defaultDocker")
        guard connected else { return }
        run({ try self.portal(["docker", on ? "activate" : "deactivate"]) }, then: { _ in })
    }

    /// A shell inside a container, in the user's Terminal.
    func openTerminal(_ container: ContainerItem) {
        let script = """
            #!/bin/sh
            export DOCKER_HOST='unix://\(docker.socketPath)'
            clear
            exec docker exec -it \(container.id) sh -c 'command -v bash >/dev/null && exec bash || exec sh'
            """
        let file = FileManager.default.temporaryDirectory.appendingPathComponent("portal-\(container.shortID).command")
        do {
            try script.write(to: file, atomically: true, encoding: .utf8)
            try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: file.path)
            NSWorkspace.shared.open(file)
        } catch {
            problem = error.localizedDescription
        }
    }
}

/// A container's output, followed live and handed to the view in batches.
/// Only the latest `shown` lines are fetched: a log can be far more than a
/// text view should hold, and the newest output is what is looked for.
final class LogStream {
    static let shown = 10_000
    private var connection: Connection?
    private let lock = NSLock()
    private var waiting = ""
    private var flushScheduled = false
    private var stopped = false
    var onText: ((String) -> Void)?
    /// Told, once, whether the log has more than is shown.
    var onEarlier: ((Bool) -> Void)?

    static let escapes = try! NSRegularExpression(pattern: "\u{1B}\\[[0-9;?]*[ -/]*[@-~]")

    func start(_ docker: Docker, container: String) {
        Thread { [self] in
            let terminal =
                ((try? docker.object("/containers/\(container)/json"))?["Config"] as? [String: Any])?["Tty"] as? Bool
                ?? false
            guard
                let stream = try? docker.open(
                    "/containers/\(container)/logs?stdout=1&stderr=1&follow=1&tail=\(LogStream.shown)")
            else { return }
            // Whether anything came before: one line more than is shown.
            Thread { [self] in
                guard
                    let check = try? docker.open(
                        "/containers/\(container)/logs?stdout=1&stderr=1&tail=\(LogStream.shown + 1)")
                else { return }
                var decoder = LogDecoder(raw: terminal)
                var lines = 0
                while let data = check.next() {
                    lines += decoder.feed(data).utf8.reduce(0) { $1 == 10 ? $0 + 1 : $0 }
                }
                let earlier = lines > LogStream.shown
                DispatchQueue.main.async { self.onEarlier?(earlier) }
            }.start()
            lock.lock()
            connection = stream
            let late = stopped
            lock.unlock()
            if late { return }
            var decoder = LogDecoder(raw: terminal)
            while let data = stream.next() {
                let text = decoder.feed(data)
                if !text.isEmpty { deliver(text) }
            }
        }.start()
    }

    private func deliver(_ text: String) {
        lock.lock()
        waiting += text
        // Cap what is queued for the view; when output outruns drawing,
        // only the most recent part is kept.
        if waiting.utf8.count > 512 * 1024 {
            waiting = String(waiting.suffix(256 * 1024))
        }
        let schedule = !flushScheduled
        flushScheduled = true
        lock.unlock()
        guard schedule else { return }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.08) { [self] in
            lock.lock()
            let text = waiting
            waiting = ""
            flushScheduled = false
            lock.unlock()
            let range = NSRange(text.startIndex..., in: text)
            onText?(LogStream.escapes.stringByReplacingMatches(in: text, range: range, withTemplate: ""))
        }
    }

    func stop() {
        lock.lock()
        stopped = true
        connection?.cancel()
        connection = nil
        lock.unlock()
        onText = nil
        onEarlier = nil
    }
}

/// What a running container is using, as Portal reports it each second.
/// It is followed only while something shows it.
final class UsageStream {
    private var connection: Connection?
    private let lock = NSLock()
    private var stopped = false
    var onUsage: ((String) -> Void)?

    func start(_ docker: Docker, container: String) {
        Thread { [self] in
            guard let stream = try? docker.open("/containers/\(container)/stats") else { return }
            lock.lock()
            connection = stream
            let late = stopped
            lock.unlock()
            if late { return }
            var pending = Data()
            while let data = stream.next() {
                pending.append(data)
                while let end = pending.firstIndex(of: 10) {
                    let line = pending[pending.startIndex..<end]
                    pending.removeSubrange(pending.startIndex...end)
                    guard let sample = try? JSONSerialization.jsonObject(with: line) as? [String: Any] else { continue }
                    let text = UsageStream.describe(sample)
                    DispatchQueue.main.async { self.onUsage?(text) }
                }
            }
        }.start()
    }

    /// "CPU 1.5% · 84 MB of 2 GB", or nothing for a container that is not running.
    static func describe(_ sample: [String: Any]) -> String {
        func number(_ path: String...) -> Double {
            var value: Any? = sample
            for key in path { value = (value as? [String: Any])?[key] }
            return (value as? NSNumber)?.doubleValue ?? 0
        }
        let limit = number("memory_stats", "limit")
        guard limit > 0 else { return "" }
        let busy = number("cpu_stats", "cpu_usage", "total_usage") - number("precpu_stats", "cpu_usage", "total_usage")
        let all = number("cpu_stats", "system_cpu_usage") - number("precpu_stats", "system_cpu_usage")
        let memory = { (bytes: Double) in ByteCountFormatter.string(fromByteCount: Int64(bytes), countStyle: .memory) }
        let cpu =
            all > 0 && number("precpu_stats", "system_cpu_usage") > 0
            ? String(format: "CPU %.1f%% · ", busy / all * number("cpu_stats", "online_cpus") * 100) : ""
        return "\(cpu)\(memory(number("memory_stats", "usage"))) of \(memory(limit))"
    }

    func stop() {
        lock.lock()
        stopped = true
        connection?.cancel()
        connection = nil
        lock.unlock()
        onUsage = nil
    }
}
