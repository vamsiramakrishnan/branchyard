//! Human output: one compact line per event, tables, branch summaries and
//! minimal ANSI color. Everything here is pure so it can be tested without a
//! terminal or an engine.

use std::collections::{HashMap, HashSet};

use branchyard::skills::Source;
use branchyard::{
    Activity, BranchInfo, BranchStatus, CandidateInfo, Event, HarnessInfo, RecordedEvent, SkillSet,
    TurnOutcome, Usage,
};
use serde_json::Value;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::args::shell_quote;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Bold,
    Dim,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
}

impl Tone {
    fn code(self) -> &'static str {
        match self {
            Tone::Bold => "1",
            Tone::Dim => "2",
            Tone::Red => "31",
            Tone::Green => "32",
            Tone::Yellow => "33",
            Tone::Blue => "34",
            Tone::Magenta => "35",
            Tone::Cyan => "36",
        }
    }
}

/// Whether to emit ANSI color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    pub color: bool,
}

impl Style {
    #[cfg(test)]
    pub const PLAIN: Style = Style { color: false };

    pub fn paint(self, tone: Tone, text: &str) -> String {
        if self.color && !text.is_empty() {
            format!("\x1b[{}m{text}\x1b[0m", tone.code())
        } else {
            text.to_owned()
        }
    }
}

/// Branch prefix colors for interleaved output, in order of first appearance.
const BRANCH_TONES: [Tone; 5] = [
    Tone::Cyan,
    Tone::Magenta,
    Tone::Yellow,
    Tone::Green,
    Tone::Blue,
];

/// How many terminal columns `text` takes: two for a wide (East Asian)
/// character, none for a combining mark, one otherwise.
pub fn width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Shorten `text` to `max` terminal columns, marking the cut with an
/// ellipsis. A wide character that would straddle the limit is dropped
/// whole.
pub fn truncate(text: &str, max: usize) -> String {
    if width(text) <= max {
        return text.to_owned();
    }
    let room = max.saturating_sub(1);
    let mut short = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > room {
            break;
        }
        used += w;
        short.push(c);
    }
    short.push('…');
    short
}

/// A message's human-readable payload, including frozen handoff evidence.
pub(crate) fn message_body(message: &branchyard::Message) -> String {
    let Some(handoff) = &message.handoff else {
        return message.text.clone();
    };
    let artifacts = handoff
        .artifacts
        .iter()
        .map(|artifact| artifact.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{}\n  handoff from {} (incarnation {}, turn {}, event {})\n  result: {}\n  artifacts: {}",
        message.text,
        handoff.source,
        handoff.version.incarnation,
        handoff.version.turn,
        handoff.version.result_event,
        truncate(&handoff.result.to_string(), 2000),
        if artifacts.is_empty() {
            "none"
        } else {
            &artifacts
        },
    )
}

/// Shorten `text` to `max` terminal columns by cutting its middle, marked
/// with an ellipsis: for a branch name, whose end (`-2`, `-codex`) is what
/// tells it from its siblings.
pub fn truncate_middle(text: &str, max: usize) -> String {
    if width(text) <= max {
        return text.to_owned();
    }
    let room = max.saturating_sub(1);
    let tail_room = room / 2;
    let mut tail = Vec::new();
    let mut used = 0;
    for c in text.chars().rev() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > tail_room {
            break;
        }
        used += w;
        tail.push(c);
    }
    let head = truncate(text, room.saturating_sub(used) + 1);
    let head = head.strip_suffix('…').unwrap_or(&head);
    format!("{head}…{}", tail.iter().rev().collect::<String>())
}

/// `text` followed by spaces up to `columns` terminal columns.
fn pad_right(text: &str, columns: usize) -> String {
    format!("{text}{}", " ".repeat(columns.saturating_sub(width(text))))
}

/// A tool invocation's input as one short line: the field a person would
/// recognize (a command, a path) when there is one, else compact JSON.
/// Wrapped inputs are read through: an ACP tool call (its `rawInput`, else
/// the path it touches, else its title) and a `{"tool", "arguments"}` pair
/// (the tool's name, then its field: `write_file hello.txt`).
pub fn compact_input(input: &Value) -> String {
    let text = recognizable(input).unwrap_or_else(|| match input {
        Value::Null => String::new(),
        other => other.to_string(),
    });
    truncate(&text.split_whitespace().collect::<Vec<_>>().join(" "), 80)
}

/// The part of a tool's input a person would recognize, if there is one.
fn recognizable(input: &Value) -> Option<String> {
    const KEYS: [&str; 7] = [
        "command",
        "cmd",
        "file_path",
        "path",
        "url",
        "pattern",
        "query",
    ];
    let map = match input {
        Value::String(text) => return Some(text.clone()),
        Value::Object(map) => map,
        _ => return None,
    };
    let field = KEYS.iter().find_map(|key| match map.get(*key) {
        Some(Value::String(text)) => Some(text.clone()),
        // A command as its words: `["bash", "-lc", "ls"]`.
        Some(Value::Array(words)) if words.iter().all(Value::is_string) => Some(
            words
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
        ),
        _ => None,
    });
    if field.is_some() {
        return field;
    }
    if let Some(raw) = map.get("rawInput").filter(|raw| !raw.is_null()) {
        return recognizable(raw).or_else(|| Some(raw.to_string()));
    }
    let tool = ["tool", "name", "toolName"]
        .iter()
        .find_map(|key| map.get(*key).and_then(Value::as_str));
    let arguments = ["arguments", "args", "input", "parameters"]
        .iter()
        .find_map(|key| map.get(*key));
    if let (Some(tool), Some(arguments)) = (tool, arguments) {
        // Arguments may come as a JSON string, as in OpenAI's function calls.
        let parsed = match arguments {
            Value::String(text) => serde_json::from_str(text).unwrap_or_else(|_| arguments.clone()),
            other => other.clone(),
        };
        return Some(match recognizable(&parsed) {
            Some(field) => format!("{tool} {field}"),
            None => tool.to_owned(),
        });
    }
    // An ACP tool call without its input: the first path it touches, from
    // its locations or a diff, else its title.
    let path = |list: &str| {
        map.get(list)?
            .as_array()?
            .iter()
            .find_map(|item| item.get("path").and_then(Value::as_str))
            .map(str::to_owned)
    };
    if map.contains_key("toolCallId") {
        return path("locations")
            .or_else(|| path("content"))
            .or_else(|| map.get("title").and_then(Value::as_str).map(str::to_owned));
    }
    None
}

pub fn usd(value: f64) -> String {
    if value > 0.0 && value < 0.01 {
        format!("${value:.4}")
    } else {
        format!("${value:.2}")
    }
}

pub fn tokens(count: u64) -> String {
    match count {
        0..=999 => count.to_string(),
        1_000..=999_999 => format!("{:.1}k", count as f64 / 1e3),
        _ => format!("{:.1}M", count as f64 / 1e6),
    }
}

fn usage_text(usage: &Usage) -> String {
    let parts: Vec<String> = [
        usage.cost_usd.map(usd),
        usage.input_tokens.map(|n| format!("{} in", tokens(n))),
        usage.output_tokens.map(|n| format!("{} out", tokens(n))),
        usage
            .cached_input_tokens
            .map(|n| format!("{} cached", tokens(n))),
    ]
    .into_iter()
    .flatten()
    .collect();
    if parts.is_empty() {
        return "usage reported without figures".into();
    }
    let scope = if usage.cumulative { " (session)" } else { "" };
    format!("usage {}{scope}", parts.join(" · "))
}

fn outcome_line(turn: u64, outcome: &TurnOutcome, style: Style) -> String {
    match outcome {
        TurnOutcome::Completed => style.paint(Tone::Green, &format!("turn {turn} completed")),
        TurnOutcome::Interrupted => style.paint(Tone::Yellow, &format!("turn {turn} interrupted")),
        TurnOutcome::Failed { message } => {
            style.paint(Tone::Red, &format!("turn {turn} failed: {message}"))
        }
        TurnOutcome::LimitReached { limit } => style.paint(
            Tone::Yellow,
            &format!("turn {turn} stopped at limit: {limit}"),
        ),
        TurnOutcome::Refused => style.paint(Tone::Yellow, &format!("turn {turn} refused")),
    }
}

