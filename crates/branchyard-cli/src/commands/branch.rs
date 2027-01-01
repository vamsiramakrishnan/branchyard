//! Looking at and finishing branches: `by ls`, `show`, `diff`, `log`, `merge` and `rm`.

use std::sync::mpsc::{self, RecvTimeoutError};

use super::*;
use branchyard::LeftBehind;

/// Explain one recorded branch without re-running its harness or contacting a provider.
pub fn explain(target: &Target, name: &str, as_json: bool) -> Outcome {
    use branchyard::{models::ModelActivity, SandboxEvent, SandboxOrigin};
    use serde_json::json;

    let (info, events) = match target {
        Target::Local => {
            let yard = open()?;
            let branch = yard.branch(name)?;
            (branch.info().clone(), branch.events()?)
        }
        Target::Remote(remote) => (
            remote.repo.branch(name)?,
            remote.repo.events(name, 0)?.events,
        ),
    };
    let mut calls = Vec::new();
    let mut launches = Vec::new();
    for event in &events {
        match &event.activity {
            Activity::Model(activity) => {
                if let ModelActivity::Call(call) = activity.as_ref() {
                    calls.push(json!({
                        "at_ms": event.at_ms, "model": call.model, "backend": call.backend,
                        "decision": call.decision, "status": call.status, "cost_usd": call.cost_usd,
                        "control_plane": call.control_plane, "retry_after": call.retry_after,
                        "failed_over": call.failed_over,
                    }));
                }
            }
            Activity::Sandbox(event) => {
                if let SandboxEvent::Started {
                    provider,
                    sandbox,
                    origin,
                    ..
                } = event.as_ref()
                {
                    let lease = match origin {
                        SandboxOrigin::Fresh {
                            reason: Some(reason),
                        } => reason
                            .strip_prefix("SandboxPlex lease=")
                            .and_then(|s| s.split_once(" generation="))
                            .and_then(|(id, generation)| {
                                Some(json!({"id":id,"generation": generation.parse::<u64>().ok()?}))
                            }),
                        _ => None,
                    };
                    launches.push(json!({"provider":provider,"sandbox":sandbox,"lease":lease}));
                }
            }
            _ => {}
        }
    }
    let usage = crate::models_cmd::summary(&events);
    let network = egress_summary(&events);
    let state = status_state_name(&info.status);
    let refusal = calls
        .iter()
        .rev()
        .find(|call| call["decision"] == "refused");
    let next = match &info.status {
        BranchStatus::Ready => format!("Review the candidate with `by diff {name}`"),
        BranchStatus::Failed { .. } | BranchStatus::Blocked { .. } | BranchStatus::Interrupted => {
            format!("Inspect the failure with `by log {name}`")
        }
        BranchStatus::BudgetExceeded { .. } => {
            format!("Check remaining budget with `by show {name}`")
        }
        _ => format!("Inspect branch details with `by show {name}`"),
    };
    if as_json {
        return print(&json::text(&json!({
            "branch": info.name, "state": state, "parent":info.parent, "children": info.children,
            "harness":info.harness, "turns":info.turns,"provider":info.provider, "candidate":info.candidate,
            "reported_cost_usd":info.cost_usd, "usage_gaps":info.usage_gaps, "launches":launches,
            "network":network.map(|v| v.0), "models":usage.map(|v| v.0), "calls":calls, "next":next,
        })));
    }
    let mut lines = vec![
        format!("{}  {state}", info.name),
        format!(
            "Execution  {} on {} · {} turns · {} children",
            info.harness,
            info.provider,
            info.turns,
            info.children.len()
        ),
    ];
    if let Some(parent) = info.parent {
        lines.push(format!("Parent     {parent}"));
    }
    for launch in &launches {
        if let Some(id) = launch["lease"]["id"].as_str() {
            lines.push(format!("Compute    aiplex sandboxes get {id}"));
        }
    }
    if let Some((_, text)) = network {
        lines.push(format!("Network    {text}"));
    }
    if let Some((_, text)) = usage {
        lines.push(format!("Models     {text}"));
    }
    let cost = info
        .cost_usd
        .map_or_else(|| "unknown".to_owned(), |usd| format!("USD {usd:.6}"));
    lines.push(format!(
        "Reported   {cost} · {} usage gaps",
        info.usage_gaps
    ));
    if let Some(c) = info.candidate {
        lines.push(format!(
            "Candidate  {} · {} files",
            c.commit, c.files_changed
        ));
    }
    if let Some(call) = refusal {
        lines.push(format!(
            "Refusal    {}",
            call["control_plane"]["error_code"]
                .as_str()
                .unwrap_or("see branch log")
        ));
    }
    if let Some(id) = refusal
        .or_else(|| calls.last())
        .and_then(|v| v["control_plane"]["request_id"].as_str())
    {
        lines.push(format!("Ledger     aiplex usage records --request-id {id}"));
    }
    lines.push(format!("Next       {next}\n"));
    print(&lines.join("\n"))
}

