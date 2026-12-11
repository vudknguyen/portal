// Portal's settings, and the memory ceiling of one stack's VM.

import SwiftUI

/// Memory sizes to choose from, in MB, up to what the Mac has.
func memoryChoices(upTo mac: Int) -> [Int] {
    [1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64, 96, 128].map { $0 * 1024 }.filter { $0 <= mac }
}

func memoryText(_ mb: Int) -> String {
    mb % 1024 == 0 ? "\(mb / 1024) GB" : String(format: "%.1f GB", Double(mb) / 1024)
}

/// Portal ▸ Settings… (⌘,).
struct SettingsView: View {
    @Environment(Store.self) private var store

    var body: some View {
        Form {
            SwiftUI.Section {
                Picker(
                    "Stack memory ceiling",
                    selection: Binding(get: { store.stackMemoryDefault }, set: { store.setStackMemoryDefault($0) })
                ) {
                    Text("Portal's default (\(memoryText(store.builtinStackMemory)))").tag(Int?.none)
                    Divider()
                    ForEach(memoryChoices(upTo: store.macMemory), id: \.self) { mb in
                        Text(memoryText(mb)).tag(Int?.some(mb))
                    }
                }
                .disabled(!store.connected)
            } footer: {
                Text(
                    "The most memory a Compose stack's VM can take, unless the stack sets its own (in the app, or with the label dev.portal.stack-memory). A VM takes from your Mac only what its programs use, so a higher ceiling costs little until they need it. A stack gets a new ceiling when it starts again."
                )
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            }
        }
        .formStyle(.grouped)
        .frame(width: 460)
        .onAppear { store.loadSettings() }
    }
}

/// Where a stack's ceiling came from, as the daemon says (see its
/// `stack_ceiling`), in words.
func ceilingSource(_ source: String) -> String {
    switch source {
    case "stack": "set for this stack"
    case "label": "set by the label dev.portal.stack-memory"
    case "environment": "set by PORTAL_STACK_MEMORY"
    case "settings": "your default for stacks"
    case "default": "Portal's default"
    case "limits": "what its services' memory limits add up to"
    case "mac": "all your Mac has"
    default: "set when it started"
    }
}

/// The sheet behind "Change…": one stack's ceiling, and a restart for it.
struct StackMemorySheet: View {
    @Environment(Store.self) private var store
    @Environment(\.dismiss) private var dismiss
    let stack: String
    /// What it has now, in MB.
    let current: Int
    @State private var choice: Int?

    init(stack: String, current: Int, chosen: Int?) {
        self.stack = stack
        self.current = current
        _choice = State(initialValue: chosen)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Memory for \(stack)").font(.headline)
            Text(
                "The most memory the stack's VM can take. It takes from your Mac only what its programs use, so a higher ceiling costs little until they need it."
            )
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
            Picker("Ceiling", selection: $choice) {
                Text("As the stack or your default says").tag(Int?.none)
                Divider()
                ForEach(memoryChoices(upTo: store.macMemory), id: \.self) { mb in
                    Text(memoryText(mb)).tag(Int?.some(mb))
                }
            }
            .frame(maxWidth: 320)
            Text(
                "It has \(memoryText(current)) now. A new ceiling takes effect when the stack starts again: its containers stop, and start in a new VM."
            )
            .font(.callout)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
            HStack {
                SettingsLink { Text("Default for all stacks…") }
                Spacer()
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button("Save") {
                    store.setStackMemory(stack, choice, restart: false)
                    dismiss()
                }
                Button("Save and Restart") {
                    store.setStackMemory(stack, choice, restart: true)
                    dismiss()
                }
                .keyboardShortcut(.defaultAction)
            }
        }
        .padding(20)
        .frame(width: 480)
    }
}
