//! Remote mode end to end: the built `by` binary against `by serve`
//! spawned on 127.0.0.1, compared with the same commands run locally.
//! Hermetic: the fake ACP agent stands in for every harness. Requires
//! `git`, `sh` and `kill`.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use branchyard_testkit::fake_agent;
use branchyard_testkit::wait;
use serde_json::Value;

static COUNTER: AtomicU64 = AtomicU64::new(0);

const BY: &str = env!("CARGO_BIN_EXE_by");
const ANSWER_SCHEMA: &str = r#"{"type":"object","required":["answer"],"additionalProperties":false,"properties":{"answer":{"type":"string"}}}"#;

/// A temporary directory holding repositories. Removed on drop.
struct Dir(PathBuf, branchyard_testkit::Scratch);

impl Dir {
    fn new() -> Dir {
        fake_agent!();
        let scratch = branchyard_testkit::Scratch::new("remote-test");
        Dir(scratch.path().to_path_buf(), scratch)
    }

    /// A repository at `<dir>/<name>` with one commit on `main`.
    fn repo(&self, name: &str) -> PathBuf {
        let root = self.1.join(name);
        fs::create_dir_all(&root).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "Test"],
            &["config", "user.email", "test@localhost"],
        ] {
            assert!(command("git", &root).args(args).status().unwrap().success());
        }
        fs::write(root.join("a.txt"), "one\n").unwrap();
        assert!(command("git", &root)
            .args(["add", "."])
            .status()
            .unwrap()
            .success());
        assert!(command("git", &root)
            .args(["commit", "-q", "-m", "initial"])
            .status()
            .unwrap()
            .success());
        root
    }
}

fn command(program: &str, dir: &Path) -> Command {
    let mut command = Command::new(program);
    branchyard_testkit::hermetic(&mut command)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("NO_COLOR", "1")
        // Never a person's own ~/.config/branchyard/config.toml.
        .env(
            "BRANCHYARD_USER_CONFIG",
            "/nonexistent/branchyard-config.toml",
        )
        .env("PAGER", "cat")
        .stdin(Stdio::null());
    command
}

/// `by serve` on an ephemeral loopback port. Stopped with SIGTERM on drop.
struct Served {
    child: Child,
    url: String,
    token_file: PathBuf,
}

impl Served {
    /// A server that accepts the opt-out [`with_agent`] sends: the fake
    /// agent has no permission system of its own for the policy to
    /// compose with.
    fn start(dir: &Path, repos: &[(&str, &Path)], extra: &[&str]) -> Served {
        let mut all = extra.to_vec();
        if !all.contains(&"--allow-unapproved-tools") {
            all.push("--allow-unapproved-tools");
        }
        Served::launch(dir, repos, &all)
    }

    /// A server with exactly the flags `extra`.
    fn launch(dir: &Path, repos: &[(&str, &Path)], extra: &[&str]) -> Served {
        let data = dir.join(format!("data-{}", COUNTER.fetch_add(1, Ordering::Relaxed)));
        let mut serve = command(BY, dir);
        serve.args([
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--quiet",
            "--shutdown-grace",
            "5",
            // Never this machine's real harnesses or usage files; the
            // inventory is tested in tests/harnesses.rs with fakes.
            "--no-inventory",
        ]);
        serve.arg("--data-dir").arg(&data);
        for (name, root) in repos {
            serve
                .arg("--repo")
                .arg(format!("{name}={}", root.display()));
        }
        serve.args(extra);
        let log = fs::File::create(dir.join("server.log")).unwrap();
        let mut child = serve.stdout(Stdio::piped()).stderr(log).spawn().unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let url = line
            .trim()
            .strip_prefix("listening on ")
            .unwrap_or_else(|| {
                let log = fs::read_to_string(dir.join("server.log")).unwrap_or_default();
                panic!("server did not start: {line:?}\n{log}")
            })
            .to_owned();
        Served {
            child,
            url,
            token_file: data.join("token"),
        }
    }

    fn stop(&mut self) -> Option<i32> {
        branchyard_support::best_effort(
            "send the kill signal",
            Command::new("kill")
                .args(["-TERM", &self.child.id().to_string()])
                .status(),
        );
        if let Ok(status) =
            wait::try_until_for(Duration::from_secs(20), || self.child.try_wait().unwrap())
        {
            return status.code();
        }
        branchyard_support::best_effort("kill the test server", self.child.kill());
        branchyard_support::best_effort("reap the test server", self.child.wait());
        None
    }

    /// `by --remote URL --token-file F <args>`, run from `cwd`.
    fn by(&self, cwd: &Path, args: &[&str]) -> Output {
        command(BY, cwd)
            .arg("--remote")
            .arg(&self.url)
            .arg("--token-file")
            .arg(&self.token_file)
            .args(args)
            .output()
            .unwrap()
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            self.stop();
        }
    }
}

/// `args` with the fake agent as the harness command, and `gemini-cli` as
/// the harness where the command takes one and names none. The fake has no
/// permission system of its own for the policy to compose with, so its
/// permissions decide (`--allow-unapproved-tools`).
fn with_agent(args: &[&str]) -> Vec<String> {
    let mut all: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    if matches!(args[0], "run" | "fan" | "send" | "fork") {
        all.extend(["--command".into(), fake_agent!().display().to_string()]);
        if !args.contains(&"--allow-unapproved-tools") {
            all.push("--allow-unapproved-tools".into());
        }
        if args[0] == "run" && !args.contains(&"--harness") {
            all.extend(["--harness".into(), "gemini-cli".into()]);
        }
    }
    all
}

fn local(root: &Path, args: &[&str]) -> Output {
    command(BY, root).args(with_agent(args)).output().unwrap()
}

fn assert_json_send_outcome(prompt: &str, state: &str, exit: i32) {
    let dir = Dir::new();
    let here = dir.repo("here");
    let there = dir.repo("there");
    let server = Served::start(&dir.0, &[("app", &there)], &["--allow-client-commands"]);
    let both = |args: &[&str]| {
        let remote_args = with_agent(args);
        [
            ("local", local(&here, args)),
            (
                "remote",
                server.by(
                    &dir.0,
                    &remote_args.iter().map(String::as_str).collect::<Vec<_>>(),
                ),
            ),
        ]
    };
    for (mode, output) in both(&["run", "WHOAMI", "--name", "follow", "--yes", "--json"]) {
        assert!(output.status.success(), "{mode}: {}", text(&output.stderr));
    }
    for (mode, output) in both(&["send", "follow", prompt, "--yes", "--json"]) {
        // Parsing the entire stream also rejects a second error JSON after Sent.
        let sent: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(sent.as_object().unwrap().len(), 2, "{mode}: {sent}");
        assert_eq!(sent["name"], "follow", "{mode}: {sent}");
        assert_eq!(sent["status"]["state"], state, "{mode}: {sent}");
        if prompt.starts_with("SH ") {
            assert!(
                sent["status"]["reason"]
                    .as_str()
                    .unwrap()
                    .contains("snapshot failed"),
                "{mode}: {sent}"
            );
        }
        assert_eq!(
            output.status.code(),
            Some(exit),
            "{mode}: {sent}\n{}",
            text(&output.stderr)
        );
    }
}

#[test]
fn json_send_reports_success_with_one_sent_object() {
    assert_json_send_outcome("WHOAMI", "no_changes", 0);
}

#[test]
fn json_send_reports_harness_failure_with_one_sent_object() {
    assert_json_send_outcome("EXIT", "failed", 1);
}

#[test]
fn json_send_reports_snapshot_failure_with_one_sent_object() {
    assert_json_send_outcome("SH git checkout -q --detach", "failed", 1);
}

