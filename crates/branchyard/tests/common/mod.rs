//! Temporary repositories and the fake ACP agent, for hermetic engine tests.
//! Requires `git` and `sh`; runs no real harness and makes no network calls.

#![allow(dead_code)]
#![allow(clippy::unwrap_used)] // tests: a panic is the failure report
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Once;

use branchyard::{Activity, Event, RecordedEvent, TaskBuilder, TaskOptions, Yard};

// The engine runs these in sandboxes with a cleaned environment, so they
// are built without coverage instrumentation (see `built_uninstrumented`).
pub use branchyard_testkit::fake_agent_here_uninstrumented as fake_agent;

/// The `branchyard-bridge` binary, built once per target directory.
pub fn bridge_binary() -> &'static Path {
    branchyard_testkit::built_uninstrumented(
        "branchyard-bridge",
        "branchyard-bridge",
        &std::env::current_exe().unwrap(),
    )
}

/// The `branchyard-mcp` binary, built once per target directory: the stdio
/// server a sandboxed turn's delegation endpoint runs on this host.
pub fn mcp_server() -> &'static Path {
    branchyard_testkit::built(
        "branchyard-mcp",
        "branchyard-mcp",
        &std::env::current_exe().unwrap(),
    )
}

static HERMETIC: Once = Once::new();

/// A temporary directory holding a repository at `repo/` with one commit
/// on `main`. Removed on drop.
pub struct Fixture {
    pub dir: PathBuf,
    pub root: PathBuf,
    pub yard: Yard,

    _scratch: branchyard_testkit::Scratch,
}

impl Fixture {
    pub fn new() -> Fixture {
        HERMETIC.call_once(|| {
            // Keep the host's git configuration out, set a nested-session
            // marker the engine must strip and a variable it must pass on.
            // Nothing that changes where the engine itself talks to is set
            // here (a `BRANCHYARD_REMOTE`, say): that would reach every test
            // in the binary. `engine_env.rs` sets its own.
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            std::env::set_var("CLAUDECODE", "1");
            std::env::set_var("BY_TEST_VISIBLE", "yes");
        });
        // Build the agent before any test body runs. The first build can
        // recompile dependencies (a single-package build unifies features
        // differently from `cargo test --workspace`), which must not count
        // against a test's own timing.
        fake_agent();
        let scratch = branchyard_testkit::Scratch::new("sdk");
        let dir = scratch.path().to_path_buf();
        fs::create_dir_all(dir.join("repo")).unwrap();
        let root = dir.join("repo");
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["config", "user.email", "test@localhost"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "initial"]);
        let yard = Yard::open(&root).unwrap();
        Fixture {
            dir,
            root,
            yard,
            _scratch: scratch,
        }
    }

    pub fn git(&self, args: &[&str]) -> String {
        git(&self.root, args)
    }

    /// Have git lose the commit that `by/<name>` is at.
    pub fn lose(&self, name: &str) {
        let refs = self.root.join(".git/refs/heads/by");
        // Git may have packed them all.
        fs::create_dir_all(&refs).unwrap();
        fs::write(refs.join(name), format!("{}\n", "12".repeat(20))).unwrap();
    }

    /// Options that run the fake agent through an ACP profile.
    /// A Gemini CLI turn driven by the fake agent, which has no permission
    /// system of its own. Gemini CLI keeps a restricting policy only in a
    /// home Branchyard prepares, so a local turn in the test's own home lets
    /// the harness's permissions decide (`unapproved_tools`): there are none.
    pub fn options(&self) -> TaskOptions {
        TaskOptions {
            harness: Some("gemini-cli".into()),
            command: Some(vec![fake_agent().display().to_string()]),
            unapproved_tools: true,
            ..TaskOptions::default()
        }
    }

    pub fn task(&self, prompt: &str) -> TaskBuilder {
        self.yard.task(prompt).options(self.options())
    }
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// The text the harness sent, joined.
pub fn text(events: &[RecordedEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match &e.activity {
            Activity::Harness(Event::MessageDelta { text, .. }) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Change a branch's stored record in `.branchyard/state.db` directly,
/// standing in for state the engine did not write.
pub fn edit_record(root: &Path, name: &str, edit: impl FnOnce(&mut serde_json::Value)) {
    let db = rusqlite::Connection::open(root.join(".branchyard/state.db")).unwrap();
    let text: String = db
        .query_row("SELECT record FROM branches WHERE name = ?1", [name], |r| {
            r.get(0)
        })
        .unwrap();
    let mut record: serde_json::Value = serde_json::from_str(&text).unwrap();
    edit(&mut record);
    db.execute(
        "UPDATE branches SET record = ?2 WHERE name = ?1",
        [name, &record.to_string()],
    )
    .unwrap();
}

/// Whether `answer`, an echoed prompt, names the turn's tools: by the path
/// of their index, or in the words used when that path is too long for the
/// line (macOS's temporary directories).
pub fn names_its_tools(answer: &str) -> bool {
    let index = [
        "/.branchyard/tools/INDEX.md",
        "INDEX.md in .branchyard/tools of your home",
    ];
    index.iter().any(|named| answer.contains(named)) && answer.contains("bin/tools search")
}

/// A branch's stored record, as JSON.
pub fn stored_record(root: &Path, name: &str) -> serde_json::Value {
    let db = rusqlite::Connection::open(root.join(".branchyard/state.db")).unwrap();
    let text: String = db
        .query_row("SELECT record FROM branches WHERE name = ?1", [name], |r| {
            r.get(0)
        })
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

/// Panic unless every branch's record agrees with its event log
/// (`Yard::drift`): what each test that drives a write path checks last.
pub fn assert_no_drift(yard: &branchyard::Yard) {
    let drift = yard.drift(None).unwrap();
    assert!(drift.is_empty(), "records and logs disagree: {drift:?}");
}

/// Qualifies an ignored child-test name for `--exact` re-execution of the
/// current test binary, whether the caller's file is compiled standalone or
/// as a module inside `tests/it.rs`.
pub fn child_test_name(module_path: &str, name: &str) -> String {
    match module_path.split_once("::") {
        Some((_, rest)) if !rest.is_empty() => format!("{rest}::{name}"),
        _ => name.to_string(),
    }
}

/// Run the ignored test `child` of this binary in a process of its own, on
/// the repository at `root` (`BY_CHILD_ROOT`), and see it abort where the
/// `BRANCHYARD_FAULT` in `env` says.
pub fn crash(child: &str, root: &Path, env: &[(&str, &str)]) {
    let status = Command::new(std::env::current_exe().unwrap())
        .args([child, "--exact", "--ignored", "--test-threads=1"])
        .env("BY_CHILD_ROOT", root)
        .envs(env.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success(), "the child was meant to abort");
}