pub fn ls(env: &Env, target: &Target, as_json: bool, active: bool, statuses: &[String]) -> Outcome {
    let parsed_statuses = parse_status_filters(statuses)?;
    let mut infos = match target {
        Target::Local => open()?.branches()?,
        Target::Remote(remote) => remote.repo.branches()?,
    };
    if active {
        infos.retain(is_active_branch);
    }
    if !parsed_statuses.is_empty() {
        infos.retain(|info| {
            let state = status_state_name(&info.status);
            parsed_statuses.iter().any(|wanted| wanted == state)
        });
    }
    if as_json {
        let list = infos.iter().map(json::branch).collect();
        return print(&json::text(&serde_json::Value::Array(list)));
    }
    // Recorded maps and their progress follow the branches (docs/map.md).
    let maps = crate::map_cmd::ls_section(target, env.style()).unwrap_or_default();
    // A server's queued work has no branch yet: say so, or ten runs read
    // as eight.
    let queued = match target {
        Target::Local => String::new(),
        Target::Remote(remote) => remote::queued_line(remote, &infos),
    };
    if infos.is_empty() {
        let msg = if active || !parsed_statuses.is_empty() {
            format!("no matching branches\n{queued}{maps}")
        } else {
            format!("no branches; start one with: by run \"<prompt>\"\n{queued}{maps}")
        };
        return print(&msg);
    }
    print(&format!(
        "{}{queued}{maps}",
        render::branch_table(
            &infos,
            branchyard_support::time::now_ms() / 1000,
            env.style()
        )
    ))
}

const VALID_STATUS_FILTERS: &[&str] = &[
    "running",
    "waiting",
    "waiting_on_children",
    "awaiting_plan_approval",
    "ready",
    "no_changes",
    "merged",
    "failed",
    "budget_exceeded",
    "blocked",
    "interrupted",
    "discarded",
];

fn parse_status_filters(raw: &[String]) -> Result<Vec<String>, Failure> {
    let mut out = Vec::new();
    for entry in raw {
        for part in entry.split(',') {
            let normalized = part.trim().to_ascii_lowercase().replace('-', "_");
            if normalized.is_empty() {
                continue;
            }
            if !VALID_STATUS_FILTERS.contains(&normalized.as_str()) {
                return Err(Report::usage(format!(
                    "unknown status {part:?}; expected one of: {}",
                    VALID_STATUS_FILTERS.join(", ")
                ))
                .next("by ls --help")
                .into());
            }
            out.push(normalized);
        }
    }
    Ok(out)
}

fn is_active_branch(info: &branchyard::BranchInfo) -> bool {
    matches!(
        info.status,
        branchyard::BranchStatus::Running
            | branchyard::BranchStatus::Waiting
            | branchyard::BranchStatus::WaitingOnChildren
            | branchyard::BranchStatus::AwaitingPlanApproval
    )
}

fn status_state_name(status: &branchyard::BranchStatus) -> &'static str {
    match status {
        branchyard::BranchStatus::Running => "running",
        branchyard::BranchStatus::Waiting => "waiting",
        branchyard::BranchStatus::WaitingOnChildren => "waiting_on_children",
        branchyard::BranchStatus::AwaitingPlanApproval => "awaiting_plan_approval",
        branchyard::BranchStatus::Ready => "ready",
        branchyard::BranchStatus::NoChanges => "no_changes",
        branchyard::BranchStatus::Merged { .. } => "merged",
        branchyard::BranchStatus::Failed { .. } => "failed",
        branchyard::BranchStatus::BudgetExceeded { .. } => "budget_exceeded",
        branchyard::BranchStatus::Blocked { .. } => "blocked",
        branchyard::BranchStatus::Interrupted => "interrupted",
        branchyard::BranchStatus::Discarded { .. } => "discarded",
    }
}

/// `by show`, with the merge-readiness line `by pr` and `by pr --watch`
/// recorded; `refresh` asks GitHub first (local mode).
/// `by show` of a branch a queued operation will create.
pub(crate) fn show_queued(
    branch: &str,
    op: &branchyard_client::api::Operation,
    as_json: bool,
) -> Outcome {
    if as_json {
        let value = serde_json::json!({ "branch": branch, "operation": op });
        return print(&json::text(&value));
    }
    let word = |value: serde_json::Value| value.as_str().unwrap_or_default().to_owned();
    let mut text = format!(
        "branch    {branch} (not created yet)\noperation {} ({}, {})\n",
        op.id,
        word(serde_json::to_value(op.kind).unwrap_or_default()),
        word(serde_json::to_value(op.state).unwrap_or_default()),
    );
    if !op.requires.is_empty() {
        text.push_str(&format!("requires  {}\n", op.requires.join(", ")));
    }
    if let Some(waiting) = &op.waiting {
        text.push_str(&format!("waiting   {waiting}\n"));
    }
    print(&text)
}

