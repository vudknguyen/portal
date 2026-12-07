import SwiftUI

/// Clean-up: the rules for what agents leave behind, what they would do
/// now, and what they have done.
struct CleanupView: View {
    @Environment(Store.self) private var store
    /// Looking at images starts the image engine's VM, so only on request.
    @State private var withImages = false

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 22) {
                if let rules = store.rules {
                    RulesEditor(rules: rules)
                } else {
                    ProgressView().frame(maxWidth: .infinity)
                }
                Divider()
                now
                Divider()
                log
            }
            .padding(20)
            .frame(maxWidth: 760, alignment: .leading)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .background(Color(nsColor: .textBackgroundColor))
        .navigationTitle("Clean-up")
        .navigationSubtitle(leftBehind == 0 ? "Nothing left behind by agents" : "\(counted(leftBehind, "container")) left running by agents")
        .toolbar {
            ToolbarItem {
                Button { store.loadCleanup(images: withImages) } label: { Label("Check Again", systemImage: "arrow.clockwise") }
                    .help("Check the rules again")
            }
        }
        .onAppear { store.loadCleanup() }
        // What the rules say changes with the containers.
        .onChange(of: store.containers) { store.loadCleanup(images: withImages && store.cleanupImagesChecked) }
    }

    private var leftBehind: Int { store.containers.filter(\.leftBehind).count }

    @ViewBuilder private var now: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline) {
                Text("What would be cleaned now").font(.title3.weight(.semibold))
                Spacer()
                Toggle("Include images", isOn: $withImages)
                    .toggleStyle(.checkbox)
                    .help("Images and the build cache are checked by themselves whenever the image engine has been idle for a while; this checks them now, starting the engine")
                    .onChange(of: withImages) { store.loadCleanup(images: withImages) }
                Button(store.cleaning ? "Cleaning…" : "Clean Up Now") { store.cleanNow(images: withImages) }
                    .disabled(store.cleaning || store.cleanupPlan.isEmpty)
            }
            if store.cleanupPlan.isEmpty {
                Text(withImages && store.cleanupImagesChecked ? "Nothing: no rule applies to any container, volume or image." : "Nothing: no rule applies to any container or volume.")
                    .foregroundStyle(.secondary)
            }
            ForEach(Array(store.cleanupPlan.enumerated()), id: \.offset) { _, step in
                StepRow(step: step)
            }
        }
    }

    @ViewBuilder private var log: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("Done lately").font(.title3.weight(.semibold))
            if store.cleanupLog.isEmpty {
                Text("Nothing yet.").foregroundStyle(.secondary)
            }
            ForEach(Array(store.cleanupLog.prefix(50).enumerated()), id: \.offset) { _, step in
                StepRow(step: step, done: true)
            }
        }
    }
}

/// One thing clean-up would do, or did: what, to what, and why.
struct StepRow: View {
    let step: [String: Any]
    var done = false

    private func text(_ key: String) -> String { step[key] as? String ?? "" }

    var body: some View {
        let action = text("Action")
        let failed = text("Result").hasPrefix("failed")
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Image(systemName: failed ? "exclamationmark.triangle.fill" : StepRow.symbol(action))
                .foregroundStyle(failed ? Color.red : Color.secondary)
                .frame(width: 16)
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 5) {
                    Text(action.capitalized).fontWeight(.medium)
                    Text(text("Kind").replacingOccurrences(of: "-", with: " ")).foregroundStyle(.secondary)
                    Text(text("What")).fontWeight(.medium).lineLimit(1).truncationMode(.middle)
                }
                Text(failed ? text("Result") : text("Why")).font(.callout).foregroundStyle(failed ? Color.red : Color.secondary)
                Text("Rule: " + text("Rule")).font(.caption).foregroundStyle(.tertiary)
            }
            Spacer(minLength: 8)
            if done, let time = StepRow.time(text("Time")) {
                Text(time, format: .relative(presentation: .named)).font(.caption).foregroundStyle(.secondary)
            }
        }
        .textSelection(.enabled)
    }

    static func symbol(_ action: String) -> String {
        switch action {
        case "stop": "stop.circle"
        case "sleep": "moon.zzz"
        case "prune": "scissors"
        default: "trash"
        }
    }

    static func time(_ text: String) -> Date? {
        let format = ISO8601DateFormatter()
        format.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        // Portal writes nanoseconds; the formatter reads milliseconds.
        let trimmed = text.replacingOccurrences(of: #"(\.\d{3})\d+"#, with: "$1", options: .regularExpression)
        return format.date(from: trimmed)
    }
}

/// The rules as sentences: "Stop containers an agent made, 30 min after
/// the agent is gone", each with a switch and its number to change.
struct RulesEditor: View {
    @Environment(Store.self) private var store
    let rules: [String: Any]

