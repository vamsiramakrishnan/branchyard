//! `by split` and `by combine` through the built `by`, against temporary
//! repositories and the fake ACP agent: the plan is shown and nothing
//! starts until someone says so; the pieces become one branch; a run killed
//! in the middle goes on with `by split resume`; a fan's attempts become
//! one answer. Hermetic: no model is called.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
use std::fs;
use std::process::{Output, Stdio};

use branchyard_testkit::{fake_agent, wait, Repo};

const BY: &str = env!("CARGO_BIN_EXE_by");

fn repo() -> Repo {
    fake_agent!();
    branchyard_testkit::repo!(&[("a.txt", "one\n"), (".gitignore", "branchyard.toml\n")])
}

fn by(repo: &Repo, args: &[&str]) -> Output {
    repo.command(BY)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `by <args>`'s standard output; it must succeed.
fn ok(repo: &Repo, args: &[&str]) -> String {
    let out = by(repo, args);
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "by {args:?}: {stdout}\n{stderr}");
    stdout
}

/// A launcher of the fake agent whose planner answers with `pieces`.
fn planner(repo: &Repo, pieces: &str) -> String {
    let answer = repo.dir.join("plan.txt");
    fs::write(
        &answer,
        format!("Two parts.\n```json\n{{\"pieces\": {pieces}}}\n```\n"),
    )
    .unwrap();
    let script = repo.dir.join("plan");
    fs::write(&script, format!("REPLY_FILE {}", answer.display())).unwrap();
    format!(
        "env FAKE_ACP_SPLIT_PLAN={} {}",
        script.display(),
        fake_agent!().display()
    )
}

const TASK: &str = "Add CSV export";

fn split_args<'a>(command: &'a str, check: &'a str) -> Vec<&'a str> {
    vec![
        "split",
        TASK,
        "-n",
        "export",
        "--harness",
        "gemini-cli",
        "--command",
        command,
        "--check",
        check,
        "--allow-unapproved-tools",
        "--permissions",
        "full",
    ]
}

#[test]
fn a_split_shows_its_plan_and_becomes_one_branch() {
    let repo = repo();
    let command = planner(
        &repo,
        r#"[{"name": "service", "prompt": "WRITE service.txt=service\nmore", "owns": ["service.txt"]},
            {"name": "button", "prompt": "WRITE button.txt=button", "depends_on": ["service"]}]"#,
    );
    let args = split_args(&command, "test -f service.txt");
    // Nobody can answer, so nothing starts and the plan is kept.
    let shown = ok(&repo, &args);
    for said in [
        "export: 2 pieces",
        "service  gemini-cli",
        "changes  service.txt",
        "after    service",
        "Nothing started",
        "by split resume export --yes",
    ] {
        assert!(shown.contains(said), "{said:?} is not in {shown}");
    }
    let listed = ok(&repo, &["ls"]);
    assert!(!listed.contains("export-service"), "{listed}");
    // The branch is about the task, not about planning it.
    let kept: serde_json::Value =
        serde_json::from_str(&ok(&repo, &["show", "export", "--json"])).unwrap();
    assert_eq!(kept["prompt"], TASK);

    // Dropped, the plan is gone and its name is free.
    ok(&repo, &["rm", "export"]);
    let (_, stderr) = text(&by(&repo, &["split", "resume", "export"]));
    assert!(stderr.contains("no split named"), "{stderr}");
    ok(&repo, &args);

    let done = ok(&repo, &["split", "resume", "export", "--yes"]);
    for said in [
        "joined",
        "ready to merge",
        "the check passes",
        "by merge export",
    ] {
        assert!(done.contains(said), "{said:?} is not in {done}");
    }
    let diff = ok(&repo, &["diff", "export"]);
    assert!(diff.contains("service.txt") && diff.contains("button.txt"));
    ok(&repo, &["merge", "export"]);
    assert!(repo.root.join("button.txt").exists());
}

#[test]
fn a_split_whose_check_never_passes_ends_with_what_to_do() {
    let repo = repo();
    let command = planner(&repo, r#"[{"name": "one", "prompt": "WRITE one.txt=one"}]"#);
    let mut args = split_args(&command, "sh -c 'echo the reason; exit 1'");
    args.truncate(args.len() - 2);
    args.push("--yes");
    let out = by(&repo, &args);
    let (stdout, stderr) = text(&out);
    assert!(!out.status.success(), "{stdout}\n{stderr}");
    for said in [
        "not finished",
        "the check fails",
        "the reason",
        "sees nothing to split",
        "by split resume export",
    ] {
        assert!(stdout.contains(said), "{said:?} is not in {stdout}");
    }
}

#[test]
fn a_piece_cut_off_at_a_limit_is_joined_and_finished() {
    let repo = repo();
    let finish = repo.dir.join("finish");
    let command = format!(
        "env FAKE_ACP_SPLIT_FINISH={} {}",
        finish.display(),
        planner(
            &repo,
            r#"[{"name": "service", "prompt": "WRITE service.txt=service"},
                {"name": "button", "prompt": "LIMIT WRITE button.txt=half"}]"#,
        )
    );
    let mut args = split_args(&command, "grep whole button.txt");
    args.truncate(args.len() - 2);
    args.push("--yes");
    // The lead's agent dies, and the half is where the next run finds it.
    fs::write(&finish, "EXIT").unwrap();
    let out = by(&repo, &args);
    let (stdout, stderr) = text(&out);
    assert!(!out.status.success(), "{stdout}\n{stderr}");
    for said in [
        "not finished: its agent reached a limit of its harness (max_tokens); what it wrote is joined",
        "export: not finished: the lead failed: ",
        "by split resume export",
    ] {
        assert!(stdout.contains(said), "{said:?} is not in {stdout}");
    }

    fs::write(
        &finish,
        "SH grep -q half button.txt && echo whole > button.txt",
    )
    .unwrap();
    let done = ok(&repo, &["split", "resume", "export"]);
    for said in [
        "finished by the lead: its agent reached a limit of its harness (max_tokens)",
        "export: one change, ready to merge; the check passes on the result",
    ] {
        assert!(done.contains(said), "{said:?} is not in {done}");
    }
}