pub fn show(env: &Env, target: &Target, branch: &str, as_json: bool, refresh: bool) -> Outcome {
    let mut listening = None;
    let (info, events) = match target {
        Target::Local => {
            let yard = open()?;
            if refresh {
                crate::pr::refresh(&yard, branch)?;
            }
            let branch = match yard.branch(branch) {
                Ok(branch) => branch,
                // A map's name shows the map (docs/map.md).
                Err(error @ branchyard::Error::UnknownBranch(_)) => {
                    return match crate::map_cmd::show_if_map(env, target, branch, as_json) {
                        Some(shown) => shown,
                        None => Err(error.into()),
                    }
                }
                Err(error) => return Err(error.into()),
            };
            listening = Some(
                crate::ports::of_yard(&yard)
                    .remove(&branch.info().name)
                    .unwrap_or_default(),
            );
            (branch.info().clone(), branch.events()?)
        }
        Target::Remote(_) if refresh => {
            return Err(Failure::Sdk(branchyard::Error::Unsupported(
                "by show --refresh asks GitHub about a pull request by pr opened from this \
                 repository; it works in local mode only"
                    .into(),
            )))
        }
        Target::Remote(remote) => match remote.repo.branch(branch) {
            Ok(info) => (info, remote.repo.events(branch, 0)?.events),
            // Not created yet: an operation that will create it may be
            // queued, and say why no worker has claimed it.
            Err(error) if error.code() == Some("unknown_branch") => {
                match remote.repo.operations(Some(branch))?.into_iter().next() {
                    Some(op) => return show_queued(branch, &op, as_json),
                    None => {
                        return match crate::map_cmd::show_if_map(env, target, branch, as_json) {
                            Some(shown) => shown,
                            None => Err(error.into()),
                        }
                    }
                }
            }
            Err(error) => return Err(error.into()),
        },
    };
    let checkpoints = crate::attempts::checkpoints(target, &info)?;
    // What it may still spend, and what its tree has spent (docs/delegation.md
    // "Budgets"); a server that cannot inspect it, or a branch that cannot be
    // inspected, shows neither.
    let budget = match target {
        Target::Local => open().ok().and_then(|yard| {
            yard.branch(&info.name)
                .ok()?
                .delegate(TaskOptions::default())
                .ok()?
                .inspect(&info.name)
                .ok()
        }),
        Target::Remote(remote) => remote::inspect(remote, &info.name).ok(),
    };
    let (readiness, line) = crate::pr::show_readiness(&info, &events, env.style());
    // The stack it is in (`by run --base BRANCH`), in local mode.
    let stack = match target {
        Target::Local => open()
            .ok()
            .and_then(|yard| crate::stack::show(&yard, &info, &crate::pr::state(&info, &events))),
        Target::Remote(_) => None,
    };
    // The task it is an attempt of (docs/task-repos.md); a server too old
    // to say has none.
    let task = match target {
        Target::Local => open()
            .ok()
            .and_then(|yard| branchyard::tasks::view(&yard, &info.name).ok()),
        Target::Remote(remote) => remote.repo.task(&info.name).ok(),
    }
    .filter(|view| view.attempts.iter().any(|a| a.name == info.name))
    .map(|view| crate::task_cmd::show_line(&view, &info.name));
    if as_json {
        let mut value = json::branch(&info);
        if let Some((_, task)) = &task {
            value["task"] = task.clone();
        }
        value["checkpoints"] = serde_json::to_value(&checkpoints).unwrap_or_default();
        if let Some(i) = &budget {
            value["subtree_cost_usd"] = serde_json::json!(i.subtree_cost_usd);
            value["max_usd"] = serde_json::json!(i.max_usd);
            value["remaining_usd"] = serde_json::json!(i.remaining_usd);
            if let (Some(left), Some(by)) = (i.tree_remaining_usd, &i.tree_capped_by) {
                value["tree_remaining_usd"] = serde_json::json!(left);
                value["tree_capped_by"] = serde_json::json!(by);
            }
            if !i.owns.is_empty() {
                value["owns"] = serde_json::json!(i.owns);
            }
            if !i.depends_on.is_empty() {
                value["depends_on"] = serde_json::to_value(&i.depends_on).unwrap_or_default();
            }
            if i.land {
                value["land"] = serde_json::json!(true);
            }
            if let Some(review) = &i.review {
                value["review"] = serde_json::to_value(review).unwrap_or_default();
            }
            if let Some(contract) = &i.result_contract {
                value["result_contract"] = serde_json::to_value(contract).unwrap_or_default();
            }
            if let Some(result) = &i.result {
                value["result"] = result.clone();
            }
        }
        value["merge_readiness"] = readiness;
        if let Some((stack, _)) = &stack {
            value["stack"] = stack.clone();
        }
        // Only when something listens, so local and remote `show --json`
        // agree for a branch with no servers.
        if let Some(listening) = listening.as_ref().filter(|l| !l.is_empty()) {
            value["listening"] = serde_json::to_value(listening).unwrap_or_default();
        }
        // Its plan and goal, when it has them (docs/plans-and-goals.md).
        crate::plan_cmd::show_json(&info.name, &events, &mut value);
        // How its last turn's network policy was applied (docs/egress.md).
        if let Some((summary, _)) = egress_summary(&events) {
            value["egress"] = summary;
        }
        // Its own account of what it is doing, beside the protocol's status
        // (docs/delegation.md#self-reported-status).
        if let Some((summary, _)) = reported_summary(&events, branchyard_support::time::now_ms()) {
            value["reported"] = summary;
        }
        // Its calls through the model gateway (docs/model-gateway.md).
        if let Some((summary, _)) = crate::models_cmd::summary(&events) {
            value["models"] = summary;
        }
        // Its effects and waiting approvals (docs/effects.md).
        if let Some((summary, _)) = crate::effects_cmd::summary(&events) {
            value["effects"] = summary;
        }
        return print(&json::text(&value));
    }
    let mut extra: Vec<(&str, String)> = line
        .map(|line| ("merge readiness", line))
        .into_iter()
        .collect();
    if let Some((_, text)) = stack {
        extra.push(("stack", text));
    }
    if let Some((text, _)) = task {
        extra.push(("task", text));
    }
    if let Some((_, text)) = egress_summary(&events) {
        extra.push(("egress", text));
    }
    if let Some((_, text)) = reported_summary(&events, branchyard_support::time::now_ms()) {
        extra.push(("reported", text));
    }
    if let Some((_, text)) = crate::models_cmd::summary(&events) {
        extra.push(("models", text));
    }
    if let Some((_, text)) = crate::effects_cmd::summary(&events) {
        extra.push(("effects", text));
    }
    if let Some(text) = survived_line(&branchyard::survived_failures(&events), &info.name) {
        extra.push(("survived", text));
    }
    if let Some(listening) = listening.filter(|l| !l.is_empty()) {
        extra.push(("listening", crate::ports::lines(&listening).join("; ")));
    }
    extra.extend(crate::plan_cmd::show_lines(&info.name, &events));
    let mut text = render::details(
        &info,
        budget.as_ref(),
        branchyard_support::time::now_ms() / 1000,
        env.style(),
        extra,
    );
    text.push_str(&crate::attempts::checkpoint_lines(
        &checkpoints,
        env.style(),
    ));
    print(&text)
}