    private var list: [[String: Any]] { rules["rules"] as? [[String: Any]] ?? [] }
    private var enabled: Bool { rules["enabled"] as? Bool ?? true }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .firstTextBaseline) {
                VStack(alignment: .leading, spacing: 3) {
                    Text("Rules").font(.title3.weight(.semibold))
                    Text("Coding agents start containers, build images and make volumes, then move on. These rules stop and remove what they leave. Containers you made yourself are only touched by rules for all containers; volumes you made never are. Give anything the label dev.portal.keep=true to keep it.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                Spacer(minLength: 16)
                Toggle("Clean up automatically", isOn: Binding(get: { enabled }, set: { on in
                    var changed = rules
                    changed["enabled"] = on
                    store.saveRules(changed)
                }))
                .toggleStyle(.switch)
                .fixedSize()
            }
            VStack(spacing: 0) {
                ForEach(Array(list.enumerated()), id: \.offset) { index, rule in
                    if index > 0 { Divider() }
                    RuleRow(rule: rule) { changed in
                        var all = list
                        all[index] = changed
                        var updated = rules
                        updated["rules"] = all
                        store.saveRules(updated)
                    }
                    .padding(.vertical, 8)
                    .padding(.horizontal, 12)
                }
            }
            .background(.quaternary.opacity(0.35), in: RoundedRectangle(cornerRadius: 8))
            .disabled(!enabled)
            .opacity(enabled ? 1 : 0.55)
        }
    }
}

struct RuleRow: View {
    let rule: [String: Any]
    let change: ([String: Any]) -> Void
    @State private var number = ""
    /// Turning a volume rule on deletes data: asked first.
    @State private var confirming = false

    /// The `when` keys this knows: the words around the number, and its unit.
    private static let conditions: [(key: String, before: String, unit: String, after: String)] = [
        ("agent_gone_minutes", "", "min", "after the agent that started them is gone"),
        ("stopped_minutes", "once stopped for", "min", ""),
        ("stopped_hours", "once stopped for", "h", ""),
        ("running_hours", "once running for", "h", ""),
        ("idle_minutes", "once unused for", "min", ""),
        ("age_hours", "older than", "h", ""),
        ("unused_days", "for", "days", ""),
    ]

    private var on: Bool { rule["enabled"] as? Bool ?? true }

    /// The number's place in the rule: the `when` key, or the cache's limit.
    private var field: (key: String, before: String, unit: String, after: String)? {
        if rule["build_cache"] != nil { return ("max_gb", "over", "GB", "") }
        let when = rule["when"] as? [String: Any] ?? [:]
        return RuleRow.conditions.first { when[$0.key] != nil }
    }

    private var value: Double? {
        guard let field else { return nil }
        let holder = rule["build_cache"] as? [String: Any] ?? rule["when"] as? [String: Any] ?? [:]
        return (holder[field.key] as? NSNumber)?.doubleValue
    }

    private var subject: String {
        if let containers = rule["containers"] as? [String: Any] {
            let by = containers["created_by"] as? String ?? "anyone"
            let whose = by == "anyone" ? "all containers" : by == "agent" ? "containers an agent made" : "containers \(by) made"
            return whose + ((containers["project"] as? String).map { " in \($0)" } ?? "")
        }
        if let volumes = rule["volumes"] as? [String: Any] {
            let by = volumes["created_by"] as? String ?? "agent"
            return (by == "agent" ? "volumes an agent made" : "volumes \(by) made") + ", when no container has used them"
        }
        switch rule["images"] as? String {
        case "dangling": return "untagged images"
        case "built-by-agent": return "images an agent built, when no container has used them"
        case "unused": return "images no container uses,"
        default: return rule["build_cache"] != nil ? "the build cache" : "?"
        }
    }

    var body: some View {
        HStack(alignment: .center, spacing: 10) {
            Toggle("", isOn: Binding(get: { on }, set: { value in
                if value, rule["volumes"] != nil {
                    confirming = true
                } else {
                    turn(value)
                }
            }))
            .toggleStyle(.checkbox)
            .labelsHidden()
            .confirmationDialog("Remove volumes agents left?", isPresented: $confirming) {
                Button("Turn On", role: .destructive) { turn(true) }
            } message: {
                Text("A volume's data is deleted with it and cannot be pulled or built again. Only volumes an agent made are removed, never ones you made, and only once no container has used them for as long as the rule says, counted from when this rule first saw them unused. Label a volume dev.portal.keep=true to keep it.")
            }
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 5) {
                    Text((rule["then"] as? String ?? "").capitalized).fontWeight(.medium)
                    Text(subject)
                    if let field {
                        if !field.before.isEmpty { Text(field.before) }
                        TextField("", text: $number)
                            .frame(width: 46)
                            .multilineTextAlignment(.trailing)
                            .onSubmit(commit)
                        Text(field.unit)
                        if !field.after.isEmpty { Text(field.after) }
                    }
                }
                .lineLimit(1)
                Text(rule["name"] as? String ?? "").font(.caption).foregroundStyle(.secondary)
            }
            .opacity(on ? 1 : 0.5)
            Spacer(minLength: 0)
        }
        .onAppear { number = value.map(RuleRow.format) ?? "" }
        .onChange(of: value) { number = value.map(RuleRow.format) ?? "" }
    }

    private func turn(_ value: Bool) {
        var changed = rule
        changed["enabled"] = value
        change(changed)
    }

    static func format(_ value: Double) -> String {
        value == value.rounded() ? String(Int(value)) : String(value)
    }

    /// A new number, once it is entered: back to Portal, which checks it.
    private func commit() {
        guard let field, let entered = Double(number.replacingOccurrences(of: ",", with: ".")), entered >= 0, entered != value else {
            number = value.map(RuleRow.format) ?? ""
            return
        }
        var changed = rule
        let holder = rule["build_cache"] != nil ? "build_cache" : "when"
        var inner = rule[holder] as? [String: Any] ?? [:]
        inner[field.key] = entered
        changed[holder] = inner
        change(changed)
    }
}
