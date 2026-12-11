//! Clean-up rules: what to stop, remove or prune, and when.
//!
//! Coding agents start containers and stacks and build images, then move
//! on and leave them. A rule names what it applies to, when it applies and
//! what then happens:
//!
//! ```json
//! { "name": "Stop what an agent left running",
//!   "containers": { "created_by": "agent" },
//!   "when": { "agent_gone_minutes": 30 },
//!   "then": "stop" }
//! ```
//!
//! Rules are in `$PORTAL_HOME/rules.json`, or the defaults below. Only
//! containers an agent created are matched by `created_by: agent`: one a
//! person made and an agent later restarted is still that person's. The
//! label `dev.portal.keep=true` on a container, image or volume keeps it
//! from every rule. Volumes hold data that may exist nowhere else, so a
//! rule for them takes only volumes an agent made, only removes ones no
//! container has used for a while, and is off until turned on. This module
//! decides; the Docker API (`dockerapi`) gathers the facts and carries the
//! plan out.

use serde_json::{Value, json};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub enum Who {
    Anyone,
    /// Made by any coding agent.
    Agent,
    /// Made by this one (`Claude Code`, `Codex`…), by name.
    Named(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Images {
    /// Untagged: what a failed or replaced build leaves.
    Dangling,
    /// Tagged by a build an agent ran.
    BuiltByAgent,
    /// Any image no container is made from.
    Unused,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Containers {
        created_by: Who,
        project: Option<String>,
    },
    Images(Images),
    /// Volumes an agent made (never `Anyone`: one a person made may hold
    /// the only copy of their data).
    Volumes {
        created_by: Who,
    },
    BuildCache {
        max_bytes: u64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum When {
    /// The agent run that last started it ended this long ago.
    AgentGone(Duration),
    /// Stopped this long.
    Stopped(Duration),
    /// Running this long.
    Running(Duration),
    /// Its published ports, and Docker, unused this long.
    Idle(Duration),
    /// Made this long ago (images).
    Age(Duration),
    /// No container made from it, and built or made this long ago (images);
    /// no container has used it this long (volumes).
    Unused(Duration),
    /// Always (the build cache's limit says when).
    Always,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Sleep,
    Stop,
    Remove,
    Prune,
}

impl Action {
    pub fn name(self) -> &'static str {
        match self {
            Action::Sleep => "sleep",
            Action::Stop => "stop",
            Action::Remove => "remove",
            Action::Prune => "prune",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    pub name: String,
    pub enabled: bool,
    pub target: Target,
    pub when: When,
    pub then: Action,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rules {
    pub enabled: bool,
    pub rules: Vec<Rule>,
}

/// The rules a new install has: agents' leftovers are stopped, then
/// removed; build leftovers go; the build cache stays under 5 GB.
pub fn defaults() -> Value {
    json!({
        "enabled": true,
        "rules": [
            { "name": "Stop what an agent left running", "containers": { "created_by": "agent" }, "when": { "agent_gone_minutes": 30 }, "then": "stop" },
            { "name": "Remove containers agents made, once stopped a day", "containers": { "created_by": "agent" }, "when": { "stopped_hours": 24 }, "then": "remove" },
            { "name": "Remove half-built images", "images": "dangling", "when": { "age_hours": 1 }, "then": "remove" },
            { "name": "Remove images agents built, unused for a week", "images": "built-by-agent", "when": { "unused_days": 7 }, "then": "remove" },
            { "name": "Keep the build cache under 5 GB", "build_cache": { "max_gb": 5 }, "then": "prune" },
            volume_rule(),
        ],
    })
}

/// Off until turned on: what it removes cannot be pulled or built again.
fn volume_rule() -> Value {
    json!({ "name": "Remove volumes agents made, unused for two weeks", "volumes": { "created_by": "agent" }, "when": { "unused_days": 14 }, "then": "remove", "enabled": false })
}

/// Saved rules, with the kinds of rule added since they were saved (off):
/// so they show up to be turned on.
pub fn with_new_kinds(mut value: Value) -> Value {
    if let Some(rules) = value["rules"].as_array_mut() {
        if !rules.iter().any(|r| r.get("volumes").is_some()) {
            rules.push(volume_rule());
        }
    }
    value
}

impl Rules {
    pub fn parse(value: &Value) -> Result<Rules, String> {
        let rules = value["rules"].as_array().ok_or("rules: a list is needed")?;
        Ok(Rules {
            enabled: value["enabled"].as_bool().unwrap_or(true),
            rules: rules
                .iter()
                .enumerate()
                .map(|(i, rule)| Rule::parse(rule).map_err(|e| format!("rule {}: {e}", i + 1)))
                .collect::<Result<_, _>>()?,
        })
    }
}

impl Rule {
    fn parse(value: &Value) -> Result<Rule, String> {
        let name = value["name"].as_str().filter(|n| !n.is_empty()).ok_or("a name is needed")?.to_string();
        let minutes = |key: &str, per: u64| {
            value["when"][key].as_f64().filter(|n| *n >= 0.0).map(|n| Duration::from_secs_f64(n * per as f64 * 60.0))
        };
        let when = [
            ("agent_gone_minutes", 1, When::AgentGone as fn(Duration) -> When),
            ("stopped_minutes", 1, When::Stopped),
            ("stopped_hours", 60, When::Stopped),
            ("running_hours", 60, When::Running),
            ("idle_minutes", 1, When::Idle),
            ("age_hours", 60, When::Age),
            ("unused_days", 24 * 60, When::Unused),
        ]
        .into_iter()
        .find_map(|(key, per, make)| minutes(key, per).map(make));
        let then = match value["then"].as_str() {
            Some("sleep") => Action::Sleep,
            Some("stop") => Action::Stop,
            Some("remove") => Action::Remove,
            Some("prune") => Action::Prune,
            other => return Err(format!("then: sleep, stop, remove or prune, not {other:?}")),
        };
        let (target, when) = if let Some(containers) = value["containers"].as_object() {
            let created_by = match containers.get("created_by").and_then(Value::as_str) {
                None | Some("anyone") => Who::Anyone,
                Some("agent") => Who::Agent,
                Some(name) => Who::Named(name.to_string()),
            };
            let when =
                when.ok_or("when: agent_gone_minutes, stopped_minutes, stopped_hours, running_hours or idle_minutes")?;
            if matches!(when, When::Age(_) | When::Unused(_)) || then == Action::Prune {
                return Err(
                    "containers are stopped, put to sleep or removed, after agent_gone, stopped, running or idle"
                        .into(),
                );
            }
            let project = containers.get("project").and_then(Value::as_str).map(String::from);
            (Target::Containers { created_by, project }, when)
        } else if let Some(images) = value["images"].as_str() {
            let images = match images {
                "dangling" => Images::Dangling,
                "built-by-agent" => Images::BuiltByAgent,
                "unused" => Images::Unused,
                other => return Err(format!("images: dangling, built-by-agent or unused, not {other}")),
            };
            let when =
                when.filter(|w| matches!(w, When::Age(_) | When::Unused(_))).ok_or("when: age_hours or unused_days")?;
            if then != Action::Remove {
                return Err("images are removed".into());
            }
            (Target::Images(images), when)
        } else if let Some(volumes) = value["volumes"].as_object() {
            let created_by = match volumes.get("created_by").and_then(Value::as_str) {
                Some("agent") => Who::Agent,
                Some(name) if name != "anyone" => Who::Named(name.to_string()),
                _ => {
                    return Err(
                        "volumes: created_by agent or an agent's name; volumes people made are never removed".into()
                    );
                }
            };
            let when = when.filter(|w| matches!(w, When::Unused(_))).ok_or("when: unused_days")?;
            if then != Action::Remove {
                return Err("volumes are removed".into());
            }
            (Target::Volumes { created_by }, when)
        } else if let Some(max) = value["build_cache"]["max_gb"].as_f64() {
            if then != Action::Prune {
                return Err("the build cache is pruned".into());
            }
            (Target::BuildCache { max_bytes: (max.max(0.0) * (1u64 << 30) as f64) as u64 }, When::Always)
        } else {
            return Err("containers, images, volumes or build_cache: what the rule is for".into());
        };
        Ok(Rule { name, enabled: value["enabled"].as_bool().unwrap_or(true), target, when, then })
    }
}

/// What is known of a container when the rules are checked.
#[derive(Clone, Debug, Default)]
pub struct ContainerFacts {
    pub id: String,
    pub name: String,
    pub project: Option<String>,
    /// The agent that created it, if one did.
    pub created_by: Option<String>,
    pub running: bool,
    /// How long ago the agent run that last started it ended; none while it
    /// runs, or when a person started it last.
    pub agent_gone: Option<Duration>,
    pub stopped_for: Option<Duration>,
    pub running_for: Option<Duration>,
    /// Without traffic on published ports or Docker use; none when it has
    /// no ports (a worker is busy without any).
    pub idle_for: Option<Duration>,
    pub keep: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ImageFacts {
    pub id: String,
    pub tags: Vec<String>,
    pub age: Duration,
    /// The agent whose build tagged it last.
    pub built_by: Option<String>,
    pub built_ago: Option<Duration>,
    pub used: bool,
    pub keep: bool,
}

#[derive(Clone, Debug, Default)]
pub struct VolumeFacts {
    pub name: String,
    /// The agent that made it, if one did.
    pub created_by: Option<String>,
    /// How long no container has used it; none while one does.
    pub unused_for: Option<Duration>,
    /// What it takes on the Mac's disk.
    pub bytes: u64,
    pub keep: bool,
}

/// One thing to do, and why.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub rule: String,
    pub action: Action,
    /// `container`, `image`, `volume` or `build-cache`.
    pub kind: &'static str,
    pub id: String,
    pub what: String,
    pub why: String,
}

impl Step {
    pub fn to_json(&self) -> Value {
        json!({ "Rule": self.rule, "Action": self.action.name(), "Kind": self.kind, "Id": self.id, "What": self.what, "Why": self.why })
    }
}

fn ago(d: Duration) -> String {
    let m = d.as_secs() / 60;
    match m {
        0 => "under a minute".into(),
        1..=119 => format!("{m} min"),
        120..=2879 => format!("{} h", m / 60),
        _ => format!("{} days", m / 1440),
    }
}

fn size(b: u64) -> String {
    match b {
        0..0x10_0000 => format!("{} KB", b.div_ceil(1024)),
        0x10_0000..0x4000_0000 => format!("{} MB", b >> 20),
        _ => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
    }
}

/// What the rules say to do now. A container, image or volume is handled
/// by the first rule that takes it.
pub fn plan(
    rules: &Rules,
    containers: &[ContainerFacts],
    images: &[ImageFacts],
    volumes: &[VolumeFacts],
    cache_bytes: Option<u64>,
) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    if !rules.enabled {
        return steps;
    }
    let taken = |steps: &[Step], id: &str| steps.iter().any(|s| s.id == id);
    for rule in rules.rules.iter().filter(|r| r.enabled) {
        match &rule.target {
            Target::Containers { created_by, project } => {
                for c in containers.iter().filter(|c| !c.keep) {
                    let by = match created_by {
                        Who::Anyone => true,
                        Who::Agent => c.created_by.is_some(),
                        Who::Named(name) => c.created_by.as_deref().is_some_and(|by| by.eq_ignore_ascii_case(name)),
                    };
                    if !by || project.as_ref().is_some_and(|p| c.project.as_ref() != Some(p)) || taken(&steps, &c.id) {
                        continue;
                    }
                    // Nothing to stop or put to sleep in a stopped container.
                    if !c.running && matches!(rule.then, Action::Stop | Action::Sleep) {
                        continue;
                    }
                    let why = match rule.when {
                        When::AgentGone(limit) => c.agent_gone.filter(|gone| *gone >= limit).map(|gone| {
                            format!(
                                "{} that started it ended {} ago",
                                c.created_by.as_deref().unwrap_or("the agent"),
                                ago(gone)
                            )
                        }),
                        When::Stopped(limit) => {
                            c.stopped_for.filter(|d| *d >= limit).map(|d| format!("stopped for {}", ago(d)))
                        }
                        When::Running(limit) => {
                            c.running_for.filter(|d| *d >= limit).map(|d| format!("running for {}", ago(d)))
                        }
                        When::Idle(limit) => {
                            c.idle_for.filter(|d| *d >= limit).map(|d| format!("unused for {}", ago(d)))
                        }
                        _ => None,
                    };
                    if let Some(why) = why {
                        steps.push(Step {
                            rule: rule.name.clone(),
                            action: rule.then,
                            kind: "container",
                            id: c.id.clone(),
                            what: c.name.clone(),
                            why,
                        });
                    }
                }
            }
            Target::Images(which) => {
                for image in images.iter().filter(|i| !i.keep && !i.used) {
                    if taken(&steps, &image.id) {
                        continue;
                    }
                    let matches = match which {
                        Images::Dangling => image.tags.is_empty(),
                        Images::BuiltByAgent => image.built_by.is_some(),
                        Images::Unused => true,
                    };
                    let age = image.built_ago.unwrap_or(image.age);
                    let why = match rule.when {
                        When::Age(limit) if matches && image.age >= limit => {
                            Some(format!("untagged, made {} ago", ago(image.age)))
                        }
                        When::Unused(limit) if matches && age >= limit => Some(match &image.built_by {
                            Some(agent) => format!("built by {agent} {} ago; no container uses it", ago(age)),
                            None => format!("made {} ago; no container uses it", ago(age)),
                        }),
                        _ => None,
                    };
                    if let Some(why) = why {
                        let what = image
                            .tags
                            .first()
                            .cloned()
                            .unwrap_or_else(|| image.id.trim_start_matches("sha256:").chars().take(12).collect());
                        steps.push(Step {
                            rule: rule.name.clone(),
                            action: Action::Remove,
                            kind: "image",
                            id: image.id.clone(),
                            what,
                            why,
                        });
                    }
                }
            }
            Target::Volumes { created_by } => {
                let When::Unused(limit) = rule.when else { continue };
                for v in volumes.iter().filter(|v| !v.keep) {
                    let Some(agent) = v.created_by.as_deref() else { continue };
                    let by = match created_by {
                        Who::Anyone => false,
                        Who::Agent => true,
                        Who::Named(name) => agent.eq_ignore_ascii_case(name),
                    };
                    let Some(unused) = v.unused_for.filter(|d| by && *d >= limit) else { continue };
                    let id = format!("volume:{}", v.name);
                    if !taken(&steps, &id) {
                        let why = format!(
                            "made by {agent}; no container has used it for {} ({})",
                            ago(unused),
                            size(v.bytes)
                        );
                        steps.push(Step {
                            rule: rule.name.clone(),
                            action: Action::Remove,
                            kind: "volume",
                            id,
                            what: v.name.clone(),
                            why,
                        });
                    }
                }
            }
            Target::BuildCache { max_bytes } => {
                if let Some(size) = cache_bytes.filter(|size| size > max_bytes) {
                    let gb = |b: u64| {
                        if b >= 1 << 30 {
                            format!("{:.1} GB", b as f64 / (1u64 << 30) as f64)
                        } else {
                            format!("{} MB", b >> 20)
                        }
                    };
                    steps.push(Step {
                        rule: rule.name.clone(),
                        action: Action::Prune,
                        kind: "build-cache",
                        id: max_bytes.to_string(),
                        what: "build cache".into(),
                        why: format!("{} is over {}", gb(size), gb(*max_bytes)),
                    });
                }
            }
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: Duration = Duration::from_secs(60);

    fn agent_container(id: &str) -> ContainerFacts {
        ContainerFacts {
            id: id.into(),
            name: id.into(),
            created_by: Some("Codex".into()),
            running: true,
            ..Default::default()
        }
    }

    #[test]
    fn defaults_parse() {
        let rules = Rules::parse(&defaults()).unwrap();
        assert_eq!(rules.rules.len(), 6);
        assert!(!rules.rules[5].enabled, "the volume rule starts off");
        assert_eq!(rules.rules[0].when, When::AgentGone(30 * MIN));
    }

    #[test]
    fn bad_rules_are_refused() {
        let bad = |rule: Value| Rules::parse(&json!({ "rules": [rule] })).is_err();
        assert!(bad(json!({ "name": "x", "containers": {}, "when": { "age_hours": 1 }, "then": "stop" })));
        assert!(bad(json!({ "name": "x", "images": "dangling", "when": { "age_hours": 1 }, "then": "stop" })));
        assert!(bad(json!({ "name": "x", "containers": {}, "when": { "idle_minutes": 5 }, "then": "explode" })));
        assert!(bad(json!({ "containers": {}, "when": { "idle_minutes": 5 }, "then": "stop" })));
        // Volumes: only an agent's, only removed, only when unused.
        assert!(bad(json!({ "name": "x", "volumes": {}, "when": { "unused_days": 1 }, "then": "remove" })));
        assert!(bad(
            json!({ "name": "x", "volumes": { "created_by": "anyone" }, "when": { "unused_days": 1 }, "then": "remove" })
        ));
        assert!(bad(
            json!({ "name": "x", "volumes": { "created_by": "agent" }, "when": { "age_hours": 1 }, "then": "remove" })
        ));
        assert!(bad(
            json!({ "name": "x", "volumes": { "created_by": "agent" }, "when": { "unused_days": 1 }, "then": "prune" })
        ));
    }

    #[test]
    fn volumes_an_agent_left() {
        let mut value = defaults();
        value["rules"][5]["enabled"] = json!(true);
        let rules = Rules::parse(&value).unwrap();
        let day = 24 * 60 * MIN;
        let volume = |name: &str, by: Option<&str>, unused: Option<u64>| VolumeFacts {
            name: name.into(),
            created_by: by.map(String::from),
            unused_for: unused.map(|d| day * d as u32),
            bytes: 57 << 20,
            keep: false,
        };
        let mut kept = volume("kept", Some("Codex"), Some(30));
        kept.keep = true;
        let volumes = [
            volume("left", Some("Claude Code"), Some(15)),
            volume("recent", Some("Claude Code"), Some(3)),
            volume("in-use", Some("Claude Code"), None),
            volume("mine", None, Some(90)),
            kept,
        ];
        let steps = plan(&rules, &[], &[], &volumes, None);
        let done: Vec<&str> = steps.iter().map(|s| s.what.as_str()).collect();
        assert_eq!(done, ["left"]);
        assert_eq!(steps[0].why, "made by Claude Code; no container has used it for 15 days (57 MB)");
        // Off by default.
        assert!(plan(&Rules::parse(&defaults()).unwrap(), &[], &[], &volumes, None).is_empty());
    }

    #[test]
    fn saved_rules_get_the_volume_rule() {
        let saved =
            json!({ "rules": [{ "name": "x", "images": "dangling", "when": { "age_hours": 1 }, "then": "remove" }] });
        let rules = with_new_kinds(saved);
        assert_eq!(rules["rules"].as_array().unwrap().len(), 2);
        assert_eq!(rules["rules"][1]["enabled"], false);
        assert_eq!(with_new_kinds(rules.clone()), rules);
    }

    #[test]
    fn agents_leftovers_are_stopped_then_removed() {
        let rules = Rules::parse(&defaults()).unwrap();
        let mut gone = agent_container("gone");
        gone.agent_gone = Some(31 * MIN);
        let mut fresh = agent_container("fresh");
        fresh.agent_gone = Some(5 * MIN);
        let mut mine = agent_container("mine");
        mine.created_by = None;
        mine.agent_gone = Some(60 * MIN);
        let mut kept = agent_container("kept");
        kept.agent_gone = Some(60 * MIN);
        kept.keep = true;
        let mut old = agent_container("old");
        old.running = false;
        old.stopped_for = Some(25 * 60 * MIN);
        let steps = plan(&rules, &[gone, fresh, mine, kept, old], &[], &[], None);
        let done: Vec<(&str, Action)> = steps.iter().map(|s| (s.id.as_str(), s.action)).collect();
        assert_eq!(done, [("gone", Action::Stop), ("old", Action::Remove)]);
        assert_eq!(steps[0].why, "Codex that started it ended 31 min ago");
    }

    #[test]
    fn images_and_cache() {
        let rules = Rules::parse(&defaults()).unwrap();
        let day = 24 * 60 * MIN;
        let images = [
            ImageFacts { id: "a".into(), age: 2 * 60 * MIN, ..Default::default() },
            ImageFacts {
                id: "b".into(),
                tags: vec!["app:1".into()],
                age: 8 * day,
                built_by: Some("Claude Code".into()),
                built_ago: Some(8 * day),
                ..Default::default()
            },
            ImageFacts {
                id: "c".into(),
                tags: vec!["app:2".into()],
                age: 8 * day,
                built_by: Some("Claude Code".into()),
                built_ago: Some(8 * day),
                used: true,
                ..Default::default()
            },
            ImageFacts { id: "d".into(), tags: vec!["nginx:1".into()], age: 30 * day, ..Default::default() },
        ];
        let steps = plan(&rules, &[], &images, &[], Some(6 << 30));
        let done: Vec<&str> = steps.iter().map(|s| s.what.as_str()).collect();
        assert_eq!(done, ["a", "app:1", "build cache"]);
        assert!(plan(&rules, &[], &[], &[], Some(4 << 30)).is_empty());
    }

    #[test]
    fn rules_can_be_turned_off() {
        let mut value = defaults();
        value["enabled"] = json!(false);
        let mut gone = agent_container("gone");
        gone.agent_gone = Some(60 * MIN);
        assert!(plan(&Rules::parse(&value).unwrap(), &[gone], &[], &[], None).is_empty());
    }
}