/// The one line `by show` gives steps a branch's engine survived (a sandbox
/// that would not tear down, a lease that would not release): how many, the
/// first, and where the rest are. `None` when there are none. The same
/// failures were printed as `by: warning: ...` when they happened.
pub(crate) fn survived_line(failures: &[&str], branch: &str) -> Option<String> {
    let first = failures.first()?;
    let count = match failures.len() {
        1 => "1 step failed".to_owned(),
        n => format!("{n} steps failed"),
    };
    Some(format!(
        "{count} and the run carried on, the first: {first}. See: by log {branch}"
    ))
}

/// The branch's latest self-reported status, as JSON and as one line for
/// `by show`: `blocked: waiting on the API key (https://...), 3m ago`, or
/// `blocked: waiting on the API key (stale, 14m old)` once it is stale
/// (`docs/delegation.md#self-reported-status`). `None` when it never
/// reported one. A claim of the harness's, shown beside the status the
/// protocol gives.
pub(crate) fn reported_summary(
    events: &[branchyard::RecordedEvent],
    now_ms: u64,
) -> Option<(serde_json::Value, String)> {
    let report = branchyard::reported::latest(events, now_ms)?;
    let age = render::age_text(now_ms.saturating_sub(report.at_ms) / 1000);
    let mut text = render::reported_text(&report);
    text.push_str(&match (report.stale, age.as_str()) {
        (true, "now") => " (stale, just now)".to_owned(),
        (true, age) => format!(" (stale, {age} old)"),
        (false, "now") => ", just now".to_owned(),
        (false, age) => format!(", {age} ago"),
    });
    Some((serde_json::to_value(&report).ok()?, text))
}

/// How the branch's last turn with a network policy applied it, and what
/// its proxy decided in that turn: as JSON and as one line. `None` when no
/// turn had one.
pub(crate) fn egress_summary(
    events: &[branchyard::RecordedEvent],
) -> Option<(serde_json::Value, String)> {
    use branchyard::EgressActivity;
    let at = events.iter().rposition(|e| {
        matches!(&e.activity, Activity::Egress(egress)
            if matches!(egress.as_ref(), EgressActivity::Applied { .. }))
    })?;
    let Activity::Egress(applied) = &events[at].activity else {
        return None;
    };
    let EgressActivity::Applied {
        policy,
        allow,
        enforcement,
        reason,
        ..
    } = applied.as_ref()
    else {
        return None;
    };
    let (mut allowed, mut denied) = (0, 0);
    for event in &events[at + 1..] {
        if let Activity::Egress(egress) = &event.activity {
            if let EgressActivity::Decision { allowed: yes, .. } = egress.as_ref() {
                match yes {
                    true => allowed += 1,
                    false => denied += 1,
                }
            }
        }
    }
    let mut text = format!(
        "{} ({policy}); {allowed} allowed, {denied} denied",
        enforcement.as_str()
    );
    if let Some(reason) = reason {
        text.push_str(&format!("; not enforced: {reason}"));
    }
    let value = serde_json::json!({
        "policy": policy,
        "allow": allow,
        "enforcement": enforcement,
        "reason": reason,
        "allowed": allowed,
        "denied": denied,
    });
    Some((value, text))
}

