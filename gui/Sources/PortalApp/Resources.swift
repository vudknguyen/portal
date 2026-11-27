import SwiftUI

/// "1 image", "3 images".
func counted(_ count: Int, _ noun: String) -> String {
    "\(count) \(noun)\(count == 1 ? "" : "s")"
}

struct ImagesView: View {
    @Environment(Store.self) private var store
    @State private var selection: ImageItem.ID?
    @State private var removing: ImageItem?

    var body: some View {
        Group {
            if let images = store.images {
                if images.isEmpty {
                    ContentUnavailableView("No images", systemImage: "square.stack.3d.up", description: Text("Images appear here once pulled or built."))
                } else {
                    Table(images, selection: $selection) {
                        TableColumn("Image") { Text($0.name).lineLimit(1) }
                        TableColumn("Size") { Text(ByteCountFormatter.string(fromByteCount: $0.size, countStyle: .file)).monospacedDigit() }
                            .width(90)
                        TableColumn("Created") { Text($0.created, format: .relative(presentation: .named)) }
                            .width(130)
                    }
                    .contextMenu(forSelectionType: ImageItem.ID.self) { ids in
                        if let image = images.first(where: { ids.contains($0.id) }) {
                            Button("Delete…", role: .destructive) { removing = image }
                        }
                    }
                }
            } else {
                // Images are loaded on request only: listing them starts the
                // image engine's VM, which holds memory until it idles out.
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
        }
        .navigationTitle("Images")
        .navigationSubtitle(store.images.map { counted($0.count, "image") } ?? "")
        .toolbar {
            ToolbarItem {
                Button { store.loadImages() } label: { Label("Refresh", systemImage: "arrow.clockwise") }
                    .disabled(store.loadingImages)
            }
        }
        .confirmationDialog("Delete \(removing?.name ?? "")?", isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } })) {
            Button("Delete", role: .destructive) {
                if let removing { store.remove(removing) }
            }
        }
    }
}

struct VolumesView: View {
    @Environment(Store.self) private var store
    @State private var selection: VolumeItem.ID?
    @State private var removing: VolumeItem?

    var body: some View {
        Group {
            if store.volumes.isEmpty {
                ContentUnavailableView("No volumes", systemImage: "externaldrive", description: Text("Volumes keep data that outlives a container."))
            } else {
                Table(store.volumes, selection: $selection) {
                    TableColumn("Volume") { Text($0.name).lineLimit(1) }
                    TableColumn("Created") { Text($0.created) }.width(110)
                }
                .contextMenu(forSelectionType: VolumeItem.ID.self) { ids in
                    if let volume = store.volumes.first(where: { ids.contains($0.id) }) {
                        Button("Show in Finder") { NSWorkspace.shared.selectFile(nil, inFileViewerRootedAtPath: volume.path) }
                        Button("Delete…", role: .destructive) { removing = volume }
                    }
                }
            }
        }
        .navigationTitle("Volumes")
        .navigationSubtitle(counted(store.volumes.count, "volume"))
        .onAppear { store.loadVolumes() }
        .toolbar {
            ToolbarItem {
                Button { store.loadVolumes() } label: { Label("Refresh", systemImage: "arrow.clockwise") }
            }
        }
        .confirmationDialog("Delete \(removing?.name ?? "")?", isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } })) {
            Button("Delete", role: .destructive) {
                if let removing { store.remove(removing) }
            }
        } message: {
            Text("All data in the volume will be deleted.")
        }
    }
}

struct NetworksView: View {
    @Environment(Store.self) private var store
    @State private var selection: NetworkItem.ID?

    var body: some View {
        Table(store.networks, selection: $selection) {
            TableColumn("Network") { Text($0.name).lineLimit(1) }
            TableColumn("Driver") { Text($0.driver).foregroundStyle(.secondary) }.width(80)
            TableColumn("Address range") { Text($0.subnet).monospacedDigit() }.width(140)
            TableColumn("Containers") { network in
                let names = store.containers.filter { $0.networks.contains { $0.network == network.name } }.map(\.name)
                Text(names.joined(separator: ", ")).lineLimit(1).help(names.joined(separator: "\n"))
            }
        }
        .contextMenu(forSelectionType: NetworkItem.ID.self) { ids in
            if let network = store.networks.first(where: { ids.contains($0.id) }), !network.builtin {
                Button("Delete", role: .destructive) { store.remove(network) }
            }
        }
        .navigationTitle("Networks")
        .navigationSubtitle(counted(store.networks.count, "network"))
        .onAppear { store.loadNetworks() }
        .toolbar {
            ToolbarItem {
                Button { store.loadNetworks() } label: { Label("Refresh", systemImage: "arrow.clockwise") }
            }
        }
    }
}
