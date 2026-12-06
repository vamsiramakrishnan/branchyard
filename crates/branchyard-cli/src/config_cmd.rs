//! `by config show|path|validate|schema|trust|untrust`: the configuration `by`
//! reads, where it is, whether it loads, its JSON Schema, and per-repository
//! trust for sensitive project-file sections.

use std::path::Path;

use serde_json::{json, Value};

use crate::args::ConfigAction;
use crate::commands::{print, Failure, Outcome};
use crate::errors::Report;
use crate::setup_io::{self, locate};
use crate::workspace_cmd::{self, TrustSection};

/// `by config ACTION`; the files it reads are in `by config --help`.
pub fn main(action: &ConfigAction, json: bool) -> Outcome {
    let cwd = std::env::current_dir()?;
    match action {
        ConfigAction::Show => show(&cwd, json),
        ConfigAction::Path => path(&cwd, json),
        ConfigAction::Validate { file } => validate(&cwd, file.as_deref(), json),
        // The schema is JSON either way.
        ConfigAction::Schema => print(&branchyard_setup::schema::config_json()),
        ConfigAction::Trust => trust(&cwd, json),
        ConfigAction::Untrust => untrust(&cwd, json),
    }
}

fn to_json(value: &Value) -> String {
    format!(
        "{}\n",
        serde_json::to_string_pretty(value).unwrap_or_default()
    )
}

fn show(cwd: &Path, json: bool) -> Outcome {
    let env = |name: &str| std::env::var(name).ok();
    let effective = setup_io::load_trusted(cwd, Some(&env))
        .map_err(|e| crate::errors::config(&e.to_string()))?;
    let flat = effective.config.flatten();
    if json {
        let values: serde_json::Map<String, Value> = flat
            .iter()
            .map(|(key, value)| {
                (
                    key.clone(),
                    json!({ "value": value, "source": effective.sources.get(key) }),
                )
            })
            .collect();
        return print(&to_json(&json!({
            "values": values,
            "ignored_keys": effective.ignored_project_keys,
        })));
    }
    if flat.is_empty() && effective.ignored_project_keys.is_empty() {
        return print(
            "No configuration: every default is by's own. Write one with `by init project`.\n",
        );
    }
    let width = flat.keys().map(|k| k.len()).max().unwrap_or(0);
    let mut text = String::new();
    for (key, value) in &flat {
        let shown = match value {
            Value::String(s) => s.clone(),
            Value::Number(n) => match n.as_f64() {
                Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
                _ => n.to_string(),
            },
            other => other.to_string(),
        };
        let source = effective
            .sources
            .get(key)
            .map(|s| s.to_string())
            .unwrap_or_default();
        text.push_str(&format!("{key:<width$}  {shown}  ({source})\n"));
    }
    for note in effective.project_trust_notes() {
        text.push_str(&format!("note     {note}\n"));
    }
    print(&text)
}

fn path(cwd: &Path, json: bool) -> Outcome {
    let located = locate(cwd);
    let user_exists = located.user.is_file();
    if json {
        return print(&to_json(&json!({
            "user": { "path": located.user, "exists": user_exists },
            "project": { "path": located.project, "exists": located.project_exists },
        })));
    }
    let mark = |exists: bool| match exists {
        true => "",
        false => " (not found)",
    };
    print(&format!(
        "user     {}{}\nproject  {}{}\n",
        located.user.display(),
        mark(user_exists),
        located.project.display(),
        mark(located.project_exists)
    ))
}