/// One line for a non-text event. Message deltas are text, not lines, and
/// return `None`.
pub fn event_line(event: &Event, style: Style) -> Option<String> {
    let dim = |text: String| style.paint(Tone::Dim, &text);
    Some(match event {
        Event::MessageDelta { .. } => return None,
        Event::Ready => dim("harness ready".into()),
        Event::SessionStarted {
            session,
            forked_from: None,
        } => dim(format!("session {session}")),
        Event::SessionStarted {
            session,
            forked_from: Some(parent),
        } => dim(format!("session {session} forked from {parent}")),
        Event::OpenFailed { reason } => style.paint(Tone::Red, &format!("open failed: {reason}")),
        Event::TurnAccepted { turn, .. } => dim(format!("turn {turn} accepted")),
        Event::ToolStarted { name, target, .. } => {
            let arrow = style.paint(Tone::Cyan, "▸");
            match target {
                Some(target) => format!("{arrow} {name} {}", dim(target.value.clone())),
                None => format!("{arrow} {name}"),
            }
        }
        Event::PermissionRequested { request, .. } => style.paint(
            Tone::Yellow,
            format!("asks {}: {}", request.tool, compact_input(&request.input))
                .trim_end_matches([':', ' ']),
        ),
        Event::PermissionWithdrawn { key } => {
            dim(format!("permission request {} withdrawn", key.0))
        }
        Event::UsageObserved { usage, .. } => dim(usage_text(usage)),
        Event::InterruptAcknowledged { turn } => dim(format!("turn {turn} interrupt acknowledged")),
        Event::SteerAccepted { turn, steer } => {
            dim(format!("turn {turn} took steered input {steer}"))
        }
        Event::SteerRejected {
            turn,
            steer,
            reason,
        } => style.paint(
            Tone::Yellow,
            &format!("turn {turn} did not take steered input {steer}: {reason}"),
        ),
        Event::TurnEnded { turn, outcome } => outcome_line(*turn, outcome, style),
        Event::OutcomeUnknown { turn, reason } => {
            style.paint(Tone::Red, &format!("turn {turn} outcome unknown: {reason}"))
        }
        Event::UnsupportedRequest { method } => dim(format!("unsupported request {method}")),
        Event::Warning { message } => style.paint(Tone::Yellow, &format!("warning: {message}")),
        Event::ProtocolViolation { detail } => {
            style.paint(Tone::Red, &format!("protocol violation: {detail}"))
        }
        Event::Progress { .. } => dim("working".into()),
        Event::HarnessTaskStarted {
            task,
            background: true,
        } => dim(format!(
            "background task {} started: {}",
            task.task_id, task.description
        )),
        Event::HarnessTaskStarted { task, .. } => dim(format!(
            "task {} started: {}",
            task.task_id, task.description
        )),
        Event::HarnessTaskEnded {
            task_id, status, ..
        } => dim(format!("task {task_id} {status}")),
        Event::BackgroundTasks { running } if running.is_empty() => {
            dim("no background tasks running".into())
        }
        Event::BackgroundTasks { running } => dim(format!(
            "background tasks running: {}",
            running
                .iter()
                .map(|t| t.task_id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
        Event::Unrecognized { kind } => dim(format!("unrecognized {kind}")),
        Event::SessionClosed => dim("session closed".into()),
    })
}

/// The answer a permission request got, as one line.
pub fn decision_line(tool: &str, allowed: bool, message: Option<&str>, style: Style) -> String {
    match (allowed, message) {
        (true, _) => style.paint(Tone::Green, &format!("allowed {tool}")),
        (false, Some(message)) => style.paint(Tone::Red, &format!("denied {tool}: {message}")),
        (false, None) => style.paint(Tone::Red, &format!("denied {tool}")),
    }
}

/// A workspace lifecycle phase: one line, and when it failed the last
/// lines of its output, indented.
pub fn workspace_line(report: &branchyard::WorkspaceReport, style: Style) -> String {
    use branchyard::WorkspacePhase;
    let secs = report.duration_ms as f64 / 1000.0;
    let port = report
        .port
        .map(|p| format!(", port {p}"))
        .unwrap_or_default();
    let mut line = match report.phase {
        WorkspacePhase::Copy => {
            let mut text = format!("workspace copy: {} file(s)", report.copied.len());
            if !report.copied.is_empty() {
                text.push_str(&format!(" ({})", truncate(&report.copied.join(", "), 80)));
            }
            if !report.refused.is_empty() {
                text.push_str(&format!("; refused {}", report.refused.join("; ")));
            }
            text
        }
        WorkspacePhase::Run if report.ok && report.exit_code.is_none() => format!(
            "workspace run: started `{}`{port}; {}",
            truncate(&report.commands.join(" && "), 60),
            report.output.trim()
        ),
        WorkspacePhase::Setup | WorkspacePhase::Teardown | WorkspacePhase::Run => {
            let phase = match report.phase {
                WorkspacePhase::Setup => "setup",
                WorkspacePhase::Run => "run",
                _ => "teardown",
            };
            let outcome = match (report.ok, &report.error, report.exit_code) {
                (true, _, _) => "ok".to_owned(),
                (false, Some(error), _) => error.clone(),
                (false, None, Some(code)) => format!("exit {code}"),
                (false, None, None) => "failed".to_owned(),
            };
            let last = report.commands.last().map_or("", String::as_str);
            format!(
                "workspace {phase}: {outcome} after {secs:.1}s{port} ({} command(s), last `{}`)",
                report.commands.len(),
                truncate(last, 60)
            )
        }
    };
    if let Some(pool) = &report.pool {
        let reason = pool.reason.as_deref().unwrap_or("no ready slot");
        match &pool.slot {
            Some(slot) => {
                line.push_str(&format!("; worktree from warm pool slot {slot}"));
                if let Some(how) = &pool.reason {
                    line.push_str(&format!(" ({how})"));
                }
            }
            None => line.push_str(&format!("; no warm pool slot ({reason})")),
        }
    }
    let tone = match report.ok {
        true => Tone::Dim,
        false => Tone::Red,
    };
    if !report.ok && !report.output.trim().is_empty() {
        let lines: Vec<&str> = report.output.trim_end().lines().collect();
        let start = lines.len().saturating_sub(20);
        for output in &lines[start..] {
            line.push_str(&format!("\n    {output}"));
        }
    }
    style.paint(tone, &line)
}

/// A turn's skills in its `provisioned:` line: the set's digest, how many
/// built-in skills and each custom one's label, the repository skills
/// withheld and why, and each of the person's own skills withheld and why.
/// Nothing for an empty record.
fn skills_parts(skills: &SkillSet) -> Vec<String> {
    let mut parts = Vec::new();
    if !skills.entries.is_empty() {
        let (built_in, custom): (Vec<_>, Vec<_>) = skills
            .entries
            .iter()
            .partition(|entry| entry.source == Source::BuiltIn);
        let mut named = vec![format!("{} built-in", built_in.len())];
        named.extend(custom.iter().map(|entry| entry.label()));
        parts.push(format!(
            "skills {} ({})",
            skills.set.get(..12).unwrap_or(&skills.set),
            named.join(", ")
        ));
    }
    if let Some(withheld) = &skills.withheld {
        parts.push(format!("repository skills withheld: {}", withheld.reason));
    }
    for withheld in &skills.user_withheld {
        parts.push(format!(
            "user skill {} withheld: {}",
            withheld.name, withheld.reason
        ));
    }
    for withheld in &skills.aiplex_withheld {
        parts.push(format!(
            "aiplex skill {} withheld: {}",
            withheld.name, withheld.reason
        ));
    }
    parts
}

/// One line for recorded activity. Message deltas are text, not lines, and
/// return `None`.
pub fn activity_line(activity: &Activity, style: Style) -> Option<String> {
    Some(match activity {
        Activity::Harness(event) => return event_line(event, style),
        Activity::Prompt(text) => style.paint(
            Tone::Bold,
            &format!(
                "prompt: {}",
                truncate(&text.split_whitespace().collect::<Vec<_>>().join(" "), 100)
            ),
        ),
        Activity::Decision {
            tool,
            allowed,
            message,
            ..
        } => decision_line(tool, *allowed, message.as_deref(), style),
        Activity::Snapshot(candidate) => style.paint(
            Tone::Green,
            &format!(
                "candidate {} ({})",
                short_commit(&candidate.commit),
                candidate_text(Some(candidate))
            ),
        ),
        Activity::TurnCost { cost_usd } => {
            style.paint(Tone::Dim, &format!("turn cost {}", usd(*cost_usd)))
        }
        Activity::Status(status) => {
            let (text, tone) = status_text(status);
            style.paint(tone, &format!("status: {text}"))
        }
        Activity::Warning(message) => style.paint(Tone::Yellow, &format!("warning: {message}")),
        Activity::Delegation {
            tool,
            branch,
            outcome,
            refused,
        } => {
            let tone = if *refused { Tone::Red } else { Tone::Cyan };
            let target = if branch.is_empty() {
                String::new()
            } else {
                format!(" {branch}")
            };
            let verb = if *refused { "refused" } else { "delegated" };
            style.paint(tone, &format!("{verb}: {tool}{target}: {outcome}"))
        }
        Activity::Provisioned {
            auth,
            files,
            env,
            secrets,
            unused_secrets,
            connectors,
            knowledge,
            skills,
            managed,
            permissions,
            manifest,
        } => {
            let mut parts = Vec::new();
            if let Some(auth) = auth {
                parts.push(format!("auth {auth}"));
            }
            if let Some(rules) = permissions {
                let mut lists = Vec::new();
                for (word, list) in [("allow", &rules.allow), ("deny", &rules.deny)] {
                    if !list.is_empty() {
                        lists.push(format!("{word}: {}", list.join(", ")));
                    }
                }
                parts.push(format!(
                    "permission rules: {} ({})",
                    rules.path,
                    lists.join("; ")
                ));
            }
            if let Some(managed) = managed {
                let deny = match managed.deny.is_empty() {
                    true => "nothing".to_owned(),
                    false => managed.deny.join(", "),
                };
                let mut flags = vec![format!("deny: {deny}")];
                if managed.bypass_disabled {
                    flags.push("bypass disabled".to_owned());
                }
                if managed.telemetry_off {
                    flags.push("telemetry off".to_owned());
                }
                parts.push(format!(
                    "managed settings: {} ({})",
                    managed.path,
                    flags.join("; ")
                ));
            }
            if !knowledge.is_empty() {
                parts.push(format!(
                    "knowledge {}",
                    knowledge
                        .iter()
                        .map(|id| format!("#{id}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if !connectors.is_empty() {
                parts.push(format!("connectors {}", connectors.join(", ")));
            }
            let (capabilities, other_files): (Vec<_>, Vec<_>) = files
                .iter()
                .map(String::as_str)
                .partition(|path| path.starts_with(".branchyard/capabilities/"));
            if !other_files.is_empty() {
                parts.push(format!("wrote {}", other_files.join(", ")));
            }
            if !capabilities.is_empty() {
                parts.push("document skills: .branchyard/capabilities/INDEX.md".into());
            }
            if !env.is_empty() {
                parts.push(format!("set {}", env.join(", ")));
            }
            if !unused_secrets.is_empty() {
                parts.push(format!("unused secrets {}", unused_secrets.join(", ")));
            }
            // Under the variable that holds it, when that is another name
            // (a provider login's key, `ZAI_API_KEY (as OPENAI_API_KEY)`).
            let exposed: Vec<String> = secrets
                .iter()
                .filter(|d| d.tool_env)
                .map(|d| match &d.via {
                    branchyard::Via::Env { var } if *var != d.secret => {
                        format!("{} (as {var})", d.secret)
                    }
                    _ => d.secret.clone(),
                })
                .collect();
            if !exposed.is_empty() {
                parts.push(format!(
                    "{} in the environment of its tool commands",
                    exposed.join(", ")
                ));
            }
            parts.extend(skills_parts(skills));
            // The session's manifest digest last: a reference, not news.
            if let Some(manifest) = manifest {
                parts.push(format!("manifest {manifest}"));
            }
            style.paint(Tone::Dim, &format!("provisioned: {}", parts.join("; ")))
        }
        Activity::Steered { by, text, .. } => style.paint(
            Tone::Bold,
            &format!(
                "steered {}: {}",
                branchyard::operations::actor_text(by),
                truncate(&text.split_whitespace().collect::<Vec<_>>().join(" "), 100)
            ),
        ),
        Activity::Recovered { reason, killed } => {
            let killed = match killed.is_empty() {
                true => String::new(),
                false => format!(
                    " (killed {})",
                    killed
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
            style.paint(Tone::Yellow, &format!("recovered: {reason}{killed}"))
        }
        Activity::Stalled { .. } => style.paint(
            Tone::Yellow,
            "stalled: no harness activity for its stall window",
        ),
        Activity::Resumed => style.paint(Tone::Cyan, "resumed: activity seen again"),
        // A marker for readers of the log, not an event of the turn.
        Activity::Traced { .. } => return None,
        Activity::Workspace(report) => workspace_line(report, style),
        Activity::Adopted(adoption) => style.paint(
            Tone::Cyan,
            &format!(
                "adopted {} session {} at {} ({}){}",
                adoption.harness,
                adoption.session,
                short_commit(&adoption.base),
                adoption.how,
                match adoption.diff_files.len() {
                    0 => String::new(),
                    n => format!(
                        ", {n} changed file{} applied",
                        if n == 1 { "" } else { "s" }
                    ),
                }
            ),
        ),
        Activity::ConnectorCall(call) => style.paint(
            match call.decision.as_str() {
                "allowed" => Tone::Cyan,
                _ => Tone::Yellow,
            },
            &format!("connector: {}", call.describe()),
        ),
        Activity::Egress(egress) => style.paint(
            match egress.as_ref() {
                branchyard::EgressActivity::Decision { allowed: true, .. }
                | branchyard::EgressActivity::Applied {
                    enforcement: branchyard::EgressEnforcement::Enforced,
                    ..
                } => Tone::Cyan,
                _ => Tone::Yellow,
            },
            &egress.describe(),
        ),
        Activity::Guard(guard) => style.paint(
            match guard.enforcement() {
                branchyard::GuardEnforcement::Enforced => Tone::Cyan,
                branchyard::GuardEnforcement::Advisory => Tone::Yellow,
                branchyard::GuardEnforcement::Refused => Tone::Red,
            },
            &format!("guard: {}", guard.describe()),
        ),
        Activity::Sandbox(event) => style.paint(
            match event.as_ref() {
                branchyard::SandboxEvent::Started {
                    origin: branchyard::SandboxOrigin::Fresh { reason: Some(_) },
                    ..
                }
                | branchyard::SandboxEvent::NotKept { .. }
                | branchyard::SandboxEvent::NoSnapshot { .. } => Tone::Yellow,
                _ => Tone::Cyan,
            },
            &event.describe(),
        ),
        Activity::Startup(startup) => style.paint(Tone::Dim, &startup.line()),
        Activity::Fleet(activity) => style.paint(
            match activity.as_ref() {
                branchyard::FleetActivity::FailedOver { .. } => Tone::Yellow,
                _ => Tone::Cyan,
            },
            &activity.describe(),
        ),
        Activity::Knowledge(activity) => style.paint(Tone::Cyan, &activity.describe()),
        Activity::Skill(activity) => style.paint(Tone::Dim, &activity.describe()),
        Activity::Memory(activity) => style.paint(Tone::Cyan, &activity.describe()),
        Activity::Plan(activity) => style.paint(
            match activity.as_ref() {
                branchyard::PlanActivity::Proposed(_)
                | branchyard::PlanActivity::Rejected { .. } => Tone::Yellow,
                _ => Tone::Cyan,
            },
            &activity.describe(),
        ),
        Activity::Model(activity) => style.paint(
            match activity.as_ref() {
                branchyard::models::ModelActivity::Call(call) if call.decision == "allowed" => {
                    Tone::Cyan
                }
                branchyard::models::ModelActivity::Gateway { .. } => Tone::Cyan,
                _ => Tone::Yellow,
            },
            &activity.describe(),
        ),
        Activity::Access(activity) => style.paint(Tone::Yellow, &activity.describe()),
        Activity::Lifecycle { state, reason, .. } => style.paint(
            match state {
                // Routine: it released what it held and will continue as before.
                branchyard::LifecycleState::Idle => Tone::Dim,
                branchyard::LifecycleState::Reincarnated => Tone::Cyan,
                // The branch's next run starts over, or it is gone.
                branchyard::LifecycleState::Dormant | branchyard::LifecycleState::Deleted => {
                    Tone::Yellow
                }
            },
            &format!("{state}: {reason}"),
        ),
        Activity::Effect(activity) => style.paint(
            match activity.as_ref() {
                branchyard::effects::EffectActivity::Proxy { .. } => Tone::Cyan,
                branchyard::effects::EffectActivity::Entry { state, .. } => match state {
                    branchyard::effects::EffectState::Confirmed
                    | branchyard::effects::EffectState::Undone
                    | branchyard::effects::EffectState::Compensated => Tone::Green,
                    branchyard::effects::EffectState::Begun
                    | branchyard::effects::EffectState::Staged => Tone::Cyan,
                    _ => Tone::Yellow,
                },
                branchyard::effects::EffectActivity::Answered { allow: true, .. } => Tone::Green,
                _ => Tone::Yellow,
            },
            &activity.describe(),
        ),
        Activity::Goal(activity) => style.paint(
            match activity.as_ref() {
                branchyard::GoalActivity::Verdict { met: true, .. } => Tone::Green,
                branchyard::GoalActivity::Verdict { met: false, .. }
                | branchyard::GoalActivity::Exhausted { .. } => Tone::Yellow,
                _ => Tone::Cyan,
            },
            &activity.describe(),
        ),
        Activity::StatusReport {
            state,
            summary,
            link,
            ..
        } => style.paint(
            reported_tone(*state),
            &branchyard::reported::describe(*state, summary, link.as_deref()),
        ),
        Activity::Result { value } => style.paint(
            Tone::Green,
            &format!(
                "result {}",
                branchyard::contract::one_line(value, RESULT_LINE)
            ),
        ),
        Activity::Feedback(feedback) => {
            let comments = feedback
                .items
                .iter()
                .filter(|i| i.kind == branchyard::FeedbackKind::Comment)
                .count();
            let source = match feedback.source {
                branchyard::FeedbackSource::PullRequest => "pull request",
                branchyard::FeedbackSource::Review => "review",
            };
            format!(
                "{source} feedback: {} piece{} ({comments} comment{}){}",
                feedback.items.len(),
                if feedback.items.len() == 1 { "" } else { "s" },
                if comments == 1 { "" } else { "s" },
                feedback
                    .reference
                    .as_deref()
                    .map(|r| format!(" on {r}"))
                    .unwrap_or_default()
            )
        }
        Activity::Brief { text } => format!(
            "brief: {}",
            truncate(
                &text.split_whitespace().collect::<Vec<_>>().join(" "),
                RESULT_LINE
            )
        ),
        Activity::Message(message) => {
            let reply = match message.in_reply_to {
                Some(id) => format!(" (re #{id})"),
                None => String::new(),
            };
            style.paint(
                Tone::Cyan,
                &format!(
                    "message #{} {} {} -> {}{reply}: {}",
                    message.id,
                    message.kind,
                    message.from,
                    message.to,
                    truncate(
                        &message_body(message)
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" "),
                        100
                    )
                ),
            )
        }
        Activity::PullRequest(activity) => {
            let (text, tone) = crate::pr::log_line(activity);
            style.paint(tone, &text)
        }
        Activity::MessagesDelivered { ids, via } => {
            let ids = ids
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join(", ");
            let via = match via {
                branchyard::DeliveredVia::TurnStart { boundary } => {
                    format!("at the turn's start ({boundary})")
                }
                branchyard::DeliveredVia::Steer { steer, boundary } => {
                    format!("into the running turn (steered input {steer}, {boundary})")
                }
            };
            style.paint(Tone::Cyan, &format!("delivered {ids} {via}"))
        }
        Activity::Checkpoint(c) => style.paint(
            Tone::Green,
            &format!(
                "checkpoint {} at {} ({} file(s), +{} -{})",
                c.turn,
                short_commit(&c.commit),
                c.files_changed,
                c.insertions,
                c.deletions
            ),
        ),
        Activity::Rewound {
            from, to, session, ..
        } => {
            let from = from.map(|n| format!(" from {n}")).unwrap_or_default();
            style.paint(
                Tone::Yellow,
                &format!(
                    "rewound{from} to checkpoint {to}; the next turn {}",
                    session.describe()
                ),
            )
        }
        Activity::ForkedAt {
            branch,
            turn,
            session,
            ..
        } => style.paint(
            if session.native() {
                Tone::Cyan
            } else {
                Tone::Yellow
            },
            &format!(
                "forked from {branch} at checkpoint {turn}; this branch {}",
                session.describe()
            ),
        ),
    })
}

/// Turns a stream of events from one or more branches into terminal text.
///
/// Unprefixed, message deltas stream through as they arrive. Prefixed, for
/// several branches at once, deltas are buffered per branch and emitted as
/// whole lines so branches never interleave within a line.
pub struct Renderer {
    style: Style,
    prefixed: bool,
    partial: HashMap<String, String>,
    mid_line: bool,
    tones: HashMap<String, Tone>,
    width: usize,
}

impl Renderer {
    pub fn new(style: Style, prefixed: bool) -> Self {
        Renderer {
            style,
            prefixed,
            partial: HashMap::new(),
            mid_line: false,
            tones: HashMap::new(),
            width: 0,
        }
    }

    pub fn event(&mut self, branch: &str, event: &Event) -> String {
        match event {
            Event::MessageDelta { text, .. } => return self.text(branch, text),
            // Kept in the record for `by log`; noise in live output: a
            // message the driver does not know, liveness, and each model
            // call's tokens (the turn's total comes at its end).
            Event::Unrecognized { .. } | Event::Progress { .. } => return String::new(),
            Event::UsageObserved { usage, .. } if !usage.cumulative && usage.cost_usd.is_none() => {
                return String::new()
            }
            _ => {}
        }
        match event_line(event, self.style) {
            Some(line) => self.line(branch, &line),
            None => String::new(),
        }
    }

    /// Live output for one activity. The prompt is not echoed, and status
    /// changes are left to the closing summary.
    pub fn activity(&mut self, branch: &str, activity: &Activity) -> String {
        match activity {
            Activity::Harness(event) => self.event(branch, event),
            Activity::Prompt(_) | Activity::Status(_) => String::new(),
            other => match activity_line(other, self.style) {
                Some(line) => self.line(branch, &line),
                None => String::new(),
            },
        }
    }

    /// Fix prefix colors and width for branches known in advance, so the
    /// first lines already line up.
    pub fn reserve(&mut self, branches: &[String]) {
        for branch in branches {
            let next = BRANCH_TONES[self.tones.len() % BRANCH_TONES.len()];
            self.tones.entry(branch.clone()).or_insert(next);
            self.width = self.width.max(width(branch));
        }
    }

    /// A whole line for `branch`, ending any text in progress first.
    pub fn line(&mut self, branch: &str, line: &str) -> String {
        let mut out = self.end_text(branch);
        out.push_str(&self.prefix(branch));
        out.push_str(line);
        out.push('\n');
        out
    }

    /// End every branch's text in progress, such as before a prompt or at exit.
    pub fn finish(&mut self) -> String {
        let mut branches: Vec<String> = self.partial.keys().cloned().collect();
        branches.sort();
        let mut out: String = branches.iter().map(|b| self.end_text(b)).collect();
        if self.mid_line {
            self.mid_line = false;
            out.push('\n');
        }
        out
    }

    fn text(&mut self, branch: &str, text: &str) -> String {
        if !self.prefixed {
            if !text.is_empty() {
                self.mid_line = !text.ends_with('\n');
            }
            return text.to_owned();
        }
        let buffer = self.partial.entry(branch.to_owned()).or_default();
        buffer.push_str(text);
        let mut lines = Vec::new();
        while let Some(end) = buffer.find('\n') {
            let line: String = buffer.drain(..=end).collect();
            lines.push(line.trim_end_matches('\n').to_owned());
        }
        lines
            .iter()
            .map(|line| format!("{}{line}\n", self.prefix(branch)))
            .collect()
    }

    fn end_text(&mut self, branch: &str) -> String {
        if !self.prefixed {
            if self.mid_line {
                self.mid_line = false;
                return "\n".into();
            }
            return String::new();
        }
        match self.partial.remove(branch) {
            Some(text) if !text.is_empty() => format!("{}{text}\n", self.prefix(branch)),
            _ => String::new(),
        }
    }

    fn prefix(&mut self, branch: &str) -> String {
        if !self.prefixed {
            return String::new();
        }
        let next = BRANCH_TONES[self.tones.len() % BRANCH_TONES.len()];
        let tone = *self.tones.entry(branch.to_owned()).or_insert(next);
        self.width = self.width.max(width(branch));
        let label = format!("{} │", pad_right(branch, self.width));
        format!("{} ", self.style.paint(tone, &label))
    }
}

/// A table column: header, maximum width before truncation, alignment.
pub struct Column {
    pub header: &'static str,
    pub max: usize,
    pub right: bool,
}

pub struct Cell {
    pub text: String,
    pub tone: Option<Tone>,
}

impl Cell {
    pub fn plain(text: impl Into<String>) -> Cell {
        Cell {
            text: text.into(),
            tone: None,
        }
    }

    pub fn toned(text: impl Into<String>, tone: Tone) -> Cell {
        Cell {
            text: text.into(),
            tone: Some(tone),
        }
    }
}

/// Columns separated by two spaces, cells truncated to their column's
/// maximum, with no trailing whitespace.
pub fn table(columns: &[Column], rows: &[Vec<Cell>], style: Style) -> String {
    let cells: Vec<Vec<(String, Option<Tone>)>> = rows
        .iter()
        .map(|row| {
            row.iter()
                .zip(columns)
                .map(|(cell, column)| (truncate(&cell.text, column.max), cell.tone))
                .collect()
        })
        .collect();
    let widths: Vec<usize> = columns
        .iter()
        .enumerate()
        .map(|(i, column)| {
            cells
                .iter()
                .map(|row| width(&row[i].0))
                .chain([column.header.len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let header: Vec<(String, Option<Tone>)> = columns
        .iter()
        .map(|column| (column.header.to_owned(), Some(Tone::Dim)))
        .collect();
    let mut out = String::new();
    for row in std::iter::once(&header).chain(&cells) {
        let mut line = String::new();
        for (i, ((text, tone), column)) in row.iter().zip(columns).enumerate() {
            let pad = " ".repeat(widths[i].saturating_sub(width(text)));
            let painted = match tone {
                Some(tone) => style.paint(*tone, text),
                None => text.clone(),
            };
            if i > 0 {
                line.push_str("  ");
            }
            if column.right {
                line.push_str(&pad);
                line.push_str(&painted);
            } else {
                line.push_str(&painted);
                if i + 1 < columns.len() {
                    line.push_str(&pad);
                }
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

pub fn status_text(status: &BranchStatus) -> (String, Tone) {
    match status {
        BranchStatus::Running => ("running".into(), Tone::Cyan),
        BranchStatus::Ready => ("ready".into(), Tone::Green),
        BranchStatus::NoChanges => ("no changes".into(), Tone::Dim),
        BranchStatus::Interrupted => ("interrupted".into(), Tone::Yellow),
        BranchStatus::BudgetExceeded { limit } => (
            format!("over budget: {}", branchyard::operations::limit_text(limit)),
            Tone::Yellow,
        ),
        BranchStatus::Discarded { reason } => (format!("discarded: {reason}"), Tone::Dim),
        BranchStatus::Failed { reason } => (format!("failed: {reason}"), Tone::Red),
        BranchStatus::Merged { target, .. } => (format!("merged into {target}"), Tone::Blue),
        BranchStatus::Waiting => ("waiting".into(), Tone::Dim),
        BranchStatus::Blocked { reason } => (format!("blocked: {reason}"), Tone::Red),
        BranchStatus::AwaitingPlanApproval => ("awaiting plan approval".into(), Tone::Yellow),
        BranchStatus::WaitingOnChildren => ("waiting on children".into(), Tone::Cyan),
    }
}

/// [`status_text`], with what a running turn is parked on when it waits
/// for an approval (`waiting for approval: …`), or else a `stalled` marker
/// while it has had no harness activity for its stall window. A running
/// turn whose engine is no longer heard from also says so
/// (`running (no heartbeat for 14s)`, `running (engine lost: …)`).
pub fn branch_status_text(info: &BranchInfo) -> (String, Tone) {
    let (text, tone) = status_text(&info.status);
    let silent = match info.status {
        BranchStatus::Running => info
            .liveness
            .as_ref()
            .and_then(|l| l.describe(branchyard_support::time::now_ms())),
        _ => None,
    };
    match (&info.awaiting, silent, info.stalled) {
        (Some(awaiting), silent, _) => {
            let mut text = format!("waiting for approval: {}", awaiting.about);
            if let Some(silent) = silent {
                text.push_str(&format!(" ({silent})"));
            }
            (text, Tone::Yellow)
        }
        (None, Some(silent), _) => (format!("{text} ({silent})"), Tone::Yellow),
        (None, None, true) => (format!("{text} (stalled)"), Tone::Yellow),
        (None, None, false) => (text, tone),
    }
}

/// The tone of a self-reported state: blocked and failure are bad,
/// complete is good, working is under way and idle is quiet.
pub fn reported_tone(state: branchyard::ReportedState) -> Tone {
    use branchyard::ReportedState;
    match state {
        ReportedState::Working => Tone::Cyan,
        ReportedState::Idle => Tone::Dim,
        ReportedState::Blocked | ReportedState::Failure => Tone::Red,
        ReportedState::Complete => Tone::Green,
    }
}

/// A self-reported status on one line: `blocked: waiting on the API key
/// (https://...)`.
pub fn reported_text(report: &branchyard::StatusReport) -> String {
    let summary = report
        .summary
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    match &report.link {
        Some(link) => format!("{}: {summary} ({link})", report.state),
        None => format!("{}: {summary}", report.state),
    }
}

pub fn candidate_text(candidate: Option<&CandidateInfo>) -> String {
    match candidate {
        None => "-".into(),
        Some(c) => {
            let files = if c.files_changed == 1 {
                "file"
            } else {
                "files"
            };
            format!(
                "{} {files} +{} -{}",
                c.files_changed, c.insertions, c.deletions
            )
        }
    }
}

pub fn cost_text(cost: Option<f64>) -> String {
    cost.map_or_else(|| "-".into(), usd)
}

pub fn age_text(seconds: u64) -> String {
    match seconds {
        0..=9 => "now".into(),
        10..=59 => format!("{seconds}s"),
        60..=3_599 => format!("{}m", seconds / 60),
        3_600..=86_399 => format!("{}h", seconds / 3_600),
        _ => format!("{}d", seconds / 86_400),
    }
}

fn short_commit(commit: &str) -> &str {
    commit.get(..10).unwrap_or(commit)
}

/// Branches with each fork directly under its parent. A branch whose parent
/// is gone is shown as a root.
pub fn tree_order(infos: &[BranchInfo]) -> Vec<(usize, &BranchInfo)> {
    let names: HashSet<&str> = infos.iter().map(|info| info.name.as_str()).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    fn visit<'a>(
        info: &'a BranchInfo,
        depth: usize,
        infos: &'a [BranchInfo],
        seen: &mut HashSet<&'a str>,
        out: &mut Vec<(usize, &'a BranchInfo)>,
    ) {
        if !seen.insert(&info.name) {
            return;
        }
        out.push((depth, info));
        for child in infos
            .iter()
            .filter(|child| child.parent.as_deref() == Some(&info.name))
        {
            visit(child, depth + 1, infos, seen, out);
        }
    }
    for root in infos.iter().filter(|info| {
        info.parent
            .as_deref()
            .is_none_or(|parent| !names.contains(parent))
    }) {
        visit(root, 0, infos, &mut seen, &mut out);
    }
    out
}

/// `by ls`.
pub fn branch_table(infos: &[BranchInfo], now: u64, style: Style) -> String {
    let columns = [
        Column {
            header: "BRANCH",
            max: 40,
            right: false,
        },
        Column {
            header: "HARNESS",
            max: 20,
            right: false,
        },
        Column {
            header: "STATUS",
            max: 32,
            right: false,
        },
        Column {
            header: "CANDIDATE",
            max: 24,
            right: false,
        },
        Column {
            header: "TURNS",
            max: 6,
            right: true,
        },
        Column {
            header: "COST",
            max: 10,
            right: true,
        },
        Column {
            header: "AGE",
            max: 6,
            right: true,
        },
    ];
    let rows: Vec<Vec<Cell>> = tree_order(infos)
        .into_iter()
        .map(|(depth, info)| {
            let name = match depth {
                0 => info.name.clone(),
                _ => format!("{}└ {}", "  ".repeat(depth - 1), info.name),
            };
            let (status, tone) = branch_status_text(info);
            vec![
                Cell::plain(truncate_middle(&name, 40)),
                Cell::plain(&info.harness),
                Cell::toned(status, tone),
                Cell::plain(candidate_text(info.candidate.as_ref())),
                Cell::plain(info.turns.to_string()),
                Cell::plain(cost_text(info.cost_usd)),
                Cell::plain(age_text(now.saturating_sub(info.created_at))),
            ]
        })
        .collect();
    table(&columns, &rows, style)
}

/// The table closing `by fan`.
pub fn comparison_table(infos: &[&BranchInfo], style: Style) -> String {
    let columns = [
        Column {
            header: "BRANCH",
            max: 40,
            right: false,
        },
        Column {
            header: "STATUS",
            max: 40,
            right: false,
        },
        Column {
            header: "CANDIDATE",
            max: 24,
            right: false,
        },
        Column {
            header: "TURNS",
            max: 6,
            right: true,
        },
        Column {
            header: "COST",
            max: 10,
            right: true,
        },
    ];
    let rows: Vec<Vec<Cell>> = infos
        .iter()
        .map(|info| {
            let (status, tone) = status_text(&info.status);
            vec![
                Cell::plain(truncate_middle(&info.name, 40)),
                Cell::toned(status, tone),
                Cell::plain(candidate_text(info.candidate.as_ref())),
                Cell::plain(info.turns.to_string()),
                Cell::plain(cost_text(info.cost_usd)),
            ]
        })
        .collect();
    table(&columns, &rows, style)
}

/// `by harnesses`.
pub fn harness_table(harnesses: &[HarnessInfo], style: Style) -> String {
    let columns = [
        Column {
            header: "HARNESS",
            max: 24,
            right: false,
        },
        Column {
            header: "PROFILE",
            max: 32,
            right: false,
        },
        Column {
            header: "DEFAULT",
            max: 7,
            right: false,
        },
        Column {
            header: "ON PATH",
            max: 7,
            right: false,
        },
        Column {
            header: "LIVE RUN",
            max: 48,
            right: false,
        },
    ];
    let rows: Vec<Vec<Cell>> = harnesses
        .iter()
        .map(|h| {
            vec![
                Cell::plain(&h.harness),
                Cell::plain(&h.profile),
                Cell::plain(if h.default { "*" } else { "" }),
                match h.available {
                    true => Cell::toned("yes", Tone::Green),
                    false => Cell::toned("no", Tone::Dim),
                },
                // Three honest levels: a recorded session on a version, or none.
                match h
                    .qualification
                    .as_deref()
                    .and_then(branchyard::inventory::live_score)
                {
                    Some(_) => Cell::plain(branchyard::inventory::live_level(
                        h.qualification.as_deref(),
                    )),
                    None => Cell::toned("no live run", Tone::Dim),
                },
            ]
        })
        .collect();
    table(&columns, &rows, style)
}

/// `info`'s children, quoted, for a command line.
fn children_words(info: &BranchInfo) -> String {
    info.children
        .iter()
        .map(|child| shell_quote(child))
        .collect::<Vec<_>>()
        .join(" ")
}

/// [`next_commands`] for a branch that has a check: `by check X`, which runs
/// it without merging, comes before `by merge X`.
pub fn next_commands_checked(info: &BranchInfo, has_check: bool) -> Vec<String> {
    let mut next = next_commands(info);
    if has_check {
        let merge = format!("by merge {}", shell_quote(&info.name));
        if let Some(at) = next.iter().position(|command| *command == merge) {
            next.insert(at, format!("by check {}", shell_quote(&info.name)));
        }
    }
    next
}

/// Commands that make sense after a branch reaches its status.
pub fn next_commands(info: &BranchInfo) -> Vec<String> {
    let name = shell_quote(&info.name);
    match &info.status {
        BranchStatus::Ready => vec![format!("by diff {name}"), format!("by merge {name}")],
        BranchStatus::NoChanges => vec![
            format!("by send {name} \"<prompt>\""),
            format!("by rm {name}"),
        ],
        BranchStatus::Running => vec![format!("by log {name}")],
        BranchStatus::WaitingOnChildren => vec![
            format!("by children {name}"),
            format!("by wait --all {}", children_words(info)),
        ],
        BranchStatus::AwaitingPlanApproval => vec![
            format!("by plan show {name}"),
            format!("by plan approve {name} [--edit]"),
            format!("by plan reject {name} --reason \"...\" [--replan]"),
        ],
        BranchStatus::Merged { .. } | BranchStatus::Discarded { .. } => {
            vec![format!("by rm {name}")]
        }
        BranchStatus::Waiting | BranchStatus::Blocked { .. } => {
            let parent = info.parent.as_deref().map(shell_quote).unwrap_or_default();
            vec![format!("by graph show {parent}"), format!("by rm {name}")]
        }
        BranchStatus::Interrupted
        | BranchStatus::BudgetExceeded { .. }
        | BranchStatus::Failed { .. } => {
            let mut next = vec![format!("by log {name}")];
            if info.candidate.is_some() {
                next.push(format!("by diff {name}"));
            }
            next.push(format!("by rm {name}"));
            next
        }
    }
}

pub(crate) fn key_values(pairs: &[(&str, String)], style: Style) -> String {
    let width = pairs.iter().map(|(key, _)| key.len()).max().unwrap_or(0);
    let mut out = String::new();
    for (key, value) in pairs {
        let mut lines = value.lines();
        let first = lines.next().unwrap_or("");
        let label = style.paint(Tone::Dim, &format!("{key:<width$}"));
        out.push_str(format!("{label}  {first}").trim_end());
        out.push('\n');
        for line in lines {
            out.push_str(format!("{:width$}  {line}", "").trim_end());
            out.push('\n');
        }
    }
    out
}

fn candidate_detail(info: &BranchInfo) -> String {
    match &info.candidate {
        Some(c) => format!("{} at {}", candidate_text(Some(c)), short_commit(&c.commit)),
        None => "none".into(),
    }
}

fn cost_detail(info: &BranchInfo) -> String {
    let turns = if info.turns == 1 { "turn" } else { "turns" };
    match info.cost_usd {
        Some(cost) => format!("{} over {} {turns}", usd(cost), info.turns),
        None => format!("not reported, {} {turns}", info.turns),
    }
}

/// The summary closing `by run`, `by send` and `by fork`; for a branch whose
/// merge must pass `check`, a check line says so, and the next commands run
/// it before they merge.
pub fn summary_with_check(info: &BranchInfo, check: Option<&[String]>, style: Style) -> String {
    let (status, tone) = status_text(&info.status);
    let mut pairs = vec![
        ("branch", format!("{} ({})", info.name, info.git_branch)),
        ("status", style.paint(tone, &status)),
        ("candidate", candidate_detail(info)),
        ("cost", cost_detail(info)),
    ];
    if let Some(check) = check {
        pairs.push(("check", check_line(&info.name, check)));
    }
    let next = next_commands_checked(info, check.is_some());
    if !next.is_empty() {
        pairs.push(("next", next.join("\n")));
    }
    key_values(&pairs, style)
}

/// What a branch's children hold of its budget, as the budget line's
/// parenthesis: `($0.60 reserved by 1 live child, $0.25 spent by settled
/// ones)`. Empty for a branch whose children hold nothing.
fn held_text(i: &branchyard::Inspection) -> String {
    let mut parts = Vec::new();
    if i.reserving_children > 0 {
        let children = match i.reserving_children {
            1 => "1 live child".to_owned(),
            n => format!("{n} live children"),
        };
        parts.push(format!("{} reserved by {children}", usd(i.reserved_usd)));
    }
    if i.settled_children_usd > 0.0 {
        parts.push(format!(
            "{} spent by settled ones",
            usd(i.settled_children_usd)
        ));
    }
    match parts.is_empty() {
        true => String::new(),
        false => format!(" ({})", parts.join(", ")),
    }
}

/// The lines that say what a branch has spent with its descendants, what
/// it may still spend and what the cost limits above it leave, for `by
/// inspect` and `by show`: `subtree cost` (with `every_subtree`, or when it
/// has children, so a branch with none does not say its own cost twice),
/// `budget` when it has a cost limit, and `tree budget` when a branch above
/// it has one.
pub fn budget_lines(
    i: &branchyard::Inspection,
    every_subtree: bool,
) -> Vec<(&'static str, String)> {
    let money = |v: Option<f64>| v.map_or("unknown".into(), usd);
    let mut lines = Vec::new();
    if every_subtree || !i.children.is_empty() {
        lines.push(("subtree cost", usd(i.subtree_cost_usd)));
    }
    if let Some(max) = i.max_usd {
        lines.push((
            "budget",
            format!(
                "{} of {} left{}",
                money(i.remaining_usd),
                usd(max),
                held_text(i)
            ),
        ));
    }
    if let (Some(left), Some(by)) = (i.tree_remaining_usd, &i.tree_capped_by) {
        lines.push((
            "tree budget",
            format!("{} left under {by}'s cost limit", usd(left)),
        ));
    }
    lines
}

/// A branch's harness as every command names it to a person: the harness
/// ID typed (`--harness claude-code`) and the profile it resolved to.
pub fn harness_label(harness: &str, profile: &str) -> String {
    branchyard_harness::profiles::label(harness, profile)
}

/// Where a branch's harness runs, as `provider` and `isolated` record it,
/// in words that say what that does and does not give: `local: as your
/// user, no sandbox`, `local, isolated: private HOME, not a sandbox`,
/// `microsandbox: a microVM per turn`. Shared by `by show` and `by inspect`.
pub fn runs_text(provider: &str, isolated: bool) -> String {
    match (provider, isolated) {
        ("local", false) => "local: as your user, no sandbox".into(),
        ("local", true) => "local, isolated: private HOME, not a sandbox".into(),
        ("microsandbox", _) => "microsandbox: a microVM per turn".into(),
        ("substrate", _) => "substrate: an Agent Substrate actor per turn".into(),
        ("container", _) => "container: an owned worker-local container per turn".into(),
        ("agent_sandbox", _) => "agent_sandbox: an owned Kubernetes sandbox per turn".into(),
        (other, _) => match other.strip_prefix("recipe:") {
            Some(_) => format!("{other}: a machine its recipe makes"),
            None => other.to_owned(),
        },
    }
}

/// `by inspect`.
pub fn inspection(i: &branchyard::Inspection, style: Style) -> String {
    let (status, tone) = status_text(&i.status);
    let (status, tone) = match i.stalled {
        true => (format!("{status} (stalled)"), Tone::Yellow),
        false => (status, tone),
    };
    let money = |v: Option<f64>| v.map_or("not reported".into(), usd);
    let mut pairs = vec![
        ("branch", i.name.clone()),
        ("status", style.paint(tone, &status)),
        ("harness", harness_label(&i.harness, &i.profile)),
        (
            "model",
            i.model
                .clone()
                .unwrap_or_else(|| "the harness's default".into()),
        ),
        ("provider", runs_text(&i.provider, i.isolated)),
    ];
    if let Some(guard) = &i.guard {
        pairs.push(("guard", guard.describe()));
    }
    pairs.extend([
        ("parent", i.parent.clone().unwrap_or_else(|| "none".into())),
        (
            "children",
            match i.children.is_empty() {
                true => "none".into(),
                false => i.children.join(", "),
            },
        ),
        ("candidate", candidate_text(i.candidate.as_ref())),
        ("turns", i.turns.to_string()),
        ("cost", money(i.cost_usd)),
    ]);
    if i.usage_gaps > 0 {
        pairs.push((
            "usage gaps",
            format!(
                "{} usage row{} failed to store",
                i.usage_gaps,
                if i.usage_gaps == 1 { "" } else { "s" }
            ),
        ));
    }
    pairs.extend(budget_lines(i, true));
    pairs.push(("check", check_text(i)));
    if !i.owns.is_empty() || !i.owns_within.is_empty() {
        pairs.push(("owns", owns_text(&i.owns, &i.owns_within)));
    }
    if i.land {
        pairs.push(("landing", landing_text(i.landing.as_ref())));
    }
    if let Some(review) = &i.review {
        pairs.push(("review", review_text(review)));
    }
    if !i.grants.is_empty() {
        let grants: Vec<String> = i.grants.iter().map(|g| g.to_string()).collect();
        pairs.push(("connectors", grants.join(", ")));
    }
    if let Some(envelope) = &i.envelope {
        // Its own profile only (stored empty): name it.
        let own = envelope.harnesses.is_empty() || envelope.harnesses == [i.profile.as_str()];
        let harnesses = match own {
            true => format!("{} only (its own)", harness_label(&i.harness, &i.profile)),
            false => envelope.harnesses.join(", "),
        };
        pairs.push((
            "envelope",
            format!(
                "depth {}, {} children, harnesses: {harnesses}",
                envelope.max_depth, envelope.max_children
            ),
        ));
    }
    if let Some(seat) = &i.seat {
        let spawns = match i.seats.is_empty() {
            true => "none".to_owned(),
            false => i.seats.join(", "),
        };
        pairs.push(("seat", format!("{seat}; spawns seats: {spawns}")));
    }
    if !i.depends_on.is_empty() {
        pairs.push(("depends on", dependencies_text(&i.depends_on)));
    }
    if !i.bindings.is_empty() {
        pairs.push(("bindings", bindings_text(&i.bindings)));
    }
    if i.graph_revision > 0 {
        pairs.push(("graph revision", i.graph_revision.to_string()));
    }
    if let Some(report) = &i.reported {
        pairs.push((
            "reported",
            match report.stale {
                true => style.paint(Tone::Dim, &format!("{} (stale)", reported_text(report))),
                false => style.paint(reported_tone(report.state), &reported_text(report)),
            },
        ));
    }
    if let Some(wanted) = &i.result_contract {
        pairs.push(("result contract", result_contract_text(wanted)));
    }
    if let Some(result) = &i.result {
        pairs.push((
            "result",
            style.paint(
                Tone::Green,
                &branchyard::contract::one_line(result, RESULT_LINE),
            ),
        ));
    }
    if !i.last_message.is_empty() {
        pairs.push(("last message", i.last_message.trim_end().to_owned()));
    }
    key_values(&pairs, style)
}

/// Characters of a result `by log` and `by inspect` show on their line;
/// `--json` has all of it.
const RESULT_LINE: usize = 400;

/// A result contract on one line: whether it is required, and its schema.
fn result_contract_text(contract: &branchyard::ResultContract) -> String {
    format!(
        "{}; schema {}",
        match contract.required {
            true => "required",
            false => "optional",
        },
        branchyard::contract::one_line(&contract.schema, RESULT_LINE)
    )
}

/// `by check`: how the branch's check ended on its current work, and its
/// output's tail when it did not pass.
pub fn check_report(r: &branchyard::CheckReport, style: Style) -> String {
    use branchyard::CheckVerdict;
    let (outcome, tone) = match (&r.check, r.outcome) {
        (_, _) if !r.conflicts.is_empty() => (
            format!(
                "conflicts with {} in {}; the check did not run",
                r.target.as_deref().unwrap_or("its target"),
                r.conflicts.join(", ")
            ),
            Tone::Red,
        ),
        (None, _) => (
            "no check: integrating it runs none".to_owned(),
            Tone::Yellow,
        ),
        (Some(_), CheckVerdict::Passed) => ("passed".to_owned(), Tone::Green),
        (Some(_), CheckVerdict::Failed) => ("failed".to_owned(), Tone::Red),
        (Some(_), CheckVerdict::TimedOut) => ("timed out".to_owned(), Tone::Red),
        (Some(_), CheckVerdict::NotStarted) => ("could not start".to_owned(), Tone::Red),
        (Some(_), CheckVerdict::NotRun) => ("did not run".to_owned(), Tone::Red),
    };
    // Outside its scope, integrating it is refused whatever the check says.
    let (outcome, tone) = match r.outside_scope.is_empty() {
        true => (outcome, tone),
        false => (
            format!(
                "{outcome}; but it changes {} outside the paths it owns, so integrating it is \
                 refused: {}",
                match r.outside_scope.len() {
                    1 => "1 file".to_owned(),
                    n => format!("{n} files"),
                },
                r.outside_scope.join(", ")
            ),
            Tone::Red,
        ),
    };
    let mut pairs = vec![("branch", r.branch.clone())];
    if let Some(check) = &r.check {
        let source = match &r.inherited_from {
            Some(parent) => format!("inherited from {parent}"),
            None => "its own".into(),
        };
        pairs.push(("check", format!("{} ({source})", check.join(" "))));
    }
    let work = match &r.target {
        Some(target) => format!("{} merged into {target}", short_commit(&r.work)),
        None => short_commit(&r.work).to_owned(),
    };
    pairs.push(("work", work));
    pairs.push(("outcome", style.paint(tone, &outcome)));
    let mut text = key_values(&pairs, style);
    if !r.passed() && !r.output_tail.trim().is_empty() {
        text.push_str(r.output_tail.trim_end());
        text.push('\n');
    }
    text
}

/// What became of a branch left to the engine to land.
fn landing_text(landing: Option<&branchyard::Landing>) -> String {
    let Some(landing) = landing else {
        return "left to the engine; not tried yet".to_owned();
    };
    let mut text = landing
        .note
        .clone()
        .unwrap_or_else(|| "left to the engine".to_owned());
    if landing.fixes > 0 {
        text.push_str(&format!(
            "; {} of {} turns to fix it sent",
            landing.fixes,
            branchyard::LAND_FIXES
        ));
    }
    if landing.left {
        text.push_str("; left for its parent");
    }
    text
}

/// A branch's reviewer before it lands.
fn review_text(review: &branchyard::ReviewSpec) -> String {
    let mut text = format!("by {}", review.harness);
    if let Some(model) = &review.model {
        text.push_str(&format!(" with model {model}"));
    }
    if let Some(usd) = review.budget_usd {
        text.push_str(&format!(", ${usd:.2} each"));
    }
    if review.rubric.is_some() {
        text.push_str(", with a rubric");
    }
    text
}

/// The paths a branch owns, and the scopes above it it works within.
fn owns_text(owns: &[String], within: &[Vec<String>]) -> String {
    let mut text = match owns.is_empty() {
        true => "nothing of its own".to_owned(),
        false => owns.join(", "),
    };
    for scope in within {
        text.push_str(&format!("; within {}", scope.join(", ")));
    }
    text
}

/// A check as `by show` and the summary after a turn say it: the command,
/// and that it runs at merge, or now with `by check`.
fn check_line(branch: &str, check: &[String]) -> String {
    format!(
        "{} (runs at merge; `by check {}` runs it now)",
        command_text(check),
        shell_quote(branch)
    )
}

/// A command's words as a shell would need them quoted, so that
/// `sh -c 'echo hi'` reads as one command and not as four words.
fn command_text(argv: &[String]) -> String {
    let words: Vec<String> = argv.iter().map(|word| shell_quote(word)).collect();
    words.join(" ")
}

/// The check a branch's merge must pass, where it came from, and the
/// siblings that share it, which are integrated together.
fn check_text(i: &branchyard::Inspection) -> String {
    let Some(check) = &i.check else {
        return "none".into();
    };
    let command = command_text(check);
    let source = match (i.check_inherited, &i.parent) {
        (true, Some(parent)) => format!("inherited from {parent}"),
        _ => "its own".into(),
    };
    match i.check_shared_with.is_empty() {
        true => format!("{command} ({source})"),
        false => format!(
            "{command} ({source}); shared with {}, so they are integrated together: by \
             integrate {} {}",
            i.check_shared_with.join(", "),
            i.name,
            i.check_shared_with.join(" ")
        ),
    }
}

/// `by show`'s check line: [`check_text`], and that it runs at merge unless
/// the siblings sharing it have already said how it is run.
fn show_check_text(i: &branchyard::Inspection) -> String {
    match (&i.check, i.check_shared_with.is_empty()) {
        (Some(_), true) => format!(
            "{}; runs at merge, or now with `by check {}`",
            check_text(i),
            shell_quote(&i.name)
        ),
        _ => check_text(i),
    }
}

fn dependencies_text(dependencies: &[branchyard::Dependency]) -> String {
    dependencies
        .iter()
        .map(|d| match d.after {
            branchyard::After::Settled => d.prerequisite.clone(),
            branchyard::After::Integrated => format!("{} (integrated)", d.prerequisite),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn bindings_text(bindings: &[branchyard::Binding]) -> String {
    bindings
        .iter()
        .map(|b| format!("{} ({})", b.scratch, b.access))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `by graph show`: each child, its status and what it waits for.
pub fn graph(g: &branchyard::Graph, style: Style) -> String {
    let mut out = format!("{}'s graph, revision {}\n", g.branch, g.revision);
    if g.children.is_empty() {
        out.push_str("  no children\n");
        return out;
    }
    let width = g.children.iter().map(|c| c.name.len()).max().unwrap_or(0);
    for child in &g.children {
        let (status, tone) = status_text(&child.status);
        let waits: Vec<branchyard::Dependency> = g
            .dependencies
            .iter()
            .filter(|d| d.dependent == child.name)
            .cloned()
            .collect();
        let mut line = format!(
            "  {:width$}  {}",
            child.name,
            style.paint(tone, &status),
            width = width
        );
        if !waits.is_empty() {
            // Waiting (or blocked) it is still after them; otherwise the
            // dependency is history, and a discarded prerequisite says so.
            let after = match child.status {
                BranchStatus::Waiting | BranchStatus::Blocked { .. } => "after",
                _ => "was after",
            };
            let named: Vec<String> = waits
                .iter()
                .map(|d| {
                    let discarded = g.children.iter().any(|c| {
                        c.name == d.prerequisite
                            && matches!(c.status, BranchStatus::Discarded { .. })
                    });
                    let mut text = dependencies_text(std::slice::from_ref(d));
                    if discarded {
                        text.push_str(", now discarded");
                    }
                    text
                })
                .collect();
            line.push_str(&format!("  {after} {}", named.join(", ")));
        }
        if !child.bindings.is_empty() {
            line.push_str(&format!("  binds {}", bindings_text(&child.bindings)));
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// `by delegate`: what the plan created, and what to do next.
pub fn delegated(d: &branchyard::Delegated, style: Style) -> String {
    let mut out = format!(
        "{} delegated {} at revision {}\n",
        d.branch,
        match d.spawned.len() {
            1 => "1 child".to_owned(),
            n => format!("{n} children"),
        },
        d.revision
    );
    for spawned in &d.spawned {
        let (status, tone) = status_text(&spawned.status);
        let mut line = format!("  {} {}", spawned.name, style.paint(tone, &status));
        if !spawned.depends_on.is_empty() {
            line.push_str(&format!("  after {}", spawned.depends_on.join(", ")));
        }
        if !spawned.owns.is_empty() {
            line.push_str(&format!("  owns {}", spawned.owns.join(", ")));
        }
        out.push_str(&line);
        out.push('\n');
    }
    if d.brief_entries > 0 {
        out.push_str(&format!(
            "the shared brief has {} {}{}\n",
            d.brief_entries,
            match d.brief_entries {
                1 => "entry",
                _ => "entries",
            },
            match d.steered.is_empty() {
                true => String::new(),
                false => format!("; sent to {}", d.steered.join(", ")),
            }
        ));
    }
    out.push_str(&d.next);
    out.push('\n');
    out
}

/// `by brief`: the shared brief's entries, oldest first.
pub fn brief(b: &branchyard::Brief, _style: Style) -> String {
    if b.entries.is_empty() {
        return format!(
            "{} has no shared brief; by brief TEXT adds an entry every child it delegates to \
             is given\n",
            b.branch
        );
    }
    let mut out = format!("{}'s shared brief:\n", b.branch);
    for (index, entry) in b.entries.iter().enumerate() {
        out.push_str(&format!("{}. {}\n", index + 1, entry.trim_end()));
    }
    if !b.steered.is_empty() {
        out.push_str(&format!(
            "the new entry was sent to {}\n",
            b.steered.join(", ")
        ));
    }
    out
}

/// `by graph apply`: what the proposal created, and the revision.
pub fn graph_applied(a: &branchyard::GraphApplied, style: Style) -> String {
    let mut out = format!("{}'s graph is at revision {}\n", a.branch, a.revision);
    for spawned in &a.spawned {
        let (status, tone) = status_text(&spawned.status);
        out.push_str(&format!(
            "  {} {}\n",
            spawned.name,
            style.paint(tone, &status)
        ));
    }
    if !a.dependencies.is_empty() {
        out.push_str(&format!(
            "  {} dependenc{}\n",
            a.dependencies.len(),
            if a.dependencies.len() == 1 {
                "y"
            } else {
                "ies"
            }
        ));
    }
    out
}

/// `by show`.
/// With `extra` `(key, value)` lines at the end, aligned with the rest.
pub fn details(
    info: &BranchInfo,
    budget: Option<&branchyard::Inspection>,
    now: u64,
    style: Style,
    extra: Vec<(&str, String)>,
) -> String {
    let (status, tone) = branch_status_text(info);
    let mut pairs = vec![
        ("branch", info.name.clone()),
        ("git branch", info.git_branch.clone()),
        ("harness", harness_label(&info.harness, &info.profile)),
        ("provider", runs_text(&info.provider, info.isolated)),
    ];
    if let Some(guard) = &info.guard {
        pairs.push(("guard", guard.describe()));
    }
    pairs.extend([
        ("status", style.paint(tone, &status)),
        ("prompt", info.prompt.clone()),
    ]);
    if let Some(parent) = &info.parent {
        let label = if info.depth > 0 {
            "parent"
        } else {
            "forked from"
        };
        pairs.push((label, parent.clone()));
    }
    if let Some(superseded_by) = &info.superseded_by {
        pairs.push(("reincarnated as", superseded_by.clone()));
    }
    pairs.extend([
        ("base", short_commit(&info.base).to_owned()),
        ("candidate", candidate_detail(info)),
        ("cost", cost_detail(info)),
    ]);
    if let Some(inspection) = budget {
        pairs.extend(budget_lines(inspection, false));
        if inspection.check.is_some() {
            pairs.push(("check", show_check_text(inspection)));
        }
        if !inspection.owns.is_empty() {
            let mut scope = inspection.owns.join(", ");
            if !inspection.owns_within.is_empty() {
                let ancestors: Vec<String> = inspection
                    .owns_within
                    .iter()
                    .map(|s| s.join(", "))
                    .collect();
                scope.push_str(&format!(" (within {})", ancestors.join("; ")));
            }
            pairs.push(("owns", scope));
        }
        if !inspection.depends_on.is_empty() {
            let deps: Vec<String> = inspection
                .depends_on
                .iter()
                .map(|d| match d.after {
                    branchyard::After::Settled => d.prerequisite.clone(),
                    branchyard::After::Integrated => format!("{} (integrated)", d.prerequisite),
                })
                .collect();
            pairs.push(("depends on", deps.join(", ")));
        }
        if inspection.land {
            let land_text = match &inspection.landing {
                Some(landing) => match &landing.note {
                    Some(note) => format!("auto ({note})"),
                    None => "auto".into(),
                },
                None => "auto".into(),
            };
            pairs.push(("land", land_text));
        }
        if let Some(review) = &inspection.review {
            let mut text = review.harness.clone();
            if let Some(model) = &review.model {
                text.push_str(&format!(" ({model})"));
            }
            if let Some(usd) = review.budget_usd {
                text.push_str(&format!(", max ${usd:.2}"));
            }
            pairs.push(("review", text));
        }
        if let Some(contract) = &inspection.result_contract {
            let mut text = if contract.required {
                "required".to_owned()
            } else {
                "optional".to_owned()
            };
            if let Some(desc) = contract.schema.get("description").and_then(|v| v.as_str()) {
                text.push_str(&format!(" ({desc})"));
            } else if !contract.schema.is_null() {
                text.push_str(" (JSON schema)");
            }
            pairs.push(("contract", text));
        }
        if let Some(result) = &inspection.result {
            let compact = serde_json::to_string(result).unwrap_or_default();
            let shown = if compact.chars().count() > 200 {
                let cut: String = compact.chars().take(200).collect();
                format!("{cut}…")
            } else {
                compact
            };
            pairs.push(("result", shown));
        }
    }
    pairs.extend([
        (
            "session",
            info.session.clone().unwrap_or_else(|| "none".into()),
        ),
        ("worktree", info.worktree.display().to_string()),
        (
            "created",
            match age_text(now.saturating_sub(info.created_at)).as_str() {
                "now" => "just now".to_owned(),
                age => format!("{age} ago"),
            },
        ),
    ]);
    if let BranchStatus::Merged { commit, .. } = &info.status {
        pairs.push(("merge commit", short_commit(commit).to_owned()));
    }
    pairs.extend(extra);
    key_values(&pairs, style)
}

/// `by log`: one timestamped line per activity, with consecutive message
/// deltas joined into the text they spell.
pub fn log_text(events: &[RecordedEvent], style: Style) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < events.len() {
        let stamp = style.paint(
            Tone::Dim,
            &branchyard_support::time::rfc3339(events[i].at_ms),
        );
        let indent = " ".repeat(24);
        if let Activity::Harness(Event::MessageDelta { .. }) = events[i].activity {
            let mut text = String::new();
            while let Some(RecordedEvent {
                activity: Activity::Harness(Event::MessageDelta { text: delta, .. }),
                ..
            }) = events.get(i)
            {
                text.push_str(delta);
                i += 1;
            }
            for (n, line) in text.trim_end_matches('\n').lines().enumerate() {
                let lead = if n == 0 { stamp.as_str() } else { &indent };
                out.push_str(format!("{lead}  {line}").trim_end());
                out.push('\n');
            }
            continue;
        }
        if let Some(line) = activity_line(&events[i].activity, style) {
            out.push_str(&format!("{stamp}  {line}\n"));
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_running_branch_whose_engine_is_silent_or_lost_says_so() {
        let now = branchyard_support::time::now_ms();
        let mut branch = info("b", None);
        branch.status = BranchStatus::Running;
        branch.stalled = true;
        let silent = |state, heard_ms, reason: Option<&str>| branchyard::Liveness {
            state,
            heard_ms,
            known_until_ms: heard_ms + 30_000,
            reason: reason.map(str::to_owned),
        };
        branch.liveness = Some(silent(branchyard::LivenessState::Live, now, None));
        assert_eq!(branch_status_text(&branch).0, "running (stalled)");
        branch.liveness = Some(silent(
            branchyard::LivenessState::Unknown,
            now - 14_500,
            None,
        ));
        let (text, tone) = branch_status_text(&branch);
        assert_eq!(text, "running (no heartbeat for 14s)");
        assert_eq!(tone, Tone::Yellow);
        branch.liveness = Some(silent(
            branchyard::LivenessState::Lost,
            now - 40_000,
            Some("its engine (pid 7) is no longer running"),
        ));
        assert_eq!(
            branch_status_text(&branch).0,
            "running (engine lost: its engine (pid 7) is no longer running)"
        );
    }

    #[test]
    fn engine_liveness_keeps_approval_attention_and_does_not_label_settled_work() {
        let mut branch = info("b", None);
        branch.status = BranchStatus::Running;
        branch.stage = Some(branchyard::stage::Reason::Approval.into());
        branch.awaiting = Some(branchyard::Awaiting {
            kind: branchyard::AwaitingKind::Approval,
            id: "ask-1".into(),
            about: "publish the result".into(),
            since_ms: 0,
        });
        branch.liveness = Some(branchyard::Liveness {
            state: branchyard::LivenessState::Lost,
            heard_ms: 0,
            known_until_ms: 0,
            reason: Some("lease expired".into()),
        });
        assert_eq!(
            branch_status_text(&branch),
            (
                "waiting for approval: publish the result (engine lost: lease expired)".into(),
                Tone::Yellow
            )
        );
        branch.status = BranchStatus::Ready;
        branch.awaiting = None;
        branch.stage = Some(branchyard::stage::Reason::Ready.into());
        assert_eq!(branch_status_text(&branch), ("ready".into(), Tone::Green));
    }

    #[test]
    fn blank_handoff_note_still_displays_frozen_evidence() {
        let mut message: branchyard::Message = serde_json::from_value(serde_json::json!({
            "id": 1, "from": "lead", "to": "writer", "kind": "answer",
            "text": "", "at_ms": 0, "next_turn": true,
            "handoff": {
                "source": "research", "version": {"incarnation": 7, "turn": 2, "result_event": 14},
                "result": {"finding": "measured"}, "artifacts": [{
                    "id": "art1", "digest": "abc", "size": 8, "name": "evidence.txt",
                    "media_type": "text/plain", "publisher_branch": "research",
                    "turn": 2, "created_at": 0
                }]
            }
        }))
        .unwrap();
        let text = message_body(&message);
        for evidence in [
            "research",
            "incarnation 7",
            "turn 2",
            "event 14",
            "measured",
            "art1",
        ] {
            assert!(text.contains(evidence), "{text}");
        }
        message.handoff = None;
        message.next_turn = false;
        message.text = "ordinary message".into();
        assert_eq!(message_body(&message), "ordinary message");
    }

    #[test]
    fn widths_count_terminal_columns() {
        assert_eq!(width("abc"), 3);
        assert_eq!(width("日本語"), 6);
        assert_eq!(width("e\u{301}"), 1);
        assert_eq!(truncate("日本語のテキスト", 7), "日本語…");
        assert_eq!(width(&truncate("日本語のテキスト", 8)), 7);
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abc", 3), "abc");
        let columns = [
            Column {
                header: "NAME",
                max: 20,
                right: false,
            },
            Column {
                header: "N",
                max: 5,
                right: true,
            },
        ];
        let rows = vec![
            vec![Cell::plain("日本"), Cell::plain("1")],
            vec![Cell::plain("abcdef"), Cell::plain("22")],
        ];
        let text = table(&columns, &rows, Style::PLAIN);
        let ends: Vec<usize> = text.lines().map(width).collect();
        assert_eq!(ends, [10, 10, 10], "{text}");
    }
    use branchyard::{NativeSession, PermissionKey, PermissionRequest};
    use serde_json::json;
    use std::path::PathBuf;

    const PLAIN: Style = Style::PLAIN;

    /// A turn's own cost is a line of `by log`, and an object of
    /// `by log --json`.
    #[test]
    fn a_turns_cost_is_a_line_of_its_own() {
        let activity = Activity::TurnCost { cost_usd: 0.03 };
        assert_eq!(activity_line(&activity, PLAIN).unwrap(), "turn cost $0.03");
        let recorded = crate::json::recorded(&branchyard::RecordedEvent { at_ms: 7, activity });
        assert_eq!(recorded["activity"], "turn_cost");
        assert_eq!(recorded["cost_usd"], 0.03);
    }

    #[test]
    fn sandbox_events_say_which_path_a_turn_took() {
        use branchyard::{SandboxEvent, SandboxOrigin, SnapshotMethod};
        let line = |event| activity_line(&Activity::Sandbox(Box::new(event)), PLAIN).unwrap();
        assert_eq!(
            line(SandboxEvent::Started {
                provider: "microsandbox".into(),
                sandbox: "by-a-1".into(),
                origin: SandboxOrigin::Branched {
                    branch: "a".into(),
                    turn: 3,
                    method: SnapshotMethod::LiveBranch,
                },
                placed: None,
            }),
            "sandbox: branched from a's checkpoint 3 (microsandbox live branch)"
        );
        assert_eq!(
            line(SandboxEvent::Started {
                provider: "substrate".into(),
                sandbox: "by-a-2".into(),
                origin: SandboxOrigin::Fresh {
                    reason: Some("provider can't branch: it declares neither".into()),
                },
                placed: None,
            }),
            "sandbox: fresh (provider can't branch: it declares neither)"
        );
        assert_eq!(
            line(SandboxEvent::Kept {
                provider: "substrate".into(),
                sandbox: "by-a-2".into(),
            }),
            "sandbox: kept paused for the next turn (substrate by-a-2)"
        );
    }

    #[test]
    fn provisioned_document_skills_group_assets_without_hiding_other_configuration() {
        for (files, written) in [
            (
                vec![
                    ".gemini/settings.json",
                    ".branchyard/capabilities-extra/config.json",
                ],
                "wrote .gemini/settings.json, .branchyard/capabilities-extra/config.json",
            ),
            (
                vec![
                    ".branchyard/capabilities/INDEX.md",
                    ".branchyard/capabilities/runtime/document_skills/__init__.py",
                    ".gemini/settings.json",
                    ".branchyard/capabilities/skills/pptx/SKILL.md",
                    ".branchyard/capabilities/skills/gdocs/SKILL.md",
                ],
                "wrote .gemini/settings.json; document skills: .branchyard/capabilities/INDEX.md",
            ),
            (
                vec![".branchyard/capabilities/runtime/document_skills/render.py"],
                "document skills: .branchyard/capabilities/INDEX.md",
            ),
        ] {
            let provisioned = Activity::Provisioned {
                auth: Some("zai".into()),
                files: files.iter().map(|path| (*path).to_owned()).collect(),
                env: vec!["OPENAI_API_KEY".into()],
                secrets: Vec::new(),
                unused_secrets: Vec::new(),
                connectors: Vec::new(),
                knowledge: Vec::new(),
                skills: SkillSet::default(),
                managed: None,
                permissions: None,
                manifest: None,
            };
            assert_eq!(
                activity_line(&provisioned, PLAIN).unwrap(),
                format!("provisioned: auth zai; {written}; set OPENAI_API_KEY")
            );
            assert_eq!(
                serde_json::to_value(&provisioned).unwrap()["provisioned"]["files"],
                json!(files)
            );
        }
    }

    #[test]
    fn a_provider_login_says_which_variable_holds_its_key() {
        use branchyard::{Delivery, Via};
        let provisioned = Activity::Provisioned {
            auth: Some("zai".into()),
            files: Vec::new(),
            env: vec!["OPENAI_API_KEY".into(), "OPENAI_BASE_URL".into()],
            secrets: vec![
                Delivery {
                    secret: "ZAI_API_KEY".into(),
                    via: Via::Env {
                        var: "OPENAI_API_KEY".into(),
                    },
                    tool_env: true,
                },
                Delivery {
                    secret: "GH_TOKEN".into(),
                    via: Via::Env {
                        var: "GH_TOKEN".into(),
                    },
                    tool_env: true,
                },
            ],
            unused_secrets: Vec::new(),
            connectors: Vec::new(),
            knowledge: Vec::new(),
            skills: SkillSet::default(),
            managed: None,
            permissions: None,
            manifest: None,
        };
        assert_eq!(
            activity_line(&provisioned, PLAIN).unwrap(),
            "provisioned: auth zai; set OPENAI_API_KEY, OPENAI_BASE_URL; ZAI_API_KEY (as \
             OPENAI_API_KEY), GH_TOKEN in the environment of its tool commands"
        );
    }

    #[test]
    fn a_turns_skills_name_their_set_and_the_repository_skills_withheld() {
        use branchyard::skills::SkillEntry;
        let entry = |source, name: &str| SkillEntry {
            source,
            name: name.into(),
            digest: "0".repeat(64),
        };
        let provisioned = |skills| Activity::Provisioned {
            auth: None,
            files: Vec::new(),
            env: vec!["A".into()],
            secrets: Vec::new(),
            unused_secrets: Vec::new(),
            connectors: Vec::new(),
            knowledge: Vec::new(),
            skills,
            managed: None,
            permissions: None,
            manifest: None,
        };
        let staged = SkillSet {
            set: "3f2a9c1d0e4b5a6978".into(),
            entries: vec![
                entry(Source::BuiltIn, "pdf"),
                entry(Source::BuiltIn, "docx"),
                entry(Source::Repository, "style-guide"),
            ],
            withheld: None,
            user_withheld: Vec::new(),
            aiplex_withheld: Vec::new(),
            aiplex_pulls: Default::default(),
        };
        assert_eq!(
            activity_line(&provisioned(staged.clone()), PLAIN).unwrap(),
            "provisioned: set A; skills 3f2a9c1d0e4b (2 built-in, repository:style-guide)"
        );
        let mine = SkillSet {
            entries: [
                staged.entries.clone(),
                vec![entry(Source::User, "memory-parser")],
            ]
            .concat(),
            user_withheld: vec![branchyard::skills::WithheldSkill {
                name: "docx".into(),
                reason: "docx is a built-in skill's name, which is reserved".into(),
            }],
            ..staged.clone()
        };
        assert_eq!(
            activity_line(&provisioned(mine), PLAIN).unwrap(),
            "provisioned: set A; skills 3f2a9c1d0e4b (2 built-in, repository:style-guide, \
             user:memory-parser); user skill docx withheld: docx is a built-in skill's name, \
             which is reserved"
        );
        let withheld = SkillSet {
            entries: staged.entries[..2].to_vec(),
            withheld: Some(branchyard::WithheldSkills {
                entries: vec![entry(Source::Repository, "style-guide")],
                reason: "you have not trusted this repository's skills".into(),
            }),
            ..staged
        };
        assert_eq!(
            activity_line(&provisioned(withheld.clone()), PLAIN).unwrap(),
            "provisioned: set A; skills 3f2a9c1d0e4b (2 built-in); repository skills withheld: \
             you have not trusted this repository's skills"
        );
        let recorded = crate::json::recorded(&RecordedEvent {
            at_ms: 1,
            activity: provisioned(withheld),
        });
        assert_eq!(
            recorded["skills"]["withheld"]["reason"],
            "you have not trusted this repository's skills"
        );
        assert_eq!(recorded["skills"]["entries"][0]["layer"], "built_in");
        assert_eq!(
            activity_line(&provisioned(SkillSet::default()), PLAIN).unwrap(),
            "provisioned: set A"
        );
    }

    #[test]
    fn lifecycle_events_say_where_the_branch_stands_and_why() {
        use branchyard::LifecycleState;
        let line = |state, reason: &str| {
            activity_line(
                &Activity::Lifecycle {
                    state,
                    reason: reason.into(),
                    idle_since_ms: 1_000,
                },
                PLAIN,
            )
            .unwrap()
        };
        assert_eq!(
            line(
                LifecycleState::Idle,
                "no turn for 30m; released its kept sandbox by-a-2"
            ),
            "idle: no turn for 30m; released its kept sandbox by-a-2"
        );
        assert_eq!(
            line(LifecycleState::Dormant, "no turn for 7d"),
            "dormant: no turn for 7d"
        );
        assert_eq!(
            line(LifecycleState::Reincarnated, "a fresh session after 7d"),
            "reincarnated: a fresh session after 7d"
        );
        assert_eq!(
            line(LifecycleState::Deleted, "no turn for 30d"),
            "deleted: no turn for 30d"
        );
        // Colored, the states differ: routine is dim, a change is yellow.
        let colored = |state| {
            activity_line(
                &Activity::Lifecycle {
                    state,
                    reason: "r".into(),
                    idle_since_ms: 0,
                },
                Style { color: true },
            )
            .unwrap()
        };
        assert_ne!(
            colored(LifecycleState::Idle),
            colored(LifecycleState::Dormant)
        );
    }

    fn request(tool: &str, input: Value) -> PermissionRequest {
        PermissionRequest {
            key: PermissionKey("k1".into()),
            tool: tool.into(),
            input,
        }
    }

    pub(crate) fn info(name: &str, parent: Option<&str>) -> BranchInfo {
        BranchInfo {
            name: name.into(),
            git_branch: format!("by/{name}"),
            worktree: PathBuf::from(format!("/repo/.branchyard/worktrees/{name}")),
            prompt: "Fix the flaky test".into(),
            harness: "claude-code".into(),
            profile: "claude-code-stream-json".into(),
            session: None,
            parent: parent.map(str::to_owned),
            children: Vec::new(),
            depth: 0,
            base: "0123456789abcdef".into(),
            candidate: None,
            status: BranchStatus::Ready,
            turns: 1,
            cost_usd: None,
            created_at: 10_000,
            stalled: false,
            awaiting: None,
            stage: None,
            liveness: None,
            superseded_by: None,
            model: None,
            provider: "local".into(),
            isolated: false,
            guard: None,
            usage_gaps: 0,
        }
    }

    fn line(event: Event) -> String {
        event_line(&event, PLAIN).unwrap()
    }

    #[test]
    fn every_event_renders_as_one_line() {
        let session = NativeSession::new("s-2").unwrap();
        let parent = NativeSession::new("s-1").unwrap();
        let cases = [
            (Event::Ready, "harness ready"),
            (
                Event::SessionStarted {
                    session: session.clone(),
                    forked_from: None,
                },
                "session s-2",
            ),
            (
                Event::SessionStarted {
                    session,
                    forked_from: Some(parent),
                },
                "session s-2 forked from s-1",
            ),
            (
                Event::OpenFailed {
                    reason: "not logged in".into(),
                },
                "open failed: not logged in",
            ),
            (
                Event::TurnAccepted {
                    turn: 1,
                    native: None,
                },
                "turn 1 accepted",
            ),
            (
                Event::ToolStarted {
                    turn: 1,
                    call_id: "c".into(),
                    name: "Bash".into(),
                    target: None,
                },
                "▸ Bash",
            ),
            (
                Event::ToolStarted {
                    turn: 1,
                    call_id: "c".into(),
                    name: "Bash".into(),
                    target: branchyard_harness::ToolTarget::command("cargo test -q"),
                },
                "▸ Bash cargo test -q",
            ),
            (
                Event::PermissionRequested {
                    turn: Some(1),
                    request: request("Bash", json!({"command": "cargo test\n  -q"})),
                },
                "asks Bash: cargo test -q",
            ),
            (
                Event::PermissionRequested {
                    turn: None,
                    request: request("Think", Value::Null),
                },
                "asks Think",
            ),
            (
                Event::PermissionWithdrawn {
                    key: PermissionKey("k9".into()),
                },
                "permission request k9 withdrawn",
            ),
            (
                Event::UsageObserved {
                    turn: Some(1),
                    usage: Usage {
                        cumulative: true,
                        input_tokens: Some(12_345),
                        output_tokens: Some(678),
                        cached_input_tokens: Some(2_000_000),
                        cost_usd: Some(0.0421),
                        ..Usage::default()
                    },
                },
                "usage $0.04 · 12.3k in · 678 out · 2.0M cached (session)",
            ),
            (
                Event::UsageObserved {
                    turn: None,
                    usage: Usage::default(),
                },
                "usage reported without figures",
            ),
            (
                Event::InterruptAcknowledged { turn: 2 },
                "turn 2 interrupt acknowledged",
            ),
            (
                Event::TurnEnded {
                    turn: 1,
                    outcome: TurnOutcome::Completed,
                },
                "turn 1 completed",
            ),
            (
                Event::TurnEnded {
                    turn: 1,
                    outcome: TurnOutcome::Interrupted,
                },
                "turn 1 interrupted",
            ),
            (
                Event::TurnEnded {
                    turn: 1,
                    outcome: TurnOutcome::Failed {
                        message: "boom".into(),
                    },
                },
                "turn 1 failed: boom",
            ),
            (
                Event::TurnEnded {
                    turn: 1,
                    outcome: TurnOutcome::LimitReached {
                        limit: "max turns".into(),
                    },
                },
                "turn 1 stopped at limit: max turns",
            ),
            (
                Event::TurnEnded {
                    turn: 1,
                    outcome: TurnOutcome::Refused,
                },
                "turn 1 refused",
            ),
            (
                Event::OutcomeUnknown {
                    turn: 3,
                    reason: "closed".into(),
                },
                "turn 3 outcome unknown: closed",
            ),
            (
                Event::UnsupportedRequest {
                    method: "fs/read".into(),
                },
                "unsupported request fs/read",
            ),
            (
                Event::Warning {
                    message: "retrying".into(),
                },
                "warning: retrying",
            ),
            (
                Event::ProtocolViolation {
                    detail: "bad frame".into(),
                },
                "protocol violation: bad frame",
            ),
            (
                Event::Unrecognized {
                    kind: "system/hook".into(),
                },
                "unrecognized system/hook",
            ),
            (Event::SessionClosed, "session closed"),
        ];
        for (event, expected) in cases {
            assert_eq!(line(event), expected);
        }
        assert_eq!(
            event_line(
                &Event::MessageDelta {
                    turn: 1,
                    text: "hi".into()
                },
                PLAIN
            ),
            None
        );
    }

    #[test]
    fn color_wraps_only_when_enabled() {
        let color = Style { color: true };
        assert_eq!(color.paint(Tone::Red, "x"), "\x1b[31mx\x1b[0m");
        assert_eq!(color.paint(Tone::Red, ""), "");
        assert_eq!(PLAIN.paint(Tone::Red, "x"), "x");
        let tool = Event::ToolStarted {
            turn: 1,
            call_id: "c".into(),
            name: "Edit".into(),
            target: None,
        };
        assert_eq!(event_line(&tool, color).unwrap(), "\x1b[36m▸\x1b[0m Edit");
    }

    #[test]
    fn decisions_render() {
        assert_eq!(decision_line("Bash", true, None, PLAIN), "allowed Bash");
        assert_eq!(
            decision_line("Bash", false, Some("Denied by Branchyard policy."), PLAIN),
            "denied Bash: Denied by Branchyard policy."
        );
        assert_eq!(decision_line("Bash", false, None, PLAIN), "denied Bash");
    }

    #[test]
    fn engine_activity_renders_as_lines() {
        let decision = Activity::Decision {
            tool: "Bash".into(),
            allowed: false,
            message: Some("no".into()),
            source: branchyard::DecisionSource::Default,
        };
        let cases = [
            (decision, "denied Bash: no"),
            (
                Activity::Prompt("fix  the\ntest".into()),
                "prompt: fix the test",
            ),
            (
                Activity::Snapshot(CandidateInfo {
                    commit: "0123456789abcdef".into(),
                    files_changed: 2,
                    insertions: 3,
                    deletions: 1,
                }),
                "candidate 0123456789 (2 files +3 -1)",
            ),
            (Activity::Status(BranchStatus::Ready), "status: ready"),
            (
                Activity::Warning("processes outlived the harness".into()),
                "warning: processes outlived the harness",
            ),
            (Activity::Harness(Event::Ready), "harness ready"),
            (
                Activity::Delegation {
                    tool: "spawn".into(),
                    branch: "kid".into(),
                    outcome: "started".into(),
                    refused: false,
                },
                "delegated: spawn kid: started",
            ),
            (
                Activity::Delegation {
                    tool: "spawn".into(),
                    branch: String::new(),
                    outcome: "denied: over budget".into(),
                    refused: true,
                },
                "refused: spawn: denied: over budget",
            ),
        ];
        for (activity, expected) in cases {
            assert_eq!(activity_line(&activity, PLAIN).as_deref(), Some(expected));
        }
        let mut r = Renderer::new(PLAIN, false);
        assert_eq!(r.activity("b", &Activity::Prompt("x".into())), "");
        assert_eq!(r.activity("b", &Activity::Status(BranchStatus::Ready)), "");
        assert_eq!(
            r.activity("b", &Activity::Warning("w".into())),
            "warning: w\n"
        );
    }

    /// A self-reported status is one line in `by log`, with the link when
    /// there is one, and live output shows it as it arrives.
    #[test]
    fn a_self_reported_status_is_a_log_line() {
        use branchyard::ReportedState;
        let said = |state, summary: &str, link: Option<&str>| Activity::StatusReport {
            state,
            summary: summary.into(),
            link: link.map(Into::into),
            ttl_seconds: None,
        };
        assert_eq!(
            activity_line(
                &said(ReportedState::Working, "reading the failing test", None),
                PLAIN
            )
            .as_deref(),
            Some("status working: reading the failing test")
        );
        let blocked = said(
            ReportedState::Blocked,
            "needs the\nAPI key",
            Some("https://example.com/i/1"),
        );
        assert_eq!(
            activity_line(&blocked, PLAIN).as_deref(),
            Some("status blocked: needs the API key (https://example.com/i/1)")
        );
        // Blocked and failure are red, complete green, working cyan.
        let color = Style { color: true };
        for (state, code) in [
            (ReportedState::Blocked, "31"),
            (ReportedState::Failure, "31"),
            (ReportedState::Complete, "32"),
            (ReportedState::Working, "36"),
            (ReportedState::Idle, "2"),
        ] {
            let line = activity_line(&said(state, "x", None), color).unwrap();
            assert!(
                line.starts_with(&format!("\x1b[{code}m")),
                "{state}: {line:?}"
            );
        }
        let mut r = Renderer::new(PLAIN, false);
        assert_eq!(
            r.activity("b", &said(ReportedState::Complete, "done", None)),
            "status complete: done\n"
        );
    }

    /// A reported result is one line of compact JSON in `by log`, green,
    /// cut to a length so a large one does not flood the log; `--json` has
    /// all of it.
    #[test]
    fn a_reported_result_is_a_compact_log_line() {
        let result = |value: serde_json::Value| Activity::Result { value };
        assert_eq!(
            activity_line(&result(json!({"files": ["a.rs"], "ok": true})), PLAIN).as_deref(),
            Some(r#"result {"files":["a.rs"],"ok":true}"#)
        );
        let long = activity_line(&result(json!("x".repeat(1000))), PLAIN).unwrap();
        assert_eq!(long.chars().count(), "result ".len() + RESULT_LINE + 1);
        assert!(long.ends_with('…'));
        let green = activity_line(&result(json!(1)), Style { color: true }).unwrap();
        assert!(green.starts_with("\x1b[32m"), "{green:?}");
        let mut r = Renderer::new(PLAIN, false);
        assert_eq!(r.activity("b", &result(json!([1, 2]))), "result [1,2]\n");
    }

    /// `by inspect` shows the contract a branch was spawned with, and the
    /// result it reported, only once there is one.
    #[test]
    fn inspect_shows_the_result_contract_and_the_result() {
        let mut i: branchyard::Inspection = serde_json::from_value(serde_json::json!({
            "name": "kid", "status": {"state": "ready"}, "harness": "claude-code",
            "profile": "claude-code-stream-json", "parent": "root", "children": [],
            "depth": 1, "turns": 1, "candidate": null, "cost_usd": null,
            "subtree_cost_usd": 0.0, "max_usd": null, "remaining_usd": null,
            "envelope": null, "last_message": "",
        }))
        .unwrap();
        let value_of = |text: &str, key: &str| {
            text.lines()
                .find(|l| l.starts_with(key))
                .map(|l| l[key.len()..].trim().to_owned())
        };
        let plain = inspection(&i, Style::PLAIN);
        assert_eq!(value_of(&plain, "result"), None, "{plain}");
        i.result_contract =
            Some(branchyard::ResultContract::new(json!({"type": "object"}), true).unwrap());
        let text = inspection(&i, Style::PLAIN);
        assert_eq!(
            value_of(&text, "result contract").as_deref(),
            Some(r#"required; schema {"type":"object"}"#)
        );
        assert_eq!(value_of(&text, "result  "), None, "no result yet: {text}");
        i.result = Some(json!({"files": ["a.rs"]}));
        i.result_contract = i.result_contract.map(|c| branchyard::ResultContract {
            required: false,
            ..c
        });
        let text = inspection(&i, Style::PLAIN);
        assert!(
            value_of(&text, "result contract")
                .unwrap()
                .starts_with("optional; schema "),
            "{text}"
        );
        let result_line = text
            .lines()
            .find(|l| l.starts_with("result ") && !l.starts_with("result contract"))
            .unwrap();
        assert_eq!(
            result_line.split_whitespace().skip(1).collect::<String>(),
            r#"{"files":["a.rs"]}"#
        );
    }

    #[test]
    fn compact_input_prefers_recognizable_fields() {
        assert_eq!(
            compact_input(&json!({"file_path": "src/lib.rs", "content": "x"})),
            "src/lib.rs"
        );
        assert_eq!(compact_input(&json!({"a": 1})), r#"{"a":1}"#);
        assert_eq!(compact_input(&json!("ls")), "ls");
        let long = compact_input(&json!({ "command": "x".repeat(200) }));
        assert_eq!(long.chars().count(), 80);
        assert!(long.ends_with('…'));
    }

    /// A permission line names what the call touches, not its raw JSON
    /// (round 8: `asks acp:edit: {"toolCallId":"write_file__call_935705",
    /// "status":"pending","title":"Writing to …`).
    #[test]
    fn compact_input_reads_through_wrapped_tool_calls() {
        // Gemini CLI: an ACP tool call with no input, a diff and locations.
        let gemini = json!({"toolCallId": "write_file__call_935705", "status": "pending",
            "title": "Writing to notes/x.md", "kind": "edit",
            "content": [{"type": "diff", "path": "/w/notes/x.md", "oldText": null, "newText": "x"}],
            "locations": [{"path": "/w/notes/x.md"}]});
        assert_eq!(compact_input(&gemini), "/w/notes/x.md");
        let shell = json!({"toolCallId": "run_shell_command-1", "title": "echo hi > a.txt",
            "kind": "execute", "content": [], "locations": []});
        assert_eq!(compact_input(&shell), "echo hi > a.txt");
        // Hermes: the tool and its arguments, as an OpenAI function call.
        let hermes =
            json!({"tool": "write_file", "arguments": {"content": "hello", "path": "hello.txt"}});
        assert_eq!(compact_input(&hermes), "write_file hello.txt");
        let encoded = json!({"name": "terminal", "arguments": "{\"command\": \"ls -la\"}"});
        assert_eq!(compact_input(&encoded), "terminal ls -la");
        assert_eq!(
            compact_input(&json!({"tool": "todo", "arguments": {"items": []}})),
            "todo"
        );
        // An ACP call that carries its input.
        let raw = json!({"toolCallId": "c", "title": "bash", "rawInput": {"command": "touch m"}});
        assert_eq!(compact_input(&raw), "touch m");
        // A command given as its words.
        assert_eq!(
            compact_input(&json!({"command": ["bash", "-lc", "cargo test"]})),
            "bash -lc cargo test"
        );
        // Nothing to go on: the call's id, as JSON.
        assert_eq!(
            compact_input(&json!({"toolCallId": "call_943d"})),
            r#"{"toolCallId":"call_943d"}"#
        );
        // And the line, as the console and `by log` print it.
        let asked = Event::PermissionRequested {
            turn: Some(1),
            request: request("acp:edit", gemini),
        };
        assert_eq!(
            event_line(&asked, Style::PLAIN).unwrap(),
            "asks acp:edit: /w/notes/x.md"
        );
    }

    /// A name too long for its column keeps its end, which is what tells a
    /// fan's branches apart.
    #[test]
    fn truncate_middle_keeps_the_end_of_a_name() {
        let gemini = "create-a-file-named-fan-txt-containing-it-gemini-cli";
        let agy = "create-a-file-named-fan-txt-containing-it-antigravity";
        let (a, b) = (truncate_middle(gemini, 40), truncate_middle(agy, 40));
        assert_ne!(a, b);
        assert_eq!(width(&a), 40);
        assert_eq!(a, "create-a-file-named-…ining-it-gemini-cli");
        assert!(b.ends_with("it-antigravity"), "{b}");
        assert_eq!(truncate_middle("short", 40), "short");
        assert_eq!(truncate_middle("abcdef", 3), "a…f");
    }

    fn delta(text: &str) -> Event {
        Event::MessageDelta {
            turn: 1,
            text: text.into(),
        }
    }

    #[test]
    fn unprefixed_text_streams_and_breaks_before_lines() {
        let mut r = Renderer::new(PLAIN, false);
        let mut out = r.event("a", &delta("Hel"));
        out += &r.event("a", &delta("lo"));
        out += &r.event("a", &Event::SessionClosed);
        out += &r.event("a", &delta("done\n"));
        out += &r.event("a", &Event::SessionClosed);
        out += &r.event("a", &delta("tail"));
        out += &r.finish();
        assert_eq!(out, "Hello\nsession closed\ndone\nsession closed\ntail\n");
        assert_eq!(r.finish(), "");
    }

    #[test]
    fn prefixed_text_is_emitted_in_whole_lines_per_branch() {
        let mut r = Renderer::new(PLAIN, true);
        let mut out = r.event("x-codex", &delta("one "));
        out += &r.event("x-claude-code", &delta("alpha\nbe"));
        out += &r.event("x-codex", &delta("two\n"));
        out += &r.event("x-claude-code", &Event::Ready);
        out += &r.event("x-codex", &delta("left"));
        out += &r.finish();
        assert_eq!(
            out,
            "x-claude-code │ alpha\n\
             x-codex       │ one two\n\
             x-claude-code │ be\n\
             x-claude-code │ harness ready\n\
             x-codex       │ left\n"
        );
    }

    /// The budget line says what holds the part of it that is not left.
    #[test]
    fn inspect_explains_what_children_hold_of_the_budget() {
        let mut i: branchyard::Inspection = serde_json::from_value(serde_json::json!({
            "name": "meta", "status": {"state": "running"}, "harness": "claude-code",
            "profile": "claude-code-stream-json", "parent": null, "children": ["a", "b", "c"],
            "depth": 0, "turns": 1, "candidate": null, "cost_usd": 0.1,
            "subtree_cost_usd": 0.35, "max_usd": 1.5, "remaining_usd": 0.2,
            "reserved_usd": 0.95, "reserving_children": 2, "settled_children_usd": 0.25,
            "envelope": null, "last_message": "",
        }))
        .unwrap();
        let text = inspection(&i, Style::PLAIN);
        assert!(
            text.contains(
                "$0.20 of $1.50 left ($0.95 reserved by 2 live children, $0.25 spent by settled ones)"
            ),
            "{text}"
        );
        (i.reserving_children, i.reserved_usd, i.settled_children_usd) = (0, 0.0, 0.0);
        let text = inspection(&i, Style::PLAIN);
        assert!(text.contains("$0.20 of $1.50 left") && !text.contains("reserved by"));
    }

    /// `by inspect` and `by show` say what a branch may still spend, what
    /// its tree has spent, and what the limit above it leaves, in the same
    /// words.
    #[test]
    fn budget_lines_say_what_the_trees_above_leave() {
        let mut i: branchyard::Inspection = serde_json::from_value(serde_json::json!({
            "name": "kid", "status": {"state": "running"}, "harness": "claude-code",
            "profile": "claude-code-stream-json", "parent": "meta", "children": ["leaf"],
            "depth": 1, "turns": 1, "candidate": null, "cost_usd": 0.04,
            "subtree_cost_usd": 0.07, "max_usd": 0.5, "remaining_usd": 0.43,
            "tree_remaining_usd": 0.06, "tree_capped_by": "meta",
            "envelope": null, "last_message": "",
        }))
        .unwrap();
        let text = inspection(&i, Style::PLAIN);
        for line in [
            "subtree cost  $0.07\n",
            "budget        $0.43 of $0.50 left\n",
            "tree budget   $0.06 left under meta's cost limit\n",
        ] {
            assert!(text.contains(line), "{line:?} not in {text}");
        }
        // `by show` has the same lines after the cost, and no subtree cost
        // for a branch with no children, which would only repeat its cost.
        let shown = details(&info("kid", None), Some(&i), 10_000, PLAIN, Vec::new());
        assert!(
            shown.contains(
                "cost          not reported, 1 turn\n\
                 subtree cost  $0.07\n\
                 budget        $0.43 of $0.50 left\n\
                 tree budget   $0.06 left under meta's cost limit\n\
                 session"
            ),
            "{shown}"
        );
        i.children.clear();
        let shown = details(&info("kid", None), Some(&i), 10_000, PLAIN, Vec::new());
        assert!(!shown.contains("subtree cost"), "{shown}");
        assert!(shown.contains("tree budget"), "{shown}");
        // Nothing to say without a limit anywhere: no lines.
        (i.max_usd, i.remaining_usd) = (None, None);
        (i.tree_remaining_usd, i.tree_capped_by) = (None, None);
        let shown = details(&info("kid", None), Some(&i), 10_000, PLAIN, Vec::new());
        assert!(!shown.contains("budget"), "{shown}");
        assert!(inspection(&i, Style::PLAIN).contains("subtree cost  $0.07\n"));
    }

    /// `by show` and `by inspect` say where a branch ran and what that
    /// does not give: a private HOME is not a sandbox.
    #[test]
    fn show_and_inspect_say_where_the_branch_ran() {
        let line = |text: String| {
            text.lines()
                .find(|l| l.starts_with("provider"))
                .map(|l| l.split_whitespace().skip(1).collect::<Vec<_>>().join(" "))
        };
        let mut b = info("b", None);
        let shown = |b: &BranchInfo| details(b, None, 100, Style::PLAIN, Vec::new());
        assert_eq!(
            line(shown(&b)).as_deref(),
            Some("local: as your user, no sandbox")
        );
        b.isolated = true;
        assert_eq!(
            line(shown(&b)).as_deref(),
            Some("local, isolated: private HOME, not a sandbox")
        );
        b.provider = "recipe:devbox".into();
        b.isolated = false;
        assert_eq!(
            line(shown(&b)).as_deref(),
            Some("recipe:devbox: a machine its recipe makes")
        );
        assert_eq!(
            runs_text("microsandbox", false),
            "microsandbox: a microVM per turn"
        );
        assert_eq!(
            runs_text("substrate", false),
            "substrate: an Agent Substrate actor per turn"
        );
        assert_eq!(
            runs_text("container", false),
            "container: an owned worker-local container per turn"
        );
        assert_eq!(
            runs_text("agent_sandbox", false),
            "agent_sandbox: an owned Kubernetes sandbox per turn"
        );

        let mut i: branchyard::Inspection = serde_json::from_value(serde_json::json!({
            "name": "kid", "status": {"state": "ready"}, "harness": "claude-code",
            "profile": "claude-code-stream-json", "parent": null, "children": [],
            "depth": 0, "turns": 1, "candidate": null, "cost_usd": null,
            "subtree_cost_usd": 0.0, "max_usd": null, "remaining_usd": null,
            "envelope": null, "last_message": "", "provider": "local", "isolated": true,
        }))
        .unwrap();
        assert_eq!(
            line(inspection(&i, Style::PLAIN)).as_deref(),
            Some("local, isolated: private HOME, not a sandbox")
        );
        // An answer from a server that does not say reads as a plain local run.
        i = serde_json::from_value(serde_json::json!({
            "name": "kid", "status": {"state": "ready"}, "harness": "claude-code",
            "profile": "claude-code-stream-json", "parent": null, "children": [],
            "depth": 0, "turns": 1, "candidate": null, "cost_usd": null,
            "subtree_cost_usd": 0.0, "max_usd": null, "remaining_usd": null,
            "envelope": null, "last_message": "",
        }))
        .unwrap();
        assert_eq!(
            line(inspection(&i, Style::PLAIN)).as_deref(),
            Some("local: as your user, no sandbox")
        );
    }

    /// `by show` and `by inspect` say what held the harness's writes, under
    /// the provider line, once a turn has recorded it.
    #[test]
    fn show_and_inspect_say_what_guarded_the_harness() {
        let guard_line = |text: &str| {
            text.lines()
                .find(|l| l.starts_with("guard "))
                .map(|l| l.split_whitespace().skip(1).collect::<Vec<_>>().join(" "))
        };
        let mut b = info("b", None);
        let shown = details(&b, None, 100, Style::PLAIN, Vec::new());
        assert_eq!(guard_line(&shown), None, "no turn yet: no guard line");
        b.guard = Some(branchyard::Guard::Landlock {
            preset: branchyard::PolicyPreset::EditWorktree,
            abi: 7,
            writable: vec!["/w".into()],
            enforcement: branchyard::GuardEnforcement::Enforced,
        });
        let shown = details(&b, None, 100, Style::PLAIN, Vec::new());
        assert_eq!(
            guard_line(&shown).as_deref(),
            Some(
                "landlock (edit-worktree, ABI 7, enforced): writes only in its worktree, its git \
                 directory, HOME, its temporary directory and /dev"
            )
        );
        let lines: Vec<&str> = shown.lines().collect();
        let at = |key: &str| lines.iter().position(|l| l.starts_with(key));
        assert_eq!(at("guard"), at("provider").map(|p| p + 1), "{shown}");

        let i: branchyard::Inspection = serde_json::from_value(serde_json::json!({
            "name": "kid", "status": {"state": "ready"}, "harness": "pi",
            "profile": "pi-rpc", "parent": null, "children": [],
            "depth": 0, "turns": 1, "candidate": null, "cost_usd": null,
            "subtree_cost_usd": 0.0, "max_usd": null, "remaining_usd": null,
            "envelope": null, "last_message": "", "provider": "local", "isolated": false,
            "guard": {"kind": "none", "reason": "the full preset allows every tool and names \
                      no file scope"},
        }))
        .unwrap();
        assert_eq!(
            guard_line(&inspection(&i, Style::PLAIN)).as_deref(),
            Some("none (advisory): the full preset allows every tool and names no file scope")
        );
    }

    /// The model line names the model a branch was given, or says it runs
    /// its harness's default.
    #[test]
    fn inspect_names_the_model() {
        let mut i: branchyard::Inspection = serde_json::from_value(serde_json::json!({
            "name": "kid", "status": {"state": "ready"}, "harness": "claude-code",
            "profile": "claude-code-stream-json", "parent": "root", "children": [],
            "depth": 1, "turns": 1, "candidate": null, "cost_usd": null,
            "subtree_cost_usd": 0.0, "max_usd": null, "remaining_usd": null,
            "envelope": null, "last_message": "", "model": "haiku",
        }))
        .unwrap();
        let line = |text: String| {
            text.lines()
                .find(|l| l.starts_with("model"))
                .map(|l| l.split_whitespace().skip(1).collect::<Vec<_>>().join(" "))
        };
        assert_eq!(line(inspection(&i, Style::PLAIN)).as_deref(), Some("haiku"));
        i.model = None;
        assert_eq!(
            line(inspection(&i, Style::PLAIN)).as_deref(),
            Some("the harness's default")
        );
    }

    /// `by inspect` shows the branch's own account beside its status, only
    /// once it has made one.
    #[test]
    fn inspect_shows_what_the_branch_reported() {
        let mut i: branchyard::Inspection = serde_json::from_value(serde_json::json!({
            "name": "kid", "status": {"state": "running"}, "harness": "claude-code",
            "profile": "claude-code-stream-json", "parent": "root", "children": [],
            "depth": 1, "turns": 1, "candidate": null, "cost_usd": null,
            "subtree_cost_usd": 0.0, "max_usd": null, "remaining_usd": null,
            "envelope": null, "last_message": "",
        }))
        .unwrap();
        assert!(!inspection(&i, Style::PLAIN)
            .lines()
            .any(|line| line.starts_with("reported")));
        i.reported = Some(branchyard::StatusReport::new(
            branchyard::ReportedState::Blocked,
            "needs the\nAPI key".into(),
            Some("https://example.com/i/1".into()),
            None,
            5,
        ));
        let text = inspection(&i, Style::PLAIN);
        let line = text.lines().find(|l| l.starts_with("reported")).unwrap();
        assert_eq!(
            line.split_whitespace()
                .skip(1)
                .collect::<Vec<_>>()
                .join(" "),
            "blocked: needs the API key (https://example.com/i/1)"
        );
        // The protocol's status is still its own line.
        assert!(text.contains("running"), "{text}");
    }

    #[test]
    fn reserved_branches_line_up_from_the_first_line() {
        let mut r = Renderer::new(PLAIN, true);
        r.reserve(&["a".into(), "longer-name".into()]);
        assert_eq!(r.line("a", "x"), "a           │ x\n");
        let mut color = Renderer::new(Style { color: true }, true);
        color.reserve(&["b".into(), "a".into()]);
        assert!(color.line("a", "x").starts_with("\x1b[35m"));
    }

    #[test]
    fn branches_get_distinct_colors() {
        let mut r = Renderer::new(Style { color: true }, true);
        let a = r.line("a", "x");
        let b = r.line("b", "x");
        assert!(a.starts_with("\x1b[36m"), "{a:?}");
        assert!(b.starts_with("\x1b[35m"), "{b:?}");
        assert_eq!(r.line("a", "x"), a);
    }

    #[test]
    fn tables_align_truncate_and_trim() {
        let columns = [
            Column {
                header: "NAME",
                max: 6,
                right: false,
            },
            Column {
                header: "N",
                max: 5,
                right: true,
            },
            Column {
                header: "NOTE",
                max: 10,
                right: false,
            },
        ];
        let rows = vec![
            vec![Cell::plain("short"), Cell::plain("1"), Cell::plain("")],
            vec![
                Cell::plain("much-too-long"),
                Cell::plain("123"),
                Cell::plain("ok"),
            ],
        ];
        assert_eq!(
            table(&columns, &rows, PLAIN),
            "NAME      N  NOTE\n\
             short     1\n\
             much-…  123  ok\n"
        );
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abcd", 3), "ab…");
    }

    #[test]
    fn colored_tables_pad_by_visible_width() {
        let columns = [
            Column {
                header: "S",
                max: 10,
                right: false,
            },
            Column {
                header: "X",
                max: 10,
                right: false,
            },
        ];
        let rows = vec![vec![Cell::toned("ok", Tone::Green), Cell::plain("y")]];
        let text = table(&columns, &rows, Style { color: true });
        assert_eq!(text.lines().nth(1).unwrap(), "\x1b[32mok\x1b[0m  y");
    }

    #[test]
    fn ls_shows_forks_under_their_parents() {
        let mut root = info("flaky", None);
        root.candidate = Some(CandidateInfo {
            commit: "abc".into(),
            files_changed: 3,
            insertions: 12,
            deletions: 4,
        });
        root.cost_usd = Some(0.42);
        let mut other = info("docs", None);
        other.status = BranchStatus::Failed {
            reason: "harness exited".into(),
        };
        other.created_at = 10_000 - 7_200;
        let fork = info("flaky-alt", Some("flaky"));
        let grandchild = info("flaky-alt-2", Some("flaky-alt"));
        let orphan = info("orphan", Some("removed"));
        let infos = [root, other, grandchild, fork, orphan];
        let order: Vec<(usize, &str)> = tree_order(&infos)
            .into_iter()
            .map(|(d, i)| (d, i.name.as_str()))
            .collect();
        assert_eq!(
            order,
            [
                (0, "flaky"),
                (1, "flaky-alt"),
                (2, "flaky-alt-2"),
                (0, "docs"),
                (0, "orphan")
            ]
        );
        assert_eq!(
            branch_table(&infos, 10_030, PLAIN),
            "BRANCH           HARNESS      STATUS                  CANDIDATE       TURNS   COST  AGE\n\
             flaky            claude-code  ready                   3 files +12 -4      1  $0.42  30s\n\
             └ flaky-alt      claude-code  ready                   -                   1      -  30s\n\
             \x20 └ flaky-alt-2  claude-code  ready                   -                   1      -  30s\n\
             docs             claude-code  failed: harness exited  -                   1      -   2h\n\
             orphan           claude-code  ready                   -                   1      -  30s\n"
        );
    }

    #[test]
    fn status_candidate_cost_and_age_texts() {
        let merged = BranchStatus::Merged {
            target: "main".into(),
            commit: "c".into(),
        };
        assert_eq!(status_text(&merged).0, "merged into main");
        assert_eq!(
            status_text(&BranchStatus::BudgetExceeded {
                limit: "$2.00".into()
            })
            .0,
            "over budget: $2.00"
        );
        assert_eq!(status_text(&BranchStatus::NoChanges).0, "no changes");
        let one = CandidateInfo {
            commit: "c".into(),
            files_changed: 1,
            insertions: 0,
            deletions: 2,
        };
        assert_eq!(candidate_text(Some(&one)), "1 file +0 -2");
        assert_eq!(cost_text(Some(0.004)), "$0.0040");
        assert_eq!(cost_text(Some(12.0)), "$12.00");
        assert_eq!(cost_text(None), "-");
        assert_eq!(
            [5, 42, 600, 7_200, 200_000].map(age_text),
            ["now", "42s", "10m", "2h", "2d"]
        );
    }

    /// The battery's graph scenario: after every child was discarded,
    /// `by graph show` still read `after models (integrated)` as if they
    /// waited. A dependency of a child that no longer waits is history, and
    /// a discarded prerequisite says so.
    #[test]
    fn a_graph_shows_dependencies_that_no_longer_wait_as_history() {
        let node = |name: &str, status: BranchStatus| branchyard::GraphNode {
            name: name.into(),
            status,
            depends_on: Vec::new(),
            bindings: Vec::new(),
            seat: None,
        };
        let discarded = || BranchStatus::Discarded {
            reason: "redo".into(),
        };
        let after = |dependent: &str| branchyard::Dependency {
            dependent: dependent.into(),
            prerequisite: "models".into(),
            after: branchyard::After::Integrated,
        };
        let graph = branchyard::Graph {
            branch: "meta".into(),
            revision: 3,
            children: vec![
                node("models", discarded()),
                node("store", discarded()),
                node("api", BranchStatus::Waiting),
            ],
            dependencies: vec![after("store"), after("api")],
        };
        let text = super::graph(&graph, PLAIN);
        assert!(
            text.contains("was after models (integrated), now discarded"),
            "{text}"
        );
        assert!(
            text.contains("  after models (integrated), now discarded"),
            "{text}"
        );
    }

    #[test]
    fn harness_table_marks_default_and_qualification() {
        let harnesses = [
            HarnessInfo {
                harness: "claude-code".into(),
                profile: "claude-code-stream-json".into(),
                default: true,
                available: true,
                qualification: Some("9/9 on Claude Code 2.1.283".into()),
            },
            HarnessInfo {
                harness: "codex".into(),
                profile: "codex-app-server".into(),
                default: false,
                available: false,
                qualification: None,
            },
        ];
        assert_eq!(
            harness_table(&harnesses, PLAIN),
            "HARNESS      PROFILE                  DEFAULT  ON PATH  LIVE RUN\n\
             claude-code  claude-code-stream-json  *        yes      live 9/9 (2.1.283)\n\
             codex        codex-app-server                  no       no live run\n"
        );
    }

    #[test]
    fn summary_ends_with_next_commands() {
        let mut ready = info("fix it", None);
        ready.candidate = Some(CandidateInfo {
            commit: "0123456789abcdef".into(),
            files_changed: 2,
            insertions: 5,
            deletions: 1,
        });
        ready.cost_usd = Some(0.5);
        ready.turns = 2;
        assert_eq!(
            summary_with_check(&ready, None, PLAIN),
            "branch     fix it (by/fix it)\n\
             status     ready\n\
             candidate  2 files +5 -1 at 0123456789\n\
             cost       $0.50 over 2 turns\n\
             next       by diff 'fix it'\n\
             \x20          by merge 'fix it'\n"
        );
        // A configured check is said, and offered before the merge it gates.
        let check = ["cargo".to_owned(), "test".to_owned()];
        let checked = summary_with_check(&ready, Some(&check), PLAIN);
        assert!(
            checked.contains(
                "check      cargo test (runs at merge; `by check 'fix it'` runs it now)\n"
            ),
            "{checked}"
        );
        assert!(
            checked.contains(
                "next       by diff 'fix it'\n\x20          by check 'fix it'\n\x20          by merge 'fix it'\n"
            ),
            "{checked}"
        );
        let mut failed = info("f", None);
        failed.status = BranchStatus::Failed { reason: "x".into() };
        assert_eq!(next_commands(&failed), ["by log f", "by rm f"]);
        assert_eq!(
            next_commands_checked(&failed, true),
            ["by log f", "by rm f"]
        );
        let mut none = info("n", None);
        none.status = BranchStatus::NoChanges;
        assert_eq!(next_commands(&none), ["by send n \"<prompt>\"", "by rm n"]);
    }

    #[test]
    fn details_include_fork_parent_and_session() {
        let mut fork = info("alt", Some("flaky"));
        fork.session = Some("s-9".into());
        let text = details(&fork, None, 10_000 + 120, PLAIN, Vec::new());
        assert!(text.contains("forked from  flaky\n"), "{text}");
        assert!(text.contains("session      s-9\n"));
        assert!(text.contains("base         0123456789\n"));
        assert!(text.contains("created      2m ago\n"));
        assert!(text.contains("cost         not reported, 1 turn\n"));
    }

    #[test]
    fn timestamps_are_utc() {
        use branchyard_support::time::rfc3339;
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(951_827_696_007), "2000-02-29T12:34:56.007Z");
        assert_eq!(rfc3339(1_790_380_800_000), "2026-09-26T00:00:00.000Z");
    }

    #[test]
    fn log_joins_message_deltas() {
        let at = |at_ms, event| RecordedEvent {
            at_ms,
            activity: Activity::Harness(event),
        };
        let events = [
            at(0, Event::Ready),
            at(1, delta("Looking at ")),
            at(2, delta("the test.\nFound it.\n")),
            at(3, Event::SessionClosed),
            RecordedEvent {
                at_ms: 4,
                activity: Activity::Decision {
                    tool: "Bash".into(),
                    allowed: true,
                    message: None,
                    source: branchyard::DecisionSource::Asked,
                },
            },
        ];
        assert_eq!(
            log_text(&events, PLAIN),
            "1970-01-01T00:00:00.000Z  harness ready\n\
             1970-01-01T00:00:00.001Z  Looking at the test.\n\
             \x20                         Found it.\n\
             1970-01-01T00:00:00.003Z  session closed\n\
             1970-01-01T00:00:00.004Z  allowed Bash\n"
        );
    }
}