#[test]
fn remote_contracted_native_answers_survive_run_and_fan_without_git_changes() {
    let dir = Dir::new();
    let repo = dir.repo("remote");
    let answer = dir.0.join("answer.json");
    fs::write(&answer, r#"{"answer":"supported finding"}"#).unwrap();
    let prompt = format!("Research the answer\nREPLY_FILE {}", answer.display());
    let server = Served::start(&dir.0, &[("app", &repo)], &["--allow-client-commands"]);
    for kind in ["run", "fan"] {
        let harnesses = if kind == "run" {
            "gemini-cli"
        } else {
            "gemini-cli,qwen-code"
        };
        let args = with_agent(&[
            kind,
            &prompt,
            "--name",
            &format!("valid-{kind}"),
            "--harness",
            harnesses,
            "--result-schema",
            ANSWER_SCHEMA,
            "--result-deliverable",
            "--json",
        ]);
        let output = server.by(&dir.0, &args.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(
            output.status.success(),
            "{kind}: {}\n{}",
            text(&output.stderr),
            text(&output.stdout)
        );
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        let branches = if kind == "run" {
            vec![&value]
        } else {
            value["branches"].as_array().unwrap().iter().collect()
        };
        assert_eq!(branches.len(), if kind == "run" { 1 } else { 2 });
        for branch in branches {
            assert_eq!(branch["status"]["state"], "no_changes", "{branch}");
            assert!(branch["candidate"].is_null());
            assert_eq!(branch["turns"], 1);
            assert_eq!(branch["children"], serde_json::json!([]));
            assert_eq!(
                branch["result"],
                serde_json::json!({"answer":"supported finding"})
            );
            assert_eq!(branch["result_complete"], true);
            assert_eq!(branch["result_contract"]["purpose"], "deliverable");
            assert_eq!(branch["result_contract"]["required"], true);
            assert!(branch["result_event"].as_u64().is_some_and(|seq| seq > 0));
            assert!(branch["result_error"].is_null());
        }
    }
    assert_eq!(
        branchyard::Yard::open(&repo)
            .unwrap()
            .branches()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn remote_contracted_schema_stdin_is_consumed_once_for_run_and_fan() {
    let dir = Dir::new();
    let repo = dir.repo("remote");
    let answer = dir.0.join("answer.json");
    fs::write(&answer, r#"{"answer":"schema supplied on stdin"}"#).unwrap();
    let prompt = format!("REPLY_FILE {}", answer.display());
    let server = Served::start(&dir.0, &[("app", &repo)], &["--allow-client-commands"]);
    let schema: Value = serde_json::from_str(ANSWER_SCHEMA).unwrap();
    for kind in ["run", "fan"] {
        let harnesses = if kind == "run" {
            "gemini-cli"
        } else {
            "gemini-cli,qwen-code"
        };
        let mut args = vec![
            "--remote".to_owned(),
            server.url.clone(),
            "--token-file".to_owned(),
            server.token_file.display().to_string(),
        ];
        args.extend(with_agent(&[
            kind,
            &prompt,
            "--name",
            &format!("stdin-{kind}"),
            "--harness",
            harnesses,
            "--result-schema-file",
            "-",
            "--result-deliverable",
            "--json",
        ]));
        let (output, _) = session(
            &dir.0,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            &schema,
            &[],
        );
        let value: Value = serde_json::from_str(&output).unwrap();
        let branches = if kind == "run" {
            vec![&value]
        } else {
            value["branches"].as_array().unwrap().iter().collect()
        };
        assert_eq!(branches.len(), if kind == "run" { 1 } else { 2 });
        for branch in branches {
            assert_eq!(branch["result_contract"]["schema"], schema);
            assert_eq!(branch["result_complete"], true);
            assert_eq!(branch["result"]["answer"], "schema supplied on stdin");
            assert_eq!(branch["turns"], 1);
        }
    }
}

#[test]
fn remote_contracted_fan_accepts_one_complete_answer_and_uses_remote_hints() {
    let dir = Dir::new();
    let repo = dir.repo("remote");
    // Both profiles use the same fake command. The fake selects its final
    // answer from the fan's named worktree, without changing any files.
    let bad = format!("gemini-cli={}", fake_agent!().display());
    let good = format!("qwen-code={}", fake_agent!().display());
    let server = Served::start(
        &dir.0,
        &[("app", &repo)],
        &["--harness-command", &bad, "--harness-command", &good],
    );
    let prompt = r#"SH case "$PWD" in *-gemini-cli) printf '```json\n{"answer":42}\n```\n';; *) printf '```json\n{"answer":"supported finding"}\n```\n';; esac"#;
    let output = server.by(
        &dir.0,
        &[
            "fan",
            prompt,
            "--name",
            "mixed",
            "--harness",
            "gemini-cli,qwen-code",
            "--result-schema",
            ANSWER_SCHEMA,
            "--result-deliverable",
            // The server's fake agent has no permission system of its own
            // for the policy to compose with.
            "--allow-unapproved-tools",
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "{}\n{}",
        text(&output.stderr),
        text(&output.stdout)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    let branches = value["branches"].as_array().unwrap();
    assert_eq!(branches.len(), 2);
    let invalid = branches
        .iter()
        .find(|branch| branch["harness"] == "gemini-cli")
        .unwrap();
    let valid = branches
        .iter()
        .find(|branch| branch["harness"] == "qwen-code")
        .unwrap();
    assert_eq!(invalid["result_complete"], false);
    assert!(invalid["result_error"].is_string());
    assert_eq!(valid["result_complete"], true);
    assert_eq!(valid["result"]["answer"], "supported finding");
    for branch in branches {
        assert_eq!(branch["status"]["state"], "no_changes");
        assert_eq!(branch["turns"], 1);
        assert!(branch["candidate"].is_null());
    }
    let output = server.by(
        &dir.0,
        &[
            "fan",
            prompt,
            "--name",
            "mixed-text",
            "--harness",
            "gemini-cli,qwen-code",
            "--result-schema",
            ANSWER_SCHEMA,
            "--result-deliverable",
            "--allow-unapproved-tools",
        ],
    );
    assert!(
        output.status.success(),
        "{}\n{}",
        text(&output.stderr),
        text(&output.stdout)
    );
    let stdout = text(&output.stdout);
    let hint = stdout
        .lines()
        .find(|line| line.contains("next:") && line.contains("inspect"))
        .unwrap();
    assert!(hint.contains("by --remote"), "{stdout}");
    assert!(hint.contains(&server.url), "{hint}");
    assert!(
        hint.contains("--token-file") && hint.contains(&server.token_file.display().to_string()),
        "{hint}"
    );
    assert!(
        hint.contains("--repo app") && hint.contains("--json"),
        "{hint}"
    );
    assert!(
        !hint.contains("--check") && !hint.contains("compare"),
        "{hint}"
    );
}

#[test]
fn remote_contracted_required_failures_add_no_turns_and_optional_reports_keep_legacy_success() {
    let dir = Dir::new();
    let repo = dir.repo("remote");
    let answer = dir.0.join("invalid.json");
    fs::write(&answer, r#"{"answer":42}"#).unwrap();
    let prompt = format!("Research the answer\nREPLY_FILE {}", answer.display());
    let server = Served::start(&dir.0, &[("app", &repo)], &["--allow-client-commands"]);
    for kind in ["run", "fan"] {
        let harnesses = if kind == "run" {
            "gemini-cli"
        } else {
            "gemini-cli,qwen-code"
        };
        let args = with_agent(&[
            kind,
            &prompt,
            "--name",
            &format!("invalid-{kind}"),
            "--harness",
            harnesses,
            "--result-schema",
            ANSWER_SCHEMA,
            "--result-deliverable",
            "--json",
        ]);
        let output = server.by(&dir.0, &args.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(
            output.status.code(),
            Some(1),
            "{}\n{}",
            text(&output.stderr),
            text(&output.stdout)
        );
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        let branches = if kind == "run" {
            vec![&value]
        } else {
            value["branches"].as_array().unwrap().iter().collect()
        };
        assert_eq!(branches.len(), if kind == "run" { 1 } else { 2 });
        for branch in branches {
            assert_eq!(branch["status"]["state"], "no_changes");
            assert_eq!(branch["turns"], 1);
            assert_eq!(branch["children"], serde_json::json!([]));
            assert_eq!(branch["result_complete"], false);
            assert!(branch["result"].is_null());
            assert!(branch["result_error"]
                .as_str()
                .is_some_and(|error| !error.is_empty()));
        }
    }
    for (name, flags, required, status) in [
        ("optional", vec!["--result-schema", ANSWER_SCHEMA], false, 0),
        (
            "required",
            vec!["--result-schema", ANSWER_SCHEMA, "--result-required"],
            true,
            1,
        ),
        ("legacy", Vec::new(), false, 0),
    ] {
        let mut args = with_agent(&["run", &prompt, "--name", name, "--json"]);
        args.extend(flags.iter().map(|flag| (*flag).to_owned()));
        let output = server.by(&dir.0, &args.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(
            output.status.code(),
            Some(status),
            "{name}: {}\n{}",
            text(&output.stderr),
            text(&output.stdout)
        );
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["status"]["state"], "no_changes");
        assert_eq!(value["turns"], 1);
        if flags.is_empty() {
            assert!(
                value.get("result_complete").is_none(),
                "legacy output changed: {value}"
            );
        } else {
            assert_eq!(value["result_complete"], false);
            assert_eq!(value["result_contract"]["required"], required);
            assert!(
                value["result_contract"].get("purpose").is_none(),
                "report is the default"
            );
            assert!(value["result_error"].is_string());
        }
    }
    let branches = branchyard::Yard::open(&repo).unwrap().branches().unwrap();
    assert_eq!(branches.len(), 6);
    assert!(branches
        .iter()
        .all(|branch| branch.turns == 1 && branch.children.is_empty()));
}

#[test]
fn remote_contracted_checks_are_refused_before_any_submission() {
    let dir = Dir::new();
    let repo = dir.repo("remote");
    let server = Served::start(&dir.0, &[("app", &repo)], &["--allow-client-commands"]);
    for kind in ["run", "fan"] {
        let args = with_agent(&[
            kind,
            "WRITE forbidden.txt=never",
            "--name",
            &format!("blocked-{kind}"),
            "--harness",
            "gemini-cli",
            "--result-schema",
            ANSWER_SCHEMA,
            "--result-deliverable",
            "--check",
            "true",
            "--json",
        ]);
        let output = server.by(&dir.0, &args.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(!output.status.success());
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["error"]["kind"], "unsupported", "{value}");
        assert!(value.to_string().contains("coordinator"), "{value}");
    }
    let token = fs::read_to_string(&server.token_file).unwrap();
    let client = branchyard_client::Client::new(&server.url, token.trim()).unwrap();
    assert!(
        client.repo("app").operations(None).unwrap().is_empty(),
        "no task was admitted"
    );
    assert!(
        branchyard::Yard::open(&repo)
            .unwrap()
            .branches()
            .unwrap()
            .is_empty(),
        "no native prompt or branch was created"
    );
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Replace what legitimately differs between two repositories: their
/// paths, commit IDs, task IDs, times and ages.
fn normalize(text: &str, root: &Path) -> String {
    let text = text.replace(&root.display().to_string(), "<root>");
    // A table's AGE column is relative to when each side ran, which can
    // differ by seconds under load: compare the rest of the row.
    let aged = text.lines().next().is_some_and(|h| h.ends_with(" AGE"));
    let mut out = String::new();
    for line in text.lines() {
        let line = if aged {
            mask_age(line)
        } else {
            line.to_owned()
        };
        // `by show`'s "created 10s ago" is relative too, and "just now" until
        // the first second passes: the two sides may print one each.
        let line = match line.trim_start().strip_prefix("created") {
            Some(rest) if rest.ends_with(" ago") || rest.trim() == "just now" => {
                let indent = line.len() - line.trim_start().len();
                format!("{}created <age>", &line[..indent])
            }
            _ => line,
        };
        // The startup line's phases are times each side takes for itself.
        // A fan's log prefixes it with the branch (`name │ startup: ...`).
        let line = if line.contains("startup: ") {
            startup_times(&line)
        } else {
            line
        };
        let line = match line.get(..24) {
            Some(stamp) if stamp.as_bytes()[10] == b'T' && stamp.ends_with('Z') => {
                format!("<time>{}", &line[24..])
            }
            _ => line.to_owned(),
        };
        out.push_str(&task_ids(&hex_runs(&line)));
        out.push('\n');
    }
    out
}

#[test]
fn a_created_age_compares_equal_whichever_side_of_a_second_it_was_read() {
    let root = Path::new("/r");
    assert_eq!(
        normalize("created     just now\n", root),
        normalize("created     3s ago\n", root)
    );
    assert_eq!(normalize("created     3s ago\n", root), "created <age>\n");
}

/// A row's last field, when it is an age such as `now` or `12s`, becomes
/// `<age>`.
fn mask_age(line: &str) -> String {
    let Some((rest, age)) = line.rsplit_once(' ') else {
        return line.to_owned();
    };
    let unit = age.strip_suffix(['s', 'm', 'h', 'd']);
    let is_age = age == "now"
        || unit.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if is_age {
        format!("{rest} <age>")
    } else {
        line.to_owned()
    }
}

/// Task IDs (ULIDs: 26 characters of Crockford's base 32, as words)
/// become `<task>`.
fn task_ids(line: &str) -> String {
    let ulid = |c: char| c.is_ascii_digit() || (c.is_ascii_uppercase() && !"ILOU".contains(c));
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if i == 0 || !chars[i - 1].is_ascii_alphanumeric() {
            let mut j = i;
            while j < chars.len() && ulid(chars[j]) {
                j += 1;
            }
            let bounded = j == chars.len() || !chars[j].is_ascii_alphanumeric();
            if bounded && j - i == 26 {
                out.push_str("<task>");
                i = j;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Each `N ms` in a startup line becomes `<n> ms`.
fn startup_times(line: &str) -> String {
    let words: Vec<&str> = line.split(' ').collect();
    let mut out: Vec<String> = Vec::with_capacity(words.len());
    for (i, word) in words.iter().enumerate() {
        // `ms`, or `ms` at the end of a JSON string (`ms",`).
        let next_is_ms = words.get(i + 1).is_some_and(|n| {
            n.strip_prefix("ms")
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
        });
        if next_is_ms && !word.is_empty() && word.chars().all(|c| c.is_ascii_digit()) {
            out.push("<n>".to_owned());
        } else {
            out.push((*word).to_owned());
        }
    }
    out.join(" ")
}

/// Runs of 7 or more hex digits containing a digit become `<sha>`.
fn hex_runs(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
        if hex(chars[i]) && (i == 0 || !chars[i - 1].is_ascii_alphanumeric()) {
            let mut j = i;
            while j < chars.len() && hex(chars[j]) {
                j += 1;
            }
            let run = &chars[i..j];
            let bounded = j == chars.len() || !chars[j].is_ascii_alphanumeric();
            // A word spelt from a to f is not a commit ID (`acceded`, `defaced`),
            // so a short run needs a digit; a commit ID of ten or more letters
            // without one (`cbcfabfded`, once in CI) is still a commit ID.
            let digit = run.iter().any(|c| c.is_ascii_digit());
            if bounded && run.len() >= 7 && (digit || run.len() >= 10) {
                out.push_str("<sha>");
                i = j;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// JSON with times zeroed, for structural comparison.
fn json(bytes: &[u8], root: &Path) -> Value {
    fn scrub(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, v) in map.iter_mut() {
                    if matches!(key.as_str(), "created_at" | "at_ms" | "acquired_at") {
                        *v = Value::from(0);
                    } else if key == "phases" {
                        // A turn's startup phases are times; the two sides
                        // take their own.
                        if let Value::Object(phases) = v {
                            phases.values_mut().for_each(|t| *t = Value::from(0));
                        }
                    } else {
                        scrub(v);
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(scrub),
            _ => {}
        }
    }
    let raw = text(bytes);
    let mut value: Value = serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{e}: {raw}"));
    scrub(&mut value);
    let text = normalize(&serde_json::to_string_pretty(&value).unwrap(), root);
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

#[test]
fn remote_commands_print_what_local_ones_do() {
    let dir = Dir::new();
    let here = dir.repo("here");
    let there = dir.repo("there");
    let server = Served::start(&dir.0, &[("app", &there)], &["--allow-client-commands"]);

    let both = |args: &[&str]| -> (Output, Output) {
        let l = local(&here, args);
        let r = server.by(
            &dir.0,
            &with_agent(args)
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
        (l, r)
    };
    let same = |args: &[&str]| {
        let (l, r) = both(args);
        assert_eq!(
            l.status.code(),
            r.status.code(),
            "{args:?}\nlocal: {}\nremote: {}",
            text(&l.stderr),
            text(&r.stderr)
        );
        assert_eq!(
            normalize(&text(&l.stdout), &here),
            normalize(&text(&r.stdout), &there),
            "{args:?}\nremote stderr: {}",
            text(&r.stderr)
        );
        (l, r)
    };
    let same_json = |args: &[&str]| {
        let (l, r) = both(args);
        assert!(
            l.status.success() && r.status.success(),
            "{args:?}: {}",
            text(&r.stderr)
        );
        assert_eq!(json(&l.stdout, &here), json(&r.stdout, &there), "{args:?}");
    };

    let (_, r) = same(&["run", "WRITE hello.txt=hi", "--name", "hello", "--yes"]);
    assert!(
        text(&r.stdout).contains("wrote hello.txt"),
        "{}",
        text(&r.stdout)
    );
    assert!(
        text(&r.stderr).contains("remote mode on"),
        "{}",
        text(&r.stderr)
    );
    let (_, r) = same(&["run", "PERMISSION WRITE p.txt=1", "--name", "p"]);
    assert!(
        text(&r.stderr).contains("will be denied"),
        "{}",
        text(&r.stderr)
    );
    assert!(text(&r.stdout).contains("denied write marker"));
    same(&["send", "hello", "WHOAMI"]);
    same(&[
        "fork",
        "hello",
        "WRITE g.txt=2",
        "--fresh-session",
        "--name",
        "hello-alt",
        "--yes",
    ]);
    // A turn limit reaches the same state on both sides. A short duration
    // can expire before one harness opens and after the other starts a turn.
    same(&["run", "say hi", "--name", "slow", "--max-turns", "1"]);
    let (_, r) = same(&["send", "slow", "this turn must not start"]);
    assert!(
        text(&r.stdout).contains("over budget: max_turns"),
        "{}",
        text(&r.stdout)
    );
    same(&["run", "EXIT", "--name", "exits"]);

    // Two branches interleave in either order; compare line sets.
    let (l, r) = both(&[
        "fan",
        "WRITE f.txt=x",
        "--harness",
        "gemini-cli,qwen-code",
        "--yes",
    ]);
    assert!(r.status.success(), "{}", text(&r.stderr));
    let lines = |out: &Output, root: &Path| {
        let mut lines: Vec<String> = normalize(&text(&out.stdout), root)
            .lines()
            .map(str::to_owned)
            .collect();
        lines.sort();
        lines
    };
    assert_eq!(lines(&l, &here), lines(&r, &there));

    for args in [
        &["ls"][..],
        &["show", "hello"],
        &["show", "hello-alt"],
        &["diff", "hello"],
        &["log", "hello"],
        &["log", "p"],
        &["harnesses", "--profiles"],
    ] {
        same(args);
    }
    for args in [
        &["ls", "--json"][..],
        &["show", "hello", "--json"],
        &["log", "hello", "--json"],
        &["harnesses", "--profiles", "--json"],
    ] {
        same_json(args);
    }

    // Waits, discards and retries go through the server's routes.
    same(&["wait", "p", "exits"]);
    same(&["wait", "slow", "hello", "--any", "--timeout", "5"]);
    same_json(&["wait", "p", "--json"]);
    let (_, r) = same(&["discard", "exits", "--reason", "superseded"]);
    assert!(
        text(&r.stdout).starts_with("discarded exits: superseded;"),
        "{}",
        text(&r.stdout)
    );
    same_json(&["show", "exits", "--json"]);

    let (_, r) = same(&["merge", "hello"]);
    assert!(text(&r.stdout).starts_with("merged hello into main"));
    assert_eq!(fs::read_to_string(there.join("hello.txt")).unwrap(), "hi\n");
    same(&["rm", "hello-alt"]);
    same(&["ls"]);

    // Errors print the same message and exit the same way.
    for args in [
        &["merge", "nope"][..],
        &["merge", "hello"],
        &["diff", "nope"],
        &["send", "nope", "x"],
        &["run", "x", "--harness", "nope"],
        &["rm", "nope"],
        &["cancel", "nope"],
        &["wait", "nope"],
        &["discard", "nope"],
        &["send", "p", "--retry"],
    ] {
        let (l, r) = same(args);
        // The same status both ways: a server's code reads as the kind a
        // local `by` gives the same error (docs/cli.md, "Exit status").
        assert!(!l.status.success(), "{args:?}");
        assert_eq!(l.status.code(), r.status.code(), "{args:?}");
        assert_eq!(
            normalize(&text(&l.stderr), &here)
                .lines()
                .last()
                .map(str::to_owned),
            normalize(&text(&r.stderr), &there)
                .lines()
                .last()
                .map(str::to_owned),
            "{args:?}"
        );
    }
    assert_eq!(
        server.by(&dir.0, &["merge", "nope"]).stderr,
        b"by: no branch named nope\n  next: by ls\n"
    );
}

/// `by log --follow` against a server prints the branch's history as `by
/// log` does, then what is recorded after it started, from the event
/// stream; `by watch --once` shows the history at once.
#[test]
fn log_follow_and_watch_once_read_the_servers_event_stream() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let server = Served::start(&dir.0, &[("app", &there)], &["--allow-client-commands"]);
    let first = server.by(
        &dir.0,
        &with_agent(&["run", "WRITE a.txt=1", "--name", "f"])
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    );
    assert!(first.status.success(), "{}", text(&first.stderr));

    // Every time, with no wait: the history is read up to the feed's head.
    for _ in 0..3 {
        let watched = server.by(&dir.0, &["watch", "--once"]);
        assert!(watched.status.success(), "{}", text(&watched.stderr));
        let frame = text(&watched.stdout);
        assert!(
            frame.contains("f  ") && frame.contains("wrote a.txt"),
            "{frame}"
        );
    }

    let logged = server.by(&dir.0, &["log", "f", "--json"]);
    let history: Vec<Value> = serde_json::from_slice(&logged.stdout).unwrap();
    assert!(!history.is_empty());
    let mut follow = command(BY, &dir.0)
        .arg("--remote")
        .arg(&server.url)
        .arg("--token-file")
        .arg(&server.token_file)
        .args(["log", "f", "--follow", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let stdout = follow.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line.unwrap()).is_err() {
                return;
            }
        }
    });
    let mut lines: Vec<Value> = Vec::new();
    fn read_until(
        rx: &std::sync::mpsc::Receiver<String>,
        lines: &mut Vec<Value>,
        what: &str,
        done: &dyn Fn(&[Value]) -> bool,
    ) {
        while !done(lines) {
            match rx.recv_timeout(wait::DEFAULT_TIMEOUT) {
                Ok(line) => lines.push(serde_json::from_str(&line).unwrap()),
                Err(_) => panic!("{what}: {lines:#?}"),
            }
        }
    }
    let count = history.len();
    read_until(&rx, &mut lines, "the history", &|lines| {
        lines.len() >= count
    });
    // The same events, one per line.
    assert_eq!(&lines[..count], &history[..]);

    // A turn sent after it started arrives on the stream.
    let sent = server.by(
        &dir.0,
        &with_agent(&["send", "f", "WRITE b.txt=2"])
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    );
    assert!(sent.status.success(), "{}", text(&sent.stderr));
    read_until(&rx, &mut lines, "the new turn", &|lines| {
        lines
            .iter()
            .any(|l| l["activity"] == "prompt" && l["text"] == "WRITE b.txt=2")
    });
    // Each event once: the new turn's prompt is not repeated.
    let prompts = lines
        .iter()
        .filter(|l| l["activity"] == "prompt" && l["text"] == "WRITE b.txt=2")
        .count();
    assert_eq!(prompts, 1);
    branchyard_support::best_effort("stop by log --follow", follow.kill());
    branchyard_support::best_effort("reap by log --follow", follow.wait());
}

#[test]
fn by_cancel_stops_a_turn_on_the_server() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let server = Served::start(&dir.0, &[("app", &there)], &["--allow-client-commands"]);
    let args = with_agent(&["run", "HANG", "--name", "held"]);
    let running = command(BY, &dir.0)
        .arg("--remote")
        .arg(&server.url)
        .arg("--token-file")
        .arg(&server.token_file)
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let runner = std::thread::spawn(move || running.wait_with_output().unwrap());
    wait::until("the turn to start", || {
        text(&server.by(&dir.0, &["log", "held"]).stdout).contains("prompt: HANG")
    });
    let cancel = server.by(&dir.0, &["cancel", "held"]);
    assert!(cancel.status.success(), "{}", text(&cancel.stderr));
    assert_eq!(text(&cancel.stdout), "asked held to stop\n");
    let ran = runner.join().unwrap();
    assert!(ran.status.success(), "{}", text(&ran.stderr));
    assert!(
        text(&ran.stdout).contains("interrupted"),
        "{}",
        text(&ran.stdout)
    );
    // The token `by serve` made is `default`: the log names it as a token,
    // not as `cancelled by default`.
    assert!(
        text(&ran.stdout).contains("cancelled by the default token through the server"),
        "{}",
        text(&ran.stdout)
    );
    let json_cancel = server.by(&dir.0, &["cancel", "held", "--json"]);
    // Nothing runs any more; the note says so, through the server too.
    let json_cancel: Value = serde_json::from_slice(&json_cancel.stdout).unwrap();
    assert_eq!(json_cancel["cancelled"], serde_json::json!([]));
    assert!(
        json_cancel["note"]
            .as_str()
            .unwrap()
            .contains("by discard held"),
        "{json_cancel}"
    );
}

#[test]
fn by_send_steer_reaches_a_turn_on_the_server() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let server = Served::start(&dir.0, &[("app", &there)], &["--allow-client-commands"]);
    let args = with_agent(&["run", "AWAIT_STEER", "--name", "live"]);
    let running = command(BY, &dir.0)
        .arg("--remote")
        .arg(&server.url)
        .arg("--token-file")
        .arg(&server.token_file)
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let runner = std::thread::spawn(move || running.wait_with_output().unwrap());
    wait::until("the turn to start", || {
        text(&server.by(&dir.0, &["log", "live"]).stdout).contains("waiting for steering")
    });
    let steer = server.by(
        &dir.0,
        &["send", "live", "--steer", "and the tests", "--json"],
    );
    assert!(steer.status.success(), "{}", text(&steer.stderr));
    let steered: Value = serde_json::from_slice(&steer.stdout).unwrap();
    assert_eq!(steered["branch"], "live");
    assert!(
        steered["by"]
            .as_str()
            .unwrap()
            .ends_with("through the server"),
        "{steered}"
    );
    assert!(
        matches!(steered["state"]["state"].as_str(), Some("accepted")),
        "{steered}"
    );
    let ran = runner.join().unwrap();
    assert!(ran.status.success(), "{}", text(&ran.stderr));
    let log = text(&server.by(&dir.0, &["log", "live"]).stdout);
    assert!(log.contains("steered: and the tests"), "{log}");
    // No turn runs now: refused, as locally.
    let late = server.by(&dir.0, &["send", "live", "--steer", "late"]);
    assert!(!late.status.success());
    assert!(
        text(&late.stderr).contains("has no running turn to steer"),
        "{}",
        text(&late.stderr)
    );
}

#[test]
fn remote_mode_is_configured_by_flags_or_environment() {
    let dir = Dir::new();
    let one = dir.repo("one");
    let two = dir.repo("two");
    let agent = format!("gemini-cli={}", fake_agent!().display());
    let server = Served::start(
        &dir.0,
        &[("one", &one), ("two", &two)],
        &["--harness-command", &agent],
    );

    // Two repositories: which one must be said.
    let ambiguous = server.by(&dir.0, &["ls"]);
    assert_eq!(ambiguous.status.code(), Some(2));
    assert_eq!(
        text(&ambiguous.stderr),
        "by: the server serves one, two: name one\n  next: pass --repo one, or set \
         BRANCHYARD_REPO, or set repo under [remote] in branchyard.toml\n"
    );
    let run = server.by(
        &dir.0,
        &[
            "--repo",
            "two",
            "run",
            "WRITE t.txt=2",
            "--name",
            "t",
            "--harness",
            "gemini-cli",
            "--yes",
        ],
    );
    assert!(run.status.success(), "{}", text(&run.stderr));

    // The same through the environment.
    let listed = command(BY, &dir.0)
        .env("BRANCHYARD_REMOTE", &server.url)
        .env("BRANCHYARD_TOKEN_FILE", &server.token_file)
        .env("BRANCHYARD_REPO", "two")
        .args(["ls", "--json"])
        .output()
        .unwrap();
    assert!(listed.status.success(), "{}", text(&listed.stderr));
    let branches: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(branches[0]["name"], "t");
    assert_eq!(branches[0]["status"]["state"], "ready");

    // This server keeps executables to its own configuration.
    let refused = server.by(
        &dir.0,
        &["--repo", "one", "run", "x", "--command", "/bin/sh", "--yes"],
    );
    assert_eq!(refused.status.code(), Some(4));
    assert!(
        text(&refused.stderr).contains("does not accept a request's own command"),
        "{}",
        text(&refused.stderr)
    );
    let ask = server.by(&dir.0, &["--repo", "one", "run", "x", "--ask"]);
    assert_eq!(ask.status.code(), Some(2));
    assert!(text(&ask.stderr).contains("--ask is not available in remote mode"));

    // Credentials and reachability.
    let wrong = dir.0.join("wrong.token");
    fs::write(&wrong, "not-the-token-0123456789\n").unwrap();
    let refused = command(BY, &dir.0)
        .args(["--remote", &server.url, "--token-file"])
        .arg(&wrong)
        .args(["--repo", "one", "ls"])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(3));
    assert_eq!(
        text(&refused.stderr),
        "by: a valid bearer token is required\n"
    );
    let missing = command(BY, &dir.0)
        .args(["--remote", &server.url, "ls"])
        .output()
        .unwrap();
    assert!(text(&missing.stderr).contains("remote mode needs a token"));
    let local_only = command(BY, &one)
        .args(["--repo", "one", "ls"])
        .output()
        .unwrap();
    assert!(text(&local_only.stderr).contains("pass --remote URL too"));
    let serve_remote = command(BY, &dir.0)
        .args(["--remote", &server.url, "serve"])
        .output()
        .unwrap();
    assert_eq!(serve_remote.status.code(), Some(2));

    // Watching remotely shows the branch and its activity.
    let watched = server.by(&dir.0, &["--repo", "two", "watch", "--once"]);
    assert!(watched.status.success(), "{}", text(&watched.stderr));
    let frame = text(&watched.stdout);
    assert!(
        frame.contains(&server.url) && frame.contains("(two)"),
        "{frame}"
    );
    assert!(
        frame.contains("t  ") && frame.contains("wrote t.txt"),
        "{frame}"
    );

    let mut server = server;
    assert_eq!(server.stop(), Some(0), "a clean shutdown");
    let gone = command(BY, &dir.0)
        .args(["--remote", &server.url, "--token-file"])
        .arg(&server.token_file)
        .args(["--repo", "one", "ls"])
        .output()
        .unwrap();
    assert_eq!(gone.status.code(), Some(3));
    assert!(
        text(&gone.stderr).starts_with(&format!("by: cannot reach {}", server.url)),
        "{}",
        text(&gone.stderr)
    );
}

#[test]
fn serve_refuses_a_public_address_without_tls() {
    let dir = Dir::new();
    let root = dir.repo("r");
    let out = command(BY, &root)
        .args(["serve", "--listen", "0.0.0.0:0", "--data-dir"])
        .arg(dir.0.join("data"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("refusing to serve plain HTTP on 0.0.0.0:0"),
        "{}",
        text(&out.stderr)
    );
    let help = command(BY, &root).args(["help", "serve"]).output().unwrap();
    assert!(text(&help.stdout).contains("--insecure-bind"));
}

#[test]
fn delegation_commands_print_what_local_ones_do() {
    let dir = Dir::new();
    let here = dir.repo("here");
    let there = dir.repo("there");
    let server = Served::start(
        &dir.0,
        &[("app", &there)],
        &["--allow-client-commands", "--allow-delegation"],
    );
    let both = |args: &[&str]| -> (Output, Output) {
        let l = local(&here, args);
        let r = server.by(
            &dir.0,
            &with_agent(args)
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
        (l, r)
    };
    // The same exit status, and the same JSON on stdout.
    let same_json = |args: &[&str]| -> Value {
        let (l, r) = both(args);
        assert_eq!(
            l.status.code(),
            r.status.code(),
            "{args:?}\nlocal: {}{}\nremote: {}{}",
            text(&l.stdout),
            text(&l.stderr),
            text(&r.stdout),
            text(&r.stderr)
        );
        let (l, r) = (json(&l.stdout, &here), json(&r.stdout, &there));
        assert_eq!(l, r, "{args:?}");
        r
    };
    let same_text = |args: &[&str]| {
        let (l, r) = both(args);
        assert_eq!(l.status.code(), r.status.code(), "{args:?}");
        assert_eq!(
            normalize(&text(&l.stdout), &here),
            normalize(&text(&r.stdout), &there),
            "{args:?}\nremote stderr: {}",
            text(&r.stderr)
        );
        text(&r.stdout)
    };

    for args in [
        &["run", "say hi", "--name", "root", "--delegate=2", "--yes"][..],
        &["run", "say hi", "--name", "plain", "--yes"],
    ] {
        let (l, r) = both(args);
        assert!(
            l.status.success() && r.status.success(),
            "{}",
            text(&r.stderr)
        );
    }
    let kid = same_json(&[
        "spawn",
        "WRITE kid.txt=k",
        "--parent",
        "root",
        "--name",
        "kid",
        "--yes",
        "--json",
    ]);
    assert_eq!(kid["status"]["state"], "ready");
    assert_eq!(kid["envelope"]["max_depth"], 1);
    same_json(&["inspect", "kid", "--json"]);
    same_json(&["inspect", "root", "--json"]);
    same_json(&["children", "root", "--json"]);
    same_json(&["events", "kid", "--cursor", "0", "--limit", "2", "--json"]);
    same_json(&["events", "kid", "--json"]);
    let sent = same_json(&["send", "kid", "WHOAMI", "--json"]);
    assert_eq!(sent["name"], "kid");
    same_text(&["inspect", "kid"]);
    same_text(&["events", "kid", "--cursor", "1", "--limit", "3"]);

    // `check` runs the branch's check as integrating it would, on the
    // server, and prints the report a local one does; a check that fails
    // exits 1 either way.
    let report = same_json(&["check", "kid", "--json"]);
    assert_eq!(report["outcome"], "not_run", "{report}");
    assert_eq!(report["target"], "by/root");
    same_text(&["check", "kid"]);
    same_json(&[
        "spawn",
        "WRITE bad.txt=b",
        "--parent",
        "root",
        "--name",
        "bad",
        "--check",
        "false",
        "--yes",
        "--json",
    ]);
    let failed = same_json(&["check", "bad", "--json"]);
    assert_eq!(failed["outcome"], "failed", "{failed}");
    let (l, r) = both(&["check", "bad"]);
    assert_eq!((l.status.code(), r.status.code()), (Some(1), Some(1)));
    assert_eq!(
        normalize(&text(&l.stdout), &here),
        normalize(&text(&r.stdout), &there)
    );

    // `report-status --as` states a branch's own status through the
    // server; a blocked one reaches the parent's inbox, and the
    // inspection shows it.
    let said = same_json(&[
        "report-status",
        "blocked",
        "needs the API key",
        "--as",
        "kid",
        "--link",
        "https://example.com/issues/7",
        "--json",
    ]);
    assert_eq!(said["report"]["state"], "blocked", "{said}");
    assert_eq!(said["escalation"]["to"], "root");
    let inspected = same_json(&["inspect", "kid", "--json"]);
    assert_eq!(inspected["reported"], said["report"]);
    same_text(&[
        "report-status",
        "working",
        "reading the tests",
        "--as",
        "kid",
    ]);
    same_json(&["inbox", "--as", "root", "--json"]);

    // A root asks the person, who reads and answers it without --as; its
    // turn has ended, so the answer says how to start the next.
    let asked = same_json(&["ask", "Which database?", "--as", "root", "--json"]);
    assert_eq!(asked["message"]["to"], "@person", "{asked}");
    same_json(&["inbox", "--json"]);
    same_text(&["inbox"]);
    let id = asked["message"]["id"].to_string();
    let (l, r) = both(&["answer", &id, "Postgres"]);
    assert!(
        l.status.success() && r.status.success(),
        "{}",
        text(&r.stderr)
    );
    assert_eq!(
        normalize(&text(&l.stdout), &here),
        normalize(&text(&r.stdout), &there)
    );
    assert!(
        text(&r.stdout).contains("root reads it when its next turn starts"),
        "{}",
        text(&r.stdout)
    );
    let inbox = same_json(&["inbox", "--json"]);
    assert_eq!(inbox["answered"][0], asked["message"]["id"], "{inbox}");
    let listed = same_text(&["inbox"]);
    assert!(
        listed.contains(&format!("#{id} question from root [answered]")),
        "{listed}"
    );

    let merged = same_json(&["integrate", "kid", "--json"]);
    assert_eq!(merged["target"], "by/root");
    assert_eq!(
        command("git", &there)
            .args(["show", "by/root:kid.txt"])
            .output()
            .unwrap()
            .stdout,
        b"k\n"
    );

    // Refusals are the same JSON errors.
    for args in [
        &["spawn", "x", "--parent", "plain", "--json"][..],
        &["spawn", "x", "--json"],
        &["integrate", "plain", "--json"],
        &["inspect", "nope", "--json"],
        &["children", "--json"],
        &["events", "nope", "--json"],
        &["check", "nope", "--json"],
        &["check", "--json"],
        &["report-status", "working", "x", "--as", "nope", "--json"],
        &["report-status", "working", "x", "--json"],
        &["report-status", "working", " ", "--as", "kid", "--json"],
        &[
            "report-status",
            "working",
            "x",
            "--link",
            "ftp://example.com/",
            "--as",
            "kid",
            "--json",
        ],
    ] {
        let error = same_json(args);
        assert!(error["error"]["kind"].is_string(), "{args:?}: {error}");
    }
    let (l, r) = both(&["integrate", "plain"]);
    assert_eq!(l.status.code(), Some(4));
    assert_eq!(text(&l.stderr), text(&r.stderr));
}

#[test]
fn a_harness_on_the_server_delegates_with_by_in_its_shell() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let prompt = [
        "SH by spawn 'WRITE kid.txt=k' --name kid --wait --json",
        "SH by integrate kid --json",
    ]
    .join("\n");
    let args = with_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    // Refused unless the operator offers delegation.
    let plain = Served::start(&dir.0, &[("app", &there)], &["--allow-client-commands"]);
    let refused = plain.by(&dir.0, &args);
    assert_eq!(refused.status.code(), Some(4));
    assert!(
        text(&refused.stderr).contains("does not offer delegation"),
        "{}",
        text(&refused.stderr)
    );
    drop(plain);

    let server = Served::start(
        &dir.0,
        &[("app", &there)],
        &["--allow-client-commands", "--allow-delegation"],
    );
    let out = server.by(&dir.0, &args);
    assert!(
        out.status.success(),
        "{}\n{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("delegated") && stdout.contains("kid"),
        "{stdout}"
    );
    let log = text(&server.by(&dir.0, &["log", "root", "--json"]).stdout);
    assert!(
        log.contains("\"sh: 0\\n"),
        "the harness's by commands succeeded: {log}"
    );
    let root: Value =
        serde_json::from_slice(&server.by(&dir.0, &["show", "root", "--json"]).stdout).unwrap();
    assert_eq!(root["children"], serde_json::json!(["kid"]));
    let kid: Value =
        serde_json::from_slice(&server.by(&dir.0, &["show", "kid", "--json"]).stdout).unwrap();
    assert_eq!(kid["status"]["state"], "merged");
    assert_eq!(
        command("git", &there)
            .args(["show", "by/root:kid.txt"])
            .output()
            .unwrap()
            .stdout,
        b"k\n"
    );
}

#[test]
fn unapproved_tools_need_the_operators_consent() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let args = with_agent(&[
        "run",
        "WRITE u.txt=1",
        "--name",
        "u",
        "--allow-unapproved-tools",
        "--yes",
    ]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let plain = Served::launch(&dir.0, &[("app", &there)], &["--allow-client-commands"]);
    let refused = plain.by(&dir.0, &args);
    assert_eq!(refused.status.code(), Some(4));
    assert!(
        text(&refused.stderr).contains("--allow-unapproved-tools"),
        "{}",
        text(&refused.stderr)
    );
    drop(plain);
    let server = Served::start(
        &dir.0,
        &[("app", &there)],
        &["--allow-client-commands", "--allow-unapproved-tools"],
    );
    let out = server.by(&dir.0, &args);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("wrote u.txt"),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn remote_secrets_come_from_the_servers_table() {
    let dir = Dir::new();
    let there = dir.repo("there");
    // Inherited by the server, which reads it; the client never sees it.
    std::env::set_var("BY_TEST_SERVE_GEMINI", "served-key");
    let server = Served::start(
        &dir.0,
        &[("app", &there)],
        &[
            "--allow-client-commands",
            "--secret",
            "GEMINI_API_KEY=BY_TEST_SERVE_GEMINI",
        ],
    );
    let args = with_agent(&[
        "run",
        "SH test ${#GEMINI_API_KEY} -eq 10 && echo key-from-the-server",
        "--name",
        "s",
        "--isolated",
        "--secret",
        "GEMINI_API_KEY",
        "--model",
        "gemini-served",
        "--yes",
    ]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = server.by(&dir.0, &args);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("key-from-the-server"),
        "{}",
        text(&out.stdout)
    );
    assert!(
        text(&out.stdout).contains("provisioned: auth api-key"),
        "{}",
        text(&out.stdout)
    );

    // A source is the server's to choose.
    let args = with_agent(&[
        "run",
        "x",
        "--isolated",
        "--secret",
        "GEMINI_API_KEY=HOME",
        "--yes",
    ]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let refused = server.by(&dir.0, &args);
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        text(&refused.stderr).contains("secrets come from the server"),
        "{}",
        text(&refused.stderr)
    );
    // A secret the server does not define.
    let args = with_agent(&[
        "run",
        "x",
        "--isolated",
        "--secret",
        "OPENAI_API_KEY",
        "--yes",
    ]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let refused = server.by(&dir.0, &args);
    assert_eq!(refused.status.code(), Some(4));
    assert!(
        text(&refused.stderr).contains("--secret OPENAI_API_KEY"),
        "{}",
        text(&refused.stderr)
    );
}

/// `by serve --database`: the same commands with the server's state in
/// PostgreSQL. Runs with the `postgres` feature when
/// `BY_TEST_POSTGRES_URL` is set.
#[cfg(feature = "postgres")]
#[test]
fn by_serve_keeps_its_state_in_postgres() {
    let Some(url) = std::env::var("BY_TEST_POSTGRES_URL")
        .ok()
        .filter(|u| !u.is_empty())
    else {
        eprintln!("skipped: set BY_TEST_POSTGRES_URL to run the PostgreSQL remote test");
        return;
    };
    let dir = Dir::new();
    let there = dir.repo("there");
    // A repository name no other run uses, since it scopes the state.
    let name = format!("pg-{}", std::process::id());
    let server = Served::start(
        &dir.0,
        &[(&name, &there)],
        &["--allow-client-commands", "--database", &url],
    );
    let args = with_agent(&["run", "WRITE p.txt=1", "--name", "p", "--yes"]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = server.by(&dir.0, &args);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let listed = server.by(&dir.0, &["ls", "--json"]);
    let branches: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(branches[0]["name"], "p");
    assert_eq!(branches[0]["status"]["state"], "ready");
    assert!(!there.join(".branchyard/state.db").exists());
}

/// A rig of the fake agent for both sides: a lead that may spawn two
/// workers.
const TEAM: &str = r#"
version = 1
name = "team"
root = "lead"

[seats.lead]
harness = "gemini-cli"
delegates_to = ["worker"]
policy = { default = "allow", delegation_commands = true }

[seats.worker]
description = "Writes files."
instances = 2
policy = { deny = ["Edit"] }
"#;

fn result_rig(dir: &Path, purpose: &str, checked: bool) -> String {
    let path = dir.join(format!("{purpose}-{checked}.toml"));
    let check = if checked {
        "check = [\"sh\", \"-c\", \"exit 1\"]\n"
    } else {
        ""
    };
    let result = format!(
        r#"result = {{ purpose = "{purpose}", required = true, schema = {{ type = "object", required = ["answer"], properties = {{ answer = {{ type = "string" }} }}, additionalProperties = false }} }}
{check}"#
    );
    fs::write(
        &path,
        TEAM.replace("[seats.lead]\n", &format!("[seats.lead]\n{result}")),
    )
    .unwrap();
    path.display().to_string()
}

#[test]
fn rig_results_enforce_the_same_contract_in_remote_text_and_json() {
    let dir = Dir::new();
    let repo = dir.repo("remote");
    let server = Served::start(
        &dir.0,
        &[("app", &repo)],
        &["--allow-client-commands", "--allow-delegation"],
    );
    let agent = fake_agent!().display().to_string();
    for as_json in [true, false] {
        for purpose in ["report", "deliverable"] {
            let spec = result_rig(&dir.0, purpose, false);
            for (label, answer, expected) in [
                ("valid", r#"{"answer":"finding"}"#, 0),
                ("missing", "no structured result", 1),
                ("invalid", r#"{"answer":42}"#, 1),
            ] {
                let name = format!("{purpose}-{label}-{as_json}");
                let answer_file = dir.0.join(format!("{name}.json"));
                fs::write(&answer_file, answer).unwrap();
                let prompt = format!("Research\nREPLY_FILE {}", answer_file.display());
                let mut args = vec![
                    "rig",
                    "run",
                    &spec,
                    &prompt,
                    "--name",
                    &name,
                    "--command",
                    &agent,
                ];
                if as_json {
                    args.push("--json");
                }
                let output = server.by(&dir.0, &args);
                assert_eq!(
                    output.status.code(),
                    Some(expected),
                    "{}\n{}",
                    text(&output.stdout),
                    text(&output.stderr)
                );
                if as_json {
                    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
                    assert_eq!(value["rig"], "team");
                    assert_eq!(value["descendants"], serde_json::json!([]));
                    assert!(value.get("error").is_none());
                    assert_eq!(value["root"]["status"]["state"], "no_changes");
                    assert_eq!(value["root"]["turns"], 1);
                    assert_eq!(value["root"]["children"], serde_json::json!([]));
                    assert_eq!(value["root"]["result_complete"], expected == 0);
                    if expected == 0 {
                        assert_eq!(
                            value["root"]["result"],
                            serde_json::json!({"answer":"finding"})
                        );
                        assert!(value["root"]["result_event"].as_u64().is_some());
                    } else {
                        assert!(value["root"]["result"].is_null());
                        assert!(value["root"]["result_error"].is_string());
                    }
                } else {
                    let output = text(&output.stdout);
                    assert!(
                        output.contains(&format!(
                            "result {name}: {}",
                            if expected == 0 {
                                "complete"
                            } else {
                                "incomplete"
                            }
                        )),
                        "{output}"
                    );
                    if expected != 0 {
                        assert!(
                            output.contains(&format!("--remote {}", server.url)),
                            "{output}"
                        );
                        assert!(!output.contains("next: by compare"), "{output}");
                    }
                }
            }
        }
    }
    let branches = branchyard::Yard::open(&repo).unwrap().branches().unwrap();
    assert_eq!(branches.len(), 12);
    assert!(branches
        .iter()
        .all(|branch| branch.turns == 1 && branch.children.is_empty()));
}

#[test]
fn rig_remote_deliverable_checks_are_refused_before_any_submission() {
    let dir = Dir::new();
    let repo = dir.repo("remote");
    let server = Served::start(
        &dir.0,
        &[("app", &repo)],
        &["--allow-client-commands", "--allow-delegation"],
    );
    let spec = result_rig(&dir.0, "deliverable", true);
    let agent = fake_agent!().display().to_string();
    for as_json in [true, false] {
        let mut args = vec![
            "rig",
            "run",
            &spec,
            "WRITE forbidden.txt=never",
            "--command",
            &agent,
        ];
        if as_json {
            args.push("--json");
        }
        let output = server.by(&dir.0, &args);
        assert_eq!(
            output.status.code(),
            Some(4),
            "{}\n{}",
            text(&output.stdout),
            text(&output.stderr)
        );
        if as_json {
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(value["error"]["kind"], "unsupported");
        }
    }
    let token = fs::read_to_string(&server.token_file).unwrap();
    let client = branchyard_client::Client::new(&server.url, token.trim()).unwrap();
    assert!(client.repo("app").operations(None).unwrap().is_empty());
    assert!(branchyard::Yard::open(&repo)
        .unwrap()
        .branches()
        .unwrap()
        .is_empty());
    assert!(!repo.join("forbidden.txt").exists());
}

#[test]
fn rig_runs_print_what_local_ones_do() {
    let dir = Dir::new();
    let here = dir.repo("here");
    let there = dir.repo("there");
    let spec = dir.0.join("team.toml");
    fs::write(&spec, TEAM).unwrap();
    let spec = spec.display().to_string();
    let agent = fake_agent!().display().to_string();
    let prompt = [
        "SH by spawn --seat worker 'WRITE w.txt=w' --wait --json",
        "SH by integrate team-worker --json",
    ]
    .join("\n");
    let run = ["rig", "run", &spec, &prompt, "--command", &agent, "--json"];

    // A rig's root delegates, so the operator must allow delegation.
    let plain = Served::start(&dir.0, &[("app", &there)], &["--allow-client-commands"]);
    let refused = plain.by(&dir.0, &run);
    assert_eq!(refused.status.code(), Some(4));
    let refused: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(refused["error"]["kind"], "delegation_not_allowed");
    drop(plain);

    let server = Served::start(
        &dir.0,
        &[("app", &there)],
        &["--allow-client-commands", "--allow-delegation"],
    );
    let l = command(BY, &here).args(run).output().unwrap();
    let r = server.by(&dir.0, &run);
    assert!(l.status.success(), "{}", text(&l.stderr));
    assert!(
        r.status.success(),
        "{}\n{}",
        text(&r.stdout),
        text(&r.stderr)
    );
    let (lj, rj) = (json(&l.stdout, &here), json(&r.stdout, &there));
    assert_eq!(lj, rj);
    assert_eq!(rj["root"]["children"], serde_json::json!(["team-worker"]));
    assert_eq!(rj["descendants"][0]["status"]["state"], "merged");
    assert_eq!(
        command("git", &there)
            .args(["show", "by/team:w.txt"])
            .output()
            .unwrap()
            .stdout,
        b"w\n"
    );

    // Filling a seat as a person: the same JSON, and the same refusals.
    for args in [
        &[
            "spawn",
            "WRITE x.txt=x",
            "--parent",
            "team",
            "--seat",
            "worker",
            "--yes",
            "--json",
        ][..],
        &["spawn", "x", "--parent", "team", "--yes", "--json"],
        &[
            "spawn", "x", "--parent", "team", "--seat", "boss", "--yes", "--json",
        ],
        &["inspect", "team", "--json"],
    ] {
        let l = command(BY, &here).args(args).output().unwrap();
        let r = server.by(&dir.0, args);
        assert_eq!(
            l.status.code(),
            r.status.code(),
            "{args:?}\n{}",
            text(&r.stderr)
        );
        assert_eq!(json(&l.stdout, &here), json(&r.stdout, &there), "{args:?}");
    }
    let inspected: Value = serde_json::from_slice(
        &server
            .by(&dir.0, &["inspect", "team-worker-2", "--json"])
            .stdout,
    )
    .unwrap();
    assert_eq!(inspected["seat"], "worker");

    // A seat's secrets are names the operator must define, like a task's.
    let secret = dir.0.join("secret.toml");
    fs::write(
        &secret,
        TEAM.replace("name = \"team\"", "name = \"vault\"").replace(
            "instances = 2",
            "instances = 2\nisolated = true\nsecrets = [\"UNDEFINED_KEY\"]",
        ),
    )
    .unwrap();
    let secret = secret.display().to_string();
    let refused = server.by(&dir.0, &["rig", "run", &secret, "go", "--json"]);
    assert_eq!(refused.status.code(), Some(4));
    let refused: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(refused["error"]["kind"], "secret_not_allowed", "{refused}");
}

/// `by artifact` and `by scratch` against `--remote`: the same JSON as
/// local mode. Artifact ids are per-repository sequence numbers
/// (`art1`, `art2`, …), so running the same sequence of commands against
/// two freshly created, identical repositories gives identical ids too;
/// nothing needs to be scrubbed beyond what `json()` already normalizes.
#[test]
fn artifact_and_scratch_commands_print_what_local_ones_do() {
    let dir = Dir::new();
    let here = dir.repo("here");
    let there = dir.repo("there");
    let server = Served::start(&dir.0, &[("app", &there)], &["--allow-client-commands"]);

    // A branch to act as, created identically in both repositories, plus
    // an unrelated one to stand in for a sibling that needs an explicit
    // share.
    for name in ["hello", "buddy"] {
        let args = ["run", "WRITE hello.txt=hi", "--name", name, "--yes"];
        let l = local(&here, &args);
        assert!(l.status.success(), "{}", text(&l.stderr));
        let r = server.by(
            &dir.0,
            &with_agent(&args)
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
        assert!(r.status.success(), "{}", text(&r.stderr));
    }

    let payload = dir.0.join("payload.txt");
    fs::write(&payload, "shared artifact bytes\n").unwrap();
    let payload = payload.display().to_string();
    let out_local = dir.0.join("out-local.bin");
    let out_remote = dir.0.join("out-remote.bin");
    let out_local2 = dir.0.join("out-local-2.bin");
    let out_remote2 = dir.0.join("out-remote-2.bin");

    let both =
        |args: &[&str]| -> (Output, Output) { (local(&here, args), server.by(&dir.0, args)) };
    let same_json = |args: &[&str]| -> (Value, Value) {
        let (l, r) = both(args);
        assert!(
            l.status.success() && r.status.success(),
            "{args:?}\nlocal: {}\nremote: {}",
            text(&l.stderr),
            text(&r.stderr)
        );
        let (lj, rj) = (json(&l.stdout, &here), json(&r.stdout, &there));
        assert_eq!(lj, rj, "{args:?}");
        (lj, rj)
    };

    let (_, published) = same_json(&[
        "artifact",
        "publish",
        &payload,
        "--name",
        "greeting.txt",
        "--label",
        "k=v",
        "--branch",
        "hello",
        "--json",
    ]);
    let id = published["id"].as_str().unwrap().to_owned();
    same_json(&["artifact", "list", "--branch", "hello", "--json"]);

    let l = local(
        &here,
        &[
            "artifact",
            "get",
            &id,
            "--out",
            out_local.to_str().unwrap(),
            "--branch",
            "hello",
        ],
    );
    let r = server.by(
        &dir.0,
        &[
            "artifact",
            "get",
            &id,
            "--out",
            out_remote.to_str().unwrap(),
            "--branch",
            "hello",
        ],
    );
    assert!(
        l.status.success() && r.status.success(),
        "{}",
        text(&r.stderr)
    );
    assert_eq!(
        text(&l.stdout).split(" to ").next(),
        text(&r.stdout).split(" to ").next()
    );
    assert_eq!(fs::read(&out_local).unwrap(), fs::read(&payload).unwrap());
    assert_eq!(fs::read(&out_remote).unwrap(), fs::read(&payload).unwrap());

    // Refused for the unrelated branch until shared; the same error kind
    // either way.
    let denied_local = local(
        &here,
        &[
            "artifact",
            "get",
            &id,
            "--out",
            out_local2.to_str().unwrap(),
            "--branch",
            "buddy",
            "--json",
        ],
    );
    let denied_remote = server.by(
        &dir.0,
        &[
            "artifact",
            "get",
            &id,
            "--out",
            out_remote2.to_str().unwrap(),
            "--branch",
            "buddy",
            "--json",
        ],
    );
    assert_eq!(denied_local.status.code(), Some(4));
    assert_eq!(denied_remote.status.code(), Some(4));
    let (lj, rj): (Value, Value) = (
        serde_json::from_slice(&denied_local.stdout).unwrap(),
        serde_json::from_slice(&denied_remote.stdout).unwrap(),
    );
    assert_eq!(lj["error"]["kind"], rj["error"]["kind"]);

    same_json(&[
        "artifact", "share", &id, "--to", "buddy", "--branch", "hello", "--json",
    ]);
    let l = local(
        &here,
        &[
            "artifact",
            "get",
            &id,
            "--out",
            out_local2.to_str().unwrap(),
            "--branch",
            "buddy",
        ],
    );
    let r = server.by(
        &dir.0,
        &[
            "artifact",
            "get",
            &id,
            "--out",
            out_remote2.to_str().unwrap(),
            "--branch",
            "buddy",
        ],
    );
    assert!(
        l.status.success() && r.status.success(),
        "{}",
        text(&r.stderr)
    );

    // Scratch areas: create, list, lock, unlock, share.
    same_json(&["scratch", "create", "cache", "--branch", "hello", "--json"]);
    same_json(&["scratch", "list", "--branch", "hello", "--json"]);
    same_json(&["scratch", "lock", "cache", "--branch", "hello", "--json"]);
    same_json(&["scratch", "unlock", "cache", "--branch", "hello", "--json"]);
    same_json(&[
        "scratch", "share", "cache", "--to", "buddy", "--branch", "hello", "--json",
    ]);
    same_json(&["scratch", "list", "--branch", "buddy", "--json"]);

    // Outside a harness, both modes need --branch; the messages differ (no
    // harness to delegate as, in either mode) but both refuse the same way.
    let l = local(&here, &["artifact", "list"]);
    let r = server.by(&dir.0, &["artifact", "list"]);
    assert!(!l.status.success());
    assert_eq!(l.status.code(), r.status.code());
}

#[test]
fn graph_commands_print_what_local_ones_do() {
    let dir = Dir::new();
    let here = dir.repo("here");
    let there = dir.repo("there");
    let server = Served::start(
        &dir.0,
        &[("app", &there)],
        &["--allow-client-commands", "--allow-delegation"],
    );
    let both = |args: &[&str]| -> (Output, Output) {
        let l = local(&here, args);
        let r = server.by(
            &dir.0,
            &with_agent(args)
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
        (l, r)
    };
    let same_json = |args: &[&str]| -> Value {
        let (l, r) = both(args);
        assert_eq!(
            l.status.code(),
            r.status.code(),
            "{args:?}\nlocal: {}\nremote: {}",
            text(&l.stderr),
            text(&r.stderr)
        );
        let (l, r) = (json(&l.stdout, &here), json(&r.stdout, &there));
        assert_eq!(l, r, "{args:?}");
        r
    };
    // The server runs children on its own threads; wait there for them as
    // the local command already did.
    let settled = |names: &[&str]| {
        wait::until("the children to settle", || {
            let graph = json(
                &server
                    .by(&dir.0, &["graph", "show", "root", "--json"])
                    .stdout,
                &there,
            );
            let done = graph["children"].as_array().unwrap().iter().all(|c| {
                !names.contains(&c["name"].as_str().unwrap())
                    || !matches!(c["status"]["state"].as_str(), Some("running"))
            });
            if done {
                Ok(())
            } else {
                Err(graph)
            }
        });
    };
    let (l, r) = both(&["run", "say hi", "--name", "root", "--delegate", "--yes"]);
    assert!(
        l.status.success() && r.status.success(),
        "{}",
        text(&r.stderr)
    );
    assert_eq!(
        same_json(&["graph", "show", "root", "--json"])["revision"],
        0
    );
    // `bad` fails (its harness dies mid-turn) only once both sides have
    // read the statuses they print: an `EXIT` that failed at once raced the
    // local command, and `blocked` was `blocked` on one side and `waiting`
    // on the other.
    let go = dir.0.join("go");
    let edits = format!(
        r#"[{{"kind":"spawn","prompt":"WRITE lib.txt=1","name":"lib"}},
        {{"kind":"spawn","prompt":"WRITE app.txt=1","name":"app","depends_on":["lib"],"after":"integrated"}},
        {{"kind":"spawn","prompt":"SH until [ -f {go} ] || [ ! -d {dir} ]; do sleep 0.05; done; kill -9 $PPID","name":"bad"}},
        {{"kind":"spawn","prompt":"WRITE x.txt=1","name":"blocked","depends_on":["bad"]}}]"#,
        go = go.display(),
        dir = dir.0.display(),
    );
    let edits = edits.as_str();
    let apply = [
        "graph",
        "apply",
        "--parent",
        "root",
        "--edits",
        edits,
        "--expected-revision",
        "0",
        "--yes",
        "--json",
    ];
    // The local command waits for its children before it prints, so it
    // runs alongside; the remote one returns once applied.
    let local_apply = command(BY, &here)
        .args(with_agent(&apply))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let r = server.by(
        &dir.0,
        &with_agent(&apply)
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    );
    // Its parent's log notes the apply once its result is read.
    wait::until("the local apply to be noted", || {
        text(&local(&here, &["events", "root", "--json"]).stdout).contains("apply_graph")
    });
    fs::write(&go, "").unwrap();
    let l = local_apply.wait_with_output().unwrap();
    assert_eq!(
        l.status.code(),
        r.status.code(),
        "local: {}\nremote: {}",
        text(&l.stderr),
        text(&r.stderr)
    );
    let applied = json(&r.stdout, &there);
    assert_eq!(json(&l.stdout, &here), applied);
    assert_eq!(applied["revision"], 1);
    assert_eq!(applied["spawned"][1]["status"]["state"], "waiting");
    settled(&["lib", "bad", "blocked"]);
    let shown = same_json(&["graph", "show", "root", "--json"]);
    assert_eq!(shown["children"][1]["status"]["state"], "waiting");
    assert_eq!(shown["children"][3]["status"]["state"], "blocked");
    same_json(&["inspect", "app", "--json"]);
    same_json(&["inspect", "root", "--json"]);
    // Integrating the prerequisite starts its dependent, from the merge.
    let merged = same_json(&["integrate", "lib", "--json"]);
    assert_eq!(merged["target"], "by/root");
    settled(&["app"]);
    let shown = same_json(&["graph", "show", "root", "--json"]);
    assert_eq!(shown["children"][1]["status"]["state"], "ready");
    same_json(&["inspect", "app", "--json"]);
    // Refusals are the same JSON errors, and change nothing.
    for (args, kind) in [
        (
            &[
                "graph",
                "apply",
                "--parent",
                "root",
                "--edits",
                edits,
                "--expected-revision",
                "0",
                "--json",
            ][..],
            "stale_revision",
        ),
        (
            &[
                "graph",
                "apply",
                "--parent",
                "root",
                "--edits",
                r#"[{"kind":"add_dependency","dependent":"app","prerequisite":"lib"}]"#,
                "--expected-revision",
                "1",
                "--json",
            ],
            "denied",
        ),
        (
            &[
                "graph",
                "apply",
                "--parent",
                "root",
                "--edits",
                r#"[{"kind":"spawn","prompt":"x","name":"p","depends_on":["q"]},{"kind":"spawn","prompt":"y","name":"q","depends_on":["p"]}]"#,
                "--expected-revision",
                "1",
                "--json",
            ],
            "denied",
        ),
        (&["graph", "show", "nope", "--json"], "unknown_branch"),
    ] {
        let error = same_json(args);
        assert_eq!(error["error"]["kind"], kind, "{args:?}: {error}");
    }
    assert_eq!(
        same_json(&["graph", "show", "root", "--json"])["revision"],
        1
    );
}

#[test]
fn the_server_comes_from_flags_after_the_command_or_the_environment() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let server = Served::start(&dir.0, &[("app", &there)], &[]);
    let expected = text(&server.by(&dir.0, &["ls", "--json"]).stdout);
    assert_eq!(expected.trim(), "[]");
    // Global options after the command, and after its own flags.
    let after = command(BY, &dir.0)
        .args(["ls", "--json", "--remote", &server.url, "--token-file"])
        .arg(&server.token_file)
        .output()
        .unwrap();
    assert!(after.status.success(), "{}", text(&after.stderr));
    assert_eq!(text(&after.stdout), expected);
    // Only the environment, as clap's `env` reads it.
    let env = command(BY, &dir.0)
        .args(["ls", "--json"])
        .env("BRANCHYARD_REMOTE", &server.url)
        .env("BRANCHYARD_TOKEN_FILE", &server.token_file)
        .env("BRANCHYARD_REPO", "app")
        .output()
        .unwrap();
    assert!(env.status.success(), "{}", text(&env.stderr));
    assert_eq!(text(&env.stdout), expected);
    // A flag wins over its variable.
    let flag_wins = command(BY, &dir.0)
        .args(["ls", "--json", "--repo", "nope"])
        .env("BRANCHYARD_REMOTE", &server.url)
        .env("BRANCHYARD_TOKEN_FILE", &server.token_file)
        .env("BRANCHYARD_REPO", "app")
        .output()
        .unwrap();
    assert_eq!(flag_wins.status.code(), Some(2));
    // `--json` makes the refusal an envelope on standard output, and the
    // server's own error says which repository it does serve.
    let refused: Value = serde_json::from_slice(&flag_wins.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", text(&flag_wins.stdout)));
    assert_eq!(refused["error"]["kind"], "unknown_repo", "{refused}");
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("no repository named nope; this server serves ")
            && message.ends_with("serve it with `by serve --repo NAME=PATH`"),
        "{message}"
    );
    assert!(
        refused["error"]["detail"]["served"]
            .as_array()
            .unwrap()
            .contains(&Value::from("app")),
        "{refused}"
    );
    assert_eq!(text(&flag_wins.stderr), "");
}

#[test]
fn compare_works_remotely_and_local_only_commands_say_so() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let server = Served::start(&dir.0, &[("app", &there)], &["--allow-client-commands"]);
    for (name, prompt) in [("one", "WRITE a.txt=1"), ("two", "WRITE b.txt=2")] {
        let args = with_agent(&["run", prompt, "--name", name, "--yes"]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let ran = server.by(&dir.0, &args);
        assert!(ran.status.success(), "{}", text(&ran.stderr));
    }
    let table = server.by(&dir.0, &["compare", "one", "two"]);
    assert!(table.status.success(), "{}", text(&table.stderr));
    let table = text(&table.stdout);
    assert!(table.contains("UNIQUE FILES"), "{table}");
    assert!(table.lines().nth(1).unwrap().starts_with("one"), "{table}");
    let json: Value = serde_json::from_slice(
        &server
            .by(&dir.0, &["compare", "one", "two", "--json"])
            .stdout,
    )
    .unwrap();
    assert_eq!(json[1]["unique_files"], serde_json::json!(["b.txt"]));
    let show = text(&server.by(&dir.0, &["show", "one"]).stdout);
    assert!(
        show.contains("checkpoints") && show.contains("* 1  "),
        "{show}"
    );
    for args in [
        &["try", "one"][..],
        &["compare", "one", "two", "--diff", "one", "two"],
    ] {
        let refused = server.by(&dir.0, args);
        assert!(!refused.status.success(), "{args:?}");
        assert!(
            text(&refused.stderr).contains("remote mode"),
            "{args:?}: {}",
            text(&refused.stderr)
        );
    }
    for args in [&["split", "x", "--yes"][..], &["combine", "one", "two"]] {
        let refused = server.by(&dir.0, args);
        assert!(!refused.status.success(), "{args:?}");
        let said = text(&refused.stderr);
        assert!(said.contains("runs on this machine only"), "{said}");
    }
}

#[test]
fn rewind_and_fork_at_print_what_local_ones_do() {
    let dir = Dir::new();
    let here = dir.repo("here");
    let there = dir.repo("there");
    let server = Served::start(&dir.0, &[("app", &there)], &["--allow-client-commands"]);
    let both = |args: &[&str]| -> (Output, Output) {
        let l = local(&here, args);
        let r = server.by(
            &dir.0,
            &with_agent(args)
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
        (l, r)
    };
    let same = |args: &[&str]| {
        let (l, r) = both(args);
        assert_eq!(
            l.status.code(),
            r.status.code(),
            "{args:?}\nlocal: {}\nremote: {}",
            text(&l.stderr),
            text(&r.stderr)
        );
        assert_eq!(
            normalize(&text(&l.stdout), &here),
            normalize(&text(&r.stdout), &there),
            "{args:?}\nremote stderr: {}",
            text(&r.stderr)
        );
        (l, r)
    };
    same(&["run", "WRITE one.txt=1", "--name", "cp", "--yes"]);
    same(&["send", "cp", "WRITE two.txt=2", "--yes"]);

    // Back, forward and back again, as text and as JSON.
    let (_, r) = same(&["rewind", "cp", "--to", "1", "--yes"]);
    assert!(
        text(&r.stdout).starts_with("rewound cp from 2 to checkpoint 1"),
        "{}",
        text(&r.stdout)
    );
    same(&["show", "cp"]);
    same(&["diff", "cp"]);
    let (l, r) = both(&["rewind", "cp", "--to", "2", "--yes", "--json"]);
    assert!(
        l.status.success() && r.status.success(),
        "{}",
        text(&r.stderr)
    );
    assert_eq!(json(&l.stdout, &here), json(&r.stdout, &there));
    same(&["rewind", "cp", "--to", "1", "--yes"]);
    // Refused as locally: a checkpoint it does not have, and no --yes off a
    // terminal.
    let (l, r) = same(&["rewind", "cp", "--to", "9", "--yes"]);
    assert!(
        text(&r.stderr).contains("cp has no checkpoint 9"),
        "{}",
        text(&r.stderr)
    );
    assert!(text(&l.stderr).contains("cp has no checkpoint 9"));
    let (_, r) = same(&["rewind", "cp", "--to", "0"]);
    assert!(
        text(&r.stderr).contains("pass --yes"),
        "{}",
        text(&r.stderr)
    );

    // A fork at turn 1 says how its session goes on, and has turn 1's files.
    let (l, r) = same(&[
        "fork", "cp", "WHOAMI", "--at", "1", "--name", "cp-at", "--yes",
    ]);
    let line = |out: &Output| {
        text(&out.stderr)
            .lines()
            .find(|l| l.starts_with("by: forked from cp at checkpoint 1;"))
            .map(str::to_owned)
    };
    assert!(line(&r).is_some(), "{}", text(&r.stderr));
    assert_eq!(line(&l), line(&r));
    same(&["diff", "cp-at"]);
    let (_, r) = same(&["fork", "cp", "WHOAMI", "--at", "7", "--yes"]);
    assert!(!r.status.success());
}

#[test]
fn a_servers_tasks_are_listed_and_shown_remotely() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let server = Served::start(&dir.0, &[("app", &there)], &["--allow-client-commands"]);
    let args = with_agent(&["run", "WRITE a.txt=1", "--name", "one", "--yes"]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let ran = server.by(&dir.0, &args);
    assert!(ran.status.success(), "{}", text(&ran.stderr));
    let listed = server.by(&dir.0, &["task", "ls", "--json"]);
    assert!(listed.status.success(), "{}", text(&listed.stderr));
    let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
    let tasks = listed.as_array().unwrap();
    assert_eq!(tasks.len(), 1, "{listed}");
    assert_eq!(tasks[0]["attempts"][0]["name"], "one");
    assert_eq!(tasks[0]["attempts"][0]["conversation"][0], "1.jsonl");
    let id = tasks[0]["id"].as_str().unwrap();
    let shown: Value =
        serde_json::from_slice(&server.by(&dir.0, &["task", "show", id, "--json"]).stdout).unwrap();
    assert_eq!(shown["id"], id);
    // By an attempt's name too, and in `by show`.
    let table = text(&server.by(&dir.0, &["task", "ls"]).stdout);
    assert!(
        table.contains(id) && table.contains("1 (1 ready)"),
        "{table}"
    );
    let show: Value =
        serde_json::from_slice(&server.by(&dir.0, &["show", "one", "--json"]).stdout).unwrap();
    assert_eq!(show["task"]["id"], id);
    // What only the server's host can do says so.
    let refused = server.by(&dir.0, &["task", "rm", id, "--yes"]);
    assert!(!refused.status.success());
    assert!(
        text(&refused.stderr).contains("on the server's host"),
        "{}",
        text(&refused.stderr)
    );
}

#[test]
fn work_requiring_a_label_no_worker_carries_says_why_in_by_show() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let server = Served::start(
        &dir.0,
        &[("app", &there)],
        &[
            "--allow-client-commands",
            "--label",
            "linux",
            "--unclaimable-after",
            "0",
        ],
    );
    let args = with_agent(&[
        "run",
        "WRITE x.txt=1",
        "--name",
        "on-gpu",
        "--require-label",
        "gpu",
        "--yes",
    ]);
    let running = command(BY, &dir.0)
        .arg("--remote")
        .arg(&server.url)
        .arg("--token-file")
        .arg(&server.token_file)
        .args(&args)
        .stdout(Stdio::null())
        .stderr(fs::File::create(dir.0.join("run.err")).unwrap())
        .spawn()
        .unwrap();
    let mut running = Killed(running);
    let shown = wait::until("by show to say why it waits", || {
        let shown = text(&server.by(&dir.0, &["show", "on-gpu"]).stdout);
        if shown.contains("waiting") {
            Ok(shown)
        } else {
            Err(shown)
        }
    });
    assert!(shown.contains("not created yet"), "{shown}");
    assert!(shown.contains("requires  gpu"), "{shown}");
    assert!(shown.contains("no live worker carries"), "{shown}");
    // `by ls` has no row for it yet, and says so under the table.
    let listed = text(&server.by(&dir.0, &["ls"]).stdout);
    assert!(
        listed.contains(
            "queued on the server, not started yet: on-gpu (by show on-gpu shows its operation)"
        ),
        "{listed}"
    );
    let json: Value =
        serde_json::from_slice(&server.by(&dir.0, &["show", "on-gpu", "--json"]).stdout).unwrap();
    assert_eq!(json["operation"]["requires"][0], "gpu");
    assert_eq!(json["operation"]["state"], "queued");
    // The waiting `by run` says so on its standard error.
    wait::until("the run to say it is still queued", || {
        let err = fs::read_to_string(dir.0.join("run.err")).unwrap_or_default();
        if err.contains("is still queued: no live worker carries") {
            Ok(())
        } else {
            Err(err)
        }
    });
    assert!(running.0.try_wait().unwrap().is_none());
    drop(running);
    // Locally there are no workers to choose among.
    // Nor a worker to go on with the task if this one dies.
    for flag in [["--require-label", "gpu"], ["--auto-resume", "2"]] {
        let local = command(BY, &there)
            .args(with_agent(&["run", "x", flag[0], flag[1]]))
            .output()
            .unwrap();
        assert_eq!(local.status.code(), Some(2));
        let said = text(&local.stderr);
        assert!(
            said.contains(flag[0]) && said.contains("add --remote URL"),
            "{said}"
        );
    }
    let auto = ["--auto-resume", "2"];
    let made = command(BY, &there)
        .args(with_agent(&["run", "WRITE a.txt=1", "--name", "here"]))
        .output()
        .unwrap();
    assert!(made.status.success(), "{}", text(&made.stderr));
    let fan = "gemini-cli,gemini-cli-acp";
    for line in [
        &["send", "here", "x"][..],
        &["fork", "here", "x"],
        &["fan", "x", "--harness", fan],
    ] {
        let local = command(BY, &there)
            .args(with_agent(&[line, &auto].concat()))
            .output()
            .unwrap();
        let said = text(&local.stderr);
        assert_eq!(local.status.code(), Some(2), "{line:?}: {said}");
        assert!(said.contains("--auto-resume is done by"), "{said}");
    }
}

#[cfg(unix)]
/// `by serve` on the Unix socket `socket` (so a restart listens where the
/// last one did, with no port to race for), serving `root` as `app` from
/// `data`, with `extra`; and the URL it printed.
fn serve_unix(dir: &Path, socket: &Path, data: &Path, root: &Path, extra: &[&str]) -> Killed {
    let mut serve = command(BY, dir);
    serve
        .args([
            "serve",
            "--quiet",
            "--no-inventory",
            "--allow-client-commands",
            // Accepts the opt-out `with_agent` sends.
            "--allow-unapproved-tools",
        ])
        .arg("--listen-unix")
        .arg(socket)
        .arg("--data-dir")
        .arg(data)
        .arg("--repo")
        .arg(format!("app={}", root.display()))
        .args(extra);
    let mut child = serve
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(
        line.trim(),
        format!("listening on unix:{}", socket.display()),
        "the server did not start"
    );
    Killed(child)
}

/// `by --remote run` follows its operation across a restart of the server:
/// it says once that the server is gone and that the work is the server's,
/// waits, says when it answers again, and prints the result. On 27 October
/// 2026 ten real runs each ended at the restart with `by: cannot reach …`
/// and `next: start a server with by serve on that host, or fix the URL`,
/// while the server, restarted, finished their work.
#[cfg(unix)]
#[test]
fn a_run_follows_its_operation_across_a_server_restart() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let run_dir = dir.0.join("run");
    fs::create_dir(&run_dir).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let socket = run_dir.join("by.sock");
    let data = dir.0.join("data");
    // The first server carries no `gpu` label, so the run waits queued.
    let mut first = serve_unix(&dir.0, &socket, &data, &there, &[]);
    let url = format!("unix:{}", socket.display());
    let token = data.join("token");
    let err_path = dir.0.join("run.err");
    let running = command(BY, &dir.0)
        .arg("--remote")
        .arg(&url)
        .arg("--token-file")
        .arg(&token)
        .args(with_agent(&[
            "run",
            "WRITE later.txt=1",
            "--name",
            "later",
            "--require-label",
            "gpu",
            "--yes",
        ]))
        .stdout(Stdio::piped())
        .stderr(fs::File::create(&err_path).unwrap())
        .spawn()
        .unwrap();
    let runner = std::thread::spawn(move || running.wait_with_output().unwrap());
    let ls = |cwd: &Path| {
        command(BY, cwd)
            .arg("--remote")
            .arg(&url)
            .arg("--token-file")
            .arg(&token)
            .arg("ls")
            .output()
            .unwrap()
    };
    wait::until("the run to be queued", || {
        text(&ls(&dir.0).stdout).contains("not started yet: later")
    });
    // Stopped: the run's client is left with nobody to ask.
    branchyard_support::best_effort(
        "stop the first server",
        Command::new("kill")
            .args(["-TERM", &first.0.id().to_string()])
            .status(),
    );
    wait::until("the first server to exit", || {
        first.0.try_wait().unwrap().is_some()
    });
    let err = || fs::read_to_string(&err_path).unwrap_or_default();
    wait::until("the run to say the server is gone", || {
        err().contains("the server keeps operation")
    });
    // Restarted with the label: it claims the queued run and runs it.
    let _second = serve_unix(&dir.0, &socket, &data, &there, &["--label", "gpu"]);
    let ran = runner.join().unwrap();
    let (out, err) = (text(&ran.stdout), err());
    assert!(ran.status.success(), "{out}\n{err}");
    assert!(
        err.contains("(Ctrl-C stops watching, not the work)"),
        "{err}"
    );
    assert!(err.contains("answers again"), "{err}");
    assert!(!err.contains("next: start a server"), "{err}");
    assert!(out.contains("wrote later.txt"), "{out}");
    assert!(out.contains("status     ready"), "{out}");
}

/// A send to a branch with a private home says the harness runs there, as
/// a local `by send` does, though the send's own flags ask for nothing.
#[test]
fn a_send_to_an_isolated_branch_says_it_keeps_its_private_home() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let server = Served::start(&dir.0, &[("app", &there)], &["--allow-client-commands"]);
    let run = server.by(
        &dir.0,
        &with_agent(&[
            "run",
            "WRITE a.txt=1",
            "--name",
            "iso",
            "--isolated",
            "--yes",
        ])
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>(),
    );
    assert!(run.status.success(), "{}", text(&run.stderr));
    let send = server.by(
        &dir.0,
        &with_agent(&["send", "iso", "WRITE b.txt=2", "--yes"])
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    );
    assert!(send.status.success(), "{}", text(&send.stderr));
    let said = text(&send.stderr);
    assert!(
        said.contains("harnesses run as the server's user with a private HOME"),
        "{said}"
    );
    assert!(!said.contains("in the server's own HOME"), "{said}");
}

/// A child killed when dropped.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        branchyard_support::best_effort("kill the test child", self.0.kill());
        branchyard_support::best_effort("reap the test child", self.0.wait());
    }
}

/// `--priority` reaches the server's queue, and `by stats` summarizes the
/// branches locally (with the turns' outcomes from the event store) and
/// remotely (with the server's queue by priority); locally `--priority` is
/// refused, since there is no queue.
#[test]
fn priority_reaches_the_queue_and_by_stats_summarizes_it() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let server = Served::start(
        &dir.0,
        &[("app", &there)],
        &["--allow-client-commands", "--label", "linux"],
    );
    let done = server.by(
        &dir.0,
        &with_agent(&[
            "run",
            "WRITE a.txt=1",
            "--name",
            "done",
            "--priority",
            "-3",
            "--yes",
        ])
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>(),
    );
    assert!(done.status.success(), "{}", text(&done.stderr));
    // Requires a label no worker carries: it stays queued, at priority 7.
    let args = with_agent(&[
        "run",
        "WRITE x.txt=1",
        "--name",
        "queued",
        "--require-label",
        "gpu",
        "--priority",
        "7",
        "--yes",
    ]);
    let running = command(BY, &dir.0)
        .arg("--remote")
        .arg(&server.url)
        .arg("--token-file")
        .arg(&server.token_file)
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let running = Killed(running);
    let stats = wait::until("the operation to be queued", || {
        let out = server.by(&dir.0, &["stats", "--json"]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let stats: Value = serde_json::from_slice(&out.stdout).unwrap();
        if stats["queue"]["queued"]["7"] == 1 {
            Ok(stats)
        } else {
            Err(stats)
        }
    });
    assert_eq!(stats["branches"]["ready"], 1, "{stats}");
    assert_eq!(stats["turns"]["gemini-cli"], 1, "{stats}");
    let shown = text(&server.by(&dir.0, &["stats"]).stdout);
    assert!(
        shown.contains("queue     1 queued (priority 7: 1)"),
        "{shown}"
    );
    drop(running);

    // Locally: no queue, so no priority; the stats read the event store.
    let refused = local(&there, &["run", "x", "--priority", "2"]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(text(&refused.stderr).contains("add --remote URL"));
    let out = local(&there, &["run", "WRITE b.txt=1", "--name", "here", "--yes"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    // The server's SQLite state is the repository's own, so the branch
    // it ran counts here too.
    let stats: Value = serde_json::from_slice(&local(&there, &["stats", "--json"]).stdout).unwrap();
    assert_eq!(stats["branches"]["ready"], 2, "{stats}");
    assert_eq!(stats["outcomes"]["completed"], 2, "{stats}");
    assert_eq!(stats["turn_seconds"]["count"], 2, "{stats}");
    assert!(stats.get("queue").is_none(), "{stats}");
    let bad = local(&there, &["run", "x", "--priority", "11"]);
    assert_eq!(bad.status.code(), Some(2), "{}", text(&bad.stderr));
}

#[test]
fn plan_and_knowledge_commands_work_against_a_server() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let server = Served::start(&dir.0, &[("app", &there)], &["--allow-client-commands"]);
    let by = |args: &[&str]| -> Output {
        let args = with_agent(args);
        server.by(&dir.0, &args.iter().map(String::as_str).collect::<Vec<_>>())
    };
    let ok_json = |args: &[&str]| -> Value {
        let out = by(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // A planned run waits on the server; its plan is shown and approved
    // with an edit made here, in this machine's editor.
    let out = by(&[
        "run",
        "Mark it PERMISSION WRITE marker.txt=x",
        "--name",
        "planned",
        "--plan",
        "--yes",
    ]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let plan = ok_json(&["plan", "show", "planned", "--json"]);
    assert_eq!(plan["phase"], "awaiting", "{plan}");
    let editor = "sh -c 'printf \"WRITE edited.txt=1\" > \"$0\"'";
    let approved = ok_json(&[
        "plan", "approve", "planned", "--edit", "--editor", editor, "--yes", "--json",
    ]);
    assert_eq!(approved["status"]["state"], "ready", "{approved}");
    let show = ok_json(&["show", "planned", "--json"]);
    assert_eq!(show["plan"]["phase"], "approved", "{show}");

    // Knowledge: added and adopted as the server's caller, then given to
    // the server's next task.
    let added = ok_json(&["knowledge", "add", "Keep commits small.", "--json"]);
    assert_eq!(added["status"], "adopted", "{added}");
    let proposed = ok_json(&[
        "knowledge",
        "add",
        "Notes are dated.",
        "--propose",
        "--json",
    ]);
    let id = proposed["id"].as_u64().unwrap().to_string();
    let list = ok_json(&["knowledge", "list", "--status", "proposed", "--json"]);
    assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
    ok_json(&["knowledge", "adopt", &id, "--json"]);
    let markdown = text(&by(&["knowledge", "export"]).stdout);
    assert!(markdown.contains("Notes are dated."), "{markdown}");
    let out = by(&["run", "SHOW_INSTRUCTIONS", "--name", "told", "--yes"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let log = text(&by(&["log", "told"]).stdout);
    assert!(
        log.contains(&format!("knowledge #{}, #{id}", added["id"])),
        "{log}"
    );
    // A harness distiller runs only where its harness does.
    let refused = by(&["knowledge", "distill", "told", "--harness", "gemini-cli"]);
    assert!(!refused.status.success());
}

#[test]
fn by_services_lists_a_servers_fleet_and_the_local_registry_finds_by_serve() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let mut server = Served::start(&dir.0, &[("app", &there)], &[]);
    // Over the API: the server itself and its dispatcher, as a worker.
    let out = server.by(&dir.0, &["services", "--json"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let listed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let kinds: Vec<&str> = listed["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["kind"].as_str().unwrap())
        .collect();
    assert!(
        kinds.contains(&"server") && kinds.contains(&"worker"),
        "{kinds:?}"
    );
    let out = server.by(&dir.0, &["services", "--kind", "server"]);
    assert!(
        text(&out.stdout).contains(&server.url),
        "{}",
        text(&out.stdout)
    );
    // On this machine, without --remote: the repository's own registry
    // has the server that serves it.
    let local = command(BY, &there)
        .args(["services", "--kind", "server", "--json"])
        .output()
        .unwrap();
    assert!(local.status.success(), "{}", text(&local.stderr));
    let here: Value = serde_json::from_slice(&local.stdout).unwrap();
    assert_eq!(
        here["services"][0]["endpoints"][0]["url"],
        server.url.as_str()
    );
    assert_eq!(here["services"][0]["capabilities"]["repo"], "app");
    // A clean stop deregisters it.
    server.stop();
    let after = command(BY, &there)
        .args(["services", "--kind", "server", "--json"])
        .output()
        .unwrap();
    let after: Value = serde_json::from_slice(&after.stdout).unwrap();
    assert_eq!(after["services"], serde_json::json!([]));
}

/// The built `by` in `cwd`, with JSON `input` on stdin and `env` set:
/// its output and how long it took. It must exit 0.
fn session(cwd: &Path, args: &[&str], input: &Value, env: &[(&str, String)]) -> (String, Duration) {
    use std::io::Write as _;
    let mut command = command(BY, cwd);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    let started = std::time::Instant::now();
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let took = started.elapsed();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    (text(&out.stdout), took)
}

/// The additionalContext of a hook's output, or `None` when it printed
/// nothing.
#[allow(clippy::unwrap_in_result)] // tests: a panic is the failure report
fn context(out: &str) -> Option<String> {
    if out.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(out).unwrap();
    Some(
        value["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_owned(),
    )
}

/// A Claude Code session in a repository whose branches a server runs:
/// its hook and status line ask the server, keep their cursor in the
/// repository's own `.branchyard/hooks/`, and create nothing else there.
#[test]
fn a_session_hook_and_status_line_ask_the_server() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let here = dir.repo("here");
    let server = Served::start(&dir.0, &[("app", &there)], &["--allow-client-commands"]);
    let env = [
        ("BRANCHYARD_REMOTE", server.url.clone()),
        (
            "BRANCHYARD_TOKEN_FILE",
            server.token_file.display().to_string(),
        ),
    ];
    let input = serde_json::json!({"session_id": "s1", "cwd": here, "prompt": "go"});
    let hook = |event: &str| context(&session(&here, &["hook", event], &input, &env).0);
    assert_eq!(hook("session-start"), None);
    assert!(here.join(".branchyard/hooks/s1.json").is_file());
    let made: Vec<_> = fs::read_dir(here.join(".branchyard"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(made, ["hooks"]);

    let args = with_agent(&["run", "WRITE p.txt=1", "--name", "p", "--yes"]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = server.by(&here, &args);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let said = hook("user-prompt-submit").unwrap();
    assert!(
        said.contains("- p: ready to merge, 1 file changed: by diff p, then by merge p"),
        "{said}"
    );
    // Told once.
    assert_eq!(hook("user-prompt-submit"), None);

    let line = serde_json::json!({"workspace": {"current_dir": here}});
    assert_eq!(
        session(&here, &["statusline"], &line, &env).0,
        "by: 1 ready\n"
    );
    // `[remote]` in branchyard.toml says the same as the variables.
    fs::write(
        here.join("branchyard.toml"),
        format!(
            "[remote]\nurl = \"{}\"\ntoken_file = \"{}\"\n",
            server.url,
            server.token_file.display()
        ),
    )
    .unwrap();
    assert_eq!(
        session(&here, &["statusline"], &line, &[]).0,
        "by: 1 ready\n"
    );
}

/// A root on the server that asked the person is put to the session and
/// counted as asking; `by inbox` and `by answer ID` without `--as` reach the
/// person's inbox on the server, and once it is answered the hook and the
/// status line drop the question.
#[test]
fn a_session_hook_hears_a_question_to_you_from_the_server() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let here = dir.repo("here");
    let server = Served::start(
        &dir.0,
        &[("app", &there)],
        &["--allow-client-commands", "--allow-delegation"],
    );
    let env = [
        ("BRANCHYARD_REMOTE", server.url.clone()),
        (
            "BRANCHYARD_TOKEN_FILE",
            server.token_file.display().to_string(),
        ),
    ];
    let args = with_agent(&["run", "say hi", "--name", "root", "--delegate", "--yes"]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = server.by(&here, &args);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let asked = server.by(&here, &["ask", "Which database?", "--as", "root", "--json"]);
    assert!(asked.status.success(), "{}", text(&asked.stderr));
    let id = json(&asked.stdout, &there)["message"]["id"].to_string();

    let input = serde_json::json!({"session_id": "s1", "cwd": here, "prompt": "go"});
    let hook = |event: &str| context(&session(&here, &["hook", event], &input, &env).0);
    let said = hook("session-start").unwrap();
    assert!(
        said.contains(&format!(
            "- root asks you #{id}: \"Which database?\". Answer: by answer {id} \"TEXT\""
        )),
        "{said}"
    );
    let line = serde_json::json!({"workspace": {"current_dir": here}});
    let status = || session(&here, &["statusline"], &line, &env).0;
    assert_eq!(status(), "by: 1 asking\n");

    let listed = server.by(&here, &["inbox"]);
    assert!(
        text(&listed.stdout).starts_with(&format!("#{id} question from root")),
        "{}",
        text(&listed.stdout)
    );
    let answered = server.by(&here, &["answer", &id, "Postgres"]);
    assert!(answered.status.success(), "{}", text(&answered.stderr));
    assert!(!status().contains("asking"), "{}", status());
    assert!(
        hook("user-prompt-submit").is_none_or(|said| !said.contains("asks you")),
        "the answered question is told again"
    );
}

/// A server that closes the connection unanswered, or never answers:
/// nothing printed, exit 0, inside the hook's two seconds.
#[test]
fn a_session_hook_against_a_server_that_is_down_prints_nothing_in_time() {
    let dir = Dir::new();
    let here = dir.repo("here");
    let token = dir.0.join("token");
    fs::write(&token, "secret\n").unwrap();
    use branchyard_testkit::{MockHttp, Response};
    // Closes each connection unanswered, and reads each request then
    // never answers.
    let closing = MockHttp::start(|_| Response::close());
    let silent = MockHttp::start(|_| Response::hang());
    let input = serde_json::json!({"session_id": "s1", "cwd": here});
    for url in [closing.url(), silent.url()] {
        let env = [
            ("BRANCHYARD_REMOTE", url.clone()),
            ("BRANCHYARD_TOKEN_FILE", token.display().to_string()),
        ];
        for args in [&["hook", "session-start"][..], &["statusline"]] {
            let (out, took) = session(&here, args, &input, &env);
            assert_eq!(out, "", "{url} {args:?}");
            // Contract: the hook gives up after its 2 s deadline
            // (`hook_cmd::DEADLINE`) and prints nothing. `took` also holds
            // the start and exit of an instrumented `by`; the 3 s of margin
            // is for that on a loaded runner, and still far from a hook
            // that waits on a server which never answers.
            assert!(
                took < wait::scaled(Duration::from_secs(5)),
                "{url} {args:?}: {took:?}"
            );
        }
    }
    closing.finish();
    silent.finish();
}

/// `by serve` keeping its state in PostgreSQL, with `[serve] config` in
/// the served repository's `branchyard.toml`: a session there reads the
/// server's store. Runs with the `postgres` feature when
/// `BY_TEST_POSTGRES_URL` is set.
#[cfg(feature = "postgres")]
#[test]
fn a_session_hook_reads_a_servers_postgres_store() {
    let Some(url) = std::env::var("BY_TEST_POSTGRES_URL")
        .ok()
        .filter(|u| !u.is_empty())
    else {
        eprintln!("skipped: set BY_TEST_POSTGRES_URL to run the PostgreSQL hook test");
        return;
    };
    let dir = Dir::new();
    let there = dir.repo("there");
    // A repository name no other run uses, since it scopes the state.
    let name = format!("hook-pg-{}", std::process::id());
    let mut repos = serde_json::Map::new();
    repos.insert(name, Value::from(there.display().to_string()));
    let config = dir.0.join("server.json");
    fs::write(
        &config,
        serde_json::json!({
            "repos": repos,
            "data_dir": dir.0.join("pg-data"),
            "database": url,
            "tokens": [{"name": "t", "token": "hook-test-token-0123"}],
            "allow_client_commands": true,
        })
        .to_string(),
    )
    .unwrap();
    // A file holding a token must be the owner's alone, or the server warns.
    fs::set_permissions(&config, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    fs::write(
        there.join("branchyard.toml"),
        format!("[serve]\nconfig = \"{}\"\n", config.display()),
    )
    .unwrap();
    let mut server = Served::start(&dir.0, &[], &["--config", &config.display().to_string()]);
    server.token_file = dir.0.join("client.token");
    fs::write(&server.token_file, "hook-test-token-0123\n").unwrap();
    let input = serde_json::json!({"session_id": "s1", "cwd": there});
    let hook = |event: &str| context(&session(&there, &["hook", event], &input, &[]).0);
    assert_eq!(hook("session-start"), None);
    let args = with_agent(&["run", "WRITE p.txt=1", "--name", "p", "--yes"]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = server.by(&dir.0, &args);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!there.join(".branchyard/state.db").exists());
    let said = hook("user-prompt-submit").unwrap();
    assert!(
        said.contains("- p: ready to merge, 1 file changed: by diff p, then by merge p"),
        "{said}"
    );
    assert_eq!(hook("user-prompt-submit"), None);
    assert_eq!(
        session(&there, &["statusline"], &input, &[]).0,
        "by: 1 ready\n"
    );
}

/// `by run --remote --env ID` runs on the operator's execution preset: the
/// server's harness command and the preset's worker label, not the
/// client's; an unknown preset and a client `--command` are refused; and
/// `--env` is refused where nothing starts on a preset.
#[test]
fn run_env_runs_on_the_servers_execution_preset() {
    let dir = Dir::new();
    let there = dir.repo("there");
    let config = dir.0.join("presets.json");
    fs::write(
        &config,
        serde_json::to_vec(&serde_json::json!({
            "harness_commands": { "gemini-cli": [fake_agent!()] },
            "execution_presets": [
                {"id": "pool", "label": "Labelled pool", "provider": {"kind": "local"},
                 "harnesses": [{"harness": "gemini-cli"}], "require_labels": ["preset-pool"]}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let config = config.display().to_string();
    let server = Served::start(
        &dir.0,
        &[("app", &there)],
        &["--config", &config, "--label", "preset-pool"],
    );
    let by = |args: &[&str]| {
        command(BY, &dir.0)
            .arg("--remote")
            .arg(&server.url)
            .arg("--token-file")
            .arg(&server.token_file)
            .args(args)
            .output()
            .unwrap()
    };
    let ran = by(&[
        "run",
        "WRITE env.txt=preset",
        "--name",
        "on-env",
        "--env",
        "pool",
        "--yes",
    ]);
    assert!(ran.status.success(), "{}", text(&ran.stderr));
    let shown: Value = serde_json::from_slice(&by(&["show", "on-env", "--json"]).stdout).unwrap();
    assert_eq!(shown["harness"], "gemini-cli", "{shown}");
    let changed = text(&by(&["diff", "on-env"]).stdout);
    assert!(changed.contains("env.txt"), "{changed}");

    let unknown = by(&["run", "x", "--env", "nope", "--yes"]);
    assert!(!unknown.status.success());
    assert!(
        text(&unknown.stderr).contains("no execution preset nope"),
        "{}",
        text(&unknown.stderr)
    );
    let command_too = by(&with_agent(&["run", "x", "--env", "pool", "--yes"])
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>());
    assert!(!command_too.status.success());
    assert!(
        text(&command_too.stderr).contains("preset supplies them"),
        "{}",
        text(&command_too.stderr)
    );
    let fork = by(&["fork", "on-env", "again", "--env", "pool", "--yes"]);
    assert_eq!(fork.status.code(), Some(2), "{}", text(&fork.stderr));
    assert!(
        text(&fork.stderr).contains("by run --env ID"),
        "{}",
        text(&fork.stderr)
    );

    let local = command(BY, &there)
        .args(with_agent(&["run", "x", "--env", "pool"]))
        .output()
        .unwrap();
    assert_eq!(local.status.code(), Some(2));
    assert!(
        text(&local.stderr).contains("add --remote URL"),
        "{}",
        text(&local.stderr)
    );
}
