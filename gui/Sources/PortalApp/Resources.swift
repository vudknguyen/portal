import AppKit
import SwiftUI

/// "1 image", "3 images".
func counted(_ count: Int, _ noun: String) -> String {
    "\(count) \(noun)\(count == 1 ? "" : "s")"
}

/// A toolbar button that asks for one name in a small popover.
struct NamePrompt: View {
    let title: String
    let symbol: String
    let prompt: String
    let confirm: String
    let action: (String) -> Void
    @State private var asking = false
    @State private var name = ""

    private var entered: String { name.trimmingCharacters(in: .whitespaces) }

    var body: some View {
        Button {
            asking = true
        } label: {
            Label(title, systemImage: symbol)
        }
        .help(title)
        .popover(isPresented: $asking, arrowEdge: .bottom) {
            HStack(spacing: 8) {
                TextField(prompt, text: $name)
                    .textFieldStyle(.roundedBorder)
                    .frame(width: 240)
                    .onSubmit(submit)
                Button(confirm, action: submit)
                    .keyboardShortcut(.defaultAction)
                    .disabled(entered.isEmpty)
            }
            .padding(12)
        }
    }

    private func submit() {
        guard !entered.isEmpty else { return }
        action(entered)
        name = ""
        asking = false
    }
}

/// The names of the containers that use something, or a dash.
struct UsedBy: View {
    let names: [String]

    var body: some View {
        Text(names.isEmpty ? "–" : names.joined(separator: ", "))
            .foregroundStyle(names.isEmpty ? .tertiary : .primary)
            .lineLimit(1)
            .help(names.joined(separator: "\n"))
    }
}

struct ImagesView: View {
    @Environment(Store.self) private var store
    @State private var selection: ImageItem.ID?
    @State private var removing: ImageItem?
    @State private var pruning = false

    private func users(_ image: ImageItem) -> [String] {
        store.containers.filter { $0.imageID == image.imageID }.map(\.name)
    }

    var body: some View {
        VStack(spacing: 0) {
            if let images = store.images {
                if images.isEmpty {
                    ContentUnavailableView(
                        "No images", systemImage: "square.stack.3d.up",
                        description: Text("Images appear here once pulled or built."))
                } else {
                    Table(images, selection: $selection) {
                        TableColumn("Image") { Text($0.name).lineLimit(1) }
                        TableColumn("ID") { Text($0.shortID).font(.callout.monospaced()).foregroundStyle(.secondary) }
                            .width(110)
                        TableColumn("Size") {
                            Text(ByteCountFormatter.string(fromByteCount: $0.size, countStyle: .file)).monospacedDigit()
                        }
                        .width(90)
                        TableColumn("Created") { Text($0.created, format: .relative(presentation: .named)) }
                            .width(120)
                        TableColumn("Used by") { UsedBy(names: users($0)) }
                    }
                    .contextMenu(forSelectionType: ImageItem.ID.self) { ids in
                        if let image = images.first(where: { ids.contains($0.id) }) {
                            Button("Run") { store.run(image) }.disabled(image.name == "<untagged>")
                            Button("Copy Name") {
                                NSPasteboard.general.clearContents()
                                NSPasteboard.general.setString(image.name, forType: .string)
                            }
                            Divider()
                            Button("Delete…", role: .destructive) { removing = image }.disabled(!users(image).isEmpty)
                        }
                    }
                }
            } else {
                // Listing images starts the image engine's VM, which holds
                // memory until it idles out.
                ContentUnavailableView {
                    Label("Images", systemImage: "square.stack.3d.up")
                } description: {
                    Text("Listing images starts the image engine. It stops on its own after about 30 seconds idle.")
                } actions: {
                    if store.loadingImages {
                        ProgressView().controlSize(.small)
                    } else {
                        Button("Show Images") { store.loadImages() }
                    }
                }
            }
            if let pulling = store.pulling {
                Divider()
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(pulling).font(.callout.monospacedDigit()).foregroundStyle(.secondary).lineLimit(1)
                    Spacer()
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 7)
                .background(.bar)
            }
        }
        .navigationTitle("Images")
        .onAppear {
            // Opening the page is asking for the list; the engine idles out
            // again on its own.
            if store.images == nil { store.loadImages() }
        }
        .navigationSubtitle(
            store.images.map { images in
                "\(counted(images.count, "image")) · \(ByteCountFormatter.string(fromByteCount: Dictionary(images.map { ($0.imageID, $0.size) }, uniquingKeysWith: { a, _ in a }).values.reduce(0, +), countStyle: .file))"
            } ?? ""
        )
        .toolbar {
            ToolbarItemGroup {
                NamePrompt(title: "Pull an Image", symbol: "arrow.down.circle", prompt: "nginx:alpine", confirm: "Pull")
                { store.pull($0) }
                .disabled(store.pulling != nil)
                Button {
                    pruning = true
                } label: {
                    Label("Remove Unused", systemImage: "trash.slash")
                }
                .help("Delete images no container was made from")
                .disabled(store.images?.contains { users($0).isEmpty } != true)
                Button {
                    store.loadImages()
                } label: {
                    Label("Refresh", systemImage: "arrow.clockwise")
                }
                .disabled(store.loadingImages)
            }
        }
        .confirmationDialog(
            "Delete \(removing?.name ?? "")?",
            isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } })
        ) {
            Button("Delete", role: .destructive) {
                if let removing { store.remove(removing) }
            }
        }
        .confirmationDialog("Delete every image no container was made from?", isPresented: $pruning) {
            Button("Delete Unused Images", role: .destructive) { store.prune("images") }
        } message: {
            Text(
                "\(counted(Set((store.images ?? []).filter { users($0).isEmpty }.map(\.imageID)).count, "image")) will be deleted. They can be pulled or built again."
            )
        }
    }
}

