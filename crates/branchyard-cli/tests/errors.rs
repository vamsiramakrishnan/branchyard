//! What a failed `by` says and prints: the object that failed, why when
//! that is not obvious, and the command to run next, as text on standard
//! error and, with `--json`, as an envelope on standard output. The built
//! `by`, a temporary repository and the fake ACP agent; hermetic, with no
//! real harness and no network. Requires `git` and `sh`.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
use std::fs;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Output};

use branchyard_testkit::{fake_agent, wait};
use serde_json::Value;

/// The kit's repository, plus what this file adds.
struct Repo(branchyard_testkit::Repo);

impl std::ops::Deref for Repo {
    type Target = branchyard_testkit::Repo;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Repo {
    fn new() -> Repo {
        Repo(branchyard_testkit::repo!())
    }

    /// A finished branch `name`, written by the fake agent, with `extra`
    /// options of `by run`.
    fn branch(&self, name: &str, extra: &[&str]) {
        let mut args = vec!["run", "WRITE f.txt=1", "--name", name];
        args.extend(extra);
        let out = self.by_agent(&args);
        assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    }

    /// `by <args>` in the scratch directory above the repository, which is
    /// no repository.
    fn outside(&self, args: &[&str]) -> Output {
        branchyard_testkit::hermetic(&mut Command::new(env!("CARGO_BIN_EXE_by")))
            .args(args)
            .current_dir(&self.dir)
            .env("BRANCHYARD_USER_CONFIG", self.dir.join("user/config.toml"))
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The envelope a failed `--json` command printed on standard output.
fn envelope(out: &Output) -> Value {
    let text = stdout(out);
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|e| {
        panic!(
            "stdout is not JSON ({e}):\n{text}\nstderr:\n{}",
            stderr(out)
        )
    });
    assert!(value["error"].is_object(), "{text}");
    value["error"].clone()
}

#[test]
fn outside_a_repository_the_message_names_the_directory_and_the_way_out() {
    let repo = Repo::new();
    let here = fs::canonicalize(&repo.dir).unwrap();
    let out = repo.outside(&["ls"]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(
        stderr(&out),
        format!(
            "by: {} is not inside a git repository\n  next: cd into your project, or run \
             `git init` here\n",
            here.display()
        )
    );
    assert_eq!(stdout(&out), "");

    let json = repo.outside(&["ls", "--json"]);
    assert_eq!(json.status.code(), Some(3));
    let error = envelope(&json);
    assert_eq!(error["kind"], "not_a_repository");
    assert_eq!(error["exit"], 3);
    assert_eq!(
        error["message"],
        format!("{} is not inside a git repository", here.display())
    );
    assert_eq!(
        error["next"][0],
        "cd into your project, or run `git init` here"
    );
    assert_eq!(stderr(&json), "");
}

#[test]
fn an_unknown_branch_gets_a_did_you_mean_and_by_ls() {
    let repo = Repo::new();
    repo.branch("broken", &[]);
    repo.branch("hello", &[]);

    let typo = repo.by(&["show", "brokn"]);
    assert_eq!(typo.status.code(), Some(2));
    assert_eq!(
        stderr(&typo),
        "by: no branch named brokn; did you mean broken?\n  next: by ls\n"
    );
    let far = repo.by(&["diff", "zzzzzzzz"]);
    assert_eq!(
        stderr(&far),
        "by: no branch named zzzzzzzz\n  next: by ls\n"
    );

    let json = repo.by(&["show", "brokn", "--json"]);
    assert_eq!(json.status.code(), Some(2));
    let error = envelope(&json);
    assert_eq!(error["kind"], "unknown_branch");
    assert_eq!(error["exit"], 2);
    assert_eq!(
        error["message"],
        "no branch named brokn; did you mean broken?"
    );
    assert_eq!(error["next"][0], "by ls");
}

#[test]
fn a_running_branch_says_to_wait_for_it_or_cancel_it() {
    let repo = Repo::new();
    let agent = fake_agent!().display().to_string();
    let running = repo
        .command(env!("CARGO_BIN_EXE_by"))
        .args(["run", "HANG", "--name", "stuck", "--harness", "gemini-cli"])
        // The fake agent has no permission system of its own for the
        // policy to compose with.
        .args(["--command", &agent, "--allow-unapproved-tools"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let runner = std::thread::spawn(move || running.wait_with_output().unwrap());
    wait::until("the turn to start", || {
        stdout(&repo.by(&["log", "stuck"])).contains("prompt: HANG")
    });

    let refused = repo.by_agent(&["send", "stuck", "WHOAMI"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        stderr(&refused).ends_with(
            "by: stuck is still running its turn\n  next: by wait stuck (blocks until it settles), \
             or by cancel stuck (stops it)\n"
        ),
        "{}",
        stderr(&refused)
    );
    let json = repo.by_agent(&["send", "stuck", "WHOAMI", "--json"]);
    assert_eq!(json.status.code(), Some(1));
    let error = envelope(&json);
    assert_eq!(error["kind"], "running");
    assert_eq!(error["exit"], 1);
    assert_eq!(error["message"], "stuck is still running its turn");
    assert_eq!(error["next"].as_array().unwrap().len(), 2);

    repo.ok(&["cancel", "stuck"]);
    let ran = runner.join().unwrap();
    assert!(ran.status.success(), "{}", stderr(&ran));
}

#[test]
fn a_failed_check_names_the_check_the_exit_the_output_and_what_to_run() {
    let repo = Repo::new();
    repo.branch("broken", &["--check", "sh -c \"echo nope >&2; exit 3\""]);

    let merge = repo.by(&["merge", "broken"]);
    assert_eq!(merge.status.code(), Some(1));
    assert_eq!(stdout(&merge), "");
    assert_eq!(
        stderr(&merge),
        "by: the check for broken failed (exit 3); nothing was merged.\n  check: sh -c 'echo \
         nope >&2; exit 3'\n  output: nope\n  next: by check broken (runs the check without \
         merging)\n"
    );

    let json = repo.by(&["merge", "broken", "--json"]);
    assert_eq!(json.status.code(), Some(1));
    let error = envelope(&json);
    assert_eq!(error["kind"], "check_failed");
    assert_eq!(error["exit"], 1);
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .starts_with("the check for broken failed (exit 3); nothing was merged.\ncheck: sh"),
        "{error}"
    );
    assert_eq!(error["detail"]["status"], "exit 3");
    assert_eq!(
        error["detail"]["command"],
        serde_json::json!(["sh", "-c", "echo nope >&2; exit 3"])
    );
    assert_eq!(
        error["next"][0],
        "by check broken (runs the check without merging)"
    );

    // Nothing was merged: the branch is still ready.
    assert_eq!(
        repo.json(&["show", "broken", "--json"])["status"]["state"],
        "ready"
    );
}

#[test]
fn show_and_the_summary_say_a_check_runs_at_merge_and_offer_to_run_it() {
    let repo = Repo::new();
    let out = repo.by_agent(&[
        "run",
        "WRITE f.txt=1",
        "--name",
        "checked",
        "--check",
        "true",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let summary = stdout(&out);
    assert!(
        summary.contains("check")
            && summary.contains("true (runs at merge; `by check checked` runs it now)"),
        "{summary}"
    );
    // In the next commands, the check comes between the diff and the merge.
    let next = &summary[summary.find("\nnext").unwrap()..];
    let diff = next.find("by diff checked").unwrap();
    let check = next.find("by check checked").unwrap();
    let merge = next.find("by merge checked").unwrap();
    assert!(diff < check && check < merge, "{summary}");

    let shown = stdout(&repo.ok(&["show", "checked"]));
    assert!(
        shown.contains("check")
            && shown.contains("true (its own); runs at merge, or now with `by check checked`"),
        "{shown}"
    );

    // A branch with no check has neither the line nor the command.
    let plain = repo.by_agent(&["run", "WRITE g.txt=1", "--name", "plain"]);
    assert!(
        !stdout(&plain).contains("by check plain"),
        "{}",
        stdout(&plain)
    );
}

#[test]
fn a_merge_says_which_command_frees_the_name() {
    let repo = Repo::new();
    repo.branch("one", &[]);
    repo.branch("two", &[]);
    let text = stdout(&repo.ok(&["merge", "one", "--into", "main"]));
    assert!(
        text.starts_with("merged one into main (")
            && text.ends_with("); `by rm one` frees the name\n"),
        "{text}"
    );
    // With --rm the name is already free.
    let removed = stdout(&repo.ok(&["merge", "two", "--into", "main", "--rm"]));
    assert!(!removed.contains("frees the name"), "{removed}");
    assert!(removed.ends_with("removed two\n"), "{removed}");
}

/// A merge takes what is committed. What a person left in the branch's
/// worktree it names, and `--rm` does not delete it.
#[test]
fn a_merge_names_what_nobody_committed_and_keeps_it() {
    let repo = Repo::new();
    repo.branch("one", &[]);
    let worktree = repo.root.join(".branchyard/worktrees/one");
    for n in 1..=6 {
        fs::write(worktree.join(format!("{n}.txt")), "left\n").unwrap();
    }
    let merged = repo.ok(&["merge", "one", "--into", "main", "--rm"]);
    assert_eq!(
        stderr(&merged),
        format!(
            "by: one's worktree has changes that nobody committed, so main lacks them: \
             1.txt, 2.txt, 3.txt, 4.txt, 5.txt and 1 more\n\
             by: commit them in {}, then run `by merge one --into main --rm` again\n\
             by: kept one; `by rm one` deletes it with all of that\n",
            fs::canonicalize(&worktree).unwrap().display()
        )
    );
    let text = stdout(&merged);
    assert!(text.starts_with("merged one into main ("), "{text}");
    assert!(!text.contains("removed one"), "{text}");
    assert!(worktree.join("6.txt").is_file());

    // Done as it says, they are merged, and the branch goes.
    let there = worktree.to_str().unwrap();
    repo.git(&["-C", there, "add", "."]);
    repo.git(&["-C", there, "commit", "-q", "-m", "by hand"]);
    let again = repo.json(&["merge", "one", "--into", "main", "--rm", "--json"]);
    assert_eq!(again["late_commits"], false);
    assert_eq!(
        again["left_behind"],
        serde_json::json!({
            "uncommitted": [], "submodules": [], "not_checked_out": [], "repositories": []
        })
    );
    assert_eq!(again["removed"], true);
    assert!(repo.root.join("6.txt").is_file());
    assert!(!worktree.exists());

    // As JSON, too.
    let out = repo.by_agent(&["run", "WRITE two.txt=2", "--name", "two"]);
    assert!(out.status.success(), "{}", stderr(&out));
    fs::write(repo.root.join(".branchyard/worktrees/two/left.txt"), "x").unwrap();
    let out = repo.ok(&["merge", "two", "--into", "main", "--rm", "--json"]);
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        value["left_behind"]["uncommitted"],
        serde_json::json!(["left.txt"])
    );
    assert_eq!(value["removed"], false);
    assert!(
        stderr(&out).contains("main lacks them: left.txt"),
        "{out:?}"
    );
}

/// An agent chooses the names of its files. One can hold a command for the
/// terminal, or another line that says that all is well.
#[test]
fn a_merge_quotes_the_names_that_a_terminal_would_not_show() {
    let repo = Repo::new();
    repo.branch("one", &[]);
    let worktree = repo.root.join(".branchyard/worktrees/one");
    let names = [
        "a\u{1b}[2K\rby: one is done",
        "b\nby: one is done",
        "c\u{202e}txt.exe",
        "é's \"file\" \\.txt",
    ];
    for name in names {
        fs::write(worktree.join(name), "").unwrap();
    }
    let out = repo.ok(&["merge", "one", "--into", "main"]);
    let named = r#""a\u{1b}[2K\rby: one is done", "b\nby: one is done", "c\u{202e}txt.exe", é's "file" \.txt"#;
    let said = stderr(&out);
    let first = said.lines().next().unwrap();
    assert!(
        first.ends_with(&format!("so main lacks them: {named}")),
        "{said}"
    );
    assert_eq!(said.lines().count(), 2, "{said}");
}

/// An agent can leave a file that git waits on. The merge is done by then, and
/// whoever waits for the rest hears so.
#[test]
fn a_merge_says_that_it_is_done_when_it_looks_for_long() {
    let repo = Repo::new();
    with_submodules(&repo, &["lib"]);
    repo.branch("one", &[]);
    let worktree = repo.root.join(".branchyard/worktrees/one");
    let there = worktree.to_str().unwrap();
    repo.git(&[&["-C", there], &LOCAL[..], &["update", "--init"]].concat());
    let pipe = worktree.join("lib/.gitignore");
    assert!(repo.command("mkfifo").arg(pipe).status().unwrap().success());

    let said = repo.dir.join("said");
    let mut merge = repo.command(repo.by_path());
    merge.args(["merge", "one", "--rm"]).process_group(0);
    let mut merge = merge
        .stderr(fs::File::create(&said).unwrap())
        .spawn()
        .unwrap();
    wait::until("by to say that it is merged", || {
        let said = fs::read_to_string(&said).unwrap();
        said.starts_with("by: one is merged; ")
    });
    // As Ctrl-C does, which a terminal sends to git as well. A shell has what
    // it runs in the background ignore that signal, and so these tests.
    let all = rustix::process::Pid::from_child(&merge);
    rustix::process::kill_process_group(all, rustix::process::Signal::TERM).unwrap();
    assert!(!merge.wait().unwrap().success());
    assert_eq!(repo.git(&["show", "main:f.txt"]), "1\n");
    let left = repo.ok(&["ls", "--json"]);
    assert!(stdout(&left).contains("\"merged\""), "{}", stdout(&left));
    assert!(worktree.join("f.txt").exists());
}

/// Every command looks at the git branches first, and an agent can write where
/// git keeps them. Whoever asks for a list gets it, and hears of that once.
#[test]
fn a_list_waits_for_nothing_that_is_in_place_of_a_branch() {
    let repo = Repo::new();
    repo.branch("one", &[]);
    let pipe = repo.root.join(".git/refs/heads/by/one");
    fs::remove_file(&pipe).unwrap();
    assert!(repo.command("mkfifo").arg(pipe).status().unwrap().success());
    let out = repo.ok(&["ls"]);
    assert!(stdout(&out).contains(" ready "), "{}", stdout(&out));
    let said = stderr(&out);
    let why = ".git/refs/heads/by/one: it is no file\n";
    assert!(said.ends_with(why) && said.lines().count() == 1, "{said}");
}

/// `--pick` merges what was judged. A commit that reaches the pick after its
/// turn in the judging was seen by nobody.
#[test]
fn a_pick_that_got_a_commit_while_it_was_judged_is_not_merged() {
    let judge = ["judge", "one", "two", "--pick", "--discard-others", "--yes"];
    let compare = ["compare", "one", "two", "--check", "--pick", "one"];
    for command in [&judge[..], &compare] {
        let repo = Repo::new();
        let one = repo.root.join(".branchyard/worktrees/one");
        let (script, checked) = (repo.dir.join("check.sh"), repo.dir.join("checked"));
        let (one, checked) = (one.display(), checked.display());
        // It runs for `one`, then for `two`.
        let second = format!(
            "echo >> '{checked}'\n\
             test $(wc -l < '{checked}') = 2 || exit 0\n\
             cd '{one}' && echo > late.txt && git add . && git commit -q -m late\n"
        );
        fs::write(&script, second).unwrap();
        let check = format!("sh '{}'", script.display());
        repo.branch("one", &["--check", &check]);
        let two = [
            "run",
            "WRITE g.txt=1 WRITE h.txt=2 WRITE i.txt=3",
            "--name",
            "two",
        ];
        let out = repo.by_agent(&[&two[..], &["--check", &check]].concat());
        assert!(out.status.success(), "{}", stderr(&out));
        let (judged, main) = (
            repo.git(&["rev-parse", "by/one"]),
            repo.git(&["rev-parse", "main"]),
        );

        let out = repo.by(command);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let now = repo.git(&["rev-parse", "by/one"]);
        assert_ne!(now, judged);
        let refused = format!(
            "by: one changed: it holds {} now, not {}; nothing was merged\n  \
             next: by diff one (shows what it holds now), or run this command again to judge \
             that\n",
            now.trim(),
            judged.trim()
        );
        assert!(stderr(&out).ends_with(&refused), "{}", stderr(&out));
        assert_eq!(repo.git(&["rev-parse", "main"]), main);
        assert!(repo.by(&["show", "two"]).status.success());

        // Judged as it is now, it is merged.
        repo.ok(command);
        assert!(repo.root.join("late.txt").is_file());
    }
}

const LOCAL: [&str; 4] = ["-c", "protocol.file.allow=always", "submodule", "--quiet"];

/// Commit all there is in `dir`.
fn commit_all(repo: &Repo, dir: &str) {
    repo.git(&["-C", dir, "add", "."]);
    let [name, email] = ["user.name=T", "user.email=t@l"];
    let commit = ["commit", "-q", "-m", "work"];
    repo.git(&[&["-C", dir, "-c", name, "-c", email], &commit[..]].concat());
}

/// Add a submodule at each of `paths` to the repository's `main`.
fn with_submodules(repo: &Repo, paths: &[&str]) {
    let origin = repo.dir.join("lib.git");
    let origin = origin.to_str().unwrap();
    repo.git(&["init", "-q", "-b", "main", origin]);
    fs::write(format!("{origin}/lib.txt"), "1\n").unwrap();
    commit_all(repo, origin);
    for path in paths {
        repo.git(&[&LOCAL[..], &["add", origin, path]].concat());
    }
    repo.git(&["commit", "-q", "-m", "submodules"]);
}

/// A branch's commits have an id of each git repository inside its folder, and
/// none of the files there. The merge names those with something that is
/// nowhere else, and `--rm` keeps them.
#[test]
fn a_merge_names_the_repositories_that_it_has_only_an_id_of() {
    let repo = Repo::new();
    with_submodules(&repo, &["lib", "old"]);
    let app = "git init -q app && cd app && echo w > w.txt && git add . \
               && git -c user.name=T -c user.email=t@l commit -q -m own";
    let out = repo.by_agent(&["run", &format!("SH {app}"), "--name", "one"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let worktree = fs::canonicalize(repo.root.join(".branchyard/worktrees/one")).unwrap();
    let there = worktree.to_str().unwrap();
    repo.git(
        &[
            &["-C", there],
            &LOCAL[..],
            &["update", "--init", "lib", "old"],
        ]
        .concat(),
    );
    for path in ["lib", "old"] {
        fs::write(worktree.join(path).join("lib.txt"), "2\n").unwrap();
        commit_all(&repo, &format!("{there}/{path}"));
    }
    commit_all(&repo, there);
    // Nothing leads to that one's commit any more but the id that the branch has.
    repo.git(&["-C", &format!("{there}/old"), "checkout", "-q", "HEAD~1"]);
    repo.git(&[&["-C", there], &LOCAL[..], &["deinit", "--force", "old"]].concat());
    fs::write(worktree.join("lib/lib.txt"), "3\n").unwrap();

    let out = repo.ok(&["merge", "one", "--into", "main", "--rm", "--json"]);
    let common = fs::canonicalize(repo.root.join(".git")).unwrap();
    let kept = common.join("worktrees/one/modules/old");
    let kept = kept.to_str().unwrap();
    assert_eq!(
        stderr(&out),
        format!(
            "by: one's worktree has changes that nobody committed, so main lacks them: lib\n\
             by: commit them in {there}, first inside each submodule and then there, then run \
             `by merge one --into main --rm` again\n\
             by: one's worktree has submodules with commits that nobody pushed, so main lacks \
             them: lib\n\
             by: in each, under {there}, `git log --all --reflog --not --remotes` shows them, \
             and `git push origin COMMIT:refs/heads/NAME` pushes one\n\
             by: one has submodules that are not checked out now, with commits that nobody \
             pushed, so main lacks them; git keeps them in {kept}\n\
             by: for each such FOLDER, `git -C FOLDER --work-tree=. log --all --reflog --not \
             --remotes` shows them, and `git -C FOLDER --work-tree=. push origin \
             COMMIT:refs/heads/NAME` pushes one\n\
             by: one's worktree has files inside other git repositories, so main lacks them: \
             app\n\
             by: copy them from {there}, or run `by send one 'commit the files in app here, \
             not as a git repository'` and then `by merge one --into main --rm` again\n\
             by: kept one; `by rm one` deletes it with all of that\n"
        )
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        value["left_behind"],
        serde_json::json!({
            "uncommitted": ["lib"], "submodules": ["lib"], "not_checked_out": [kept],
            "repositories": ["app"]
        })
    );
    assert_eq!(value["removed"], false);

    // Done as it says, all of it is merged, and the branch goes.
    let lib = format!("{there}/lib");
    commit_all(&repo, &lib);
    commit_all(&repo, there);
    let said = stderr(&out);
    let commands: Vec<&str> = said
        .split('`')
        .filter(|part| part.starts_with("git "))
        .collect();
    for (named, folder) in commands.chunks(2).zip([lib.as_str(), kept]) {
        // Where the submodule is not checked out, the folder is no matter.
        let run = |command: &str| {
            let command = command.replace("FOLDER", kept);
            let args: Vec<&str> = command.split(' ').skip(1).collect();
            let at = if folder == lib { &lib } else { there };
            repo.git(&[&["-C", at], &args[..]].concat())
        };
        let shown = run(named[0]);
        let commit = shown.lines().next().unwrap();
        let commit = commit.strip_prefix("commit ").unwrap();
        let name = format!("ours-{}", folder.len());
        run(&named[1].replace("COMMIT", commit).replace("NAME", &name));
    }
    // To git, `deinit` was for all worktrees.
    repo.git(&[&LOCAL[..], &["update", "--init", "lib", "old"]].concat());
    let as_files = "SH rm -rf app/.git && git rm -q --cached app";
    let out = repo.by_agent(&["send", "one", as_files]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = repo.ok(&["merge", "one", "--into", "main", "--rm"]);
    assert_eq!(stderr(&out), "");
    assert!(repo.root.join("app/w.txt").is_file());
    assert!(!worktree.exists());
}

/// Git keeps the commits of a submodule outside of the folder: when that is
/// gone, they are still there, until somebody removes the branch.
#[test]
fn a_merge_keeps_a_branch_without_a_folder_for_the_commits_of_its_submodules() {
    let repo = Repo::new();
    with_submodules(&repo, &["lib"]);
    repo.branch("one", &[]);
    let worktree = repo.root.join(".branchyard/worktrees/one");
    let there = worktree.to_str().unwrap();
    repo.git(&[&["-C", there], &LOCAL[..], &["update", "--init"]].concat());
    fs::write(worktree.join("lib/lib.txt"), "2\n").unwrap();
    commit_all(&repo, &format!("{there}/lib"));
    commit_all(&repo, there);
    fs::remove_dir_all(&worktree).unwrap();

    let out = repo.ok(&["merge", "one", "--into", "main", "--rm"]);
    let kept = "by: kept one; `by rm one` deletes it with all of that\n";
    assert!(stderr(&out).ends_with(kept), "{}", stderr(&out));
    let common = fs::canonicalize(repo.root.join(".git")).unwrap();
    let kept = common.join("worktrees/one/modules/lib");
    let from = [&format!("--git-dir={}", kept.display()), "--work-tree=."];
    let ours = repo.git(&[&from[..], &["rev-parse", "HEAD"]].concat());
    let merged = repo.git(&["rev-parse", "main:lib"]);
    assert_eq!(ours, merged, "the commit that main names is still there");
}

/// A person's settings count in a look as they do for git. But a filter of
/// theirs, as Git LFS is one, may do what the configuration of a repository
/// says, and in a submodule an agent can write that.
#[test]
fn a_merge_looks_by_the_persons_own_settings_and_runs_no_filter_inside() {
    let mut repo = Repo::new();
    with_submodules(&repo, &["lib"]);
    repo.branch("one", &[]);
    let [ran, settings, below, ignored] =
        ["ran", "gitconfig", "below.gitconfig", "ignored"].map(|name| repo.dir.join(name));
    let filter = format!("sh -c 'echo ran >> {}; cat'", ran.display());
    let here = fs::canonicalize(&repo.dir).unwrap();
    fs::write(
        &below,
        format!("[core]\n\texcludesFile = {}\n", ignored.display()),
    )
    .unwrap();
    fs::write(&ignored, "*.mine\n").unwrap();
    // For all repositories below a folder, and for worktrees wherever they are.
    let of_these = [format!("{}/", here.display()), "**/worktrees/**".to_owned()];
    let only = of_these.map(|of| {
        format!(
            "[filter \"big\"]\n\tclean = \"{filter}\"\n\
             [includeIf \"gitdir:{of}\"]\n\tpath = {}\n",
            below.display()
        )
    });
    fs::write(&settings, &only[0]).unwrap();
    repo.0
        .set_env("GIT_CONFIG_GLOBAL", settings.to_str().unwrap());

    let worktree = repo.root.join(".branchyard/worktrees/one");
    let there = worktree.to_str().unwrap();
    repo.git(&[&["-C", there], &LOCAL[..], &["update", "--init"]].concat());
    fs::write(worktree.join("notes.mine"), "mine\n").unwrap();
    let inside = format!("{there}/lib");
    fs::write(format!("{inside}/.gitattributes"), "* filter=big\n").unwrap();
    fs::write(format!("{inside}/lib.txt"), "2\n").unwrap();
    commit_all(&repo, &inside);
    fs::write(format!("{inside}/lib.txt"), "3\n").unwrap();
    assert_eq!(repo.git(&["-C", &inside, "status", "-s"]), " M lib.txt\n");
    assert!(ran.exists(), "git runs it when nothing tells it not to");
    fs::remove_file(&ran).unwrap();

    for only in only {
        fs::write(&settings, only).unwrap();
        // Something to merge, each time.
        repo.git(&["-C", there, "commit", "-q", "--allow-empty", "-m", "more"]);
        let out = repo.ok(&["merge", "one", "--into", "main"]);
        let said = stderr(&out);
        assert!(said.contains("so main lacks them: lib\n"), "{said}");
        assert!(!said.contains("notes.mine"), "{said}");
        assert!(!ran.exists(), "the look ran the filter");
    }
}

/// A person can have git take every path for what it is, and then what tells
/// git to leave out the files that were copied there would be a path as well.
#[test]
fn a_merge_does_not_name_what_was_copied_whatever_a_path_is_to_git() {
    let repo = Repo::new();
    let copy = "[workspace]\ncopy = [\".env\"]\n";
    fs::write(repo.root.join("branchyard.toml"), copy).unwrap();
    fs::write(repo.root.join(".env"), "key\n").unwrap();
    repo.branch("one", &[]);
    let worktree = repo.root.join(".branchyard/worktrees/one");
    assert!(worktree.join(".env").exists());
    let mut merge = repo.command(repo.by_path());
    merge.args(["merge", "one", "--into", "main", "--rm"]);
    let out = merge.env("GIT_LITERAL_PATHSPECS", "1").output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stderr(&out), "");
    assert!(!worktree.exists());
}

/// A commit that reaches the branch while its check runs is not in the merge.
/// The merge says so, and with `--rm` keeps the branch, for the same command
/// to take it.
#[test]
fn a_merge_keeps_a_branch_that_got_a_commit_meanwhile() {
    let repo = Repo::new();
    for (name, flags) in [("one", &["--rm"][..]), ("two", &[])] {
        let worktree = repo.root.join(".branchyard/worktrees").join(name);
        let late = format!("{name}-late.txt");
        let check = repo.dir.join(format!("{name}.sh"));
        let script = format!(
            "cd '{}' && test ! -e {late} || exit 0\n\
             echo > {late} && git add {late} && git commit -q -m late\n",
            worktree.display()
        );
        fs::write(&check, script).unwrap();
        let check = format!("sh '{}'", check.display());
        let prompt = format!("WRITE {name}.txt=1");
        let run = ["run", &prompt, "--name", name, "--check", &check];
        assert!(repo.by_agent(&run).status.success());
        let merge = [&["merge", name, "--into", "main"], flags].concat();
        let again = merge.join(" ");

        let out = repo.ok(&merge);
        let mut said = format!(
            "by: {name} got commits while it was merged, so main lacks them: \
             run `by {again}` again\n"
        );
        if !flags.is_empty() {
            said.push_str(&format!("by: kept {name}\n"));
        }
        assert_eq!(stderr(&out), said);
        // Nor does it tell anyone to remove the branch.
        let text = stdout(&out);
        assert!(text.starts_with(&format!("merged {name} into main (")));
        assert!(text.ends_with(")\n"), "{text}");
        assert!(!repo.root.join(&late).exists());
        let shown = repo.json(&["show", name, "--json"]);
        assert_eq!(shown["status"]["state"], "ready");

        let out = repo.ok(&merge);
        assert_eq!(stderr(&out), "");
        assert!(repo.root.join(&late).is_file());
        assert_eq!(worktree.exists(), flags.is_empty());
    }
}

/// A look that fails has not found that there is nothing: the branch stays.
/// One whose folder is gone has nothing there, and goes.
#[test]
fn a_merge_that_cannot_look_for_what_nobody_committed_keeps_the_branch() {
    type Spoil = fn(&Repo, &str);
    let ways: [Spoil; 3] = [
        |repo, _| fs::write(repo.root.join(".git/worktrees/one/index"), "junk").unwrap(),
        // Whose changes are these? Nobody can tell.
        |repo, there| drop(repo.git(&["-C", there, "checkout", "-q", "--detach"])),
        // Somebody has the branch in a folder of theirs, which git would
        // delete with the branch.
        |repo, there| {
            repo.git(&["-C", there, "checkout", "-q", "--detach"]);
            let theirs = repo.dir.join("theirs");
            repo.git(&["worktree", "add", "-q", theirs.to_str().unwrap(), "by/one"]);
            fs::write(theirs.join("mine.txt"), "mine\n").unwrap();
        },
    ];
    for spoil in ways {
        let repo = Repo::new();
        repo.branch("one", &[]);
        let worktree = repo.root.join(".branchyard/worktrees/one");
        fs::write(worktree.join("left.txt"), "left\n").unwrap();
        spoil(&repo, worktree.to_str().unwrap());
        let out = repo.ok(&["merge", "one", "--into", "main", "--rm", "--json"]);
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(value["left_behind"], Value::Null);
        assert_eq!(value["removed"], false);
        let said = stderr(&out);
        let kept =
            "by: kept one; `by rm one` deletes it with what it may have that nobody committed\n";
        assert!(said.contains(kept), "{said}");
        assert!(worktree.join("left.txt").is_file());
        let theirs = repo.dir.join("theirs");
        assert_eq!(theirs.exists(), theirs.join("mine.txt").exists());
        assert!(repo.by(&["show", "one"]).status.success());
    }

    let repo = Repo::new();
    let out = repo.by_agent(&["run", "WRITE two.txt=2", "--name", "two"]);
    assert!(out.status.success(), "{}", stderr(&out));
    fs::remove_dir_all(repo.root.join(".branchyard/worktrees/two")).unwrap();
    let out = repo.ok(&["merge", "two", "--into", "main", "--rm"]);
    assert_eq!(stderr(&out), "");
    assert!(stdout(&out).ends_with("removed two\n"), "{}", stdout(&out));
    assert!(repo.root.join("two.txt").is_file());
}

/// A branch that someone moved to commits without the one it started from
/// cannot be merged, and the refusal says where to put that right.
#[test]
fn a_branch_moved_off_its_base_is_refused_with_the_way_back() {
    let repo = Repo::new();
    fs::write(repo.root.join("second.txt"), "2\n").unwrap();
    repo.git(&["add", "second.txt"]);
    repo.git(&["commit", "-q", "-m", "second"]);
    repo.branch("one", &[]);
    let worktree = repo.root.join(".branchyard/worktrees/one");
    let there = worktree.to_str().unwrap();
    repo.git(&["-C", there, "reset", "-q", "--hard", "main~1"]);
    let refused = repo.by(&["merge", "one", "--into", "main"]);
    assert!(!refused.status.success());
    let said = stderr(&refused);
    assert!(said.contains("does not descend from base"), "{said}");
    assert!(said.contains("next: by open one"), "{said}");
}

#[test]
fn a_missing_harness_says_how_to_install_or_pick_one() {
    let repo = Repo::new();
    // A PATH with git and sh and nothing else: no `gemini`.
    let bin = repo.dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for tool in ["git", "sh"] {
        let found = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join(tool))
            .find(|path| path.is_file())
            .unwrap();
        std::os::unix::fs::symlink(found, bin.join(tool)).unwrap();
    }
    let run = |extra: &[&str]| {
        repo.command(env!("CARGO_BIN_EXE_by"))
            // In the user's own home gemini-cli cannot keep the default
            // policy, and that refusal comes before the PATH lookup.
            .args([
                "run",
                "x",
                "--harness",
                "gemini-cli",
                "--allow-unapproved-tools",
            ])
            .args(extra)
            .env("PATH", &bin)
            .output()
            .unwrap()
    };
    let out = run(&[]);
    assert_eq!(out.status.code(), Some(3));
    assert!(
        stderr(&out).ends_with(
            "by: gemini-cli is not installed: gemini was not found on PATH\n  next: by harnesses \
             install gemini-cli, or pick another with by harnesses\n"
        ),
        "{}",
        stderr(&out)
    );
    let json = run(&["--json"]);
    assert_eq!(json.status.code(), Some(3));
    let error = envelope(&json);
    assert_eq!(error["kind"], "harness_unavailable");
    assert_eq!(
        error["message"],
        "gemini-cli is not installed: gemini was not found on PATH"
    );
    assert_eq!(error["next"][0], "by harnesses install gemini-cli");
    // Why, as data: the hint above is read from it, not from the text.
    assert_eq!(
        error["detail"],
        serde_json::json!({"harness": "gemini-cli", "cause": "not_on_path"})
    );
    assert_eq!(error["exit"], 3);
}

#[test]
fn a_missing_argument_is_a_usage_sentence_not_a_denial() {
    let repo = Repo::new();
    let inspect = repo.by(&["inspect"]);
    assert_eq!(inspect.status.code(), Some(2));
    assert_eq!(
        stderr(&inspect),
        "by: inspect needs a branch outside a harness: `by inspect <branch>` (`by ls` lists \
         them)\n"
    );
    let ask = repo.by(&["ask", "why"]);
    assert_eq!(
        stderr(&ask),
        "by: ask needs --as <BRANCH> outside a harness, the branch that is acting: `by ask --as \
         <branch> ...` (`by ls` lists them)\n"
    );
    let wait = repo.by(&["wait"]);
    assert_eq!(
        stderr(&wait),
        "by: wait needs the branches to wait for outside a harness: `by wait <branch>...` (`by \
         ls` lists them)\n"
    );
    assert!(!stderr(&inspect).contains("denied"));
    let json = repo.by(&["inspect", "--json"]);
    assert_eq!(envelope(&json)["kind"], "usage");
    assert_eq!(json.status.code(), Some(2));
}

#[test]
fn a_timeout_that_is_not_a_number_says_what_it_needs() {
    let repo = Repo::new();
    let out = repo.by(&["wait", "x", "--timeout", "soon"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr(&out).contains(
            "invalid value 'soon' for '--timeout <SECONDS>': needs a number of seconds, such as \
             30 or 2.5"
        ),
        "{}",
        stderr(&out)
    );
    assert!(!stderr(&out).contains("float"), "{}", stderr(&out));
}

#[test]
fn a_config_value_of_the_wrong_type_is_a_sentence() {
    let repo = Repo::new();
    fs::write(
        repo.root.join("branchyard.toml"),
        "[defaults]\nbudget_usd = \"five\"\n",
    )
    .unwrap();
    let out = repo.by(&["ls"]);
    assert_eq!(out.status.code(), Some(3));
    let text = stderr(&out);
    assert!(
        text.contains("line 2: defaults.budget_usd needs a number, not \"five\""),
        "{text}"
    );
    assert!(!text.contains("f64"), "{text}");
    assert!(
        text.contains("(fix it, or check it with `by config validate`)"),
        "{text}"
    );

    let json = repo.by(&["ls", "--json"]);
    assert_eq!(json.status.code(), Some(3));
    let error = envelope(&json);
    assert_eq!(error["kind"], "config");
    assert_eq!(error["exit"], 3);
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("defaults.budget_usd needs a number"),
        "{error}"
    );
}

#[test]
fn a_refused_command_line_is_json_too_with_exit_2() {
    let repo = Repo::new();
    let out = repo.by(&["run", "--json", "--bogus"]);
    assert_eq!(out.status.code(), Some(2));
    let error = envelope(&out);
    assert_eq!(error["kind"], "usage");
    assert_eq!(error["exit"], 2);
    assert!(
        error["message"].as_str().unwrap().contains("--bogus"),
        "{error}"
    );
    assert_eq!(stderr(&out), "");
    // Help is still help.
    let help = repo.by(&["run", "--help", "--json"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(stdout(&help).contains("Usage: by run"), "{}", stdout(&help));
}

#[test]
fn a_server_that_does_not_answer_is_remote_unreachable() {
    let repo = Repo::new();
    let token = repo.dir.join("token");
    fs::write(&token, "secret\n").unwrap();
    // A Unix socket nobody listens on: refused at once, no port involved.
    let socket = format!("unix:{}", repo.dir.join("nobody.sock").display());
    let out = repo.by(&[
        "--remote",
        &socket,
        "--token-file",
        token.to_str().unwrap(),
        "ls",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    let error = envelope(&out);
    assert_eq!(error["kind"], "remote_unreachable");
    assert_eq!(error["exit"], 3);
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .starts_with("cannot reach "),
        "{error}"
    );
}

/// Every command that takes a branch reports its failures as the envelope
/// when `--json` is on the line, whichever path found the branch missing.
#[test]
fn every_branch_command_reports_an_unknown_branch_as_json() {
    let repo = Repo::new();
    let missing = "nope";
    let lines: &[&[&str]] = &[
        &["show", missing, "--json"],
        &["log", missing, "--json"],
        &["send", missing, "hi", "--json"],
        &["steer", missing, "hi", "--json"],
        &["cancel", missing, "--json"],
        &["merge", missing, "--json"],
        &["rm", missing, "--json"],
        &["rewind", missing, "--to", "0", "--yes", "--json"],
        &["compare", missing, "--json"],
        &["undo", missing, "--json"],
        &["pr", missing, "--json"],
        &["review", missing, "--json"],
        &["fork", missing, "hi", "--json"],
        &["check", missing, "--json"],
        &["inspect", missing, "--json"],
        &["wait", missing, "--json"],
        &["skills", "ls", missing, "--json"],
        &["diff", missing, "--json"],
    ];
    // A task is not a branch: its refusal is a sentence about the argument.
    let task = repo.by(&["task", "show", missing, "--json"]);
    assert_eq!(task.status.code(), Some(2), "{}", stderr(&task));
    let error = envelope(&task);
    assert_eq!(error["kind"], "usage");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .starts_with("no task nope"),
        "{error}"
    );
    for line in lines {
        let out = repo.by(line);
        assert_eq!(out.status.code(), Some(2), "{line:?}: {}", stderr(&out));
        let error = envelope(&out);
        let kind = error["kind"].as_str().unwrap_or_default();
        assert_eq!(kind, "unknown_branch", "{line:?}: {error}");
        assert_eq!(error["exit"], 2, "{line:?}: {error}");
        assert_eq!(stderr(&out), "", "{line:?}");
    }
}

/// `fan` takes `--json` and prints its branches; `rm` and `merge` print
/// what they did; `run --json` waits for the turn and prints the branch as
/// `show --json` does, with the activity on standard error.
#[test]
fn run_fan_merge_and_rm_print_json() {
    let repo = Repo::new();
    let agent = fake_agent!().display().to_string();

    let run = repo.by_agent(&["run", "WRITE a.txt=1", "--name", "first", "--json"]);
    assert!(run.status.success(), "{}", stderr(&run));
    let shown: Value = serde_json::from_slice(&run.stdout)
        .unwrap_or_else(|e| panic!("run --json printed {e}:\n{}", stdout(&run)));
    assert_eq!(shown["name"], "first");
    assert_eq!(shown["status"]["state"], "ready");
    assert!(shown.get("merge_readiness").is_some(), "{shown}");
    assert!(stderr(&run).contains("wrote a.txt"), "{}", stderr(&run));
    assert_eq!(shown, repo.json(&["show", "first", "--json"]));

    let fan = repo.by(&[
        "fan",
        "WRITE b.txt=1",
        "--harness",
        "gemini-cli,qwen-code",
        "--command",
        &agent,
        "--allow-unapproved-tools",
        "--json",
    ]);
    assert!(fan.status.success(), "{}\n{}", stdout(&fan), stderr(&fan));
    let fanned: Value = serde_json::from_slice(&fan.stdout).unwrap();
    let branches = fanned["branches"].as_array().unwrap();
    assert_eq!(branches.len(), 2, "{fanned}");
    assert!(branches.iter().all(|b| b["status"]["state"] == "ready"));
    assert!(fanned.get("judgement").is_none());

    let merge = repo.json(&["merge", "first", "--into", "main", "--json"]);
    assert_eq!(merge["branch"], "first");
    assert_eq!(merge["target"], "main");
    assert_eq!(merge["commit"].as_str().unwrap().len(), 40, "{merge}");
    assert_eq!(merge["check"], Value::Null);
    assert_eq!(merge["removed"], false);

    let gone = repo.json(&["rm", "first", "--json"]);
    assert_eq!(gone, serde_json::json!({"removed": "first"}));

    // A merge with a check says it passed, and --rm removes the branch.
    let checked = repo.by_agent(&[
        "run",
        "WRITE c.txt=1",
        "--name",
        "second",
        "--check",
        "true",
    ]);
    assert!(checked.status.success());
    let merged = repo.json(&["merge", "second", "--into", "main", "--rm", "--json"]);
    assert_eq!(merged["check"]["command"], serde_json::json!(["true"]));
    assert_eq!(merged["check"]["result"], "passed");
    assert_eq!(merged["removed"], true);
    assert!(!repo.root.join(".branchyard/worktrees/second").exists());
}

/// The local-mode note is about the repository, so it is said the first
/// time and not on every run.
#[test]
fn the_local_mode_note_is_printed_once_per_repository() {
    let repo = Repo::new();
    let first = repo.by_agent(&["run", "WRITE a.txt=1", "--name", "a"]);
    assert!(first.status.success());
    assert!(
        stderr(&first).contains("by: local mode:"),
        "{}",
        stderr(&first)
    );
    let second = repo.by_agent(&["run", "WRITE b.txt=1", "--name", "b"]);
    assert!(second.status.success());
    assert!(
        !stderr(&second).contains("local mode:"),
        "{}",
        stderr(&second)
    );
    let send = repo.by_agent(&["send", "a", "WHOAMI"]);
    assert!(!stderr(&send).contains("local mode:"), "{}", stderr(&send));
}

/// `by mcp --list-tools` prints the tools and their input schemas without a
/// repository, a branch or a token.
#[test]
fn mcp_lists_its_tools_without_a_branch_or_a_token() {
    let repo = Repo::new();
    let out = repo.outside(&["mcp", "--list-tools"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let listing: Value = serde_json::from_slice(&out.stdout).unwrap();
    let tools = listing["tools"].as_array().unwrap();
    let spawn = tools.iter().find(|t| t["name"] == "spawn").unwrap();
    assert_eq!(spawn["inputSchema"]["type"], "object");
    assert!(
        spawn["inputSchema"]["properties"]["prompt"].is_object(),
        "{spawn}"
    );
    assert!(tools.len() >= 10, "{}", tools.len());
    assert!(repo.by(&["mcp", "--root", "/r"]).status.code() == Some(2));
}

#[test]
fn mcp_manager_help_and_child_guard_work_without_a_repository() {
    let repo = Repo::new();
    // Operator startup must not parse the current directory's task defaults.
    fs::write(repo.dir.join("branchyard.toml"), "[invalid toml").unwrap();
    let help = repo.outside(&["mcp", "manager", "--help"]);
    assert!(help.status.success(), "{}", stderr(&help));
    assert!(stdout(&help).contains("--token-file <FILE>"));
    assert!(stdout(&help).contains("--ca-file <FILE>"));
    for reserved in [branchyard::ENV_BRANCH, branchyard::ENV_TOKEN] {
        let out = branchyard_testkit::hermetic(&mut Command::new(env!("CARGO_BIN_EXE_by")))
            .args([
                "mcp",
                "manager",
                "--url",
                "http://127.0.0.1:1",
                "--token-file",
            ])
            .arg(repo.dir.join("does-not-exist.token"))
            .arg("--json")
            .current_dir(&repo.dir)
            .env(reserved, "fixture-managed-authority")
            .env(
                branchyard_support::MANAGER_TOKEN_ENV,
                "fixture-operator-secret",
            )
            .output()
            .unwrap();
        let error = envelope(&out);
        assert_eq!(out.status.code(), Some(3), "{error}");
        assert_eq!(error["kind"], "config");
        assert!(
            error["message"].as_str().unwrap().contains("managed"),
            "{error}"
        );
        assert_eq!(error["next"], serde_json::json!(["by mcp manager --help"]));
        assert!(!stdout(&out).contains("fixture-operator-secret"));
        assert!(!stderr(&out).contains("fixture-operator-secret"));
        assert!(
            !stdout(&out).contains("does-not-exist"),
            "guard must precede token loading: {error}"
        );
    }
}

#[test]
fn a_profile_that_cannot_route_approvals_says_how_to_allow_it() {
    let repo = Repo::new();
    // A PATH with git, sh and a `pi` that only knows its version: the
    // refusal comes before Pi is started.
    let bin = repo.dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for tool in ["git", "sh"] {
        let found = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join(tool))
            .find(|path| path.is_file())
            .unwrap();
        std::os::unix::fs::symlink(found, bin.join(tool)).unwrap();
    }
    fs::write(bin.join("pi"), "#!/bin/sh\necho 1.4.0\n").unwrap();
    fs::set_permissions(
        bin.join("pi"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let run = |extra: &[&str]| {
        repo.command(env!("CARGO_BIN_EXE_by"))
            .args(["run", "x", "--harness", "pi"])
            .args(extra)
            .env("PATH", &bin)
            .output()
            .unwrap()
    };
    let out = run(&[]);
    assert_eq!(out.status.code(), Some(4), "{}", stderr(&out));
    let text = stderr(&out);
    assert!(
        text.contains(
            "by: unsupported: pi-rpc does not route tool permission requests to Branchyard, so \
             its tools would run without your policy\n  next: add --allow-unapproved-tools (its \
             tools then run under the harness's own permissions, not your policy), or pick \
             another profile: by harnesses --profiles\n"
        ) && !text.contains("TaskOptions"),
        "{text}"
    );
    let json = envelope(&run(&["--json"]));
    assert_eq!(json["kind"], "unsupported", "{json}");
    assert_eq!(json["next"].as_array().map(Vec::len), Some(2), "{json}");
    // Refused by policy: exit 4, and the profile as data.
    assert_eq!(json["exit"], 4, "{json}");
    assert_eq!(
        json["detail"],
        serde_json::json!({"unsupported": "unrouted_approvals", "profile": "pi-rpc"})
    );
}

/// Every failure exits with the status of its kind, and with `--json` the
/// envelope's `exit` says which: 1 the operation failed, 2 the command
/// line, 3 something around the command, 4 refused (docs/cli.md, "Exit
/// status").
#[test]
fn each_kind_exits_with_its_status_and_the_envelope_says_which() {
    let repo = Repo::new();
    repo.branch("broken", &["--check", "false"]);
    repo.branch("plain", &[]);
    let token = repo.dir.join("token");
    fs::write(&token, "secret\n").unwrap();
    let token = token.display().to_string();
    let socket = format!("unix:{}", repo.dir.join("nobody.sock").display());
    let remote = ["--remote", &socket, "--token-file", &token];
    let cases: Vec<(Vec<&str>, &str, i32)> = vec![
        (vec!["merge", "broken", "--json"], "check_failed", 1),
        (vec!["show", "nope", "--json"], "unknown_branch", 2),
        (vec!["run", "--json", "--bogus"], "usage", 2),
        (vec!["--repo", "app", "ls", "--json"], "usage", 2),
        (
            [&remote[..], &["ls", "--json"]].concat(),
            "remote_unreachable",
            3,
        ),
        (
            vec!["spawn", "x", "--parent", "plain", "--json"],
            "denied",
            4,
        ),
    ];
    for (line, kind, code) in &cases {
        let out = repo.by(line);
        assert_eq!(out.status.code(), Some(*code), "{line:?}: {}", stderr(&out));
        let error = envelope(&out);
        assert_eq!(error["kind"], *kind, "{line:?}: {error}");
        assert_eq!(error["exit"], *code, "{line:?}: {error}");
    }
    let outside = repo.outside(&["ls", "--json"]);
    assert_eq!(outside.status.code(), Some(3));
    assert_eq!(envelope(&outside)["exit"], 3);
}

/// The failures given a kind and a next command in place of a bare
/// sentence: what each says, as text and as JSON, and its status.
#[test]
fn reports_say_what_failed_and_the_command_to_run() {
    let repo = Repo::new();
    // Remote options without a server: the command line, 2.
    let out = repo.by(&["--repo", "app", "ls"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        stderr(&out),
        "by: --token-file and --repo apply to remote mode; pass --remote URL too\n  next: add \
         --remote URL (or set BRANCHYARD_REMOTE), or drop --token-file and --repo\n"
    );

    // A prompt file that is not there: the operating system's words, not
    // its error number.
    let missing = repo.dir.join("no-such-prompt.txt").display().to_string();
    let out = repo.by(&["send", "any", "--prompt-file", &missing]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        stderr(&out),
        format!(
            "by: --prompt-file {missing}: no such file or directory\n  next: give a file that \
             holds the prompt, or - to read it from standard input\n"
        )
    );
    let empty = repo.dir.join("empty.txt");
    fs::write(&empty, "\n\n").unwrap();
    let out = repo.by(&[
        "send",
        "any",
        "--prompt-file",
        empty.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2));
    let error = envelope(&out);
    assert_eq!(error["kind"], "usage");
    assert_eq!(
        error["message"],
        format!("--prompt-file {} holds no prompt", empty.display())
    );
    assert_eq!(
        error["next"],
        serde_json::json!(["write the prompt into the file, or pass it as an argument"])
    );

    // A merge from a detached HEAD has no branch to merge into.
    repo.branch("one", &[]);
    repo.git(&["checkout", "-q", "--detach"]);
    let out = repo.by(&["merge", "one"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        stderr(&out),
        "by: HEAD is detached, so there is no branch to merge into\n  next: pass --into \
         <branch>, or git switch <branch>, then merge again\n"
    );
    let error = envelope(&repo.by(&["merge", "one", "--json"]));
    assert_eq!(error["kind"], "usage");
    assert_eq!(error["next"].as_array().map(Vec::len), Some(2), "{error}");
    repo.git(&["checkout", "-q", "main"]);

    // A server's queue is not here.
    let out = repo.by_agent(&["run", "x", "--priority", "5"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(
        stderr(&out).ends_with(
            "by: --priority orders a server's queue, and this command runs here\n  next: add \
             --remote URL, or drop --priority\n"
        ),
        "{}",
        stderr(&out)
    );

    // `by remote ssh` without a remote, or with one that is not ssh://.
    let out = repo.by(&["remote", "ssh", "status"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        stderr(&out),
        "by: by remote ssh needs the remote it manages\n  next: by remote ssh status \
         ssh://host/path, or pass --remote ssh://host/path\n"
    );
    let out = repo.by(&["remote", "ssh", "status", "https://h.test", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    let error = envelope(&out);
    assert_eq!(
        error["message"],
        "https://h.test is not an ssh:// remote; by remote ssh manages those only"
    );
    assert_eq!(error["exit"], 2);

    // A harness the catalog does not know.
    let out = repo.by(&["models", "list", "--harness", "nope", "--json"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    let error = envelope(&out);
    assert_eq!(error["kind"], "unknown_harness");
    assert_eq!(error["next"][0], "by harnesses --all (lists them)");
}

/// `by harnesses` and `by setup` fail as every command does: what failed
/// and the command to run on standard error, or with `--json` the envelope
/// with its `exit`, and the status of the kind. None of these needs a
/// harness, a network or a terminal.
#[test]
fn harness_and_setup_failures_say_what_failed_and_the_command_to_run() {
    let repo = Repo::new();
    // A harness the catalog does not know: the command line, 2.
    let out = repo.by(&["harnesses", "install", "nope"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert_eq!(
        stderr(&out),
        "by: nope is not a harness Branchyard knows\n  next: by harnesses --all (lists them)\n"
    );
    let json = repo.by(&["harnesses", "install", "nope", "--json"]);
    assert_eq!(json.status.code(), Some(2));
    let error = envelope(&json);
    assert_eq!(error["kind"], "unknown_harness");
    assert_eq!(error["exit"], 2);
    assert_eq!(
        error["next"],
        serde_json::json!(["by harnesses --all (lists them)"])
    );
    assert_eq!(stderr(&json), "");

    // `--on` naming no recipe: 2, before anything is detected.
    let out = repo.by(&["harnesses", "login", "codex", "--on", "recipe:"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        stderr(&out),
        "by: --on recipe:NAME needs a recipe's name\n  next: by recipe list (lists the recipes)\n"
    );

    // A provider the harness has no login for: 2, naming the one it has.
    let json = repo.by(&[
        "harnesses",
        "login",
        "claude-code",
        "--provider",
        "gemini",
        "--json",
    ]);
    assert_eq!(json.status.code(), Some(2));
    let error = envelope(&json);
    assert_eq!(error["kind"], "usage");
    assert_eq!(error["exit"], 2);
    assert_eq!(
        error["next"][0],
        "by harnesses login claude-code --provider zai"
    );

    // A harness's own `by` may not install one: refused, 4.
    let inside = |extra: &[&str]| {
        repo.command(env!("CARGO_BIN_EXE_by"))
            .args(["harnesses", "install", "codex"])
            .args(extra)
            .env("BRANCHYARD_BRANCH", "b")
            .output()
            .unwrap()
    };
    let out = inside(&[]);
    assert_eq!(out.status.code(), Some(4), "{}", stderr(&out));
    assert_eq!(
        stderr(&out),
        "by: a harness running on a branch (b) cannot install harnesses; that is a person's \
         decision, made outside any branch\n  next: run it from your own terminal, outside any \
         branch\n"
    );
    let json = inside(&["--json"]);
    assert_eq!(json.status.code(), Some(4));
    let error = envelope(&json);
    assert_eq!(
        (error["kind"].as_str(), error["exit"].as_i64()),
        (Some("denied"), Some(4))
    );

    // `by setup` outside a repository: around the command, 3.
    let here = fs::canonicalize(&repo.dir).unwrap();
    let out = repo.outside(&["setup"]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert_eq!(
        stderr(&out),
        format!(
            "by: {} is not inside a git repository, and branchyard.toml belongs to one\n  next: \
             cd into a repository (or git init here), then by setup, or by setup --no-config \
             (installs hooks alone)\n",
            here.display()
        )
    );
    let json = repo.outside(&["setup", "--json"]);
    assert_eq!(json.status.code(), Some(3));
    let error = envelope(&json);
    assert_eq!(error["kind"], "not_a_repository");
    assert_eq!(error["exit"], 3);
    assert_eq!(error["next"].as_array().map(Vec::len), Some(2), "{error}");
    assert_eq!(stderr(&json), "");
}

/// `by init`'s refusals keep the setup protocol's envelope (with its
/// `paths`), and gain the exit status of their kind; a usage error no
/// longer ends the process from inside the command.
#[test]
fn init_refusals_are_reports_with_their_status() {
    let repo = Repo::new();
    // The project topic outside a repository: around the command, 3.
    let out = repo.outside(&["init", "project", "--json", "--next"]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    let error = envelope(&out);
    assert_eq!(error["kind"], "not_a_repository");
    assert_eq!(error["exit"], 3);

    // A plugin install that names no harness: the command line, 2.
    let out = repo.by(&["init", "plugin", "--apply", "--json"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    let error = envelope(&out);
    assert_eq!(error["kind"], "usage");
    assert_eq!(
        error["message"],
        "name harness IDs or --all-detected; `by init plugin` lists them"
    );
    assert_eq!(error["exit"], 2);
    let out = repo.by(&["init", "plugin", "--apply"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        stderr(&out),
        "by: name harness IDs or --all-detected; `by init plugin` lists them\n"
    );

    // No terminal: the protocol's commands, 2.
    let out = repo.by(&["init"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr(&out).starts_with(
            "by: by init asks questions on a terminal, and none is attached.\nHarnesses and \
             scripts use the JSON protocol instead:\n"
        ),
        "{}",
        stderr(&out)
    );
}
