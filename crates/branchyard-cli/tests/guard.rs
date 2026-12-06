//! The file guard through the built `by` (docs/modes.md#the-file-guard):
//! `--permissions edit-worktree` and `read-only` said before the run, held
//! below the fake agent (whose `WRITE` and `SH` ask no permission, as a
//! harness that routes nothing to Branchyard), and recorded on the branch
//! for `by show`, `by inspect` and `by ls --json`; `--yes` unguarded; a
//! delegating harness whose `by spawn` reaches the engine from inside the
//! guard, and a child guarded in its own worktree; your own HOME holding
//! the repository, which no guard can carve out, run unguarded and said
//! so, and the same run `--isolated` guarded; a host without the
//! guard (`BRANCHYARD_GUARD=off`) saying so in one note and running
//! unguarded; `by doctor`'s `host.landlock` row. Hermetic: the fake agent,
//! git and `sh`.
//!
//! The guarded cases skip, printing why, on a host without Landlock.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
use std::process::Output;

use serde_json::{json, Value};

fn repo() -> branchyard_testkit::Repo {
    branchyard_testkit::repo!()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Whether this host can hold a harness's writes; says why not when not.
fn guarded(test: &str) -> bool {
    match branchyard::guard::support() {
        Ok(_) => true,
        Err(why) => {
            eprintln!("SKIPPED {test}: no file guard on this host: {why}");
            false
        }
    }
}

/// The harness's reply on `branch`'s turns, joined.
fn reply(repo: &branchyard_testkit::Repo, branch: &str) -> String {
    repo.json(&["log", branch, "--json"])
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["event"]["type"] == "message_delta")
        .map(|e| e["event"]["text"].as_str().unwrap().to_owned())
        .collect()
}

/// The `by: guard:` or `by: note:` line a run printed about the guard.
fn guard_line(out: &Output) -> Option<String> {
    stderr(out)
        .lines()
        .find(|l| l.starts_with("by: guard:") || l.contains("no file guard"))
        .map(str::to_owned)
}