struct VolumesView: View {
    @Environment(Store.self) private var store
    @State private var selection: VolumeItem.ID?
    @State private var removing: VolumeItem?
    @State private var pruning = false

    private func users(_ volume: VolumeItem) -> [String] {
        store.containers.filter { $0.volumes.contains(volume.name) }.map(\.name)
    }

    var body: some View {
        Group {
            if store.volumes.isEmpty {
                ContentUnavailableView(
                    "No volumes", systemImage: "externaldrive",
                    description: Text("Volumes keep data that outlives a container."))
            } else {
                Table(store.volumes, selection: $selection) {
                    TableColumn("Volume") { Text($0.name).lineLimit(1) }
                    TableColumn("Size") {
                        Text(ByteCountFormatter.string(fromByteCount: $0.size, countStyle: .file)).monospacedDigit()
                    }.width(90)
                    TableColumn("Created") { Text($0.created) }.width(110)
                    TableColumn("Used by") { UsedBy(names: users($0)) }
                }
                .contextMenu(forSelectionType: VolumeItem.ID.self) { ids in
                    if let volume = store.volumes.first(where: { ids.contains($0.id) }) {
                        Button("Show in Finder") {
                            NSWorkspace.shared.selectFile(nil, inFileViewerRootedAtPath: volume.path)
                        }
                        Button("Copy Name") {
                            NSPasteboard.general.clearContents()
                            NSPasteboard.general.setString(volume.name, forType: .string)
                        }
                        Divider()
                        Button("Delete…", role: .destructive) { removing = volume }.disabled(!users(volume).isEmpty)
                    }
                }
            }
        }
        .navigationTitle("Volumes")
        .navigationSubtitle(
            "\(counted(store.volumes.count, "volume")) · \(ByteCountFormatter.string(fromByteCount: store.volumes.map(\.size).reduce(0, +), countStyle: .file))"
        )
        .onAppear { store.loadVolumes() }
        .onChange(of: store.containers) { store.loadVolumes() }
        .toolbar {
            ToolbarItemGroup {
                NamePrompt(title: "New Volume", symbol: "plus", prompt: "Name", confirm: "Create") {
                    store.createVolume($0)
                }
                Button {
                    pruning = true
                } label: {
                    Label("Remove Unused", systemImage: "trash.slash")
                }
                .help("Delete volumes no container mounts")
                .disabled(!store.volumes.contains { users($0).isEmpty })
                Button {
                    store.loadVolumes()
                } label: {
                    Label("Refresh", systemImage: "arrow.clockwise")
                }
            }
        }
        .confirmationDialog(
            "Delete \(removing?.name ?? "")?",
            isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } })
        ) {
            Button("Delete", role: .destructive) {
                if let removing { store.remove(removing) }
            }
        } message: {
            Text("All data in the volume will be deleted.")
        }
        .confirmationDialog("Delete every volume no container mounts?", isPresented: $pruning) {
            Button("Delete Unused Volumes", role: .destructive) { store.prune("volumes") }
        } message: {
            Text(
                "\(counted(store.volumes.filter { users($0).isEmpty }.count, "volume")) and all the data in them will be deleted. This cannot be undone."
            )
        }
    }
}

