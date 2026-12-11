import SwiftUI

/// Clean-up: the rules for what agents leave behind, what they would do
/// now, and what they have done, as a settings form.
struct CleanupView: View {
    @Environment(Store.self) private var store
    /// Looking at images starts the image engine's VM, so only on request.
    @State private var withImages = false

    var body: some View {
        Form {
            if let rules = store.rules {
                RulesEditor(rules: rules)
            } else {
                ProgressView().frame(maxWidth: .infinity)
            }
            now
            log
        }
        .formStyle(.grouped)
        .navigationTitle("Clean-up")
        .navigationSubtitle(
            leftBehind == 0
                ? "Nothing left behind by agents" : "\(counted(leftBehind, "container")) left running by agents"
        )
        .toolbar {
            ToolbarItem {
                Button {
                    store.loadCleanup(images: withImages)
                } label: {
                    Label("Check Again", systemImage: "arrow.clockwise")
                }
                .help("Check the rules again")
            }
        }
        .onAppear { store.loadCleanup() }
        // What the rules say changes with the containers.
        .onChange(of: store.containers) { store.loadCleanup(images: withImages && store.cleanupImagesChecked) }
    }

    private var leftBehind: Int { store.containers.filter(\.leftBehind).count }

    private var now: some View {
        SwiftUI.Section("Would be cleaned now") {
            if store.cleanupPlan.isEmpty {
                Text(
                    withImages && store.cleanupImagesChecked
                        ? "Nothing: no rule applies to any container, volume or image."
                        : "Nothing: no rule applies to any container or volume."
                )
                .foregroundStyle(.secondary)
            }
            ForEach(Array(store.cleanupPlan.enumerated()), id: \.offset) { _, step in
                StepRow(step: step)
            }
            HStack {
                Toggle("Include images", isOn: $withImages)
                    .toggleStyle(.checkbox)
                    .help(
                        "Images and the build cache are checked by themselves whenever the image engine has been idle for a while; this checks them now, starting the engine"
                    )
                    .onChange(of: withImages) { store.loadCleanup(images: withImages) }
                Spacer()
                Button(store.cleaning ? "Cleaning…" : "Clean Up Now") { store.cleanNow(images: withImages) }
                    .disabled(store.cleaning || store.cleanupPlan.isEmpty)
            }
        }
    }