fn validate(cwd: &Path, file: Option<&str>, json: bool) -> Outcome {
    let files: Vec<std::path::PathBuf> = match file {
        Some(file) => vec![file.into()],
        None => {
            let located = locate(cwd);
            let mut files = Vec::new();
            if located.user.is_file() {
                files.push(located.user);
            }
            if located.project_exists {
                files.push(located.project);
            }
            files
        }
    };
    let mut results = Vec::new();
    let mut ok = true;
    // What the configuration says that is not wrong: the route notes of the
    // one file asked about, else of the merge, which is what `by` reads,
    // plus any untrusted project keys ignored until `by config trust`.
    let mut notes = Vec::new();
    let mut ignored_keys = Vec::new();
    for path in &files {
        match setup_io::read_layer(path) {
            Ok(layer) => {
                if file.is_some() {
                    notes = layer.models.route_notes();
                }
                results.push((path.clone(), None));
            }
            Err(e) => {
                ok = false;
                results.push((path.clone(), Some(e.to_string())));
            }
        }
    }
    // The layers must also merge.
    if ok && file.is_none() {
        match setup_io::load_trusted(cwd, None) {
            Ok(effective) => {
                notes = effective.config.models.route_notes();
                notes.extend(effective.project_trust_notes());
                ignored_keys = effective.ignored_project_keys;
            }
            Err(e) => {
                ok = false;
                results.push((cwd.to_path_buf(), Some(e.to_string())));
            }
        }
    }
    if !ok {
        notes.clear();
        ignored_keys.clear();
    }
    if json {
        let entries: Vec<Value> = results
            .iter()
            .map(|(path, error)| json!({ "path": path, "ok": error.is_none(), "error": error }))
            .collect();
        print(&to_json(&json!({
            "valid": ok,
            "files": entries,
            "notes": notes,
            "ignored_keys": ignored_keys,
        })))?;
    } else if files.is_empty() {
        print("No configuration files to validate. Write one with `by init project`.\n")?;
    } else {
        let mut text = String::new();
        for (path, error) in &results {
            match error {
                None => text.push_str(&format!("ok       {}\n", path.display())),
                Some(error) => text.push_str(&format!("invalid  {error}\n")),
            }
        }
        // Notes, not refusals: the exit status is the files'.
        for note in &notes {
            text.push_str(&format!("note     {note}\n"));
        }
        print(&text)?;
    }
    match ok {
        true => Ok(()),
        false => Err(Failure::Reported),
    }
}

fn trust(cwd: &Path, json: bool) -> Outcome {
    if workspace_cmd::in_harness().is_some() {
        return Err(Report::new(
            "denied",
            "a harness running on a branch cannot trust project configuration; trusting is a \
             person's decision, made outside any branch",
        )
        .next("run by config trust in your own terminal")
        .into());
    }
    let located = locate(cwd);
    if !located.project_exists {
        return Err(Report::new(
            "config",
            format!(
                "no {} found at {}",
                branchyard_config::PROJECT_FILE,
                located.project.display()
            ),
        )
        .next("run inside a repository with branchyard.toml, or write one with `by init project`")
        .into());
    }
    let layer = setup_io::read_layer(&located.project)
        .map_err(|e| crate::errors::config(&e.to_string()))?;
    let root = workspace_cmd::canonical(located.project.parent().unwrap_or(cwd));
    let Some(digest) = branchyard_config::project_trust_digest(&layer) else {
        if json {
            return print(&to_json(&json!({
                "root": root,
                "file": located.project,
                "digest": Value::Null,
                "trusted": true,
                "needed": false,
                "trust_file": workspace_cmd::trust_file(),
            })));
        }
        return print(&format!(
            "{} has no trust-gated sections; nothing needs trust\n",
            located.project.display()
        ));
    };
    workspace_cmd::record_trust(TrustSection::Config, &root.display().to_string(), &digest)?;
    if json {
        return print(&to_json(&json!({
            "root": root,
            "file": located.project,
            "digest": digest,
            "trusted": true,
            "needed": true,
            "trust_file": workspace_cmd::trust_file(),
        })));
    }
    let short = &digest[..12.min(digest.len())];
    print(&format!(
        "trusted {}'s branchyard.toml sensitive sections (digest {short}); any change to them lapses trust\n",
        root.display()
    ))
}

fn untrust(cwd: &Path, json: bool) -> Outcome {
    if workspace_cmd::in_harness().is_some() {
        return Err(Report::new(
            "denied",
            "a harness running on a branch cannot change project configuration trust",
        )
        .next("run by config untrust in your own terminal")
        .into());
    }
    let located = locate(cwd);
    let root = workspace_cmd::canonical(located.project.parent().unwrap_or(cwd));
    let removed = workspace_cmd::forget_trust(TrustSection::Config, &root.display().to_string())?;
    if json {
        return print(&to_json(&json!({
            "root": root,
            "removed": removed,
            "trust_file": workspace_cmd::trust_file(),
        })));
    }
    if removed {
        print(&format!(
            "revoked branchyard.toml trust for {}\n",
            root.display()
        ))
    } else {
        print(&format!(
            "{} had no recorded branchyard.toml trust\n",
            root.display()
        ))
    }
}