struct NetworksView: View {
    @Environment(Store.self) private var store
    @State private var selection: NetworkItem.ID?
    @State private var removing: NetworkItem?
    @State private var pruning = false

    private func members(_ network: NetworkItem) -> [String] {
        store.containers.filter { $0.networks.contains { $0.network == network.name } }.map(\.name)
    }

    private var unused: [NetworkItem] { store.networks.filter { !$0.builtin && members($0).isEmpty } }

    // In parts: as one expression it is more than the compiler will check.
    private var table: some View {
        Table(store.networks, selection: $selection) {
            TableColumn("Network") { (network: NetworkItem) in Text(network.name).lineLimit(1) }
            TableColumn("Driver") { (network: NetworkItem) in Text(network.driver).foregroundStyle(.secondary) }.width(
                80)
            TableColumn("Address range") { (network: NetworkItem) in Text(network.subnet).monospacedDigit() }.width(140)
            TableColumn("Containers") { (network: NetworkItem) in UsedBy(names: members(network)) }
        }
    }

    var body: some View {
        table
            .contextMenu(forSelectionType: NetworkItem.ID.self) { ids in
                if let network = store.networks.first(where: { ids.contains($0.id) }) {
                    Button("Copy Name") {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(network.name, forType: .string)
                    }
                    if !network.builtin {
                        Divider()
                        Button("Delete…", role: .destructive) { removing = network }.disabled(!members(network).isEmpty)
                    }
                }
            }
            .navigationTitle("Networks")
            .navigationSubtitle(counted(store.networks.count, "network"))
            .onAppear { store.loadNetworks() }
            .onChange(of: store.containers) { store.loadNetworks() }
            .toolbar {
                ToolbarItemGroup {
                    NamePrompt(title: "New Network", symbol: "plus", prompt: "Name", confirm: "Create") {
                        store.createNetwork($0)
                    }
                    Button {
                        pruning = true
                    } label: {
                        Label("Remove Unused", systemImage: "trash.slash")
                    }
                    .help("Delete networks no container is on")
                    .disabled(unused.isEmpty)
                    Button {
                        store.loadNetworks()
                    } label: {
                        Label("Refresh", systemImage: "arrow.clockwise")
                    }
                }
            }
            .confirmationDialog(
                "Delete \(removing?.name ?? "")?",
                isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } })
            ) {
                Button("Delete", role: .destructive) {
                    if let removing { store.remove(removing) }
                }
            }
            .confirmationDialog("Delete every network no container is on?", isPresented: $pruning) {
                Button("Delete Unused Networks", role: .destructive) { store.prune("networks") }
            } message: {
                Text("\(counted(unused.count, "network")) will be deleted.")
            }
    }
}