#[test]
fn edit_worktree_and_read_only_are_held_said_and_recorded() {
    if !guarded("edit_worktree_and_read_only_are_held_said_and_recorded") {
        return;
    }
    let repo = repo();
    let edits = repo.by_agent(&[
        "run",
        "WRITE inside.txt=in WRITE ../outside.txt=out",
        "--name",
        "edits",
        "--permissions",
        "edit-worktree",
    ]);
    assert!(edits.status.success(), "{}", stderr(&edits));
    assert_eq!(
        guard_line(&edits).as_deref(),
        Some(
            "by: guard: landlock (edit-worktree): the harness can write only in its worktree, \
             its git directory, your own HOME, its temporary directory and /dev"
        )
    );
    let said = reply(&repo, "edits");
    assert!(said.contains("wrote inside.txt"), "{said}");
    assert!(
        said.contains("write ../outside.txt failed: Permission denied"),
        "{said}"
    );
    assert!(!repo.root.join(".branchyard/worktrees/outside.txt").exists());

    let shown = repo.json(&["show", "edits", "--json"]);
    assert_eq!(shown["status"]["state"], "ready");
    assert_eq!(shown["guard"]["kind"], "landlock");
    assert_eq!(shown["guard"]["preset"], "edit-worktree");
    assert_eq!(shown["guard"]["enforcement"], "enforced");
    let writable: Vec<&str> = shown["guard"]["writable"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    assert_eq!(writable[0], shown["worktree"].as_str().unwrap());
    assert!(writable.contains(&"/dev"), "{writable:?}");
    let text = stdout(&repo.ok(&["show", "edits"]));
    assert!(
        text.lines().any(|l| l.starts_with("guard")
            && l.contains("landlock (edit-worktree, ABI ")
            && l.contains("enforced")
            && l.ends_with("writes only in its worktree, its git directory, HOME, its temporary directory and /dev")),
        "{text}"
    );
    assert_eq!(
        repo.json(&["inspect", "edits", "--json"])["guard"],
        shown["guard"]
    );
    let list = repo.json(&["ls", "--json"]);
    assert_eq!(list[0]["guard"], shown["guard"]);

    let reads = repo.by_agent(&[
        "run",
        "WRITE notes.txt=x",
        "--name",
        "reads",
        "--permissions",
        "read-only",
        "--isolated",
    ]);
    assert!(reads.status.success(), "{}", stderr(&reads));
    let line = guard_line(&reads).unwrap();
    assert!(
        line.starts_with("by: guard: landlock (read-only):"),
        "{line}"
    );
    assert!(line.contains("its private HOME"), "{line}");
    assert!(line.ends_with("not its worktree"), "{line}");
    let said = reply(&repo, "reads");
    assert!(
        said.contains("write notes.txt failed: Permission denied"),
        "{said}"
    );
    let shown = repo.json(&["show", "reads", "--json"]);
    assert_eq!(shown["status"]["state"], "no_changes");
    assert_eq!(shown["guard"]["preset"], "read-only");
    assert_eq!(shown["guard"]["enforcement"], "enforced");
    let home = repo.root.join(".branchyard/homes/reads");
    assert_eq!(shown["guard"]["writable"][0], home.display().to_string());
}

#[test]
fn yes_runs_unguarded_and_the_record_says_why() {
    let repo = repo();
    let out = repo.by_agent(&["run", "WRITE ../free.txt=out", "--name", "free", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(guard_line(&out), None, "{}", stderr(&out));
    assert!(repo.root.join(".branchyard/worktrees/free.txt").exists());
    assert_eq!(
        repo.json(&["show", "free", "--json"])["guard"],
        json!({
            "kind": "none",
            "reason": "no permission preset names a file scope (--yes, --ask and explicit rules name none)",
            "enforcement": "advisory"
        })
    );
    let text = stdout(&repo.ok(&["show", "free"]));
    assert!(
        text.lines()
            .any(|l| l.starts_with("guard") && l.contains("none (advisory): no permission preset")),
        "{text}"
    );
}

/// Landlock grants everything beneath a writable path: with your own HOME
/// holding the repository, a guard that kept HOME writable would hold
/// nothing. The run says so and records why instead of claiming a guard;
/// `--isolated`, whose private HOME holds only itself, is guarded.
#[test]
fn a_home_that_holds_the_repository_is_not_claimed_as_guarded() {
    if !guarded("a_home_that_holds_the_repository_is_not_claimed_as_guarded") {
        return;
    }
    let mut repo = repo();
    // The scratch directory holds the repository at `repo/`.
    let home = repo.dir.display().to_string();
    repo.set_env("HOME", &home);
    let out = repo.by_agent(&[
        "run",
        "WRITE ../loose.txt=out",
        "--name",
        "loose",
        "--permissions",
        "edit-worktree",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let said = format!(
        "your HOME ({}) holds this repository, and a guard that lets the harness write in HOME \
         would let it write the repository too; --isolated gives it a private HOME the guard \
         can hold",
        repo.dir.display()
    );
    assert_eq!(
        guard_line(&out).as_deref(),
        Some(
            format!(
                "by: note: no file guard for this run: {said}; --permissions edit-worktree \
                 decides only the tool calls the harness asks Branchyard about"
            )
            .as_str()
        ),
        "{}",
        stderr(&out)
    );
    assert!(!stderr(&out).contains("by: guard:"), "{}", stderr(&out));
    // Unguarded, as it said: the write beside the worktree landed.
    assert!(repo.root.join(".branchyard/worktrees/loose.txt").exists());
    assert_eq!(
        repo.json(&["show", "loose", "--json"])["guard"],
        json!({"kind": "none", "reason": said, "enforcement": "advisory"})
    );

    // With a private HOME the same run is held.
    let out = repo.by_agent(&[
        "run",
        "WRITE ../held.txt=out",
        "--name",
        "held",
        "--permissions",
        "edit-worktree",
        "--isolated",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let line = guard_line(&out).unwrap();
    assert!(
        line.starts_with("by: guard: landlock (edit-worktree)"),
        "{line}"
    );
    assert!(
        reply(&repo, "held").contains("write ../held.txt failed: Permission denied"),
        "{}",
        reply(&repo, "held")
    );
    assert_eq!(
        repo.json(&["show", "held", "--json"])["guard"]["kind"],
        "landlock"
    );
}

#[test]
fn a_host_without_the_guard_says_so_once_and_runs_unguarded() {
    let mut repo = repo();
    repo.set_env("BRANCHYARD_GUARD", "off");
    let out = repo.by_agent(&[
        "run",
        "WRITE ../loose.txt=out",
        "--name",
        "loose",
        "--permissions",
        "edit-worktree",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stderr(&out);
    let notes: Vec<&str> = text.lines().filter(|l| l.contains("file guard")).collect();
    assert_eq!(
        notes,
        [
            "by: note: no file guard on this host (BRANCHYARD_GUARD=off turns it off): \
          --permissions edit-worktree decides only the tool calls the harness asks Branchyard \
          about"
        ],
        "{text}"
    );
    assert!(repo.root.join(".branchyard/worktrees/loose.txt").exists());
    assert_eq!(
        repo.json(&["show", "loose", "--json"])["guard"],
        json!({
            "kind": "none",
            "reason": "this host cannot hold it: BRANCHYARD_GUARD=off turns it off",
            "enforcement": "advisory"
        })
    );

    let doctor: Value = serde_json::from_slice(&repo.by(&["doctor", "--json"]).stdout).unwrap();
    let row = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "host.landlock")
        .unwrap();
    assert_eq!(row["status"], "warn");
    assert_eq!(
        row["detail"],
        "no file guard: BRANCHYARD_GUARD=off turns it off"
    );
    assert!(row["fix"]
        .as_str()
        .unwrap()
        .contains("docs/modes.md#the-file-guard"));
}

#[test]
fn doctor_names_the_landlock_abi_it_found() {
    let Ok(abi) = branchyard::guard::support() else {
        eprintln!("SKIPPED doctor_names_the_landlock_abi_it_found: no file guard on this host");
        return;
    };
    let repo = repo();
    repo.ok(&["ls"]);
    let doctor: Value = serde_json::from_slice(&repo.by(&["doctor", "--json"]).stdout).unwrap();
    let row = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "host.landlock")
        .unwrap();
    assert_eq!(row["status"], "ok");
    assert!(
        row["detail"]
            .as_str()
            .unwrap()
            .starts_with(&format!("Landlock ABI {abi}: ")),
        "{row}"
    );
}

/// The parsed JSON a `SH by ... --json` line printed, after its `sh:` line.
fn sh_json(reply: &str, n: usize) -> (i32, Value) {
    let part = reply
        .split("sh: ")
        .nth(1 + n)
        .unwrap_or_else(|| panic!("no command {n} in {reply}"));
    let (status, rest) = part.split_once('\n').unwrap();
    let value = serde_json::Deserializer::from_str(rest)
        .into_iter::<Value>()
        .next()
        .and_then(Result::ok)
        .unwrap_or(Value::Null);
    (status.parse().unwrap(), value)
}

#[test]
fn a_guarded_harness_delegates_and_its_child_is_guarded_in_its_own_worktree() {
    if !guarded("a_guarded_harness_delegates_and_its_child_is_guarded_in_its_own_worktree") {
        return;
    }
    let repo = repo();
    let prompt = [
        "SH by spawn 'WRITE kid.txt=k WRITE ../kid-outside.txt=o' --name kid --wait --json",
        "SH by inspect --json",
        "SH printf r > root.txt && echo root-inside-ok",
        "SH printf o > ../root-outside.txt || echo root-outside-refused",
    ]
    .join("\n");
    let out = repo.by_agent(&[
        "run",
        &prompt,
        "--name",
        "root",
        "--delegate",
        "--permissions",
        "edit-worktree",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    // `by spawn` reached the engine's broker from inside the guard.
    let (code, kid) = sh_json(&said, 0);
    assert_eq!((code, kid["name"].as_str()), (0, Some("kid")), "{said}");
    assert_eq!(kid["status"]["state"], "ready", "{said}");
    let (code, me) = sh_json(&said, 1);
    assert_eq!((code, me["name"].as_str()), (0, Some("root")), "{said}");
    assert!(said.contains("root-inside-ok"), "{said}");
    assert!(said.contains("root-outside-refused"), "{said}");
    assert!(said.contains("Permission denied"), "{said}");
    let worktrees = repo.root.join(".branchyard/worktrees");
    assert!(!worktrees.join("root-outside.txt").exists());

    // The child ran on the engine, outside its parent's restriction, under
    // its own guard: its worktree writable, beside it refused.
    let kid_said = reply(&repo, "kid");
    assert!(kid_said.contains("wrote kid.txt"), "{kid_said}");
    assert!(
        kid_said.contains("write ../kid-outside.txt failed: Permission denied"),
        "{kid_said}"
    );
    assert!(!worktrees.join("kid-outside.txt").exists());
    let shown = repo.json(&["show", "kid", "--json"]);
    assert_eq!(shown["guard"]["kind"], "landlock");
    assert_eq!(shown["guard"]["preset"], "edit-worktree");
    assert_eq!(shown["guard"]["enforcement"], "enforced");
    assert_eq!(shown["guard"]["writable"][0], shown["worktree"]);
    assert_eq!(
        repo.json(&["show", "root", "--json"])["guard"]["kind"],
        "landlock"
    );
}

#[test]
fn required_guard_refuses_branchyard_guard_off_at_run_send_fork_and_spawn() {
    let mut repo = repo();
    repo.set_env("BRANCHYARD_GUARD", "off");

    let assert_refused = |out: &Output, expected_next: &str| {
        assert_eq!(
            out.status.code(),
            Some(4),
            "expected exit 4 (refused)\nstdout: {}\nstderr: {}",
            stdout(out),
            stderr(out)
        );
        let value: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("not JSON ({e}): {}\n{}", stdout(out), stderr(out)));
        assert_eq!(value["error"]["kind"], "unsupported", "{value}");
        assert_eq!(
            value["error"]["detail"]["unsupported"], "guard_unavailable",
            "{value}"
        );
        assert!(
            value["error"]["next"]
                .as_array()
                .unwrap()
                .iter()
                .any(|step| step.as_str().unwrap_or("").contains(expected_next)),
            "expected next containing {expected_next:?} in {value}"
        );
    };

    // 1. `by run --guard required` refuses without creating a branch.
    let refused_run = repo.by_agent(&[
        "run",
        "WRITE a.txt=1",
        "--name",
        "refused-run",
        "--permissions",
        "edit-worktree",
        "--guard",
        "required",
        "--json",
    ]);
    assert_refused(&refused_run, "BRANCHYARD_GUARD");
    assert_eq!(repo.json(&["ls", "--json"]), json!([]));

    // 2. Under `--guard best-effort`, run succeeds and stamps `advisory` in `by show` and `by log`.
    let best = repo.by_agent(&[
        "run",
        "WRITE a.txt=1",
        "--name",
        "base",
        "--delegate",
        "--permissions",
        "edit-worktree",
        "--guard",
        "best-effort",
    ]);
    assert!(best.status.success(), "{}", stderr(&best));
    let shown = repo.json(&["show", "base", "--json"]);
    assert_eq!(shown["guard"]["kind"], "none", "{shown}");
    assert_eq!(shown["guard"]["enforcement"], "advisory", "{shown}");
    let log_json = repo.json(&["log", "base", "--json"]);
    assert!(
        log_json
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["activity"] == "guard" && e["guard"]["enforcement"] == "advisory"),
        "expected guard activity in log: {log_json}"
    );
    let log_text = stdout(&repo.ok(&["log", "base"]));
    assert!(log_text.contains("guard: none (advisory):"), "{log_text}");

    // 3. `by send --guard required` refuses.
    let refused_send = repo.by_agent(&[
        "send",
        "base",
        "WRITE b.txt=2",
        "--permissions",
        "edit-worktree",
        "--guard",
        "required",
        "--json",
    ]);
    assert_refused(&refused_send, "BRANCHYARD_GUARD");

    // 4. `by fork --guard required` refuses without creating a branch.
    let agent = branchyard_testkit::fake_agent(std::path::Path::new(env!("CARGO_BIN_EXE_by")))
        .display()
        .to_string();
    let refused_fork = repo.by(&[
        "fork",
        "base",
        "WRITE c.txt=3",
        "--name",
        "refused-fork",
        "--permissions",
        "edit-worktree",
        "--guard",
        "required",
        "--fresh-session",
        "--command",
        &agent,
        "--allow-unapproved-tools",
        "--json",
    ]);
    assert_refused(&refused_fork, "BRANCHYARD_GUARD");
    let names: Vec<String> = repo
        .json(&["ls", "--json"])
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["base"]);

    // 5. `by spawn --parent base --guard required` refuses without creating a child.
    let refused_spawn = repo.by(&[
        "spawn",
        "WRITE k.txt=4",
        "--parent",
        "base",
        "--name",
        "refused-child",
        "--permissions",
        "edit-worktree",
        "--guard",
        "required",
        "--json",
    ]);
    assert_refused(&refused_spawn, "BRANCHYARD_GUARD");
    let names_after: Vec<String> = repo
        .json(&["ls", "--json"])
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names_after, ["base"]);

    // 6. `[defaults] guard = "required"` enforces without the flag and fails `by doctor` host.landlock.
    std::fs::write(
        repo.root.join("branchyard.toml"),
        "version = 1\n[defaults]\npermissions = \"edit-worktree\"\nguard = \"required\"\n",
    )
    .unwrap();
    let refused_default = repo.by_agent(&["run", "WRITE d.txt=5", "--name", "from-cfg", "--json"]);
    assert_refused(&refused_default, "BRANCHYARD_GUARD");
    let doctor: Value = serde_json::from_slice(&repo.by(&["doctor", "--json"]).stdout).unwrap();
    let row = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "host.landlock")
        .unwrap();
    assert_eq!(row["status"], "fail", "{row}");
}

#[test]
fn required_guard_refuses_writable_home_holding_repo_and_best_effort_stamps_advisory() {
    let mut repo = repo();
    repo.remove_env("BRANCHYARD_GUARD");
    // The scratch directory holds `repo/`, so writable HOME holds the repository.
    let home = repo.dir.display().to_string();
    repo.set_env("HOME", &home);

    // 1. Under `--guard required`, refuses at admission with `next:` naming `--isolated`.
    let refused = repo.by_agent(&[
        "run",
        "WRITE a.txt=1",
        "--name",
        "home-refused",
        "--permissions",
        "edit-worktree",
        "--guard",
        "required",
        "--json",
    ]);
    assert_eq!(
        refused.status.code(),
        Some(4),
        "stdout: {}\nstderr: {}",
        stdout(&refused),
        stderr(&refused)
    );
    let value: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(value["error"]["kind"], "unsupported", "{value}");
    assert_eq!(
        value["error"]["detail"]["cause"], "home_holds_repo",
        "{value}"
    );
    assert!(
        value["error"]["next"]
            .as_array()
            .unwrap()
            .iter()
            .any(|step| step.as_str().unwrap_or("").contains("--isolated")),
        "expected --isolated hint in {value}"
    );
    assert_eq!(repo.json(&["ls", "--json"]), json!([]));

    // 2. Under `--guard best-effort`, runs unguarded and stamps `advisory` in `by show` and `by log`.
    let best = repo.by_agent(&[
        "run",
        "WRITE a.txt=1",
        "--name",
        "home-advisory",
        "--permissions",
        "edit-worktree",
        "--guard",
        "best-effort",
    ]);
    assert!(best.status.success(), "{}", stderr(&best));
    let shown = repo.json(&["show", "home-advisory", "--json"]);
    assert_eq!(shown["guard"]["kind"], "none", "{shown}");
    assert_eq!(shown["guard"]["enforcement"], "advisory", "{shown}");
    assert!(
        shown["guard"]["reason"]
            .as_str()
            .unwrap()
            .contains("holds this repository"),
        "{shown}"
    );
    let log_json = repo.json(&["log", "home-advisory", "--json"]);
    assert!(
        log_json
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["activity"] == "guard" && e["guard"]["enforcement"] == "advisory"),
        "expected advisory guard event in log: {log_json}"
    );
}