    private var log: some View {
        SwiftUI.Section("Done lately") {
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
                Text(failed ? text("Result") : text("Why")).font(.callout).foregroundStyle(
                    failed ? Color.red : Color.secondary)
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

/// The rules, by what they act on: each a title ("Stop containers an
/// agent made"), its condition with the number to change ("30 minutes
/// after the agent is gone"), and a switch.
struct RulesEditor: View {
    @Environment(Store.self) private var store
    let rules: [String: Any]

    private var list: [[String: Any]] { rules["rules"] as? [[String: Any]] ?? [] }
    private var enabled: Bool { rules["enabled"] as? Bool ?? true }

    private static let groups = ["Containers", "Images", "Volumes", "Other"]

    private static func group(_ rule: [String: Any]) -> String {
        if rule["containers"] != nil { return "Containers" }
        if rule["images"] != nil || rule["build_cache"] != nil { return "Images" }
        if rule["volumes"] != nil { return "Volumes" }
        return "Other"
    }

    var body: some View {
        SwiftUI.Section {
            Toggle(
                isOn: Binding(
                    get: { enabled },
                    set: { on in
                        var changed = rules
                        changed["enabled"] = on
                        store.saveRules(changed)
                    })
            ) {
                Text("Clean up automatically")
                Text(
                    "Coding agents start containers, build images and make volumes, then move on. These rules stop and remove what they leave; what you made yourself is left alone unless a rule says all containers. Label anything dev.portal.keep=true to keep it."
                )
            }
            .toggleStyle(.switch)
        }
        ForEach(Self.groups, id: \.self) { group in
            let rows = list.enumerated().filter { Self.group($0.element) == group }
            if !rows.isEmpty {
                SwiftUI.Section(group) {
                    ForEach(rows, id: \.offset) { index, rule in
                        RuleRow(rule: rule) { changed in
                            var all = list
                            all[index] = changed
                            var updated = rules
                            updated["rules"] = all
                            store.saveRules(updated)
                        }
                    }
                }
                .disabled(!enabled)
            }
        }
    }
}

struct RuleRow: View {
    let rule: [String: Any]
    let change: ([String: Any]) -> Void
    /// Turning a volume rule on deletes data: asked first.
    @State private var confirming = false

    /// The `when` keys this knows: the words before and after the number,
    /// and its unit, one and many.
    private static let conditions: [(key: String, before: String, unit: (String, String), after: String)] = [
        ("agent_gone_minutes", "", ("minute", "minutes"), "after the agent that started them exits"),
        ("stopped_minutes", "stopped for", ("minute", "minutes"), ""),
        ("stopped_hours", "stopped for", ("hour", "hours"), ""),
        ("running_hours", "running for", ("hour", "hours"), ""),
        ("idle_minutes", "unused for", ("minute", "minutes"), ""),
        ("age_hours", "older than", ("hour", "hours"), ""),
        ("unused_days", "unused for", ("day", "days"), ""),
    ]

    private var on: Bool { rule["enabled"] as? Bool ?? true }

    /// The number's place in the rule: the `when` key, or the cache's limit.
    private var field: (key: String, before: String, unit: (String, String), after: String)? {
        if rule["build_cache"] != nil { return ("max_gb", "over", ("GB", "GB"), "") }
        let when = rule["when"] as? [String: Any] ?? [:]
        return RuleRow.conditions.first { when[$0.key] != nil }
    }

    private var holder: String { rule["build_cache"] != nil ? "build_cache" : "when" }

    private var value: Double? {
        guard let field else { return nil }
        return ((rule[holder] as? [String: Any])?[field.key] as? NSNumber)?.doubleValue
    }

    /// "Stop containers an agent made", "Prune the build cache".
    private var title: String {
        let action = (rule["then"] as? String ?? "").capitalized
        if let containers = rule["containers"] as? [String: Any] {
            let by = containers["created_by"] as? String ?? "anyone"
            let whose =
                by == "anyone" ? "all containers" : by == "agent" ? "containers an agent made" : "containers \(by) made"
            return "\(action) \(whose)" + ((containers["project"] as? String).map { " in \($0)" } ?? "")
        }
        if let volumes = rule["volumes"] as? [String: Any] {
            let by = volumes["created_by"] as? String ?? "agent"
            return "\(action) " + (by == "agent" ? "volumes an agent made" : "volumes \(by) made")
        }
        switch rule["images"] as? String {
        case "dangling": return "\(action) untagged images"
        case "built-by-agent": return "\(action) images an agent built"
        case "unused": return "\(action) images no container uses"
        default: return rule["build_cache"] != nil ? "\(action) the build cache" : action
        }
    }

    /// A line under the title, where the rule needs one.
    private var note: String? {
        if rule["volumes"] != nil { return "A volume's data is deleted with it." }
        if rule["images"] as? String == "dangling" { return "Left by builds that failed or were replaced." }
        if rule["build_cache"] != nil { return "Oldest first, until it fits." }
        return nil
    }

    var body: some View {
        LabeledContent {
            HStack(spacing: 6) {
                if let field {
                    if !field.before.isEmpty { Text(field.before).foregroundStyle(.secondary) }
                    TextField("", value: Binding(get: { value ?? 0 }, set: commit), format: .number)
                        .textFieldStyle(.roundedBorder)
                        .multilineTextAlignment(.trailing)
                        .frame(width: 52)
                        .labelsHidden()
                    Text(value == 1 ? field.unit.0 : field.unit.1).foregroundStyle(.secondary)
                    if !field.after.isEmpty { Text(field.after).foregroundStyle(.secondary) }
                }
                Toggle(
                    "",
                    isOn: Binding(
                        get: { on },
                        set: { value in
                            if value, rule["volumes"] != nil {
                                confirming = true
                            } else {
                                turn(value)
                            }
                        })
                )
                .toggleStyle(.switch)
                .controlSize(.small)
                .labelsHidden()
                .padding(.leading, 10)
            }
            .fixedSize()
        } label: {
            Text(title)
            if let note { Text(note) }
        }
        .opacity(on ? 1 : 0.6)
        .help(rule["name"] as? String ?? "")
        .confirmationDialog("Remove volumes agents left?", isPresented: $confirming) {
            Button("Turn On", role: .destructive) { turn(true) }
        } message: {
            Text(
                "A volume's data is deleted with it and cannot be pulled or built again. Only volumes an agent made are removed, never ones you made, and only once no container has used them for as long as the rule says, counted from when this rule first saw them unused. Label a volume dev.portal.keep=true to keep it."
            )
        }
    }

    private func turn(_ value: Bool) {
        var changed = rule
        changed["enabled"] = value
        change(changed)
    }

    /// A new number, once it is entered: back to Portal, which checks it.
    private func commit(_ entered: Double) {
        guard let field, entered >= 0, entered != value else { return }
        var changed = rule
        var inner = rule[holder] as? [String: Any] ?? [:]
        inner[field.key] = entered
        changed[holder] = inner
        change(changed)
    }
}