pub fn diff(env: &Env, target: &Target, branch: &str, stat: bool, as_json: bool) -> Outcome {
    let (info, diff) = match target {
        Target::Local => {
            let b = open()?.branch(branch)?;
            let info = b.info().clone();
            let diff = b.diff()?;
            (info, diff)
        }
        Target::Remote(remote) => {
            let info = remote.repo.branch(branch)?;
            let diff = remote.repo.diff(branch)?;
            (info, diff)
        }
    };
    let files = parse_diff_files(&diff);
    if as_json {
        let doc = serde_json::json!({
            "branch": info.name,
            "base": info.base,
            "commit": info.candidate.as_ref().map(|c| c.commit.as_str()),
            "files": files,
            "diff": if stat { serde_json::Value::Null } else { serde_json::Value::String(diff) },
        });
        return print(&json::text(&doc));
    }
    if stat {
        return print(&render_diff_stat(&files));
    }
    if !env.stdout_tty || diff.is_empty() {
        return print(&diff);
    }
    let text = if env.color { color_diff(&diff) } else { diff };
    page(&text)
}

#[derive(serde::Serialize)]
struct DiffFileStat {
    path: String,
    added: u64,
    removed: u64,
}

fn parse_diff_files(diff: &str) -> Vec<DiffFileStat> {
    let mut files: Vec<DiffFileStat> = Vec::new();
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let path = rest
                .rsplit_once(" b/")
                .map_or_else(|| rest.to_owned(), |(_, p)| p.to_owned());
            files.push(DiffFileStat {
                path,
                added: 0,
                removed: 0,
            });
            continue;
        }
        if let Some(current) = files.last_mut() {
            if let Some(plus) = line.strip_prefix("+++ b/") {
                current.path = plus.to_owned();
            } else if line.starts_with('+') && !line.starts_with("+++") {
                current.added += 1;
            } else if line.starts_with('-') && !line.starts_with("---") {
                current.removed += 1;
            }
        }
    }
    files
}

fn render_diff_stat(files: &[DiffFileStat]) -> String {
    if files.is_empty() {
        return "no changes\n".into();
    }
    let width = files.iter().map(|f| f.path.len()).max().unwrap_or(0);
    let mut out = String::new();
    let (mut total_added, mut total_removed) = (0u64, 0u64);
    for file in files {
        total_added += file.added;
        total_removed += file.removed;
        out.push_str(&format!(
            " {:<width$} | +{} -{}\n",
            file.path, file.added, file.removed
        ));
    }
    let count = files.len();
    out.push_str(&format!(
        " {count} file{} changed, {total_added} insertions(+), {total_removed} deletions(-)\n",
        if count == 1 { "" } else { "s" }
    ));
    out
}

/// Color a unified diff the way `git diff` does.
pub(crate) fn color_diff(diff: &str) -> String {
    let style = Style { color: true };
    diff.lines()
        .map(|line| {
            let tone = if line.starts_with("+++") || line.starts_with("---") {
                Some(Tone::Bold)
            } else if line.starts_with('+') {
                Some(Tone::Green)
            } else if line.starts_with('-') {
                Some(Tone::Red)
            } else if line.starts_with("@@") {
                Some(Tone::Cyan)
            } else if line.starts_with("diff ") {
                Some(Tone::Bold)
            } else {
                None
            };
            let line = match tone {
                Some(tone) => style.paint(tone, line),
                None => line.to_owned(),
            };
            line + "\n"
        })
        .collect()
}

/// Show `text` through `$PAGER` (default `less`), or print it if the pager
/// cannot start. Quitting the pager early is not an error.
pub(crate) fn page(text: &str) -> Outcome {
    let pager = std::env::var("PAGER")
        .ok()
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| "less".into());
    let argv = args::split_words(&pager).map_err(|e| {
        Report::new("config", format!("PAGER is not a command line: {e}"))
            .next("fix PAGER, or unset it to use less")
    })?;
    let Some((program, rest)) = argv.split_first() else {
        return print(text);
    };
    let mut command = Command::new(program);
    command.args(rest).stdin(Stdio::piped());
    if std::env::var_os("LESS").is_none() {
        // Quit if one screen, pass color through, keep the screen.
        command.env("LESS", "FRX");
    }
    let Ok(mut child) = command.spawn() else {
        return print(text);
    };
    if let Some(mut stdin) = child.stdin.take() {
        match stdin.write_all(text.as_bytes()) {
            Err(error) if error.kind() != io::ErrorKind::BrokenPipe => return Err(error.into()),
            _ => {}
        }
    }
    child.wait()?;
    Ok(())
}

pub fn log(env: &Env, target: &Target, branch: &str, as_json: bool, follow: bool) -> Outcome {
    if follow {
        return log_follow(env, target, branch, as_json);
    }
    let events = match target {
        Target::Local => {
            let yard = open()?;
            // The gateway's newest calls, if it has written any.
            best_effort(
                "ingest the connector audit log",
                yard.ingest_connector_audit(),
            );
            yard.branch(branch)?.events()?
        }
        Target::Remote(remote) => remote.repo.events(branch, 0)?.events,
    };
    if as_json {
        let list = events.iter().map(json::recorded).collect();
        return print(&json::text(&serde_json::Value::Array(list)));
    }
    print(&render::log_text(&events, env.style()))
}