/// A limit that counts over the lead's turns stops every later one too. The
/// split says how to raise it, and goes on once it is raised.
#[test]
fn a_split_whose_limit_is_spent_goes_on_with_more() {
    let repo = repo();
    let finish = repo.dir.join("finish");
    fs::write(&finish, "SH echo whole > button.txt").unwrap();
    let command = format!(
        "env FAKE_ACP_SPLIT_FINISH={} {}",
        finish.display(),
        planner(
            &repo,
            r#"[{"name": "button", "prompt": "WRITE button.txt=half"}]"#,
        )
    );
    let mut args = split_args(&command, "grep whole button.txt");
    args.truncate(args.len() - 2);
    // Its first turn made the plan.
    args.extend(["--max-turns", "1", "--yes"]);
    let spent = "not finished: the lead used up its turns (--max-turns)";
    let more = "by split resume export --max-turns <MORE>";
    for again in [args.as_slice(), &["split", "resume", "export"]] {
        let out = by(&repo, again);
        let (stdout, stderr) = text(&out);
        assert!(!out.status.success(), "{stdout}\n{stderr}");
        for said in [spent, more] {
            assert!(
                stdout.contains(said),
                "{said:?} is not in {stdout}\n{stderr}"
            );
        }
    }
    let done = ok(&repo, &["split", "resume", "export", "--max-turns", "2"]);
    let ready = "export: one change, ready to merge; the check passes on the result";
    assert!(done.contains(ready), "{done}");
}

#[test]
fn a_split_killed_in_the_middle_goes_on_where_it_was() {
    let repo = repo();
    let (go, begun) = (repo.dir.join("go"), repo.dir.join("begun"));
    let pieces = format!(
        r#"[{{"name": "quick", "prompt": "WRITE quick.txt=quick"}},
            {{"name": "slow", "prompt": "SH echo x >> {}; until [ -f {} ]; do sleep 0.05; done; echo slow > slow.txt"}}]"#,
        begun.display(),
        go.display()
    );
    let command = planner(&repo, &pieces);
    let mut args = split_args(&command, "test -f slow.txt");
    args.push("--json");
    let mut resume = vec!["split", "resume", "export", "--yes"];
    by(&repo, &args);
    let log = fs::File::create(repo.dir.join("first.log")).unwrap();
    let mut first = repo
        .command(BY)
        .args(&resume)
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    wait::until("the quick piece to land while the slow one runs", || {
        assert!(first.try_wait().unwrap().is_none(), "the split ended early");
        let quick = repo.root.join(".branchyard/worktrees/export-quick");
        begun.exists() && quick.exists() && ok(&repo, &["ls"]).contains("merged")
    });
    // One at a time: the running split keeps it.
    let (_, stderr) = text(&by(&repo, &resume));
    assert!(stderr.contains("running in another process"), "{stderr}");
    first.kill().unwrap();
    first.wait().unwrap();

    fs::write(&go, "").unwrap();
    resume.push("--json");
    let report: serde_json::Value = serde_json::from_str(&ok(&repo, &resume)).unwrap();
    assert_eq!(report["done"], true, "{report}");
    assert_eq!(report["pieces"][0]["joined"], true);
    assert_eq!(report["pieces"][1]["joined"], true, "{report}");
    // The quick piece did not run again; the slow one did.
    let quick: serde_json::Value =
        serde_json::from_str(&ok(&repo, &["show", "export-quick", "--json"])).unwrap();
    assert_eq!(quick["turns"], 1, "{quick}");
    assert_eq!(fs::read_to_string(&begun).unwrap(), "x\nx\n");
}

#[test]
fn attempts_become_one_answer() {
    let repo = repo();
    let agent = fake_agent!().display().to_string();
    for (name, prompt) in [
        ("fix-a", "WRITE a_part.txt=a"),
        ("fix-b", "WRITE b_part.txt=b"),
    ] {
        ok(
            &repo,
            &[
                "run",
                prompt,
                "-n",
                name,
                "--harness",
                "gemini-cli",
                "--command",
                &agent,
                "--yes",
            ],
        );
    }
    let script = repo.dir.join("combine");
    fs::write(&script, "WRITE both.txt=both").unwrap();
    let command = format!("env FAKE_ACP_COMBINE={} {agent}", script.display());
    let done = ok(
        &repo,
        &[
            "combine",
            "fix-a",
            "fix-b",
            "--harness",
            "gemini-cli",
            "--command",
            &command,
            "--yes",
            "--check",
            "test -f both.txt",
        ],
    );
    for said in [
        "fix-combined: made from fix-a, fix-b",
        "the check passes",
        "by merge fix-combined",
    ] {
        assert!(done.contains(said), "{said:?} is not in {done}");
    }
    let out = by(&repo, &["combine", "fix-a", "--command", &command, "--yes"]);
    assert!(text(&out).1.contains("at least two attempts"));
}
