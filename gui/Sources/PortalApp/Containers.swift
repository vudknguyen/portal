import AppKit
import SwiftUI

struct ContainersView: View {
    @Environment(Store.self) private var store
    @State private var selection: String?
    @State private var search = ""
    @State private var runningOnly = false

    private var shown: [ContainerItem] {
        store.containers.filter { c in
            (!runningOnly || c.running)
                && (search.isEmpty || c.name.localizedCaseInsensitiveContains(search) || c.image.localizedCaseInsensitiveContains(search))
        }
    }

    /// Compose projects first, each as a group; the rest under one heading.
    private var groups: [(title: String, items: [ContainerItem])] {
        let byProject = Dictionary(grouping: shown) { $0.project ?? "" }
        return byProject.keys.sorted { ($0.isEmpty ? 1 : 0, $0) < ($1.isEmpty ? 1 : 0, $1) }.map { key in
            (key.isEmpty ? "Containers" : key, byProject[key]!)
        }
    }

    var body: some View {
        HSplitView {
            list.frame(minWidth: 340, idealWidth: 430, maxWidth: .infinity, maxHeight: .infinity)
            if let selected = store.containers.first(where: { $0.id == selection }) {
                ContainerDetail(container: selected)
                    .id(selected.id)
                    .frame(minWidth: 380, idealWidth: 560, maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .searchable(text: $search, placement: .toolbar, prompt: "Name or image")
        .toolbar {
            ToolbarItem {
                Toggle(isOn: $runningOnly) { Label("Running only", systemImage: "play.circle") }
                    .help("Show running containers only")
            }
        }
        .onChange(of: store.containers.count) {
            // Debugging aid, with PORTAL_SNAPSHOT: open this container.
            if let name = ProcessInfo.processInfo.environment["PORTAL_SELECT"], selection == nil {
                selection = store.containers.first { $0.name == name }?.id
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
                Text(store.defaultDocker ? "docker run -d -p 8080:80 nginx" : "docker --context portal run -d -p 8080:80 nginx")
                    .font(.system(.callout, design: .monospaced))
                    .textSelection(.enabled)
            }
        } else if shown.isEmpty {
            ContentUnavailableView.search(text: search)
        } else {
            List(selection: $selection) {
                ForEach(groups, id: \.title) { group in
                    SwiftUI.Section(group.title) {
                        ForEach(group.items) { container in
                            ContainerRow(container: container).tag(container.id)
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
            .fill(container.running ? Color.green : container.failed ? Color.red : Color.secondary.opacity(0.4))
            .frame(width: 9, height: 9)
            .help(container.status)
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
                Text(container.image).font(.caption).foregroundStyle(.secondary).lineLimit(1)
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
                    Button { confirmingRemoval = true } label: { Image(systemName: "trash") }
                        .help("Delete")
                }
                .buttonStyle(.borderless)
                .frame(width: 44)
            }
        }
        .padding(.vertical, 3)
        .contextMenu {
            Button(container.running ? "Stop" : "Start") { store.perform(container.running ? "stop" : "start", on: container) }
            Button("Restart") { store.perform("restart", on: container) }.disabled(!container.running)
            Button("Terminal") { store.openTerminal(container) }.disabled(!container.running)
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
            Text(container.running ? "The container is running and will be stopped. Its files and log will be deleted." : "The container's files and log will be deleted.")
        }
    }
}

struct ContainerDetail: View {
    @Environment(Store.self) private var store
    let container: ContainerItem
    @State private var tab = "Logs"
    @State private var details = ""

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                StatusDot(container: container)
                VStack(alignment: .leading, spacing: 2) {
                    Text(container.name).font(.headline).lineLimit(1)
                    Text("\(container.image) · \(container.shortID) · \(container.status)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .textSelection(.enabled)
                }
                Spacer()
                Picker("", selection: $tab) {
                    Text("Logs").tag("Logs")
                    Text("Details").tag("Details")
                }
                .pickerStyle(.segmented)
                .fixedSize()
                Button { store.perform("restart", on: container) } label: { Image(systemName: "arrow.clockwise") }
                    .help("Restart")
                    .disabled(!container.running)
                Button { store.openTerminal(container) } label: { Image(systemName: "terminal") }
                    .help("Open a shell in Terminal")
                    .disabled(!container.running)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            Divider()
            if tab == "Logs" {
                LogView(docker: store.docker, container: container.id)
            } else {
                TextPane(text: details)
                    .onAppear { store.inspect(container) { details = $0 } }
            }
        }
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
        documentView = text
        hasVerticalScroller = true
        drawsBackground = true
    }

    required init?(coder: NSCoder) { fatalError("not used") }

    private var attributes: [NSAttributedString.Key: Any] {
        [.font: text.font as Any, .foregroundColor: NSColor.labelColor]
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

struct LogView: NSViewRepresentable {
    let docker: Docker
    let container: String

    func makeCoordinator() -> LogStream { LogStream() }

    func makeNSView(context: Context) -> TextPaneView {
        let view = TextPaneView()
        context.coordinator.onText = { [weak view] in view?.append($0) }
        context.coordinator.start(docker, container: container)
        return view
    }

    func updateNSView(_ view: TextPaneView, context: Context) {}

    static func dismantleNSView(_ view: TextPaneView, coordinator: LogStream) {
        coordinator.stop()
    }
}