/// How long `by log --follow` waits for an event before it prints message
/// text it held back (and, locally, before it looks again).
pub(crate) const FOLLOW_POLL: Duration = Duration::from_millis(500);

/// `by log --follow`: print what is recorded, then each new event as it is
/// recorded, until interrupted. Locally it waits on the store; remotely it
/// reads the repository's event stream ([`remote::follow_log`]) and rides
/// out a server restart.
pub(crate) fn log_follow(env: &Env, target: &Target, branch: &str, as_json: bool) -> Outcome {
    let mut out = Following::new(env, as_json);
    if let Target::Remote(remote) = target {
        return remote::follow_log(remote, branch, &mut out);
    }
    let yard = open()?;
    let local = yard.branch(branch)?;
    let mut cursor = 0u64;
    loop {
        // The gateway's newest calls, as connector_call events.
        branchyard_support::best_effort_once(
            "ingest the connector audit log",
            yard.ingest_connector_audit(),
        );
        let page = local.wait_for_events(cursor, 500, FOLLOW_POLL)?;
        cursor = page.next_cursor;
        out.take(page.events)?;
    }
}

/// What `by log --follow` prints, as events arrive. Message text still
/// streaming is held back until the events pause, so a reply is not cut
/// into many stamped pieces.
pub struct Following<'a> {
    env: &'a Env,
    as_json: bool,
    held: Vec<RecordedEvent>,
}

impl<'a> Following<'a> {
    pub(crate) fn new(env: &'a Env, as_json: bool) -> Self {
        Following {
            env,
            as_json,
            held: Vec::new(),
        }
    }

    /// Print what `events` complete; none means the events paused.
    pub fn take(&mut self, events: Vec<RecordedEvent>) -> Outcome {
        let quiet = events.is_empty();
        self.held.extend(events);
        // Everything up to the last event that is not message text is
        // complete; trailing text waits for more unless the events paused.
        let split = match quiet {
            true => self.held.len(),
            false => self
                .held
                .iter()
                .rposition(|e| !matches!(e.activity, Activity::Harness(Event::MessageDelta { .. })))
                .map_or(0, |i| i + 1),
        };
        let ready: Vec<RecordedEvent> = self.held.drain(..split).collect();
        if ready.is_empty() {
            return Ok(());
        }
        let text = match self.as_json {
            true => ready
                .iter()
                .map(|event| format!("{}\n", json::recorded(event)))
                .collect(),
            false => render::log_text(&ready, self.env.style()),
        };
        print(&text)
    }
}

/// Merge `branch`, which `by compare --pick` or `by judge --pick` judged at
/// `commit`, unless it holds something else by now. With `quietly`, for a
/// command whose stdout is JSON, it prints nothing but, remotely, the server's
/// line.
pub fn merge_judged(
    target: &Target,
    branch: &str,
    commit: &str,
    into: Option<&str>,
    quietly: bool,
) -> Outcome {
    let failed = |error| Failure::from(crate::errors::sdk(&error, Some(branch)));
    if let Target::Remote(remote) = target {
        // A server merges what the branch holds when it gets to it.
        let now = remote.repo.branch(branch)?.candidate;
        if let Some(now) = now.filter(|now| now.commit != commit) {
            return Err(failed(branchyard::Error::StaleCandidate {
                branch: branch.to_owned(),
                expected: commit.to_owned(),
                actual: now.commit,
            }));
        }
        return match quietly {
            true => remote::merge(remote, branch, into).map(drop),
            false => merge_as(target, branch, into, false, false),
        };
    }
    let yard = open()?;
    let target = match into {
        Some(target) => target.to_owned(),
        None => yard.current_branch()?.ok_or_else(detached_head)?,
    };
    let merged = yard.merge_at(branch, commit, &target).map_err(failed)?;
    let left_out = LeftOut::of(&yard, branch);
    if !quietly {
        print_merged(
            &merged.branch,
            &merged.target,
            &merged.previous,
            &merged.commit,
            left_out.is_nothing(),
        )?;
    }
    left_out.say(&target, &merge_again(branch, into, false), true);
    Ok(())
}

/// What merging a branch left out: commits that reached it once the merge had
/// begun, and what only its worktree has.
#[derive(Default)]
pub(crate) struct LeftOut {
    branch: String,
    worktree: PathBuf,
    /// Whether there are such commits: the branch is `ready` again for them.
    commits: bool,
    /// What only the worktree has; `None` when nobody could look.
    behind: Option<LeftBehind>,
}

impl LeftOut {
    /// What it is for `branch`, just merged. A look that fails says so, and
    /// no more: the merge is done.
    pub(crate) fn of(yard: &Yard, branch: &str) -> LeftOut {
        let look = "look for what the merge left out";
        let mut left_out = LeftOut {
            branch: branch.to_owned(),
            ..LeftOut::default()
        };
        if let Some(branch) = best_effort(look, yard.branch(branch)) {
            let info = branch.info();
            left_out.worktree.clone_from(&info.worktree);
            left_out.commits = info.status == BranchStatus::Ready;
            let behind = saying_it_is_merged(&info.name, || branch.left_behind());
            left_out.behind = best_effort(look, behind);
        }
        left_out
    }

