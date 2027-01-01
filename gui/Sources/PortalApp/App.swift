import AppKit
import SwiftUI

@main
struct PortalApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate
    @State private var store = Store()

    var body: some Scene {
        Window("Portal", id: "main") {
            MainView()
                .environment(store)
                .frame(minWidth: 860, minHeight: 480)
        }
        .defaultSize(width: 1080, height: 660)

        Settings {
            SettingsView().environment(store)
        }

        MenuBarExtra {
            MenuContent().environment(store)
        } label: {
            Image(nsImage: store.connected ? MenuBarIcon.connected : MenuBarIcon.disconnected)
        }
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    func applicationDidFinishLaunching(_ notification: Notification) {
        // Needed when the app is run as a plain binary rather than from an
        // app bundle: without it no window or menu appears.
        NSApp.setActivationPolicy(.regular)
        NSApp.activate(ignoringOtherApps: true)
        // For checking the look without screen-recording permission:
        // PORTAL_SNAPSHOT=/path.png saves a picture of the window, then quits.
        if let path = ProcessInfo.processInfo.environment["PORTAL_SNAPSHOT"] {
            DispatchQueue.main.asyncAfter(deadline: .now() + 4) {
                if let frame = NSApp.windows.first(where: {
                    $0.title == "Portal" || $0.contentView != nil && $0.isVisible
                })?.contentView?.superview,
                    let bitmap = frame.bitmapImageRepForCachingDisplay(in: frame.bounds)
                {
                    frame.cacheDisplay(in: frame.bounds, to: bitmap)
                    try? bitmap.representation(using: .png, properties: [:])?.write(to: URL(fileURLWithPath: path))
                }
                NSApp.terminate(nil)
            }
        }
    }

    /// Closing the window leaves the menu bar item; Portal keeps running.
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }
}

enum Section: String, CaseIterable, Identifiable {
    case containers = "Containers"
    case images = "Images"
    case volumes = "Volumes"
    case networks = "Networks"
    case cleanup = "Clean-up"

    var id: String { rawValue }
    var symbol: String {
        switch self {
        case .containers: "shippingbox"
        case .images: "square.stack.3d.up"
        case .volumes: "externaldrive"
        case .networks: "point.3.connected.trianglepath.dotted"
        case .cleanup: "wand.and.stars"
        }
    }
}

struct MainView: View {
    @Environment(Store.self) private var store
    /// PORTAL_SECTION opens another page first, for snapshots (see PORTAL_SNAPSHOT).
    @State private var section: Section? =
        ProcessInfo.processInfo.environment["PORTAL_SECTION"].flatMap(Section.init(rawValue:)) ?? .containers

    var body: some View {
        @Bindable var store = store
        NavigationSplitView {
            List(Section.allCases, selection: $section) { section in
                Label(section.rawValue, systemImage: section.symbol)
                    .badge(
                        section == .containers
                            ? store.containers.filter(\.running).count
                            : section == .cleanup ? store.containers.filter(\.leftBehind).count : 0
                    )
                    // The list selects by this, not by the row's own ID, which is a string.
                    .tag(section)
            }
            .navigationSplitViewColumnWidth(min: 170, ideal: 190, max: 240)
            .safeAreaInset(edge: .bottom) { PowerBar() }
        } detail: {
            if store.connected {
                switch section ?? .containers {
                case .containers: ContainersView()
                case .images: ImagesView()
                case .volumes: VolumesView()
                case .networks: NetworksView()
                case .cleanup: CleanupView()
                }
            } else {
                StoppedView()
            }
        }
        .alert(
            "Portal reported a problem",
            isPresented: Binding(get: { store.problem != nil }, set: { if !$0 { store.problem = nil } })
        ) {
            Button("OK", role: .cancel) {}
        } message: {
            Text(store.problem ?? "")
        }
    }
}

/// Whether Portal is up, and the switch for it.
struct PowerBar: View {
    @Environment(Store.self) private var store

    var body: some View {
        HStack(spacing: 8) {
            Circle()
                .fill(store.connected ? Color.green : Color.secondary.opacity(0.5))
                .frame(width: 8, height: 8)
            Text(
                store.switching
                    ? (store.connected ? "Stopping…" : "Starting…") : (store.connected ? "Running" : "Stopped")
            )
            .font(.callout)
            .foregroundStyle(.secondary)
            Spacer()
            if store.switching {
                ProgressView().controlSize(.small)
            } else {
                Button {
                    store.power(on: !store.connected)
                } label: {
                    Image(systemName: store.connected ? "stop.fill" : "play.fill")
                }
                .buttonStyle(.borderless)
                .help(store.connected ? "Stop Portal and its containers" : "Start Portal")
            }
        }
        .contextMenu {
            Toggle(
                "Use as Default Docker",
                isOn: Binding(get: { store.defaultDocker }, set: { store.setDefaultDocker($0) }))
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .background(.bar)
    }
}

struct StoppedView: View {
    @Environment(Store.self) private var store

    var body: some View {
        ContentUnavailableView {
            Label("Portal is stopped", systemImage: "power")
        } description: {
            Text("Start Portal to run containers.")
        } actions: {
            Button(store.switching ? "Starting…" : "Start Portal") { store.power(on: true) }
                .buttonStyle(.borderedProminent)
                .disabled(store.switching)
        }
    }
}

struct MenuContent: View {
    @Environment(Store.self) private var store
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        let running = store.containers.filter(\.running)
        Text(store.connected ? "Portal is running" : "Portal is stopped")
        if store.connected {
            Text(running.isEmpty ? "No containers running" : "\(running.count) running")
        }
        Divider()
        ForEach(running) { container in
            Menu(container.name) {
                ForEach(container.ports, id: \.self) { port in
                    Button("Open localhost:\(port.host)") {
                        NSWorkspace.shared.open(URL(string: "http://localhost:\(port.host)")!)
                    }
                }
                Button("Terminal") { store.openTerminal(container) }
                Button("Restart") { store.perform("restart", on: container) }
                Button("Stop") { store.perform("stop", on: container) }
            }
        }
        if !running.isEmpty { Divider() }
        Button("Open Portal") {
            openWindow(id: "main")
            NSApp.activate(ignoringOtherApps: true)
        }
        Button(store.connected ? "Stop Portal" : "Start Portal") { store.power(on: !store.connected) }
            .disabled(store.switching)
        Toggle(
            "Use as Default Docker", isOn: Binding(get: { store.defaultDocker }, set: { store.setDefaultDocker($0) }))
        SettingsLink { Text("Settings…") }
            .keyboardShortcut(",")
        Divider()
        Button("Quit") { NSApp.terminate(nil) }
            .keyboardShortcut("q")
    }
}