    /// Whether the merge took all there is, as far as anyone can tell.
    fn is_nothing(&self) -> bool {
        !self.commits && self.behind.as_ref().is_some_and(LeftBehind::is_empty)
    }

    /// Say what `target` lacks for it, and how it gets there: `again` is the
    /// command that merges the branch once more. Without `git`, whoever reads
    /// it has files and no repository of their own, as with a folder that they
    /// gave a task.
    pub(crate) fn say(&self, target: &str, again: &str, git: bool) {
        let branch = &self.branch;
        if self.commits {
            eprintln!(
                "by: {branch} got commits while it was merged, so {target} lacks them: \
                 run `{again}` again"
            );
        }
        let Some(behind) = &self.behind else {
            return;
        };
        let worktree = self.worktree.display();
        let copy = format!("copy them from {worktree}");
        if let Some(named) = some_of(&behind.uncommitted) {
            let is_submodule = |path: &String| {
                !path.ends_with('/') && self.worktree.join(path).join(".git").exists()
            };
            let first = match behind.uncommitted.iter().any(is_submodule) {
                true => ", first inside each submodule and then there,",
                false => ",",
            };
            let how = match git {
                true => format!("commit them in {worktree}{first} then run `{again}` again"),
                false => copy.clone(),
            };
            eprintln!(
                "by: {branch}'s worktree has changes that nobody committed, so {target} lacks \
                 them: {named}\n\
                 by: {how}"
            );
        }
        if let Some(named) = some_of(&behind.submodules) {
            eprintln!(
                "by: {branch}'s worktree has submodules with commits that nobody pushed, so \
                 {target} lacks them: {named}\n\
                 by: in each, under {worktree}, `git log --all --reflog --not --remotes` shows \
                 them, and `git push origin COMMIT:refs/heads/NAME` pushes one"
            );
        }
        if let Some(named) = some_of(&behind.not_checked_out) {
            eprintln!(
                "by: {branch} has submodules that are not checked out now, with commits that \
                 nobody pushed, so {target} lacks them; git keeps them in {named}\n\
                 by: for each such FOLDER, `git -C FOLDER --work-tree=. log --all --reflog --not \
                 --remotes` shows them, and `git -C FOLDER --work-tree=. push origin \
                 COMMIT:refs/heads/NAME` pushes one"
            );
        }
        if let Some(named) = some_of(&behind.repositories) {
            let ask = format!("commit the files in {named} here, not as a git repository");
            let (name, ask) = (shell_quote(branch), shell_quote(&ask));
            let or = match git {
                true => format!(", or run `by send {name} {ask}` and then `{again}` again"),
                false => String::new(),
            };
            eprintln!(
                "by: {branch}'s worktree has files inside other git repositories, so {target} \
                 lacks them: {named}\n\
                 by: {copy}{or}"
            );
        }
    }

    /// Say that the branch stays for it, though it was to be removed.
    fn say_kept(&self) {
        let branch = &self.branch;
        let with = match &self.behind {
            Some(behind) if behind.is_empty() => return eprintln!("by: kept {branch}"),
            Some(_) => "all of that",
            None => "what it may have that nobody committed",
        };
        let name = shell_quote(branch);
        eprintln!("by: kept {branch}; `by rm {name}` deletes it with {with}");
    }
}

/// Do `look`, and say after a few seconds that `branch` is merged: an agent can
/// have left a file there that git waits on.
fn saying_it_is_merged<T>(branch: &str, look: impl FnOnce() -> T) -> T {
    const A_WHILE: Duration = Duration::from_secs(3);
    let (looking, ended) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            if ended.recv_timeout(A_WHILE) == Err(RecvTimeoutError::Timeout) {
                eprintln!(
                    "by: {branch} is merged; looking for what that left out takes a while \
                     (Ctrl-C ends it, and the merge stands)"
                );
            }
        });
        let found = look();
        drop(looking);
        found
    })
}

/// The first few of `paths`, and how many more there are; `None` for none.
fn some_of(paths: &[String]) -> Option<String> {
    const NAMED: usize = 5;
    let (named, more) = paths.split_at(paths.len().min(NAMED));
    let named: Vec<String> = named.iter().map(|path| legible(path)).collect();
    let named = (!named.is_empty()).then(|| named.join(", "))?;
    Some(match more.len() {
        0 => named,
        more => format!("{named} and {more} more"),
    })
}

/// `path`, quoted as in a program if it has a character that a terminal acts on
/// or does not show. An agent chose the name, and can have put a command for
/// the terminal or another line in it.
fn legible(path: &str) -> String {
    let parts = path.split(['\'', '"', '\\']);
    match parts
        .into_iter()
        .all(|part| part.escape_debug().eq(part.chars()))
    {
        true => path.to_owned(),
        false => format!("{path:?}"),
    }
}

/// The command that merges `branch` again as this one did.
fn merge_again(branch: &str, into: Option<&str>, remove: bool) -> String {
    let mut again = format!("by merge {}", shell_quote(branch));
    if let Some(into) = into {
        again.push_str(&format!(" --into {}", shell_quote(into)));
    }
    if remove {
        again.push_str(" --rm");
    }
    again
}

/// `by merge`, and with `json` the branch, what it merged into, the merge
/// commit, the check's result (`null` for a branch with no check) and what
/// the merge left out (`null` when nobody could look) as one object. With
/// `remove`, a branch that the merge may have left something of is kept. A
/// server removes as asked, and does not look.
pub fn merge_as(
    target: &Target,
    branch: &str,
    into: Option<&str>,
    remove: bool,
    json: bool,
) -> Outcome {
    let (merged, check, left_out) = match target {
        Target::Remote(remote) => {
            let check = remote::inspect(remote, branch).ok().and_then(|i| i.check);
            match remote::merge(remote, branch, into) {
                Ok(merged) => (merged, check, None),
                Err(Failure::Remote(error)) => {
                    return emit_report(json, crate::errors::remote(&error, Some(branch)))
                }
                Err(other) => return Err(other),
            }
        }
        Target::Local => {
            let yard = open()?;
            let into = match into {
                Some(target) => target.to_owned(),
                None => yard.current_branch()?.ok_or_else(detached_head)?,
            };
            let check = check_of(&yard, branch);
            match yard.merge(branch, &into) {
                Ok(merged) => (merged, check, Some(LeftOut::of(&yard, branch))),
                Err(error) => return fail_in(json, &error, Some(branch)),
            }
        }
    };
    let whole = left_out.as_ref().is_none_or(LeftOut::is_nothing);
    let asked = remove;
    let remove = asked && whole;
    let say_left_out = || {
        if let Some(left_out) = &left_out {
            left_out.say(&merged.target, &merge_again(branch, into, asked), true);
            if asked && !whole {
                left_out.say_kept();
            }
        }
    };
    if json {
        say_left_out();
        if remove {
            remove_branch(target, branch, false)?;
        }
        let mut value = serde_json::to_value(&merged).unwrap_or_default();
        value["check"] = match check {
            Some(command) => serde_json::json!({ "command": command, "result": "passed" }),
            None => serde_json::Value::Null,
        };
        value["late_commits"] = serde_json::json!(left_out.as_ref().map(|left| left.commits));
        value["left_behind"] = serde_json::json!(left_out.and_then(|left| left.behind));
        value["removed"] = serde_json::json!(remove);
        return print(&json::text(&value));
    }
    print_merged(
        &merged.branch,
        &merged.target,
        &merged.previous,
        &merged.commit,
        !asked && whole,
    )?;
    say_left_out();
    if remove {
        remove_branch(target, branch, false)?;
        print(&format!("removed {branch}\n"))?;
    }
    Ok(())
}

/// The check a branch's merge must pass, when it has one.
pub(crate) fn check_of(yard: &Yard, branch: &str) -> Option<Vec<String>> {
    yard.branch(branch)
        .ok()?
        .delegate(TaskOptions::default())
        .ok()?
        .inspect(branch)
        .ok()?
        .check
}

/// `merged X into BASE (a..b)`; `free_name` adds that `by rm X` frees the
/// name, which a merged branch keeps until it is removed.
pub fn print_merged(
    branch: &str,
    target: &str,
    previous: &str,
    commit: &str,
    free_name: bool,
) -> Outcome {
    let short = |commit: &str| commit.get(..10).unwrap_or(commit).to_owned();
    let freed = match free_name {
        true => format!("; `by rm {}` frees the name", shell_quote(branch)),
        false => String::new(),
    };
    print(&format!(
        "merged {branch} into {target} ({}..{}){freed}\n",
        short(previous),
        short(commit)
    ))
}

/// `by rm`, and with `json` `{"removed": NAME}`.
pub fn rm(target: &Target, branch: &str, keep_credentials: bool, json: bool) -> Outcome {
    remove_branch(target, branch, keep_credentials)?;
    match json {
        true => print(&json::text(&serde_json::json!({ "removed": branch }))),
        false => print(&format!("removed {branch}\n")),
    }
}

/// Remove `branch`'s worktree and record, locally or on the server.
pub(crate) fn remove_branch(
    target: &Target,
    branch: &str,
    keep_credentials: bool,
) -> Result<(), Failure> {
    match target {
        Target::Local => {
            let teardown = open()?.remove_reporting(branch, &RemoveOptions { keep_credentials })?;
            if let Some(report) = teardown {
                // Best-effort: the branch is gone either way.
                eprintln!(
                    "by: {}",
                    render::workspace_line(&report, render::Style { color: false })
                );
            }
        }
        // The server decides what stays on its disk.
        Target::Remote(_) if keep_credentials => {
            return Err(Report::usage(
                "--keep-credentials is for a local yard; a server always removes them",
            )
            .next(format!(
                "by rm {} (without --keep-credentials)",
                shell_quote(branch)
            ))
            .into())
        }
        Target::Remote(remote) => remote.repo.remove(branch)?,
    }
    Ok(())
}
