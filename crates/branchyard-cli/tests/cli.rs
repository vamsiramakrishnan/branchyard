//! The built `by` binary end to end, against a temporary repository and the
//! fake ACP agent from branchyard-runtime. Hermetic: no real harness, no
//! network. Requires `git` and `sh`.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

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
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn run_ls_diff_log_merge_and_rm() {
    let repo = Repo::new();
    let out = repo.by_agent(&["run", "WRITE hello.txt=hi", "--name", "hello"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    assert!(stderr(&out).contains("no sandbox"), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("wrote hello.txt"), "{text}");
    assert!(
        text.contains("by/hello") && text.contains("ready"),
        "{text}"
    );

    let list = repo.json(&["ls", "--json"]);
    let branches = list.as_array().unwrap();
    assert_eq!(branches.len(), 1);
    assert_eq!(branches[0]["name"], "hello");
    assert_eq!(branches[0]["status"]["state"], "ready");
    assert_eq!(branches[0]["candidate"]["files_changed"], 1);
    assert_eq!(branches[0]["profile"], "gemini-cli-acp");

    let diff = repo.by(&["diff", "hello"]);
    assert!(stdout(&diff).contains("+hi"), "{}", stdout(&diff));

    let log = stdout(&repo.by(&["log", "hello"]));
    for expected in [
        "status: running",
        "harness ready",
        "prompt: WRITE hello.txt=hi",
        "wrote hello.txt",
        "candidate ",
        "session closed",
        "status: ready",
    ] {
        assert!(log.contains(expected), "{expected:?} missing from\n{log}");
    }
    let events = repo.json(&["log", "hello", "--json"]);
    let events = events.as_array().unwrap();
    assert_eq!(events[0]["activity"], "status");
    assert!(events.iter().any(|e| e["event"]["type"] == "turn_ended"));

    let merged = repo.by(&["merge", "hello"]);
    assert!(merged.status.success(), "{}", stderr(&merged));
    assert!(
        stdout(&merged).starts_with("merged hello into main"),
        "{}",
        stdout(&merged)
    );
    assert_eq!(
        fs::read_to_string(repo.root.join("hello.txt")).unwrap(),
        "hi\n"
    );
    assert_eq!(
        repo.json(&["show", "hello", "--json"])["status"]["state"],
        "merged"
    );

    let removed = repo.by(&["rm", "hello"]);
    assert_eq!(stdout(&removed), "removed hello\n");
    assert_eq!(repo.json(&["ls", "--json"]), Value::Array(Vec::new()));
    assert_eq!(
        repo.git(&["status", "--porcelain", "--untracked-files=all"]),
        ""
    );
}

#[test]
fn without_a_terminal_permissions_are_denied_and_shown() {
    let repo = Repo::new();
    let out = repo.by_agent(&["run", "PERMISSION WRITE p.txt=1", "--name", "p"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("will be denied"), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("denied write marker: Denied by Branchyard policy."),
        "{text}"
    );
    let log = stdout(&repo.by(&["log", "p"]));
    assert!(log.contains("denied write marker"), "{log}");

    let yes = repo.by_agent(&["run", "PERMISSION WRITE p.txt=1", "--name", "q", "--yes"]);
    assert!(
        stdout(&yes).contains("allowed write marker"),
        "{}",
        stdout(&yes)
    );
    let events = repo.json(&["log", "q", "--json"]);
    let decision = events
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["activity"] == "decision")
        .unwrap()
        .clone();
    assert_eq!(decision["allowed"], true);
    assert_eq!(decision["source"]["kind"], "default");
}

/// DeepSeek Harness asks with only the call's id; the line names the tool
/// and its command from the call's earlier update, not `acp:other` and an
/// id, live and in `by log`.
#[test]
fn a_permission_asked_by_call_id_alone_shows_the_tool_and_its_command() {
    let repo = Repo::new();
    let out = repo.by_agent(&["run", "PERMISSION_BY_ID", "--name", "byid", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("asks bash: touch marker.txt"), "{text}");
    assert!(text.contains("allowed bash"), "{text}");
    let log = stdout(&repo.by(&["log", "byid"]));
    assert!(log.contains("asks bash: touch marker.txt"), "{log}");
    assert!(!log.contains("toolCallId"), "{log}");
}

/// Gemini CLI 0.65.0 answers `session/load` and streams the history it
/// replays after the answer. A `by send` shows and logs only its own turn
/// (round 8: the earlier turns printed as the new turn's output).
#[test]
fn a_send_after_a_late_history_replay_shows_only_its_own_turn() {
    let mut repo = Repo::new();
    repo.0.set_env("FAKE_ACP_REPLAY", "after");
    let first = repo.by_agent(&["run", "WRITE one.txt=1", "--name", "replay"]);
    assert!(first.status.success(), "{}", stderr(&first));
    let sent = repo.by_agent(&["send", "replay", "WHOAMI"]);
    assert!(sent.status.success(), "{}", stderr(&sent));
    let text = stdout(&sent);
    // Loaded, not resumed: the fake advertises no session/resume.
    assert!(text.contains("resumed=true"), "{text}");
    assert!(!text.contains("replayed"), "{text}");
    let log = stdout(&repo.by(&["log", "replay"]));
    assert!(log.contains("resumed=true"), "{log}");
    assert!(!log.contains("replayed"), "{log}");
    assert!(!log.contains("an earlier prompt"), "{log}");
    assert!(!log.contains("an earlier reply"), "{log}");
}

#[test]
fn fan_prefixes_branches_and_compares_them() {
    let repo = Repo::new();
    let out = repo.by_agent(&[
        "fan",
        "WRITE f.txt=x",
        "--harness",
        "gemini-cli,qwen-code",
        "--yes",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("write-f-txt-x-gemini-cli │ wrote f.txt"),
        "{text}"
    );
    assert!(
        text.contains("write-f-txt-x-qwen-code  │ wrote f.txt"),
        "{text}"
    );
    assert!(text.contains("by diff write-f-txt-x-qwen-code"), "{text}");
    assert_eq!(repo.json(&["ls", "--json"]).as_array().unwrap().len(), 2);
}

/// A long prompt's fan names keep their harness suffixes within the 40
/// characters the comparison table shows, so its rows stay apart (round 8:
/// two rows read `create-a-file-named-fan-txt-containing-…`).
#[test]
fn a_fans_rows_stay_apart_however_long_its_prompt() {
    let repo = Repo::new();
    let out = repo.by_agent(&[
        "fan",
        "WRITE fan.txt=1 then create a file named fan txt containing the word fan",
        "--harness",
        "gemini-cli,qwen-code",
        "--yes",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    let list = repo.json(&["ls", "--json"]);
    let names: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    let table: Vec<&str> = text
        .lines()
        .skip_while(|line| !line.starts_with("BRANCH"))
        .collect();
    for name in &names {
        assert!(name.len() <= 40, "{name}");
        // The comparison table's row shows the whole name.
        assert!(
            table
                .iter()
                .any(|line| line.starts_with(&format!("{name} "))),
            "{name} in\n{text}"
        );
    }
    assert!(
        names.iter().any(|n| n.ends_with("-gemini-cli")),
        "{names:?}"
    );
    assert!(names.iter().any(|n| n.ends_with("-qwen-code")), "{names:?}");
}

#[test]
fn send_continues_and_max_minutes_interrupts() {
    let repo = Repo::new();
    assert!(repo
        .by_agent(&["run", "WHOAMI", "--name", "s"])
        .status
        .success());
    let sent = repo.by_agent(&["send", "s", "WHOAMI"]);
    assert!(stdout(&sent).contains("resumed=true"), "{}", stdout(&sent));

    let hung = repo.by_agent(&["run", "HANG", "--name", "h", "--max-minutes", "0.005"]);
    assert!(hung.status.success(), "{}", stderr(&hung));
    assert!(
        stdout(&hung).contains("over budget: max_duration"),
        "{}",
        stdout(&hung)
    );
}

#[test]
fn by_cancel_stops_a_turn_that_another_by_runs() {
    let repo = Repo::new();
    let agent = fake_agent!().display().to_string();
    let running = repo
        .command(env!("CARGO_BIN_EXE_by"))
        .args(["run", "HANG", "--name", "held", "--harness", "gemini-cli"])
        // The fake agent has no permission system of its own for the
        // policy to compose with.
        .args(["--command", &agent, "--allow-unapproved-tools"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let runner = std::thread::spawn(move || running.wait_with_output().unwrap());
    wait::until("the turn to start", || {
        stdout(&repo.by(&["log", "held"])).contains("prompt: HANG")
    });
    // Another process may not send to it while it runs.
    let refused = repo.by_agent(&["send", "held", "WHOAMI"]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("by: held is still running its turn\n  next: by wait held"),
        "{}",
        stderr(&refused)
    );
    let cancel = repo.by(&["cancel", "held"]);
    assert!(cancel.status.success(), "{}", stderr(&cancel));
    assert_eq!(stdout(&cancel), "asked held to stop\n");
    let ran = runner.join().unwrap();
    assert!(ran.status.success(), "{}", stderr(&ran));
    assert!(stdout(&ran).contains("interrupted"), "{}", stdout(&ran));
    assert_eq!(
        repo.json(&["show", "held", "--json"])["status"]["state"],
        "interrupted"
    );
    let log = stdout(&repo.by(&["log", "held"]));
    // The command that asked, said once (not "cancelled by by cancel").
    assert!(log.contains("warning: cancelled with `by cancel`"), "{log}");
    // Settled: a second cancel changes nothing and says what to use.
    let again = stdout(&repo.by(&["cancel", "held"]));
    assert!(
        again.starts_with("held had already stopped (interrupted), so the cancel changed nothing")
            && again.contains("by discard held"),
        "{again}"
    );
}

#[test]
fn errors_exit_nonzero() {
    let repo = Repo::new();
    let missing = repo.by(&["merge", "nope"]);
    assert_eq!(missing.status.code(), Some(2));
    assert_eq!(
        stderr(&missing),
        "by: no branch named nope\n  next: by ls\n"
    );

    let usage = repo.by(&["run"]);
    assert_eq!(usage.status.code(), Some(2));

    let unknown = repo.by(&["run", "x", "--harness", "nope"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(stderr(&unknown).contains("no harness or profile named nope"));

    let absent = repo.by(&[
        "run",
        "x",
        "--harness",
        "gemini-cli",
        "--command",
        "/nonexistent/agent",
        "--allow-unapproved-tools",
    ]);
    assert_eq!(absent.status.code(), Some(3));
    assert!(
        stderr(&absent).contains("unavailable"),
        "{}",
        stderr(&absent)
    );

    let failed = repo.by_agent(&["run", "EXIT", "--name", "exits"]);
    assert_eq!(failed.status.code(), Some(1), "{}", stdout(&failed));
    assert!(stdout(&failed).contains("failed"), "{}", stdout(&failed));

    let outside = branchyard_testkit::hermetic(&mut Command::new(env!("CARGO_BIN_EXE_by")))
        .args(["ls"])
        .current_dir(&repo.dir)
        .env(
            "BRANCHYARD_USER_CONFIG",
            "/nonexistent/branchyard-config.toml",
        )
        .output()
        .unwrap();
    assert_eq!(outside.status.code(), Some(3));
    assert!(stderr(&outside).contains("not inside a git repository"));
}

#[test]
fn watch_prints_the_tree_once_or_logs_changes_until_q() {
    let repo = Repo::new();
    let empty = repo.by(&["watch", "--once"]);
    assert!(empty.status.success(), "{}", stderr(&empty));
    assert!(
        stdout(&empty).contains("no branches yet"),
        "{}",
        stdout(&empty)
    );

    assert!(repo
        .by_agent(&["run", "WRITE w.txt=1", "--name", "w", "--yes"])
        .status
        .success());
    let agent = fake_agent!().display().to_string();
    // ACP cannot fork a session: the refusal names the flag that starts a
    // fresh one (round 8 said only "fork with a fresh session").
    let refused = repo.by(&[
        "fork",
        "w",
        "WRITE v.txt=2",
        "--name",
        "w-alt",
        "--yes",
        "--command",
        &agent,
    ]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("gemini-cli-acp cannot fork a session; pass --fresh-session"),
        "{}",
        stderr(&refused)
    );
    let fork = repo.by(&[
        "fork",
        "w",
        "WRITE v.txt=2",
        "--name",
        "w-alt",
        "--fresh-session",
        "--yes",
        "--command",
        &agent,
    ]);
    assert!(fork.status.success(), "{}", stderr(&fork));
    let once = repo
        .command(env!("CARGO_BIN_EXE_by"))
        .args(["watch", "--once"])
        .env("COLUMNS", "100")
        .output()
        .unwrap();
    let frame = stdout(&once);
    assert!(frame.starts_with("by watch · "), "{frame}");
    assert!(
        frame.contains("\nw        gemini-cli  ready"),
        "the root row:\n{frame}"
    );
    assert!(
        frame.contains("\n└ w-alt  gemini-cli  ready"),
        "the fork indented under it:\n{frame}"
    );
    assert!(frame.contains("wrote v.txt"), "{frame}");
    assert!(frame.lines().all(|l| l.chars().count() <= 100), "{frame}");

    // Without a terminal: one line per change, until `q` on stdin.
    use std::io::{BufRead, BufReader, Write};
    let mut child = repo
        .command(env!("CARGO_BIN_EXE_by"))
        .args(["watch", "--interval", "0.1"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = lines.next().unwrap().unwrap();
    assert!(first.contains("  w  ready  turns 1"), "{first}");
    let second = lines.next().unwrap().unwrap();
    assert!(second.contains("  w-alt  ready"), "{second}");
    child.stdin.take().unwrap().write_all(b"q\n").unwrap();
    let exited = wait::try_until_for(std::time::Duration::from_secs(10), || {
        child.try_wait().unwrap()
    });
    match exited {
        Ok(status) => assert!(status.success()),
        Err(_) => {
            branchyard_support::best_effort("kill the watch process", child.kill());
            panic!("by watch did not exit on q");
        }
    }
}

/// A dashboard that stays open shows what a person commits in a branch's
/// worktree meanwhile, and `m` may then merge it.
#[test]
fn an_open_watch_sees_a_commit_made_by_hand() {
    let repo = Repo::new();
    let run = repo.by_agent(&["run", "say hi", "--name", "w", "--yes"]);
    assert!(run.status.success(), "{}", stderr(&run));
    let log = repo.dir.join("watch.log");
    let mut watch = repo
        .command(env!("CARGO_BIN_EXE_by"))
        .args(["watch", "--interval", "0.1"])
        .stdin(Stdio::piped())
        .stdout(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let says = |what: &str| {
        wait::try_until_for(wait::DEFAULT_TIMEOUT, || {
            let lines = fs::read_to_string(&log).unwrap();
            match lines.contains(what) {
                true => Ok(()),
                false => Err(lines),
            }
        })
    };
    let before = says("  w  no changes  ");
    let worktree = repo.root.join(".branchyard/worktrees/w");
    fs::write(worktree.join("hand.txt"), "h\n").unwrap();
    let there = worktree.to_str().unwrap();
    repo.git(&["-C", there, "add", "hand.txt"]);
    repo.git(&["-C", there, "commit", "-q", "-m", "by hand"]);
    let after = says("  w  ready  ");
    branchyard_support::best_effort("stop by watch", watch.kill());
    watch.wait().unwrap();
    assert_eq!((before, after), (Ok(()), Ok(())));
}

/// `by watch` on a pseudo-terminal (util-linux `script`) as a cockpit:
/// `m` then `y` on the selected ready branch runs `by merge`, whose result
/// the dashboard shows, then `q` quits and restores the terminal.
#[cfg(target_os = "linux")]
#[test]
fn the_watch_cockpit_merges_the_selected_branch_on_m_then_y() {
    use std::io::Write;
    use std::process::Stdio;
    if !Path::new("/usr/bin/script").exists() {
        eprintln!("skipped: no /usr/bin/script for a pseudo-terminal");
        return;
    }
    let repo = Repo::new();
    let run = repo.by_agent(&[
        "run",
        "WRITE w.txt=1",
        "--name",
        "w",
        "--yes",
        "--check",
        "test -f w.txt",
    ]);
    assert!(run.status.success(), "{}", stderr(&run));
    let by = env!("CARGO_BIN_EXE_by");
    let mut watch = repo.command("/usr/bin/script");
    watch
        .args([
            "-qfc",
            &format!("stty cols 120 rows 30; {by} watch --interval 0.2"),
            "/dev/null",
        ])
        .env("TERM", "xterm")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut process = watch.spawn().unwrap();
    let mut keys = process.stdin.take().unwrap();
    // Every row the terminal has shown, recorded whenever the cursor
    // leaves it: ratatui redraws only changed cells, and several frames
    // can arrive in one read, so neither the raw stream nor a screen per
    // read holds every phrase. Keys are typed once the screen is ready.
    let screens = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let reader = {
        let screens = screens.clone();
        let mut out = process.stdout.take().unwrap();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut term = Screen::new(30, 120);
            let mut buf = [0u8; 4096];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let rows = term.feed(&buf[..n]);
                screens.lock().unwrap().extend(rows);
            }
        })
    };
    let drawn = || screens.lock().unwrap().len();
    let shows_after = |from: usize, text: &str| {
        let screens = screens.lock().unwrap();
        screens[from.min(screens.len())..]
            .iter()
            .any(|screen| screen.contains(text))
    };
    let wait_for = |from: usize, text: &str| {
        wait::until(&format!("{text:?} to be drawn"), || {
            if shows_after(from, text) {
                return Ok(());
            }
            // The screen as it is now: the last frame's rows, and any
            // error `by watch` printed on its way out.
            let screens = screens.lock().unwrap();
            Err(format!(
                "the screen:\n{}",
                screens[screens.len().saturating_sub(30)..].join("\n")
            ))
        })
    };
    // The dashboard draws after entering raw mode, so keys typed once a
    // ready row is shown are not flushed with the cooked-mode buffer.
    wait_for(0, "ready");
    // A follow-up first: `s`, a line of text, Enter; it runs in the
    // background while the dashboard carries on.
    keys.write_all(b"sWRITE x.txt=2\r").unwrap();
    wait::until("the send to finish", || {
        let shown = repo.json(&["show", "w", "--json"]);
        if shown["turns"] == 2 && shown["status"]["state"] == "ready" {
            Ok(())
        } else {
            Err(shown)
        }
    });
    // `m` asks only once the dashboard has seen the branch ready again. Its
    // detail pane is drawn from the same refresh that `m` reads, and says
    // `status ✔ ready` and `2 turns` once it has: that is the event to wait
    // for, on the screen as it is now (the last 30 rows). One keypress then,
    // not one per retry.
    wait::until("the detail of w to say ready, 2 turns", || {
        let screens = screens.lock().unwrap();
        let now = &screens[screens.len().saturating_sub(30)..];
        let says = |phrase: &str| {
            now.iter().any(|row| {
                row.split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .contains(phrase)
            })
        };
        if says("status ✔ ready") && says("· 2 turns") {
            return Ok(());
        }
        Err(format!("the screen:\n{}", now.join("\n")))
    });
    let asked = drawn();
    keys.write_all(b"m").unwrap();
    wait_for(asked, "not now");
    let from = drawn();
    keys.write_all(b"y").unwrap();
    wait::until("the merge to happen", || {
        fs::read_to_string(repo.root.join("x.txt")).is_ok_and(|t| t == "2\n")
    });
    // The result reaches the screen, then quit.
    wait_for(from, "merged w into main (");
    keys.write_all(b"qq").unwrap();
    drop(keys);
    let status = process.wait().unwrap();
    reader.join().unwrap();
    let screens = screens.lock().unwrap();
    assert!(
        status.success(),
        "{}",
        screens.last().cloned().unwrap_or_default()
    );
    // The send ran in the background with its output kept: its notice
    // can be replaced before a frame shows it, so look for the log.
    let logs: Vec<_> = fs::read_dir(repo.root.join(".branchyard/watch"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("w-send-"))
        .collect();
    assert_eq!(logs.len(), 1, "{logs:?}");
    for expected in [
        "running: by send w 'WRITE x.txt=2'",
        "┌ merge w ─",
        "candidate ",
        "merged w into main (",
        "◆ merged into main",
    ] {
        assert!(
            screens.iter().any(|screen| screen.contains(expected)),
            "{expected:?} never shown; last screen drawn:\n{}",
            screens
                .iter()
                .rev()
                .find(|s| !s.trim().is_empty())
                .cloned()
                .unwrap_or_default()
        );
    }
}

/// A waiting `by run` on a terminal says when its branch ends: a bell and
/// OSC 9 by default, OSC 777 when `branchyard.toml` asks, nothing with
/// `--no-notify`; and never on a pipe.
#[cfg(target_os = "linux")]
#[test]
fn a_waiting_run_notifies_on_its_terminal_when_the_branch_ends() {
    if !Path::new("/usr/bin/script").exists() {
        eprintln!("skipped: no /usr/bin/script for a pseudo-terminal");
        return;
    }
    let repo = Repo::new();
    let agent = fake_agent!().display().to_string();
    let by = env!("CARGO_BIN_EXE_by");
    let on_terminal = |name: &str, extra: &str| {
        let line = format!(
            "{by} run 'WRITE {name}.txt=1' --name {name} --yes --harness gemini-cli \
             --command {agent} {extra}"
        );
        let out = repo
            .command("/usr/bin/script")
            .args(["-qfec", &line, "/dev/null"])
            .env("TERM", "xterm")
            .env_remove("TERM_PROGRAM")
            .env_remove("VTE_VERSION")
            .env_remove("TMUX")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let screen = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{screen}");
        screen
    };
    let screen = on_terminal("a", "");
    assert!(
        screen.contains("\x07\x1b]9;Branchyard: a is ready to merge\x07"),
        "{screen:?}"
    );
    assert!(!on_terminal("b", "--no-notify").contains("\x1b]9;"));
    fs::write(
        repo.root.join("branchyard.toml"),
        "[notify]\nterminal = \"osc777\"\n",
    )
    .unwrap();
    assert!(repo.by(&["config", "validate"]).status.success());
    let screen = on_terminal("c", "");
    assert!(
        screen.contains("\x1b]777;notify;Branchyard;c is ready to merge\x07"),
        "{screen:?}"
    );
    fs::write(
        repo.root.join("branchyard.toml"),
        "[notify]\nenabled = false\n",
    )
    .unwrap();
    assert!(!on_terminal("d", "").contains("Branchyard"));
    // Piped: no escapes in the output at all.
    let piped = repo.by_agent(&["run", "WRITE e.txt=1", "--name", "e", "--yes"]);
    assert!(!stdout(&piped).contains('\x07') && !stderr(&piped).contains('\x07'));
}

/// The JSON value a `SH ... --json` line printed in a harness's reply,
/// after the `sh: <status>` line for the `n`th command.
fn sh_json(reply: &str, n: usize) -> (i32, Value) {
    let mut parts = reply.split("sh: ").skip(1 + n);
    let part = parts
        .next()
        .unwrap_or_else(|| panic!("no command {n} in {reply}"));
    let (status, rest) = part.split_once('\n').unwrap();
    let mut values = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
    (status.parse().unwrap(), values.next().unwrap().unwrap())
}

/// The harness's reply on `branch`'s last turn.
fn reply(repo: &Repo, branch: &str) -> String {
    repo.json(&["log", branch, "--json"])
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["event"]["type"] == "message_delta")
        .map(|e| e["event"]["text"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_harness_delegates_with_by_in_its_shell() {
    let repo = Repo::new();
    let prompt = [
        "SH by inspect --json",
        "SH by spawn 'WRITE kid.txt=k' --name kid --json",
        "SH by spawn 'WRITE later.txt=l' --name later --wait --json",
        "SH by children --json",
        "SH by inspect main --json",
        "SH by integrate later --json",
        "SH by send kid 'say more' --json",
        "SH by spawn x --parent other",
    ]
    .join("\n");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    let (code, me) = sh_json(&said, 0);
    assert_eq!((code, me["name"].as_str()), (0, Some("root")));
    assert_eq!(me["envelope"]["max_depth"], 1);
    let (code, kid) = sh_json(&said, 1);
    assert_eq!((code, kid["name"].as_str()), (0, Some("kid")));
    assert_eq!(kid["status"]["state"], "running");
    let (code, later) = sh_json(&said, 2);
    assert_eq!(
        (code, later["status"]["state"].as_str()),
        (0, Some("ready"))
    );
    let (_, children) = sh_json(&said, 3);
    let names: Vec<&str> = children["descendants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["kid", "later"]);
    let (code, refused) = sh_json(&said, 4);
    assert_eq!(code, 4);
    assert_eq!(refused["error"]["kind"], "denied");
    assert!(refused["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not a descendant"));
    let (code, merged) = sh_json(&said, 5);
    assert_eq!((code, merged["target"].as_str()), (0, Some("by/root")));
    let (code, sent) = sh_json(&said, 6);
    // kid may still be running its first turn; either way the answer says so.
    assert!(
        (code == 0 && sent["name"] == "kid") || sent["error"]["kind"] == "running",
        "{said}"
    );
    assert!(said.contains("inside a harness, the parent is"), "{said}");

    // `by run` waited for the whole subtree, and `by ls` shows the tree.
    let text = stdout(&out);
    assert!(text.contains("delegated"), "{text}");
    let ls = stdout(&repo.by(&["ls"]));
    assert!(ls.contains("└ kid") && ls.contains("└ later"), "{ls}");
    let list = repo.json(&["ls", "--json"]);
    for branch in list.as_array().unwrap() {
        assert_ne!(branch["status"]["state"], "running", "{branch}");
    }
    let root = repo.json(&["show", "root", "--json"]);
    assert_eq!(root["children"], serde_json::json!(["kid", "later"]));
    assert_eq!(repo.json(&["show", "kid", "--json"])["depth"], 1);
}

#[test]
fn a_harness_delegates_a_plan_and_adds_to_its_brief() {
    let repo = Repo::new();
    let plan = r#"{"brief": "Rule one: add no crates.", "tasks": [
        {"name": "a", "prompt": "WRITE src/a/x.txt=1", "owns": ["src/a"]},
        {"name": "b", "prompt": "WRITE src/b/y.txt=2", "owns": ["src/b"], "depends_on": ["a"]}]}"#
        .replace('\n', " ");
    let prompt = [
        format!("SH printf '%s' '{plan}' | by delegate --plan - --json"),
        "SH by brief 'Rule two: keep the old API.' --json".to_owned(),
        "SH by brief".to_owned(),
        "SH by delegate --plan - --parent other </dev/null".to_owned(),
    ]
    .join("\n");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    let (code, delegated) = sh_json(&said, 0);
    assert_eq!(code, 0, "{said}");
    let names: Vec<&str> = delegated["spawned"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a", "b"]);
    assert_eq!(
        delegated["spawned"][1]["owns"],
        serde_json::json!(["src/b"])
    );
    assert_eq!(
        delegated["spawned"][1]["depends_on"],
        serde_json::json!(["a"])
    );
    assert_eq!(delegated["brief_entries"], 1);
    assert!(
        delegated["next"]
            .as_str()
            .unwrap()
            .starts_with("End your turn"),
        "{delegated}"
    );
    let (code, brief) = sh_json(&said, 1);
    assert_eq!(code, 0);
    assert_eq!(
        brief["entries"],
        serde_json::json!(["Rule one: add no crates.", "Rule two: keep the old API."])
    );
    assert!(
        said.contains("root's shared brief:\n1. Rule one: add no crates.\n2. Rule two"),
        "{said}"
    );
    assert!(
        said.contains("inside a harness, the plan's children"),
        "{said}"
    );
    // `by run` waited for the plan's children, in dependency order.
    for name in ["a", "b"] {
        assert_eq!(
            repo.json(&["show", name, "--json"])["status"]["state"],
            "ready",
            "{name}"
        );
    }
    let log = stdout(&repo.by(&["log", "root"]));
    assert!(log.contains("brief: Rule two: keep the old API."), "{log}");
}

/// `by run` is killed while it checks the finished work of the lead's
/// children. `by graph resume` lands what passes, sends the one that breaks
/// the check a turn, and wakes the lead; it exits once those turns ended,
/// since they run in it.
#[test]
fn by_graph_resume_goes_on_with_a_landing_that_was_killed() {
    let repo = Repo::new();
    let file = |name: &str| repo.dir.join(name);
    let (began, go, fix, plan) = (file("began"), file("go"), file("fix"), file("plan.json"));
    fs::write(&fix, "SH echo good > bad.txt").unwrap();
    let check = format!(
        "touch {}; until [ -f {} ]; do sleep 0.05; done; ! grep -l bad *.txt",
        began.display(),
        go.display()
    );
    let tasks = ["bad", "good"].map(|name| {
        serde_json::json!({
            "name": name,
            "prompt": format!("WRITE {name}.txt={name}"),
            "check": ["sh", "-c", check],
        })
    });
    let tasks = serde_json::json!({"land": true, "tasks": tasks}).to_string();
    fs::write(&plan, tasks).unwrap();
    let agent = format!(
        "env FAKE_ACP_LAND={} {}",
        fix.display(),
        fake_agent!().display()
    );
    let prompt = format!("SH by delegate --plan {} --json", plan.display());
    let mut first = repo
        .command(env!("CARGO_BIN_EXE_by"))
        .args(["run", &prompt, "--name", "lead", "--delegate", "--yes"])
        .args(["--harness", "gemini-cli", "--command", &agent])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let states = || -> Vec<(String, String, u64)> {
        let listed = repo.json(&["ls", "--json"]);
        let of = |branch: &Value| {
            let text = |value: &Value| value.as_str().unwrap().to_owned();
            let state = text(&branch["status"]["state"]);
            (
                text(&branch["name"]),
                state,
                branch["turns"].as_u64().unwrap(),
            )
        };
        let mut states: Vec<_> = listed.as_array().unwrap().iter().map(of).collect();
        states.sort();
        states
    };
    let is = |name: &str, state: &str, turns| (name.to_owned(), state.to_owned(), turns);
    let ended = [is("bad", "ready", 1), is("good", "ready", 1)];
    wait::until("the check of the children", || {
        began.exists() && states()[..2] == ended
    });
    first.kill().unwrap();
    first.wait().unwrap();

    fs::write(&go, "").unwrap();
    let out = repo.by(&["graph", "resume", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = stdout(&out);
    assert!(said.ends_with("started bad, lead\n"), "{said}");
    let all = [
        is("bad", "merged", 2),
        is("good", "merged", 1),
        is("lead", "ready", 2),
    ];
    assert_eq!(states(), all, "{said}");
    let again = repo.by(&["graph", "resume", "--yes"]);
    assert_eq!(stdout(&again), "no branch had a turn to start\n");
}

/// A plan whose children are left to land: the harness ends its turn, the
/// engine integrates each child into its branch, and its next turn starts
/// with what landed, so the harness integrates nothing itself.
#[test]
fn a_harness_delegates_a_plan_whose_children_land_in_its_branch() {
    let repo = Repo::new();
    let plan = r#"{"land": true, "tasks": [
        {"name": "a", "prompt": "WRITE src/a/x.txt=1", "owns": ["src/a"]},
        {"name": "b", "prompt": "WRITE src/b/y.txt=2", "owns": ["src/b"]}]}"#
        .replace('\n', " ");
    let prompt = format!("SH printf '%s' '{plan}' | by delegate --plan - --json");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    let (code, delegated) = sh_json(&said, 0);
    assert_eq!(code, 0, "{said}");
    assert_eq!(delegated["spawned"][0]["land"], true, "{delegated}");
    assert!(
        delegated["next"]
            .as_str()
            .unwrap()
            .starts_with("End your turn now: the engine integrates each child"),
        "{delegated}"
    );
    for name in ["a", "b"] {
        let shown = repo.json(&["show", name, "--json"]);
        assert_eq!(shown["status"]["state"], "merged", "{shown}");
        assert_eq!(shown["status"]["target"], "by/root", "{shown}");
    }
    assert_eq!(repo.0.git(&["show", "by/root:src/a/x.txt"]), "1\n");
    assert_eq!(repo.0.git(&["show", "by/root:src/b/y.txt"]), "2\n");
    let root = repo.json(&["show", "root", "--json"]);
    assert_eq!(root["status"]["state"], "ready", "{root}");
    assert_eq!(root["turns"], 2, "its own, and the wake: {root}");
    let log = stdout(&repo.by(&["log", "root"]));
    assert!(log.contains("Landed for you"), "{log}");
    assert!(log.contains("land a: landed in by/root"), "{log}");
}

/// The battery's harness mismatch: `--harness claude-code` came back as
/// `claude-code-stream-json` with nothing relating the two. Every surface
/// names a harness by the ID typed and the profile it resolved to.
#[test]
fn a_harness_is_named_by_the_id_typed_and_its_profile_everywhere() {
    let repo = Repo::new();
    let retry = repo.dir.join("retry.py");
    fs::write(
        &retry,
        "import branchyard as b\ntry:\n    b.send('kid', retry=True)\n\
         except b.DeniedError as e:\n    print('python', e.kind)\n",
    )
    .unwrap();
    let prompt = [
        "SH by spawn 'WRITE kid.txt=k' --name kid --harness gemini-cli".to_owned(),
        "SH by inspect".to_owned(),
        "SH by inspect --json".to_owned(),
        "SH by spawn x --name other --harness qwen-code".to_owned(),
        "SH by send kid --retry".to_owned(),
        format!("SH python3 {}", retry.display()),
    ]
    .join("\n");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    for expected in [
        "spawned kid on gemini-cli (gemini-cli-acp) from",
        "harnesses: gemini-cli (gemini-cli-acp) only (its own)",
        "root may not delegate to qwen-code (qwen-code-acp); allowed: gemini-cli \
         (gemini-cli-acp) only (its own)",
        // Nothing of kid's was cut off, so there is nothing to retry.
        "kid has no cut-off turn to retry",
        "python denied",
    ] {
        assert!(said.contains(expected), "{expected:?} missing from\n{said}");
    }
    assert!(
        said.lines()
            .any(|l| l.starts_with("harness ") && l.ends_with(" gemini-cli (gemini-cli-acp)")),
        "{said}"
    );
    let (_, me) = sh_json(&said, 2);
    // One answer: the envelope's harnesses are those enforced, not a
    // stored `[]` that read as "none".
    assert_eq!(
        me["allowed_harnesses"],
        serde_json::json!(["gemini-cli-acp"])
    );
    assert_eq!(me["envelope"]["harnesses"], me["allowed_harnesses"]);
    let events = stdout(&repo.by(&["log", "root"]));
    assert!(
        events.contains("started on gemini-cli (gemini-cli-acp)"),
        "{events}"
    );
}

/// The battery's inherited whole-suite check: each child inherits its
/// parent's, which passes only once every sibling is in, and integrating
/// one alone failed with nothing but the check's output. `by inspect`
/// shows the check and who shares it, and when its `by check` failed
/// alone too, the failure names the siblings and the command, in text,
/// JSON and Python.
#[test]
fn a_failed_shared_check_names_the_siblings_to_integrate_together() {
    let repo = Repo::new();
    let script = "import branchyard as b\n\
                  try:\n    b.integrate('a')\n\
                  except b.CheckFailedError as e:\n    print('python', e.kind, e.integrate_together)\n";
    let file = repo.dir.join("shared-check.py");
    fs::write(&file, script).unwrap();
    let prompt = [
        "SH by spawn 'WRITE a.txt=a' --name a --wait --json".to_owned(),
        "SH by spawn 'WRITE b.txt=b' --name b --wait --json".to_owned(),
        "SH by check a --json".to_owned(),
        "SH by inspect a".to_owned(),
        "SH by integrate a".to_owned(),
        "SH by integrate a --json".to_owned(),
        format!("SH python3 {}", file.display()),
        "SH by inspect a --json".to_owned(),
        "SH by integrate a b".to_owned(),
    ]
    .join("\n");
    let out = repo.by_agent(&[
        "run",
        &prompt,
        "--name",
        "root",
        "--delegate",
        "--yes",
        "--check",
        "test -f a.txt -a -f b.txt",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    for expected in [
        "test -f a.txt -a -f b.txt (inherited from root); shared with b, so they are \
         integrated together: by integrate a b",
        "a failed it alone too (`by check`), so it may need siblings' work. Siblings b \
         share root's check, which they inherited, which may pass only with all of them: if \
         so, integrate them together, `by integrate a b`",
        "python check_failed ['a', 'b']",
        "merged a into by/root",
        ", after `test -f a.txt -a -f b.txt` (a, b) passed once on the result",
    ] {
        assert!(said.contains(expected), "{expected:?} missing from\n{said}");
    }
    // Merges stack, and each line shows its own range: b's starts where
    // a's ended, and the target moved once over both.
    let range = |prefix: &str| -> (String, String) {
        let line = said.lines().find(|l| l.starts_with(prefix)).unwrap();
        let inner = line.rsplit_once('(').unwrap().1.trim_end_matches(')');
        let inner = inner.split(',').next().unwrap();
        let (from, to) = inner.split_once("..").unwrap();
        (from.to_owned(), to.to_owned())
    };
    let (a_from, a_to) = range("merged a into by/root");
    let (b_from, b_to) = range("merged b into by/root");
    assert_eq!(a_to, b_from, "{said}");
    let moved = said
        .lines()
        .find(|l| l.starts_with("by/root moved once: "))
        .unwrap();
    assert!(moved.contains(&format!("{a_from}..{b_to}")), "{said}");
    let (code, failed) = sh_json(&said, 5);
    assert_eq!(code, 1, "{said}");
    assert_eq!(failed["error"]["kind"], "check_failed");
    let detail = &failed["error"]["detail"];
    assert_eq!(detail["integrate_together"], serde_json::json!(["a", "b"]));
    assert_eq!(detail["siblings"], serde_json::json!(["b"]));
    assert_eq!(detail["failed_alone"], serde_json::json!(["a"]));
    assert_eq!(detail["inherited_from"], "root");
    let (_, a) = sh_json(&said, 7);
    assert_eq!(
        a["check"],
        serde_json::json!(["test", "-f", "a.txt", "-a", "-f", "b.txt"])
    );
    assert_eq!(a["check_inherited"], true);
    assert_eq!(a["check_shared_with"], serde_json::json!(["b"]));
}

/// A dogfood integration whose check failed on a child's own code still
/// advised integrating it with the siblings sharing its check. With no
/// `by check` saying a branch fails alone, or one saying it passed alone
/// on the same work, the failure is the integrated branches' own: said
/// so, naming no sibling.
#[test]
fn a_check_that_fails_on_the_integrated_work_names_no_sibling() {
    let repo = Repo::new();
    let flag = repo.dir.join("break-the-check");
    let script = repo.dir.join("own-work.py");
    fs::write(
        &script,
        "import branchyard as b\n\
         try:\n    b.integrate('b')\n\
         except b.CheckFailedError as e:\n    \
         print('python', e.own_work, e.integrate_together)\n",
    )
    .unwrap();
    let prompt = [
        "SH by spawn 'WRITE a.txt=a' --name a --wait --json".to_owned(),
        "SH by spawn 'WRITE b.txt=b' --name b --wait --json".to_owned(),
        "SH by check a --json".to_owned(),
        format!("SH touch '{}'", flag.display()),
        "SH by integrate a".to_owned(),
        "SH by integrate a --json".to_owned(),
        "SH by integrate b --json".to_owned(),
        format!("SH python3 {}", script.display()),
    ]
    .join("\n");
    let check = format!("test ! -f {}", flag.display());
    let out = repo.by_agent(&[
        "run",
        &prompt,
        "--name",
        "root",
        "--delegate",
        "--yes",
        "--check",
        &check,
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    let (code, checked) = sh_json(&said, 2);
    assert_eq!(
        (code, &checked["outcome"]),
        (0, &serde_json::json!("passed"))
    );
    // a passed alone, on the work it would integrate.
    assert!(
        said.contains("failed on the integrated branches' own work (a)"),
        "{said}"
    );
    assert!(!said.contains("Siblings"), "{said}");
    let (code, failed) = sh_json(&said, 5);
    assert_eq!(code, 1, "{said}");
    let detail = &failed["error"]["detail"];
    assert_eq!(detail["own_work"], serde_json::json!(["a"]), "{said}");
    assert!(detail.get("integrate_together").is_none(), "{said}");
    // Nothing recorded for b: nothing says it needs a sibling.
    let (code, failed) = sh_json(&said, 6);
    assert_eq!(code, 1, "{said}");
    let detail = &failed["error"]["detail"];
    assert_eq!(detail["own_work"], serde_json::json!(["b"]), "{said}");
    assert!(detail.get("siblings").is_none(), "{said}");
    assert!(said.contains("python ['b'] []"), "{said}");
}

/// A branch that failed its `by check` alone, integrated while a sibling
/// sharing the check is still in its first turn with no candidate yet:
/// the sibling may yet bring what the check needs, so the failure names it
/// and says to wait for it, not that the work is the branch's own to fix.
#[test]
fn a_failed_shared_check_waits_for_a_sibling_still_in_its_first_turn() {
    let repo = Repo::new();
    let prompt = [
        "SH by spawn 'WRITE a.txt=a' --name a --wait --json".to_owned(),
        "SH by spawn HANG --name b --json".to_owned(),
        "SH by check a --json".to_owned(),
        "SH by integrate a --json".to_owned(),
        "SH by cancel b".to_owned(),
    ]
    .join("\n");
    let out = repo.by_agent(&[
        "run",
        &prompt,
        "--name",
        "root",
        "--delegate",
        "--yes",
        "--check",
        "test -f a.txt -a -f b.txt",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    let (code, checked) = sh_json(&said, 2);
    assert_eq!(
        (code, &checked["outcome"]),
        (1, &serde_json::json!("failed")),
        "{said}"
    );
    let (code, failed) = sh_json(&said, 3);
    assert_eq!(code, 1, "{said}");
    let detail = &failed["error"]["detail"];
    assert_eq!(detail["unsettled"], serde_json::json!(["b"]), "{said}");
    assert_eq!(detail["integrate_together"], serde_json::json!(["a", "b"]));
    assert!(detail.get("own_work").is_none(), "{said}");
    let message = failed["error"]["message"].as_str().unwrap();
    assert!(message.contains("(`by wait b`)"), "{message}");
}

/// Integrating branches whose checks differ ran each distinct check once
/// on the result, and a failure said only the failed one's output. Every
/// surface names each check, the branches it belongs to and how it ended:
/// those before the failed one passed, those after it did not run.
#[test]
fn a_failed_integration_names_every_check_its_branches_and_outcome() {
    let repo = Repo::new();
    let script = "import branchyard as b\n\
                  try:\n    b.integrate('a', 'b', 'c', 'd')\n\
                  except b.CheckFailedError as e:\n    \
                  print('python', e.kind, [(c['branches'], c['outcome']) for c in e.checks])\n\
                  m = b.integrate('d', 'e')\n\
                  print('python merged', [(c['branches'], c['outcome']) for c in m.check_results])\n";
    let file = repo.dir.join("which-check.py");
    fs::write(&file, script).unwrap();
    let prompt = [
        "SH by spawn 'WRITE a.txt=a' --name a --check 'test -f a.txt' --wait --json".to_owned(),
        "SH by spawn 'WRITE b.txt=b' --name b --check 'test -f missing.txt' --wait --json"
            .to_owned(),
        "SH by spawn 'WRITE c.txt=c' --name c --check 'test -f a.txt' --wait --json".to_owned(),
        "SH by spawn 'WRITE d.txt=d' --name d --check true --wait --json".to_owned(),
        "SH by spawn 'WRITE e.txt=e' --name e --check true --wait --json".to_owned(),
        "SH by integrate a b c d".to_owned(),
        "SH by integrate a b c d --json".to_owned(),
        format!("SH python3 {}", file.display()),
        "SH by integrate a c --json".to_owned(),
    ]
    .join("\n");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    for expected in [
        "Checks on the merged result: `test -f a.txt` (a, c) passed; `test -f missing.txt` (b) \
         failed; `true` (d) did not run",
        "python check_failed [(['a', 'c'], 'passed'), (['b'], 'failed'), (['d'], 'not_run')]",
        "python merged [(['d', 'e'], 'passed')]",
    ] {
        assert!(said.contains(expected), "{expected:?} missing from\n{said}");
    }
    let (code, failed) = sh_json(&said, 6);
    assert_eq!(code, 1, "{said}");
    assert_eq!(failed["error"]["kind"], "check_failed");
    assert_eq!(
        failed["error"]["detail"]["checks"],
        serde_json::json!([
            {"check": ["test", "-f", "a.txt"], "branches": ["a", "c"], "outcome": "passed"},
            {"check": ["test", "-f", "missing.txt"], "branches": ["b"], "outcome": "failed"},
            {"check": ["true"], "branches": ["d"], "outcome": "not_run"},
        ]),
        "{said}"
    );
    let (code, merged) = sh_json(&said, 8);
    assert_eq!(code, 0, "{said}");
    assert_eq!(
        merged["check_results"],
        serde_json::json!([
            {"check": ["test", "-f", "a.txt"], "branches": ["a", "c"], "outcome": "passed"},
        ]),
        "{said}"
    );
    assert_eq!(
        merged["checks"],
        serde_json::json!([["test", "-f", "a.txt"]])
    );
}

/// A check of an integration that could not start said its checks only
/// in its message. Its `--json` detail and Python's `CheckNotStartedError`
/// name each check, its branches and how it ended, as a failed one's do;
/// Python's `CheckTimedOutError` has the same `checks`.
#[test]
fn a_check_that_could_not_start_names_every_check_its_branches_and_outcome() {
    let repo = Repo::new();
    let fake_by = repo.dir.join("timed-out-by.sh");
    fs::write(
        &fake_by,
        "#!/bin/sh\n\
         echo '{\"error\": {\"kind\": \"check_timed_out\", \"message\": \"check timed out\", \
         \"detail\": {\"checks\": [{\"check\": [\"sleep\"], \"branches\": [\"a\"], \
         \"outcome\": \"timed_out\"}]}}}'\n\
         exit 1\n",
    )
    .unwrap();
    let mut mode = fs::metadata(&fake_by).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o755);
    fs::set_permissions(&fake_by, mode).unwrap();
    let script = format!(
        "import os\n\
         import branchyard as b\n\
         try:\n    b.integrate('a', 'b', 'c')\n\
         except b.CheckNotStartedError as e:\n    \
         print('python', e.kind, [(c['branches'], c['outcome']) for c in e.checks])\n\
         os.environ['BRANCHYARD_BY'] = {:?}\n\
         try:\n    b.integrate('a', 'b')\n\
         except b.CheckTimedOutError as e:\n    \
         print('python', e.kind, [(c['branches'], c['outcome']) for c in e.checks])\n",
        fake_by.display().to_string()
    );
    let file = repo.dir.join("not-started.py");
    fs::write(&file, script).unwrap();
    let prompt = [
        "SH by spawn 'WRITE a.txt=a' --name a --check 'test -f a.txt' --wait --json".to_owned(),
        "SH by spawn 'WRITE b.txt=b' --name b --check by-no-such-check-program --wait --json"
            .to_owned(),
        "SH by spawn 'WRITE c.txt=c' --name c --check true --wait --json".to_owned(),
        "SH by integrate a b c".to_owned(),
        "SH by integrate a b c --json".to_owned(),
        format!("SH python3 {}", file.display()),
    ]
    .join("\n");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    for expected in [
        "Checks on the merged result: `test -f a.txt` (a) passed; `by-no-such-check-program` \
         (b) could not start; `true` (c) did not run",
        "python check_not_started [(['a'], 'passed'), (['b'], 'not_started'), (['c'], \
         'not_run')]",
        "python check_timed_out [(['a'], 'timed_out')]",
    ] {
        assert!(said.contains(expected), "{expected:?} missing from\n{said}");
    }
    let (code, failed) = sh_json(&said, 4);
    assert_eq!(code, 1, "{said}");
    assert_eq!(failed["error"]["kind"], "check_not_started");
    assert_eq!(
        failed["error"]["detail"]["checks"],
        serde_json::json!([
            {"check": ["test", "-f", "a.txt"], "branches": ["a"], "outcome": "passed"},
            {"check": ["by-no-such-check-program"], "branches": ["b"], "outcome": "not_started"},
            {"check": ["true"], "branches": ["c"], "outcome": "not_run"},
        ]),
        "{said}"
    );
}

/// The battery's crash scenario: after its engine stopped, the meta was
/// continued with `by send` and no budget, and its own `by inspect` had
/// no budget line: a root's limits lived only in the turn that was given
/// them. A turn that gives none now keeps the ones given before.
#[test]
fn a_send_without_limits_keeps_the_ones_given_before() {
    let repo = Repo::new();
    let out = repo.by_agent(&[
        "run",
        "WRITE r.txt=r",
        "--name",
        "root",
        "--delegate",
        "--yes",
        "--budget-usd",
        "5",
        "--max-turns",
        "9",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let out = repo.by_agent(&["send", "root", "SH by inspect --json\nSH by inspect"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    let (_, me) = sh_json(&said, 0);
    assert_eq!(me["max_usd"], 5.0, "{said}");
    assert!(said.contains(" of $5.00 left"), "{said}");
    // A send that gives a limit replaces it.
    let out = repo.by_agent(&["send", "root", "SH by inspect --json", "--budget-usd", "7"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    // The log holds every turn's replies: this is the third command.
    let (_, me) = sh_json(&reply(&repo, "root"), 2);
    assert_eq!(me["max_usd"], 7.0);
}

/// `by show` says what a branch may still spend, what its tree has spent,
/// and, for a child, what the limit above it leaves, in text and in JSON,
/// as `by inspect` does.
#[test]
fn show_says_what_is_left_of_a_budget_and_what_the_tree_has_spent() {
    let repo = Repo::new();
    let out = repo.by_agent(&[
        "run",
        "SH by spawn 'say hi' --name kid --budget-usd 0.4 --wait --json",
        "--name",
        "root",
        "--delegate",
        "--budget-usd",
        "1",
        "--yes",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let root = repo.json(&["show", "root", "--json"]);
    assert_eq!(root["max_usd"], 1.0, "{root}");
    assert_eq!(root["remaining_usd"], 1.0, "{root}");
    assert_eq!(root["subtree_cost_usd"], 0.0, "{root}");
    assert!(root.get("tree_remaining_usd").is_none(), "nothing above it");
    let kid = repo.json(&["show", "kid", "--json"]);
    assert_eq!(kid["max_usd"], 0.4, "{kid}");
    assert_eq!(kid["remaining_usd"], 0.4, "{kid}");
    assert_eq!(kid["tree_remaining_usd"], 1.0, "{kid}");
    assert_eq!(kid["tree_capped_by"], "root", "{kid}");
    let text = stdout(&repo.by(&["show", "root"]));
    for line in [
        "subtree cost  $0.00\n",
        "budget        $1.00 of $1.00 left\n",
    ] {
        assert!(text.contains(line), "{line:?} not in\n{text}");
    }
    let text = stdout(&repo.by(&["show", "kid"]));
    for line in [
        "budget       $0.40 of $0.40 left\n",
        "tree budget  $1.00 left under root's cost limit\n",
    ] {
        assert!(text.contains(line), "{line:?} not in\n{text}");
    }
    // A branch with no limit anywhere shows none.
    let out = repo.by_agent(&["run", "say hi", "--name", "free"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let free = repo.json(&["show", "free", "--json"]);
    assert_eq!(free["max_usd"], Value::Null, "{free}");
    assert!(!stdout(&repo.by(&["show", "free"])).contains("budget"));
}

/// The battery's recovery scenario: a child's question was steered into
/// its parent's running turn and counted delivered once written to the
/// harness, which reads it only at its next step; the parent's
/// `by inbox --unread` in that step printed `empty`. Its own inbox now
/// reads such a message as unread until the turn ends.
#[test]
fn a_message_steered_into_the_running_turn_is_still_unread_in_it() {
    let repo = Repo::new();
    let prompt = [
        "SH by spawn 'SH by report tests-pass' --name kid",
        "SH by wait kid > /dev/null",
        "SH by inbox --unread --json",
        "SH by inbox --unread",
    ]
    .join("\n");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    let (code, unread) = sh_json(&said, 2);
    assert_eq!(code, 0, "{said}");
    let messages = unread["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1, "{said}");
    assert_eq!(messages[0]["text"], "tests-pass");
    assert!(said.contains("from kid [unread]: tests-pass"), "{said}");
}

/// The battery's knowledge-work campaign: `by spawn` took its prompt only
/// as an argument, so a meta with a long task spawned from Python. It
/// reads one from a file, or from standard input with `-`.
#[test]
fn spawn_reads_its_prompt_from_a_file_or_stdin() {
    let repo = Repo::new();
    let task = repo.dir.join("task.md");
    fs::write(&task, "WRITE file.txt=f\n\n").unwrap();
    let empty = repo.dir.join("empty.md");
    fs::write(&empty, "\n").unwrap();
    let prompt = [
        format!(
            "SH by spawn --prompt-file {} --name from-file --wait --json",
            task.display()
        ),
        "SH printf 'WRITE stdin.txt=s' | by spawn --prompt-file - --name from-stdin --wait --json"
            .to_owned(),
        format!("SH by spawn --prompt-file {} --name none", empty.display()),
        format!("SH by spawn inline --prompt-file {}", task.display()),
    ]
    .join("\n");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    for (n, name) in [(0, "from-file"), (1, "from-stdin")] {
        let (code, child) = sh_json(&said, n);
        assert_eq!(code, 0, "{said}");
        assert_eq!(child["name"], name);
        assert_eq!(child["status"]["state"], "ready", "{child}");
    }
    assert_eq!(
        repo.json(&["show", "from-file", "--json"])["prompt"],
        "WRITE file.txt=f"
    );
    assert!(said.contains("holds no prompt"), "{said}");
    assert!(said.contains("cannot be used with"), "{said}");
}

/// The battery's metas inlined long follow-ups in a shell argument, where
/// backticks ran as command substitution: `by send` and `by steer` read
/// their text from a file, or from standard input with `-`, as `by spawn`
/// does.
#[test]
fn send_and_steer_read_their_text_from_a_file_or_stdin() {
    let repo = Repo::new();
    let follow_up = repo.dir.join("follow-up.md");
    fs::write(&follow_up, "WRITE b.txt=`two`\n").unwrap();
    let note = repo.dir.join("note.md");
    fs::write(&note, "mind the `edge` case\n").unwrap();
    let prompt = [
        "SH by spawn 'WRITE a.txt=1' --name kid --wait --json".to_owned(),
        format!(
            "SH by send kid --prompt-file {} --wait --json",
            follow_up.display()
        ),
        "SH printf 'WRITE c.txt=3' | by send kid --prompt-file - --wait --json".to_owned(),
        "SH by spawn AWAIT_STEER --name live --json".to_owned(),
        format!("SH by steer live --prompt-file {} --json", note.display()),
        format!("SH by send kid inline --prompt-file {}", note.display()),
    ]
    .join("\n");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    for n in 0..5 {
        let (code, _) = sh_json(&said, n);
        assert_eq!(code, 0, "command {n}: {said}");
    }
    let (_, steered) = sh_json(&said, 4);
    assert_eq!(steered["branch"], "live", "{said}");
    assert!(said.contains("cannot be used with"), "{said}");
    let log = repo.json(&["log", "kid", "--json"]).to_string();
    for prompt in ["WRITE b.txt=`two`", "WRITE c.txt=3"] {
        assert!(log.contains(prompt), "{prompt:?} missing from {log}");
    }
    let live = reply(&repo, "live");
    assert!(live.contains("steered: mind the `edge` case"), "{live}");
}

#[test]
fn a_harness_steers_its_running_children_with_by_and_python() {
    let repo = Repo::new();
    let script = "import branchyard as b; b.spawn('AWAIT_STEER', name='py'); \
                  s = b.steer('py', 'from python'); print('steered', s.by, s.state['state']); \
                  d = b.wait('py', timeout=60); print('finished', d.status['state']); \
                  exec('try:\\n b.steer(\\'py\\', \\'late\\')\\nexcept b.NotRunningError as e:\\n print(\\'refused\\', e.kind)')";
    let prompt = [
        "SH by spawn AWAIT_STEER --name kid --json".to_owned(),
        "SH by send kid --steer 'check the edge case' --json".to_owned(),
        format!("SH python3 -c \"{script}\""),
    ]
    .join("\n");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    let (code, steered) = sh_json(&said, 1);
    assert_eq!(code, 0, "{said}");
    assert_eq!(steered["branch"], "kid");
    assert_eq!(steered["by"], "root");
    assert!(
        matches!(steered["state"]["state"].as_str(), Some("accepted")),
        "{said}"
    );
    for expected in ["steered root", "finished no_changes", "refused not_running"] {
        assert!(said.contains(expected), "{expected:?} missing from\n{said}");
    }
    for (child, text) in [("kid", "check the edge case"), ("py", "from python")] {
        let said = reply(&repo, child);
        assert!(said.contains(&format!("steered: {text}")), "{said}");
    }
}

/// `by send --steer` from another process adds to a turn a separate `by
/// run` process is running, and is refused, with a reason and a failing
/// exit, when no turn runs.
#[test]
fn send_steer_reaches_a_turn_another_process_runs() {
    let repo = Repo::new();
    let agent = fake_agent!().display().to_string();
    /// Kills the turn's process if the test fails before it ends.
    struct Running(std::process::Child);
    impl Drop for Running {
        fn drop(&mut self) {
            branchyard_support::best_effort("kill the test engine", self.0.kill());
            branchyard_support::best_effort("reap the test engine", self.0.wait());
        }
    }
    let mut running = Running(
        repo.command(env!("CARGO_BIN_EXE_by"))
            .args(["run", "AWAIT_STEER", "--name", "live", "--yes"])
            .args(["--harness", "gemini-cli", "--command", &agent])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait::until("live to start", || {
        let log = repo.by(&["log", "live", "--json"]);
        log.status.success() && stdout(&log).contains("waiting for steering")
    });
    let limited = repo.by(&["send", "live", "--steer", "x", "--budget-usd", "1"]);
    assert!(!limited.status.success());
    assert!(stderr(&limited).contains("send --steer takes only --json"));
    let out = repo.by(&["send", "live", "--steer", "try the other file"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    assert!(
        stdout(&out)
            .starts_with("accepted: it joined live's running turn, and the model reads it at once"),
        "{}",
        stdout(&out)
    );
    assert!(running.0.wait().unwrap().success());
    assert!(reply(&repo, "live").contains("steered: try the other file"));
    let log = stdout(&repo.by(&["log", "live"]));
    assert!(
        log.contains("steered with `by send --steer`: try the other file"),
        "{log}"
    );

    let late = repo.by(&["send", "live", "--steer", "late", "--json"]);
    assert!(!late.status.success());
    let error: Value = serde_json::from_slice(&late.stdout).unwrap();
    assert_eq!(error["error"]["kind"], "not_running");
}

/// `by send --steer --prompt-file FILE` and `by steer --prompt-file -`
/// end to end, into turns another process runs: the turn reads the file's
/// text (or stdin's), and the log names the command that steered it, `by
/// steer` as itself (it said "by send --steer").
#[test]
fn steering_takes_a_prompt_file_and_names_its_command() {
    let repo = Repo::new();
    let agent = fake_agent!().display().to_string();
    let note = repo.dir.join("note.md");
    fs::write(&note, "from the file").unwrap();
    let note = note.display().to_string();
    for (name, args, stdin, sender, text) in [
        (
            "by-send",
            vec!["send", "by-send", "--steer", "--prompt-file", note.as_str()],
            "",
            "by send --steer",
            "from the file",
        ),
        (
            "by-steer",
            vec!["steer", "by-steer", "--prompt-file", "-"],
            "from stdin",
            "by steer",
            "from stdin",
        ),
    ] {
        let mut running = Background {
            child: Some(
                repo.command(env!("CARGO_BIN_EXE_by"))
                    .args(["run", "AWAIT_STEER", "--name", name, "--yes"])
                    .args(["--harness", "gemini-cli", "--command", &agent])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap(),
            ),
            go: repo.dir.join("unused"),
        };
        wait::until("the turn to wait for steering", || {
            let log = repo.by(&["log", name, "--json"]);
            log.status.success() && stdout(&log).contains("waiting for steering")
        });
        let out = repo.by_with_stdin(&args, stdin);
        assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
        let status = wait::until("the turn to end", || {
            running.child.as_mut().unwrap().try_wait().unwrap()
        });
        assert!(status.success(), "{status}");
        assert!(reply(&repo, name).contains(&format!("steered: {text}")));
        let log = stdout(&repo.by(&["log", name]));
        assert!(
            log.contains(&format!("steered with `{sender}`: {text}")),
            "{log}"
        );
    }
}

#[test]
fn a_harness_delegates_with_the_python_module() {
    let repo = Repo::new();
    let script = "import branchyard as b; c = b.spawn('WRITE py.txt=p', name='py'); \
                  print('spawned', c.name, c.status['state']); d = b.wait(c.name, timeout=60); \
                  print('finished', d.status['state'], d.candidate['files_changed']); \
                  w = b.wait_all(c.name); s = w.settled[0]; \
                  print('typed', s.status.state, s.state, s.status == 'ready', s.status.reason); \
                  print('merged into', b.integrate(c.name).target); \
                  print('children', [x['name'] for x in b.children().descendants]); \
                  exec('try:\\n b.inspect(\\'main\\')\\nexcept b.DeniedError as e:\\n print(\\'denied\\', e.kind)')";
    let prompt = format!("SH python3 -c \"{script}\"");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    for expected in [
        "sh: 0",
        "spawned py running",
        "finished ready 1",
        "typed ready ready True None",
        "merged into by/root",
        "children ['py']",
        "denied denied",
    ] {
        assert!(said.contains(expected), "{expected:?} missing from\n{said}");
    }
    let root = repo.json(&["show", "root", "--json"]);
    assert_eq!(root["status"]["state"], "ready");
    assert_eq!(root["candidate"]["files_changed"], 1);
}

/// `branchyard_client.connect()` inside a real delegating turn: the
/// engine installs the client beside the module, and the calls return the
/// whole answer as Records and raise the shared classes.
#[test]
fn a_harness_delegates_through_the_one_api() {
    let repo = Repo::new();
    let script = "import branchyard_client as bc; by = bc.connect(); \
                  c = by.spawn('WRITE one.txt=1', name='one'); print('inside', by.inside, type(c).__name__, c.name); \
                  d = by.wait(c.name, timeout=60); print('settled', d.state, d.candidate['files_changed']); \
                  print('merged into', by.integrate(c.name).target); \
                  exec('try:\\n by.inspect(\\'main\\')\\nexcept bc.DeniedError as e:\\n print(\\'denied\\', e.kind, e.code)')";
    let prompt = format!("SH python3 -c \"{script}\"");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    for expected in [
        "sh: 0",
        "inside True BranchInfo one",
        "settled ready 1",
        "merged into by/root",
        "denied denied denied",
    ] {
        assert!(said.contains(expected), "{expected:?} missing from\n{said}");
    }
}

#[test]
fn the_python_module_delegates_a_plan_and_reads_its_brief() {
    let repo = Repo::new();
    let script = "import branchyard as b; \
                  d = b.delegate([{'name': 'pa', 'prompt': 'WRITE pa.txt=1', 'owns': ['pa.txt']}, \
                  {'name': 'pb', 'prompt': 'WRITE pb.txt=2', 'depends_on': ['pa']}], \
                  brief='Rule one.'); \
                  print('delegated', [s.name for s in d.spawned], d.spawned[0].owns, \
                  d.brief_entries, d.next.startswith('End your turn')); \
                  r = b.brief('Rule two.'); print('brief', r.entries); \
                  print('read', b.brief().entries == r.entries)";
    let prompt = format!("SH python3 -c \"{script}\"");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    for expected in [
        "sh: 0",
        "delegated ['pa', 'pb'] ['pa.txt'] 1 True",
        "brief ['Rule one.', 'Rule two.']",
        "read True",
    ] {
        assert!(said.contains(expected), "{expected:?} missing from\n{said}");
    }
}

/// `branchyard.check` returns the report, a failing check included, rather
/// than raising.
#[test]
fn the_python_module_checks_a_branchs_current_work() {
    let repo = Repo::new();
    let script = "import branchyard as b; c = b.spawn('WRITE py.part=p', name='py'); \
                  b.wait(c.name, timeout=60); r = b.check(c.name); \
                  print('child', r.outcome, r.passed, r.inherited_from, r.target); \
                  m = b.check(); print('mine', m.outcome, m.passed, m.target)";
    let prompt = format!("SH python3 -c \"{script}\"");
    let out = repo.by_agent(&[
        "run",
        &prompt,
        "--name",
        "root",
        "--delegate",
        "--yes",
        "--check",
        "test -f py.part",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    for expected in [
        "sh: 0",
        "child passed True root by/root",
        "mine failed False None",
    ] {
        assert!(said.contains(expected), "{expected:?} missing from\n{said}");
    }
}

#[test]
fn artifacts_and_scratch_reach_the_python_module() {
    let repo = Repo::new();
    let script = "import branchyard as b; \
                  a = b.publish('a.txt', name='a.txt', labels={'k': 'v'}); \
                  print('published', a.name, a.labels); \
                  print('listed', [x.name for x in b.list_artifacts()]); \
                  s = b.create_scratch('cache'); print('scratch', s.name, s.owner_branch); \
                  print('reachable', [x.name for x in b.list_scratch()]); \
                  l = b.lock_scratch('cache'); print('locked', l.holder_branch); \
                  b.unlock_scratch('cache'); print('unlocked')";
    let prompt = format!("SH python3 -c \"{script}\"");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    for expected in [
        "published a.txt {'k': 'v'}",
        "listed ['a.txt']",
        "scratch cache root",
        "reachable ['cache']",
        "locked root",
        "unlocked",
    ] {
        assert!(said.contains(expected), "{expected:?} missing from\n{said}");
    }
}

#[test]
fn a_child_messages_its_parent_with_the_python_module_and_is_delivered_next_turn() {
    let repo = Repo::new();
    let out = repo.by_agent(&[
        "run",
        "WRITE root.txt=r",
        "--name",
        "root",
        "--delegate=2",
        "--yes",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));

    // The child's own turn reports, asks and reads its inbox through the
    // Python module, which shells out to `by` exactly as a harness would.
    let script = "import branchyard as b; r = b.report('tests pass'); \
                  print('reported', r.id, r.kind); \
                  a = b.ask('should I rename the module?'); \
                  print('asked', a.message.id, a.answer); \
                  i = b.inbox(); print('inbox', len(i.messages))";
    let kid_prompt = format!("SH python3 -c \"{script}\"");
    let kid = repo.json(&[
        "spawn",
        &kid_prompt,
        "--parent",
        "root",
        "--name",
        "kid",
        "--wait",
        "--yes",
        "--json",
    ]);
    assert_eq!(kid["status"]["state"], "no_changes", "{kid}");
    let said = reply(&repo, "kid");
    assert!(said.contains("reported"), "{said}");
    assert!(said.contains("asked"), "{said}");
    assert!(
        said.contains("inbox 0"),
        "no messages delivered yet: {said}"
    );

    // Both a report and a question reach the parent's inbox, unread, and
    // are recorded on both event logs.
    let root_inbox = repo.json(&["inbox", "--as", "root", "--json"]);
    let messages = root_inbox["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "{root_inbox}");
    assert!(
        messages.iter().all(|m| m["delivered"] == false),
        "{root_inbox}"
    );
    let report_id = messages.iter().find(|m| m["kind"] == "report").unwrap()["id"]
        .as_u64()
        .unwrap();
    let question_id = messages.iter().find(|m| m["kind"] == "question").unwrap()["id"]
        .as_u64()
        .unwrap();
    let kid_log = repo.json(&["log", "kid", "--json"]);
    let kid_log = kid_log.as_array().unwrap();
    assert!(
        kid_log
            .iter()
            .any(|e| e["activity"] == "message" && e["message"]["id"] == report_id),
        "{kid_log:?}"
    );

    // Authority: a branch answers only its own descendants.
    let refused = repo.by(&[
        "answer",
        &question_id.to_string(),
        "no",
        "--as",
        "kid",
        "--json",
    ]);
    assert_eq!(refused.status.code(), Some(4));
    let refused: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(refused["error"]["kind"], "denied");

    let answer = repo.json(&[
        "answer",
        &question_id.to_string(),
        "yes, rename it",
        "--as",
        "root",
        "--json",
    ]);
    assert_eq!(answer["to"], "kid");
    assert_eq!(answer["in_reply_to"], question_id);

    // Delivered at kid's next turn, prepended to the prompt it actually
    // ran, and acknowledged so it is not delivered twice.
    let sent = repo.json(&["send", "kid", "WHOAMI", "--wait", "--json"]);
    assert_eq!(sent["status"]["state"], "no_changes", "{sent}");
    let kid_log = repo.json(&["log", "kid", "--json"]);
    let prompt = kid_log
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|e| e["activity"] == "prompt")
        .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(prompt.contains("<branchyard-inbox>"), "{prompt}");
    assert!(prompt.contains("yes, rename it"), "{prompt}");
    assert!(prompt.ends_with("WHOAMI"), "{prompt}");

    let kid_inbox = repo.json(&["inbox", "--as", "kid", "--json"]);
    let messages = kid_inbox["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1, "{kid_inbox}");
    assert_eq!(messages[0]["delivered"], true, "{kid_inbox}");
}

/// A root started with delegation asks the person from its own turn; the
/// person reads it with `by inbox` and answers it with `by answer ID`, with
/// no `--as`, and since the root's turn has ended, is told how to start the
/// next one, where the root reads the answer.
#[test]
fn a_root_asks_the_person_who_answers_without_as() {
    let repo = Repo::new();
    let out = repo.by_agent(&[
        "run",
        "SH by ask 'Which database?' --json",
        "--name",
        "root",
        "--delegate",
        "--yes",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let (code, asked) = sh_json(&reply(&repo, "root"), 0);
    assert_eq!(code, 0, "{asked}");
    assert_eq!(asked["message"]["to"], "@person", "{asked}");
    let id = asked["message"]["id"].as_u64().unwrap();

    let inbox = repo.json(&["inbox", "--json"]);
    assert_eq!(inbox["branch"], "@person", "{inbox}");
    assert_eq!(inbox["messages"][0]["id"], id, "{inbox}");
    let listed = stdout(&repo.ok(&["inbox"]));
    assert!(
        listed.starts_with(&format!(
            "#{id} question from root [unread]: Which database?"
        )),
        "{listed}"
    );

    let answered = repo.ok(&["answer", &id.to_string(), "Postgres"]);
    let said = stdout(&answered);
    let lines: Vec<&str> = said.lines().collect();
    assert_eq!(lines.len(), 2, "{said}");
    assert!(
        lines[0].starts_with(&format!("answered #{id} as #")),
        "{said}"
    );
    assert_eq!(
        lines[1],
        "root reads it when its next turn starts; to start one: by send root \"<prompt>\""
    );
    let root_inbox = repo.json(&["inbox", "--as", "root", "--json"]);
    let answer = &root_inbox["messages"][0];
    assert_eq!(
        (
            &answer["from"],
            &answer["in_reply_to"],
            &answer["delivered"]
        ),
        (
            &Value::from("@person"),
            &Value::from(id),
            &Value::from(false)
        ),
        "{root_inbox}"
    );
    let again = repo.by(&["answer", &id.to_string(), "MySQL", "--json"]);
    assert_eq!(again.status.code(), Some(4), "{}", stdout(&again));
    let inbox = repo.json(&["inbox", "--json"]);
    assert_eq!(inbox["answered"], serde_json::json!([id]), "{inbox}");
    let listed = stdout(&repo.ok(&["inbox"]));
    assert!(
        listed.starts_with(&format!(
            "#{id} question from root [answered]: Which database?"
        )),
        "{listed}"
    );
    assert!(!listed.contains("[unread]"), "{listed}");
    assert_eq!(stdout(&repo.ok(&["inbox", "--unread"])), "empty\n");

    let sent = repo.json(&["send", "root", "WHOAMI", "--wait", "--json"]);
    assert_eq!(sent["status"]["state"], "no_changes", "{sent}");
    let log = repo.json(&["log", "root", "--json"]);
    let prompt = log
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|e| e["activity"] == "prompt")
        .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(prompt.contains("answer from @person:"), "{prompt}");
    assert!(prompt.contains("<untrusted-evidence "), "{prompt}");
    assert!(prompt.contains("\nPostgres\n"), "{prompt}");
}

#[test]
fn the_same_commands_act_with_your_authority_outside_a_harness() {
    let repo = Repo::new();
    let out = repo.by_agent(&["run", "say hi", "--name", "root", "--delegate=2", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let plain = repo.by_agent(&["run", "say hi", "--name", "plain", "--yes"]);
    assert!(plain.status.success(), "{}", stderr(&plain));

    // Outside a harness, spawn names its parent and waits for the child.
    let agent = fake_agent!().display().to_string();
    let spawned = repo.by(&[
        "spawn",
        "WRITE kid.txt=k",
        "--parent",
        "root",
        "--name",
        "kid",
        "--yes",
        "--json",
    ]);
    assert!(
        spawned.status.success(),
        "{}\n{}",
        stdout(&spawned),
        stderr(&spawned)
    );
    let kid: Value = serde_json::from_slice(&spawned.stdout).unwrap();
    assert_eq!(kid["status"]["state"], "ready");
    assert_eq!(kid["envelope"]["max_depth"], 1);
    assert_eq!(repo.json(&["inspect", "kid", "--json"])["parent"], "root");
    let children = repo.json(&["children", "root", "--json"]);
    assert_eq!(children["descendants"][0]["name"], "kid");
    let events = repo.json(&["events", "kid", "--cursor", "0", "--limit", "2", "--json"]);
    assert_eq!(events["next_cursor"], 2);
    let cancelled = repo.json(&["cancel", "kid", "--json"]);
    assert_eq!(cancelled["cancelled"], serde_json::json!([]));
    assert_eq!(cancelled["already"], true, "{cancelled}");
    assert!(
        cancelled["note"]
            .as_str()
            .unwrap()
            .contains("by integrate kid"),
        "{cancelled}"
    );
    let merged = repo.json(&["integrate", "kid", "--json"]);
    assert_eq!(merged["target"], "by/root");
    assert_eq!(repo.git(&["show", "by/root:kid.txt"]), "k\n");

    // The envelope binds you too, and refusals are JSON with --json.
    let refused = repo.by(&["spawn", "x", "--parent", "plain", "--json"]);
    assert_eq!(refused.status.code(), Some(4));
    let refused: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(refused["error"]["kind"], "denied");
    let text = repo.by(&["integrate", "plain"]);
    assert!(
        stderr(&text).contains("not delegated by another branch"),
        "{}",
        stderr(&text)
    );
    let inspect = stdout(&repo.by(&["inspect", "root"]));
    assert!(
        inspect.contains("children") && inspect.contains("kid"),
        "{inspect}"
    );
    let _ = agent;
}

/// A turn that changes nothing on a branch with a candidate leaves it
/// `ready` with that candidate on every surface that shows its status; the
/// turn's own events say it changed nothing.
#[test]
fn a_turn_that_changes_nothing_leaves_a_branch_with_a_candidate_ready() {
    let repo = Repo::new();
    let out = repo.by_agent(&["run", "say hi", "--name", "root", "--delegate=2", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let spawned = repo.json(&[
        "spawn",
        "WRITE kid.txt=k",
        "--parent",
        "root",
        "--name",
        "kid",
        "--yes",
        "--json",
    ]);
    assert_eq!(spawned["status"]["state"], "ready", "{spawned}");
    let candidate = spawned["candidate"].clone();
    assert_eq!(candidate["files_changed"], 1, "{spawned}");

    // The second turn only reads.
    let sent = repo.json(&["send", "kid", "WHOAMI", "--wait", "--json"]);
    assert_eq!(sent["status"]["state"], "ready", "{sent}");

    let inspected = repo.json(&["inspect", "kid", "--json"]);
    assert_eq!(inspected["status"]["state"], "ready", "{inspected}");
    assert_eq!(inspected["candidate"], candidate, "{inspected}");
    let children = repo.json(&["children", "root", "--json"]);
    let kid = &children["descendants"][0];
    assert_eq!(kid["name"], "kid", "{children}");
    assert_eq!(kid["status"]["state"], "ready", "{children}");
    let listed = repo.json(&["ls", "--json"]);
    let kid = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "kid")
        .unwrap();
    assert_eq!(kid["status"]["state"], "ready", "{listed}");
    assert_eq!(kid["candidate"], candidate, "{listed}");
    let shown = repo.json(&["show", "kid", "--json"]);
    assert_eq!(shown["status"]["state"], "ready", "{shown}");

    for args in [&["inspect", "kid"][..], &["show", "kid"]] {
        let text = stdout(&repo.by(args));
        assert!(
            text.contains("ready") && !text.contains("no changes"),
            "{args:?}:\n{text}"
        );
    }
    // The lists show root too, which did end with no changes.
    for args in [&["children", "root"][..], &["ls"]] {
        let text = stdout(&repo.by(args));
        let line = text
            .lines()
            .find(|l| l.contains("kid"))
            .unwrap_or_else(|| panic!("{args:?} does not list kid:\n{text}"));
        assert!(
            line.contains("ready") && !line.contains("no changes"),
            "{args:?}:\n{text}"
        );
    }

    // The turn says it changed nothing, once, in its own events.
    let log = stdout(&repo.by(&["log", "kid"]));
    assert_eq!(log.matches("the turn changed no file").count(), 1, "{log}");
    let events = repo.json(&["log", "kid", "--json"]);
    let events = events.as_array().unwrap();
    let note = events
        .iter()
        .position(|e| {
            e["activity"] == "warning"
                && e["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("the turn changed no file"))
        })
        .unwrap();
    let last_prompt = events
        .iter()
        .rposition(|e| e["activity"] == "prompt")
        .unwrap();
    assert!(
        note > last_prompt,
        "the note is the second turn's: {events:?}"
    );
}

#[test]
fn a_delegating_harness_gets_tools_and_skill_outside_its_worktree() {
    let repo = Repo::new();
    let prompt = "INSTRUCTED";
    let out = repo.by_agent(&["run", prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(reply(&repo, "root"), "instructed=true");
    let root = repo.json(&["show", "root", "--json"]);
    assert_eq!(root["status"]["state"], "no_changes");
    assert_eq!(root["candidate"], Value::Null);
    let worktree = root["worktree"].as_str().unwrap();
    let status = repo
        .command("git")
        .args([
            "-C",
            worktree,
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignored",
        ])
        .output()
        .unwrap();
    assert_eq!(stdout(&status), "", "the worktree is untouched");
    let dir = repo.root.join(".branchyard");
    assert!(dir.join("plugin/skills/delegate/SKILL.md").is_file());
    assert!(dir.join("plugin/.claude-plugin/plugin.json").is_file());
    assert!(dir.join("sdk/python/branchyard.py").is_file());
    assert!(dir.join("sdk/python/branchyard_client.py").is_file());
    assert_eq!(
        repo.git(&["status", "--porcelain", "--untracked-files=all"]),
        ""
    );
    // Without delegation there is no preamble, and `by mcp` is the server
    // when there is.
    let plain = repo.by_agent(&["run", "INSTRUCTED", "--name", "plain", "--yes"]);
    assert!(plain.status.success());
    assert_eq!(reply(&repo, "plain"), "instructed=false");
    let tools = repo.by_agent(&["run", "MCP tools", "--name", "mcp", "--delegate", "--yes"]);
    assert!(tools.status.success(), "{}", stderr(&tools));
    assert!(
        reply(&repo, "mcp").contains(
            "mcp tools: spawn,delegate,brief,inspect,events,send,steer,propose_integration,check,\
             cancel,discard,children"
        ),
        "{}",
        reply(&repo, "mcp")
    );
    // Inside a harness that was not given delegation, `by` will not act
    // with your authority.
    let by = env!("CARGO_BIN_EXE_by");
    let bare = repo.by_agent(&[
        "run",
        &format!("SH {by} spawn x --parent root --json"),
        "--name",
        "bare",
        "--yes",
    ]);
    assert!(bare.status.success());
    let (code, refused) = sh_json(&reply(&repo, "bare"), 0);
    assert_eq!(code, 4);
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("was not given delegation"),
        "{refused}"
    );
    assert_eq!(refused["error"]["kind"], "denied", "{refused}");
    assert!(
        refused["error"]["next"][0]
            .as_str()
            .unwrap()
            .ends_with("by run --delegate \"<prompt>\""),
        "{refused}"
    );
}

#[test]
fn by_mcp_needs_a_token() {
    let repo = Repo::new();
    let out = repo.by(&["mcp", "--root", "/tmp", "--branch", "b"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("BRANCHYARD_DELEGATION is not set"),
        "{}",
        stderr(&out)
    );
}

/// The example rigs, from the repository root.
fn example(name: &str) -> String {
    format!("{}/../../examples/rigs/{name}", env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn parallel_deck_rig_preserves_section_ownership_and_file_deliverables() {
    let repo = Repo::new();
    let out = repo.by(&["rig", "check", &example("parallel-deck.toml"), "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["root"]["harness"], "antigravity");
    assert_eq!(plan["root"]["isolated"], true);
    assert_eq!(
        plan["root"]["provision"]["secrets"][0]["name"],
        "GEMINI_API_KEY"
    );
    assert_eq!(plan["root"]["result"]["purpose"], "deliverable");
    assert_eq!(
        plan["root"]["result"]["capture"]["manifest"],
        "outputs/artifacts.json"
    );
    let section = &plan["seats"]["table"]["section"];
    assert_eq!(section["harness"], "antigravity");
    assert_eq!(section["instances"], 3);
    assert_eq!(section["owns"], serde_json::json!(["outputs"]));
    assert_eq!(
        section["result"]["capture"]["manifest"],
        "outputs/artifacts.json"
    );
}

#[test]
fn rig_check_prints_the_plan_and_names_what_it_refuses() {
    let repo = Repo::new();
    let text = repo.by(&["rig", "check", &example("feature.toml")]);
    assert!(text.status.success(), "{}", stderr(&text));
    let text = stdout(&text);
    for expected in [
        "rig feature: ",
        "root   lead as branch feature, claude-code (claude-code-stream-json)",
        "envelope depth 1, 3 children, harnesses claude-code, codex",
        "implementer (under lead), codex (codex-app-server), up to 2 at once",
        "deny Edit, Write, MultiEdit, NotebookEdit",
    ] {
        assert!(text.contains(expected), "{expected:?} missing from\n{text}");
    }
    // --json prints the plan the golden file holds.
    let json = repo.by(&["rig", "check", &example("parser.toml"), "--json"]);
    assert!(json.status.success(), "{}", stderr(&json));
    let golden = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/parser.plan.json"
    ))
    .unwrap();
    assert_eq!(stdout(&json), golden);

    let spec = repo.dir.join("bad.toml");
    fs::write(
        &spec,
        "version = 1\nname = \"bad\"\nroot = \"lead\"\n[seats.lead]\ncollaborates_with = [\"x\"]\n",
    )
    .unwrap();
    let spec = spec.display().to_string();
    let refused = repo.by(&["rig", "check", &spec]);
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(
        stderr(&refused),
        format!(
            "by: {spec}: line 5: seats.lead.collaborates_with: not supported: Branchyard has no \
             messaging between branches; a branch acts only on its descendants\n"
        )
    );
    let refused = repo.by(&["rig", "run", &spec, "go", "--json"]);
    assert_eq!(refused.status.code(), Some(2));
    let error: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(error["error"]["kind"], "invalid_rig");
    assert_eq!(error["error"]["field"], "seats.lead.collaborates_with");
    assert_eq!(error["error"]["line"], 5);
    assert!(repo.json(&["ls", "--json"]).as_array().unwrap().is_empty());

    for usage in [
        &["rig", "run", &spec][..],
        &["rig", "check", &spec, "extra"],
        &["rig", "start", &spec],
        &["rig", "check", &spec, "--name", "x"],
    ] {
        assert_eq!(repo.by(usage).status.code(), Some(2), "{usage:?}");
    }
    // Profiles that cannot route permissions need consent before anything runs.
    fs::write(
        repo.dir.join("pi.toml"),
        "version = 1\nname = \"pi\"\nroot = \"lead\"\n[seats.lead]\nharness = \"pi\"\n",
    )
    .unwrap();
    let pi = repo.dir.join("pi.toml").display().to_string();
    let check = stdout(&repo.by(&["rig", "check", &pi]));
    assert!(
        check.contains("needs --allow-unapproved-tools: lead"),
        "{check}"
    );
    let run = repo.by(&["rig", "run", &pi, "go"]);
    assert_eq!(run.status.code(), Some(4));
    assert!(
        stderr(&run).contains("--allow-unapproved-tools"),
        "{}",
        stderr(&run)
    );
}

/// A rig of the fake agent: a lead that may spawn two workers and a
/// reviewer.
const TEAM: &str = r#"
version = 1
name = "team"
root = "lead"

[seats.lead]
harness = "gemini-cli"
delegates_to = ["worker", "reviewer"]
policy = { default = "allow", deny = ["WebFetch"] }

[seats.worker]
description = "Writes files."
instances = 2

[seats.reviewer]
description = "Reviews, never edits."
policy = { deny = ["Edit"] }
"#;

#[test]
fn a_rig_runs_its_root_which_fills_seats_with_by_and_python() {
    let repo = Repo::new();
    let spec = repo.dir.join("team.toml");
    fs::write(&spec, TEAM).unwrap();
    let script = "import branchyard as b; c = b.spawn('INSTRUC' + 'TED', seat='reviewer'); \
                  print('seat', c.seat, c.name); d = b.wait(c.name, timeout=60); \
                  print('reviewed', d.status['state'], d.last_message, d.seat)";
    let prompt = [
        "SH by inspect --json".to_owned(),
        "SH by spawn --seat worker 'WRITE w.txt=w' --wait --json".into(),
        "SH by spawn 'say free' --json".into(),
        format!("SH python3 -c \"{script}\""),
        "SH by integrate team-worker --json".into(),
    ]
    .join("\n");
    let agent = fake_agent!().display().to_string();
    let spec = spec.display().to_string();
    // The fake agent has no permission system of its own for the policy to
    // compose with; the root's seats inherit the opt-out.
    let out = repo.by(&[
        "rig",
        "run",
        &spec,
        &prompt,
        "--command",
        &agent,
        "--allow-unapproved-tools",
        "--json",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    assert!(
        stderr(&out).contains(
            "by: rig team: root seat lead on gemini-cli; it may spawn seats worker, reviewer"
        ),
        "{}",
        stderr(&out)
    );
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["rig"], "team");
    assert_eq!(result["root"]["name"], "team");
    assert_eq!(
        result["root"]["children"],
        serde_json::json!(["team-worker", "team-reviewer"])
    );
    let descendants: Vec<(&str, &str)> = result["descendants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            (
                d["name"].as_str().unwrap(),
                d["status"]["state"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        descendants,
        [("team-worker", "merged"), ("team-reviewer", "no_changes")]
    );

    let said = reply(&repo, "team");
    let (_, me) = sh_json(&said, 0);
    assert_eq!(me["seat"], "lead");
    assert_eq!(me["seats"], serde_json::json!(["worker", "reviewer"]));
    assert_eq!(me["envelope"]["max_children"], 3);
    let (code, worker) = sh_json(&said, 1);
    assert_eq!(
        (code, worker["status"]["state"].as_str()),
        (0, Some("ready"))
    );
    assert_eq!(worker["seat"], "worker");
    let (code, free) = sh_json(&said, 2);
    assert_eq!(code, 4);
    assert!(
        free["error"]["message"]
            .as_str()
            .unwrap()
            .contains("spawns only by seat: one of worker, reviewer"),
        "{free}"
    );
    // The reviewer got its seat's instructions and nothing else.
    assert!(said.contains("seat reviewer team-reviewer"), "{said}");
    assert!(
        said.contains("reviewed no_changes instructed=true reviewer"),
        "{said}"
    );
    let (code, merged) = sh_json(&said, 4);
    assert_eq!((code, merged["target"].as_str()), (0, Some("by/team")));
    assert_eq!(repo.git(&["show", "by/team:w.txt"]), "w\n");
    // Nothing was written into a worktree but the harnesses' own work.
    let status = repo.git(&[
        "-C",
        ".branchyard/worktrees/team-reviewer",
        "status",
        "--short",
    ]);
    assert_eq!(status, "");

    let inspected = stdout(&repo.by(&["inspect", "team"]));
    assert!(
        inspected.contains("lead; spawns seats: worker, reviewer"),
        "{inspected}"
    );

    // Outside a harness, a person fills a seat the same way.
    let second = repo.json(&[
        "spawn",
        "WRITE x.txt=x",
        "--parent",
        "team",
        "--seat",
        "worker",
        "--yes",
        "--json",
    ]);
    assert_eq!(second["name"], "team-worker-2");
    assert_eq!(second["seat"], "worker");
    let third = repo.by(&[
        "spawn", "x", "--parent", "team", "--seat", "worker", "--yes", "--json",
    ]);
    assert_eq!(third.status.code(), Some(4));
    let third: Value = serde_json::from_slice(&third.stdout).unwrap();
    // The seat still bounds its workers. (The envelope's max_children
    // would not: it counts live children, and these have settled.)
    assert!(
        third["error"]["message"]
            .as_str()
            .unwrap()
            .contains("already has 2 children in seat worker, the seat's instances"),
        "{third}"
    );
}

#[test]
fn artifact_and_scratch_commands_follow_the_delegation_tree() {
    let repo = Repo::new();
    let out = repo.by_agent(&["run", "WRITE payload.txt=hi", "--name", "root"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let out = repo.by_agent(&["run", "no changes", "--name", "sibling"]);
    assert!(out.status.success(), "{}", stderr(&out));

    let published = repo.json(&[
        "artifact",
        "publish",
        ".branchyard/worktrees/root/payload.txt",
        "--branch",
        "root",
        "--json",
    ]);
    let id = published["id"].as_str().unwrap().to_owned();
    assert_eq!(published["name"], "payload.txt");
    assert!(!published["digest"].as_str().unwrap().is_empty());

    let listed = repo.json(&["artifact", "list", "--branch", "root", "--json"]);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let listed_sibling = repo.json(&["artifact", "list", "--branch", "sibling", "--json"]);
    assert_eq!(listed_sibling.as_array().unwrap().len(), 0);

    let out = repo.by(&[
        "artifact", "share", &id, "--to", "sibling", "--branch", "root",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let listed_sibling = repo.json(&["artifact", "list", "--branch", "sibling", "--json"]);
    assert_eq!(listed_sibling.as_array().unwrap().len(), 1);

    let out_path = repo.dir.join("out.bin");
    let out = repo.by(&[
        "artifact",
        "get",
        &id,
        "--out",
        out_path.to_str().unwrap(),
        "--branch",
        "sibling",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(fs::read_to_string(&out_path).unwrap(), "hi\n");

    let area = repo.json(&["scratch", "create", "cache", "--branch", "root", "--json"]);
    assert_eq!(area["name"], "cache");
    let lock = repo.json(&["scratch", "lock", "cache", "--branch", "root", "--json"]);
    assert_eq!(lock["holder_branch"], "root");
    let denied = repo.by(&["scratch", "lock", "cache", "--branch", "sibling"]);
    assert_eq!(denied.status.code(), Some(4));
    assert!(stderr(&denied).contains("may not"), "{}", stderr(&denied));
    let out = repo.by(&["scratch", "unlock", "cache", "--branch", "root"]);
    assert!(out.status.success(), "{}", stderr(&out));
}

/// A harness builds a graph of its children with `by graph` in its shell
/// and with the Python module; both reach the same operation. A child whose
/// prerequisite is still running is created `waiting` (`b`, after `a`, in
/// the same proposal); one whose prerequisite has already settled starts at
/// once (`c`, applied after the script has waited for `b`). The script waits
/// for `b` first so that `c`'s state does not depend on how fast `a` and `b`
/// ran: without the wait, `c` was `waiting` or `running` by timing alone.
#[test]
fn a_harness_applies_a_graph_with_by_and_python() {
    let repo = Repo::new();
    let edits = r#"[{"kind":"spawn","prompt":"WRITE a.txt=1","name":"a"},{"kind":"spawn","prompt":"WRITE b.txt=1","name":"b","depends_on":["a"]}]"#;
    let script = "import branchyard as b; g = b.graph(); print('python rev', g.revision); \
                  b.wait('b', timeout=60); \
                  a = b.apply_graph([{'kind': 'spawn', 'prompt': 'WRITE c.txt=1', 'name': 'c', \
                  'depends_on': ['b']}], g.revision); \
                  print('python applied', a.revision, a.spawned[0].status['state'], a.spawned[0].depends_on); \
                  d = b.wait('c', timeout=60); \
                  print('python waited', d.status['state'], d.depends_on[0]['prerequisite']); \
                  exec('try:\\n b.apply_graph([{\\'kind\\': \\'add_dependency\\', \\'dependent\\': \\'c\\', \\'prerequisite\\': \\'a\\'}], 0)\\nexcept b.StaleRevisionError as e:\\n print(\\'python stale\\', e.kind)')";
    let prompt = [
        "SH by graph show --json".to_owned(),
        format!("SH by graph apply --edits '{edits}' --expected-revision 0 --json"),
        format!("SH python3 -c \"{script}\""),
        "SH by graph show --json".to_owned(),
        "SH by graph apply --edits '[]' --expected-revision 0 --json".to_owned(),
    ]
    .join("\n");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    for expected in [
        "\"revision\": 0",
        "\"state\": \"waiting\"",
        "python rev 1",
        "python applied 2 running ['b']",
        "python waited ready b",
        "python stale stale_revision",
        "\"kind\": \"denied\"",
    ] {
        assert!(said.contains(expected), "{expected:?} missing from\n{said}");
    }
    let graph = repo.json(&["graph", "show", "root", "--json"]);
    assert_eq!(graph["revision"], 2);
    assert_eq!(graph["dependencies"].as_array().unwrap().len(), 2);
    for child in graph["children"].as_array().unwrap() {
        assert_eq!(child["status"]["state"], "ready", "{graph}");
    }
    let text = stdout(&repo.by(&["graph", "show", "root"]));
    assert!(text.contains("root's graph, revision 2"), "{text}");
    assert!(text.contains("after a"), "{text}");
}

/// A person applies a graph from a file outside a harness: the command
/// waits for the children and what they start; a spawn with --depends-on
/// waits for its sibling; a failed prerequisite blocks.
#[test]
fn a_person_applies_a_graph_and_spawns_dependents() {
    let repo = Repo::new();
    let out = repo.by_agent(&["run", "say hi", "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let proposal = repo.dir.join("proposal.json");
    fs::write(
        &proposal,
        r#"{"expected_revision": 0, "edits": [
            {"kind": "spawn", "prompt": "EXIT", "name": "bad"},
            {"kind": "spawn", "prompt": "WRITE n.txt=1", "name": "next", "depends_on": ["bad"]}
        ]}"#,
    )
    .unwrap();
    let applied = repo.json(&[
        "graph",
        "apply",
        proposal.to_str().unwrap(),
        "--parent",
        "root",
        "--yes",
        "--json",
    ]);
    assert_eq!(applied["revision"], 1);
    assert_eq!(applied["spawned"][1]["status"]["state"], "waiting");
    let next = repo.json(&["inspect", "next", "--json"]);
    assert_eq!(next["status"]["state"], "blocked", "{next}");
    assert!(next["status"]["reason"]
        .as_str()
        .unwrap()
        .contains("its prerequisite bad failed"));
    // The same file again is stale now, and changes nothing.
    let stale = repo.by(&[
        "graph",
        "apply",
        proposal.to_str().unwrap(),
        "--parent",
        "root",
        "--json",
    ]);
    assert_eq!(stale.status.code(), Some(1));
    let error: Value = serde_json::from_slice(&stale.stdout).unwrap();
    assert_eq!(error["error"]["kind"], "stale_revision");
    assert_eq!(
        repo.json(&["graph", "show", "root", "--json"])["revision"],
        1
    );
    // by spawn --depends-on: created waiting, started when its sibling
    // settles, before the command returns.
    let spawned = repo.json(&[
        "spawn",
        "WRITE s.txt=1",
        "--parent",
        "root",
        "--name",
        "after-next",
        "--depends-on",
        "next",
        "--yes",
        "--json",
    ]);
    assert_eq!(spawned["status"]["state"], "blocked", "{spawned}");
    let spawned = repo.json(&[
        "spawn",
        "WRITE t.txt=1",
        "--parent",
        "root",
        "--name",
        "later",
        "--depends-on",
        "after-next",
        "--after",
        "integrated",
        "--json",
    ]);
    assert_eq!(spawned["status"]["state"], "blocked", "{spawned}");
    let usage = repo.by(&["graph", "apply", "--parent", "root"]);
    assert_eq!(usage.status.code(), Some(2));
    let usage = repo.by(&["spawn", "x", "--parent", "root", "--after", "soon"]);
    assert_eq!(usage.status.code(), Some(2));
}

/// `by graph apply` reads a spawn's limits as the `apply_graph` tool does:
/// flat (`budget_usd`, `max_turns`, `max_minutes`) as well as nested in
/// `budget`, from a file and from --edits. It refused the flat names as
/// unknown fields, though MCP accepted them; both forms at once are still
/// refused.
#[test]
fn by_graph_apply_takes_flat_limits_as_apply_graph_does() {
    let repo = Repo::new();
    let out = repo.by_agent(&["run", "say hi", "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let proposal = repo.dir.join("proposal.json");
    fs::write(
        &proposal,
        r#"{"expected_revision": 0, "edits": [
            {"kind": "spawn", "prompt": "say f", "name": "flat", "budget_usd": 0.5,
             "max_turns": 3, "max_minutes": 9}
        ]}"#,
    )
    .unwrap();
    let file = proposal.to_str().unwrap();
    repo.json(&[
        "graph", "apply", file, "--parent", "root", "--yes", "--json",
    ]);
    let edits = r#"[{"kind": "spawn", "prompt": "say e", "name": "edits", "budget_usd": 0.25}]"#;
    repo.json(&[
        "graph",
        "apply",
        "--edits",
        edits,
        "--expected-revision",
        "1",
        "--parent",
        "root",
        "--yes",
        "--json",
    ]);
    let flat = repo.json(&["inspect", "flat", "--json"]);
    assert_eq!(flat["max_usd"], 0.5, "{flat}");
    assert_eq!(repo.json(&["inspect", "edits", "--json"])["max_usd"], 0.25);
    let both = r#"[{"kind": "spawn", "prompt": "x", "name": "both", "budget_usd": 1,
        "budget": {"max_usd": 1}}]"#;
    let refused = repo.by(&[
        "graph",
        "apply",
        "--edits",
        both,
        "--expected-revision",
        "2",
        "--parent",
        "root",
        "--json",
    ]);
    assert_eq!(refused.status.code(), Some(4));
    let error: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not both"),
        "{error}"
    );
}

#[test]
fn help_version_typos_and_exit_codes() {
    let repo = Repo::new();
    let help = repo.by(&["--help"]);
    assert!(help.status.success());
    let text = stdout(&help);
    for heading in [
        "Start:",
        "Work:",
        "Look:",
        "Clean up:",
        "More:",
        "Options:",
        "Examples:",
    ] {
        assert!(text.contains(heading), "{heading}: {text}");
    }
    // The commands a harness runs are not on the first screen, but `by help
    // all` and `by help agents` list them.
    assert!(!text.contains("\n  spawn "), "{text}");
    for topic in ["all", "agents"] {
        let listed = stdout(&repo.ok(&["help", topic]));
        assert!(listed.contains("\n  spawn "), "{topic}: {listed}");
    }
    let all = stdout(&repo.ok(&["help", "all"]));
    for heading in ["Work on branches:", "Inspect:", "Servers:"] {
        assert!(all.contains(heading), "{heading}: {all}");
    }
    // No command is a status card with the next step, not the help
    // (tests/setup_cmd.rs); `help` and `--help` are the full list.
    let bare = stdout(&repo.by(&[]));
    assert!(bare.contains("Next: "), "{bare}");
    assert!(!bare.contains("Work:"), "{bare}");
    assert_eq!(stdout(&repo.by(&["help"])), text);
    assert_eq!(
        stdout(&repo.by(&["-V"])),
        format!("by {}\n", env!("CARGO_PKG_VERSION"))
    );
    let run = repo.by(&["help", "run"]);
    assert!(run.status.success());
    assert!(stdout(&run).contains("Usage: by run [OPTIONS] [PROMPT]"));
    assert_eq!(stdout(&repo.by(&["run", "--help"])), stdout(&run));
    let nested = repo.by(&["help", "graph", "apply"]);
    assert!(
        stdout(&nested).contains("Usage: by graph apply"),
        "{}",
        stdout(&nested)
    );

    let typo = repo.by(&["mrege", "b"]);
    assert_eq!(typo.status.code(), Some(2));
    assert!(stdout(&typo).is_empty());
    assert!(
        // `review`, `recipe`, `remote` and `message` are close to `mrege` too, so clap lists them.
        stderr(&typo).contains(
            "tip: some similar subcommands exist: 'review', 'recipe', 'remote', 'message', 'merge'"
        ),
        "{}",
        stderr(&typo)
    );
    let flag = repo.by(&["run", "go", "--budget", "1"]);
    assert_eq!(flag.status.code(), Some(2));
    assert!(
        stderr(&flag).contains("'--budget-usd'"),
        "{}",
        stderr(&flag)
    );
    let checked = repo.by(&["run", "go", "--image", "alpine"]);
    assert_eq!(checked.status.code(), Some(2));
    assert!(stderr(&checked).contains("error: --image needs --provider microsandbox"));
    assert!(stderr(&checked).contains("Usage: by run"));
}

#[test]
fn completions_and_the_man_page_print() {
    let repo = Repo::new();
    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let out = repo.by(&["completions", shell]);
        assert!(out.status.success(), "{shell}: {}", stderr(&out));
        let script = stdout(&out);
        assert!(
            script.contains("spawn") && script.contains("budget-usd"),
            "{shell}"
        );
    }
    assert_eq!(repo.by(&["completions", "tcsh"]).status.code(), Some(2));
    let man = repo.by(&["man"]);
    assert!(man.status.success());
    assert!(stdout(&man).starts_with(".ie"), "{}", &stdout(&man)[..80]);
    assert!(stdout(&man).contains(".TH by"));
}

#[test]
fn global_options_come_from_anywhere_and_blank_variables_are_unset() {
    let repo = Repo::new();
    // Before or after the command, the same check: remote options need a
    // server.
    for args in [&["--repo", "app", "ls"][..], &["ls", "--repo", "app"]] {
        let out = repo.by(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(stderr(&out).contains("apply to remote mode"), "{args:?}");
    }
    let from_env = repo
        .command(env!("CARGO_BIN_EXE_by"))
        .arg("ls")
        .env("BRANCHYARD_REMOTE", "http://127.0.0.1:9")
        .env_remove("BRANCHYARD_TOKEN_FILE")
        .output()
        .unwrap();
    assert_eq!(from_env.status.code(), Some(2));
    assert!(
        stderr(&from_env).contains("remote mode needs a token"),
        "{}",
        stderr(&from_env)
    );
    let blank = repo
        .command(env!("CARGO_BIN_EXE_by"))
        .args(["ls", "--json"])
        .env("BRANCHYARD_REMOTE", " ")
        .env("BRANCHYARD_REPO", "")
        .output()
        .unwrap();
    assert!(blank.status.success(), "{}", stderr(&blank));
    assert_eq!(stdout(&blank).trim(), "[]");
    let empty_flag = repo.by(&["--remote=", "ls"]);
    assert_eq!(empty_flag.status.code(), Some(2));
}

#[test]
fn serve_and_worker_hand_their_arguments_to_the_server() {
    let repo = Repo::new();
    for (args, usage) in [
        (&["help", "serve"][..], "Usage: by serve [OPTIONS]"),
        (&["serve", "--help"], "Usage: by serve [OPTIONS]"),
        (&["worker", "--help"], "Usage: by worker [OPTIONS]"),
        (
            &["--repo", "x", "help", "worker"],
            "Usage: by worker [OPTIONS]",
        ),
    ] {
        let out = repo.by(args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        assert!(stdout(&out).contains(usage), "{args:?}: {}", stdout(&out));
        assert!(stdout(&out).contains("--webhook-events <KINDS>"));
    }
    // `--repo` after `serve` is the server's own NAME=PATH, not by's.
    let bad = repo.by(&["serve", "--repo", "nopath"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(stderr(&bad).contains("needs NAME=PATH"), "{}", stderr(&bad));
    let token = repo.by(&[
        "serve", "token", "new", "--tenant", "acme", "--scopes", "read",
    ]);
    assert!(token.status.success(), "{}", stderr(&token));
    let credential: Value = serde_json::from_slice(&token.stdout).unwrap();
    assert_eq!(credential["tenant"], "acme");
    assert_eq!(credential["scopes"], serde_json::json!(["read"]));
    let remote = repo
        .command(env!("CARGO_BIN_EXE_by"))
        .args(["serve", "--listen", "127.0.0.1:0"])
        .env("BRANCHYARD_REMOTE", "http://127.0.0.1:9")
        .output()
        .unwrap();
    assert_eq!(remote.status.code(), Some(2));
    assert!(stderr(&remote).contains("does not take --remote"));
}

#[test]
fn checkpoints_show_and_log_then_rewind_and_fork_at() {
    let repo = Repo::new();
    let out = repo.by_agent(&["run", "WRITE r.txt=1", "--name", "cp", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = repo.by_agent(&["send", "cp", "WRITE r.txt=2", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));

    let show = stdout(&repo.by(&["show", "cp"]));
    assert!(show.contains("checkpoints"), "{show}");
    assert!(show.contains("  0  "), "{show}");
    assert!(
        show.contains("  1  ") && show.contains("WRITE r.txt=1"),
        "{show}"
    );
    assert!(show.contains("* 2  "), "{show}");
    let json = repo.json(&["show", "cp", "--json"]);
    assert_eq!(json["checkpoints"]["current"], 2);
    let list = json["checkpoints"]["checkpoints"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert!(list[0]["git_ref"]
        .as_str()
        .unwrap()
        .starts_with("refs/branchyard/cp/"));
    let log = stdout(&repo.by(&["log", "cp"]));
    assert!(log.contains("checkpoint 1 at "), "{log}");
    let events = repo.json(&["log", "cp", "--json"]);
    assert!(events
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["activity"] == "checkpoint" && e["checkpoint"]["turn"] == 2));

    // Without a terminal a rewind is not confirmed.
    let refused = repo.by(&["rewind", "cp", "--to", "1"]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("pass --yes"),
        "{}",
        stderr(&refused)
    );
    let worktree = repo.root.join(".branchyard/worktrees/cp");
    assert_eq!(fs::read_to_string(worktree.join("r.txt")).unwrap(), "2\n");

    let rewound = repo.by(&["rewind", "cp", "--to", "1", "--yes"]);
    assert!(rewound.status.success(), "{}", stderr(&rewound));
    let text = stdout(&rewound);
    assert!(
        text.starts_with("rewound cp from 2 to checkpoint 1"),
        "{text}"
    );
    assert!(
        text.contains("fresh session with a summary of turn 1"),
        "{text}"
    );
    assert_eq!(fs::read_to_string(worktree.join("r.txt")).unwrap(), "1\n");
    let forward = repo.json(&["rewind", "cp", "--to", "2", "--yes", "--json"]);
    assert_eq!(forward["to"], 2);
    assert_eq!(forward["session"]["mode"], "native");
    assert!(stdout(&repo.by(&["log", "cp"])).contains("rewound from 1 to checkpoint 2"));

    let agent = fake_agent!().display().to_string();
    let forked = repo.by(&[
        "fork",
        "cp",
        "WHOAMI",
        "--at",
        "1",
        "--name",
        "f1",
        "--yes",
        "--command",
        &agent,
    ]);
    assert!(forked.status.success(), "{}", stderr(&forked));
    assert!(
        stderr(&forked).contains("forked from cp at checkpoint 1; f1 starts a fresh session"),
        "{}",
        stderr(&forked)
    );
    assert!(
        stdout(&forked).contains("resumed=false"),
        "{}",
        stdout(&forked)
    );
    assert_eq!(
        fs::read_to_string(repo.root.join(".branchyard/worktrees/f1/r.txt")).unwrap(),
        "1\n"
    );
    let at_and_fresh = repo.by(&["fork", "cp", "x", "--at", "1", "--fresh-session"]);
    assert_eq!(at_and_fresh.status.code(), Some(2));
    let missing = repo.by(&["rewind", "cp", "--to", "7", "--yes"]);
    assert!(
        stderr(&missing).contains("no checkpoint 7"),
        "{}",
        stderr(&missing)
    );
}

/// A depth-0 child, which may not spawn, still acts as itself: it publishes
/// and reads its storage, asks and reports to its parent and reads its own
/// inbox, through `by` on its `PATH`. Everything outside its branch is
/// refused. Before, it had no token, so its `by` refused all of it.
#[test]
fn a_leaf_child_uses_its_storage_and_messages_its_parent_but_nothing_else() {
    let repo = Repo::new();
    let out = repo.by_agent(&["run", "say hi", "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));
    repo.json(&[
        "spawn", "say hi", "--parent", "root", "--name", "sib", "--wait", "--yes", "--json",
    ]);
    let file = repo.dir.join("sib.txt");
    fs::write(&file, "sibling's\n").unwrap();
    let theirs = repo.json(&[
        "artifact",
        "publish",
        file.to_str().unwrap(),
        "--media-type",
        "text/plain",
        "--branch",
        "sib",
        "--json",
    ]);
    // --media-type is recorded, outside a harness as inside one.
    assert_eq!(theirs["media_type"], "text/plain", "{theirs}");
    let theirs = theirs["id"].as_str().unwrap().to_owned();
    let prompt = [
        "SH printf hi > data.txt".to_owned(),
        "SH by artifact publish data.txt --media-type application/json --json".to_owned(),
        "SH by artifact list --json".to_owned(),
        "SH by inspect --json".to_owned(),
        "SH by report halfway --json".to_owned(),
        "SH by ask 'which file?' --json".to_owned(),
        "SH by inbox --json".to_owned(),
        "SH test \"$BRANCHYARD_BY\" = \"$(command -v by)\"".to_owned(),
        "SH by spawn x --name grandkid --json".to_owned(),
        "SH by inspect root --json".to_owned(),
        "SH by artifact list --branch root --json".to_owned(),
        format!("SH by artifact get {theirs} --out x.txt --json"),
        "SH by cancel sib --json".to_owned(),
        "SH by discard sib --json".to_owned(),
        "SH by integrate sib --json".to_owned(),
    ]
    .join("\n");
    let leaf = repo.json(&[
        "spawn", &prompt, "--parent", "root", "--name", "leaf", "--wait", "--yes", "--json",
    ]);
    assert_eq!(leaf["envelope"]["max_depth"], 0, "{leaf}");
    let said = reply(&repo, "leaf");
    let (code, published) = sh_json(&said, 1);
    assert_eq!(code, 0, "{said}");
    assert_eq!(published["publisher_branch"], "leaf");
    assert_eq!(published["media_type"], "application/json");
    let (code, listed) = sh_json(&said, 2);
    assert_eq!(code, 0, "{said}");
    let names: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["publisher_branch"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["leaf"], "a sibling's artifact is not listed");
    let (code, me) = sh_json(&said, 3);
    assert_eq!((code, me["name"].as_str()), (0, Some("leaf")), "{said}");
    let (code, reported) = sh_json(&said, 4);
    assert_eq!((code, reported["to"].as_str()), (0, Some("root")), "{said}");
    let (code, asked) = sh_json(&said, 5);
    assert_eq!(code, 0, "{said}");
    assert_eq!(asked["message"]["kind"], "question");
    let (code, inbox) = sh_json(&said, 6);
    assert_eq!(
        (code, inbox["branch"].as_str()),
        (0, Some("leaf")),
        "{said}"
    );
    assert!(said.contains("sh: 0\n"), "{said}");
    let found_by = said.split("sh: ").nth(8).unwrap();
    assert!(
        found_by.starts_with("0\n"),
        "BRANCHYARD_BY is by on PATH: {said}"
    );
    for (n, why) in [
        (8, "leaf may not spawn: its envelope's max_depth is 0"),
        (9, "leaf may not act on root"),
        (10, "acts only as leaf"),
        (11, "may not read"),
        (12, "leaf may not cancel"),
        (13, "leaf may not discard"),
        (14, "leaf may not integrate"),
    ] {
        let (code, refused) = sh_json(&said, n);
        assert_eq!(code, 4, "command {n}: {said}");
        assert_eq!(refused["error"]["kind"], "denied", "command {n}: {refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(why), "command {n}: {message}");
    }
    // The parent got the report and the question, which it answers.
    let messages = repo.json(&["inbox", "--as", "root", "--unread", "--json"]);
    let messages = messages["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "{messages:?}");
    // The same token reaches the MCP server, with the same scope.
    let sent = repo.json(&[
        "send",
        "leaf",
        "MCP list_artifacts {}\nMCP spawn {\"prompt\": \"x\"}",
        "--wait",
        "--yes",
        "--json",
    ]);
    assert_ne!(sent["status"]["state"], "failed", "{sent}");
    let said = reply(&repo, "leaf");
    assert!(said.contains("mcp list_artifacts: ["), "{said}");
    assert!(
        said.contains("mcp spawn error: denied: leaf may not spawn"),
        "{said}"
    );
}

/// The ask/answer protocol with a leaf: it asks and waits, its parent
/// answers from another process, and the wait returns the answer.
#[test]
fn a_leaf_asks_and_waits_for_its_parents_answer() {
    let repo = Repo::new();
    let out = repo.by_agent(&["run", "say hi", "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let mut leaf = repo
        .command(env!("CARGO_BIN_EXE_by"))
        .args(["spawn", "SH by ask 'tabs or spaces?' --wait 60 --json"])
        .args([
            "--parent", "root", "--name", "leaf", "--wait", "--yes", "--json",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let question = wait::until("the leaf's question", || {
        let inbox = repo.json(&["inbox", "--as", "root", "--json"]);
        inbox["messages"]
            .as_array()
            .and_then(|m| m.first())
            .and_then(|m| m["id"].as_u64())
    });
    repo.json(&[
        "answer",
        &question.to_string(),
        "tabs",
        "--as",
        "root",
        "--json",
    ]);
    assert!(leaf.wait().unwrap().success());
    let (code, asked) = sh_json(&reply(&repo, "leaf"), 0);
    assert_eq!(code, 0);
    assert_eq!(asked["answer"]["text"], "tabs", "{asked}");
}

/// Every harness Branchyard starts finds `by`, delegated or not.
#[test]
fn every_harness_gets_by_on_its_path() {
    let repo = Repo::new();
    let out = repo.by_agent(&["run", "ENV BRANCHYARD_BY", "--name", "plain", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let said = reply(&repo, "plain");
    assert!(said.contains("BRANCHYARD_BY=/"), "{said}");
    assert!(said.contains(env!("CARGO_BIN_EXE_by")), "{said}");
}

/// `by discard` sets a settled child aside, inside a harness and out:
/// discarded with the reason, its record kept, never run again. Like any
/// settled child it holds no slot in `max_children`, which counts the live
/// ones and points to `by discard`. `by cancel` on a settled child says to
/// use it, and `by rm` releases the lease it deletes without a warning.
#[test]
fn discard_sets_a_settled_child_aside_and_frees_its_slot() {
    let repo = Repo::new();
    let mut prompt = vec![
        "SH by spawn 'say hi' --name k --wait --json".to_owned(),
        "SH by cancel k --json".to_owned(),
        "SH by discard k --reason 'not needed' --json".to_owned(),
        "SH python3 -c \"import branchyard as b; print('py', b.discard('k').status['state'])\""
            .to_owned(),
    ];
    // k holds no slot: four live children fill the envelope beside it.
    for name in ["a", "b", "c", "d"] {
        prompt.push(format!("SH by spawn AWAIT_STEER --name {name} --json"));
    }
    prompt.push("SH by spawn 'say hi' --name e --json".to_owned());
    for name in ["a", "b", "c", "d"] {
        prompt.push(format!("SH by send {name} --steer 'that is all' --json"));
    }
    let out = repo.by_agent(&[
        "run",
        &prompt.join("\n"),
        "--name",
        "root",
        "--delegate",
        "--yes",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let said = reply(&repo, "root");
    let (code, cancelled) = sh_json(&said, 1);
    assert_eq!(code, 0, "{said}");
    assert_eq!(cancelled["cancelled"], serde_json::json!([]));
    assert!(
        cancelled["note"].as_str().unwrap().contains("by discard k"),
        "{cancelled}"
    );
    let (code, discarded) = sh_json(&said, 2);
    assert_eq!(code, 0, "{said}");
    assert_eq!(
        discarded["status"],
        serde_json::json!({"state": "discarded", "reason": "not needed"})
    );
    assert!(said.contains("py discarded"), "{said}");
    for n in 4..8 {
        assert_eq!(sh_json(&said, n).0, 0, "{said}");
    }
    let (code, full) = sh_json(&said, 8);
    assert_eq!(code, 4, "{said}");
    let message = full["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("4 live children") && message.contains("by discard"),
        "{full}"
    );
    for n in 9..13 {
        assert_eq!(sh_json(&said, n).0, 0, "{said}");
    }
    let cancel = repo.by(&["cancel", "a"]);
    assert!(cancel.status.success(), "{}", stderr(&cancel));
    assert!(
        stdout(&cancel).contains("by discard a"),
        "{}",
        stdout(&cancel)
    );
    let text = repo.by(&["discard", "a", "--reason", "lost the race"]);
    assert!(text.status.success(), "{}", stderr(&text));
    // One line per discard, not the whole inspection.
    assert_eq!(
        stdout(&text),
        "discarded a: lost the race; its record, worktree and cost stay until `by rm a`\n"
    );
    // The discarded child keeps its name until it is removed, and the
    // refusal says how to free it.
    let taken = repo.by(&["spawn", "x", "--parent", "root", "--name", "a", "--yes"]);
    assert!(!taken.status.success());
    assert!(
        stderr(&taken).contains("branch a already exists")
            && stderr(&taken).contains("`by rm a` frees it"),
        "{}",
        stderr(&taken)
    );
    let shown = repo.json(&["show", "a", "--json"]);
    assert_eq!(shown["status"]["state"], "discarded");
    // A discarded child runs no more turns.
    let again = repo.by(&["send", "a", "say more", "--yes", "--json"]);
    assert_eq!(again.status.code(), Some(4));
    let again: Value = serde_json::from_slice(&again.stdout).unwrap();
    assert!(
        again["error"]["message"]
            .as_str()
            .unwrap()
            .contains("runs no more turns"),
        "{again}"
    );
    assert_eq!(
        repo.json(&["show", "a", "--json"])["status"]["state"],
        "discarded"
    );
    repo.json(&[
        "spawn", "say hi", "--parent", "root", "--name", "e", "--wait", "--yes", "--json",
    ]);
    // Removing a settled child is quiet: no lease warning, no escapes.
    let removed = repo.by(&["rm", "b"]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    let err = stderr(&removed);
    assert!(!err.contains("warning") && !err.contains("fenced"), "{err}");
    assert!(
        !err.contains('\x1b') && !stdout(&removed).contains('\x1b'),
        "{err}"
    );
    // One list of children: inspect and children agree once b is removed,
    // and its name is free again.
    let inspected = repo.json(&["inspect", "root", "--json"]);
    let listed: Vec<String> = repo.json(&["children", "root", "--json"])["descendants"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["parent"] == "root")
        .map(|d| d["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(inspected["children"], serde_json::json!(listed));
    assert!(!listed.contains(&"b".to_owned()), "{listed:?}");
    repo.json(&[
        "spawn", "say hi", "--parent", "root", "--name", "b", "--wait", "--yes", "--json",
    ]);
    // The envelope names the harness and profile it allows.
    let shown = stdout(&repo.by(&["inspect", "root"]));
    let root = repo.json(&["show", "root", "--json"]);
    let (harness, profile) = (
        root["harness"].as_str().unwrap(),
        root["profile"].as_str().unwrap(),
    );
    assert!(
        shown.contains(&format!("harnesses: {harness} ({profile}) only (its own)")),
        "{shown}"
    );
}

/// `by run --deny` denies a tool before any permission answer, `--yes`
/// included, and the branch keeps it for later sends.
#[test]
fn run_denies_tools_and_the_branch_keeps_the_denial() {
    let repo = Repo::new();
    let out = repo.by_agent(&[
        "run",
        "PERMISSION WRITE marker.txt=x",
        "--name",
        "kept",
        "--deny",
        "write*",
        "--yes",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        reply(&repo, "kept").contains("denied"),
        "{}",
        reply(&repo, "kept")
    );
    let sent = repo.by_agent(&["send", "kept", "PERMISSION WRITE marker.txt=x", "--yes"]);
    assert!(sent.status.success(), "{}", stderr(&sent));
    assert!(
        reply(&repo, "kept").contains("denied"),
        "{}",
        reply(&repo, "kept")
    );
    assert_eq!(
        repo.json(&["show", "kept", "--json"])["candidate"],
        Value::Null
    );
    // A cost refusal names the flag as well as the limit.
    let root = repo.by_agent(&[
        "run",
        "SH by spawn x --budget-usd 2 --json",
        "--name",
        "root",
        "--delegate",
        "--budget-usd",
        "1",
        "--yes",
    ]);
    assert!(root.status.success(), "{}", stderr(&root));
    let (code, refused) = sh_json(&reply(&repo, "root"), 0);
    assert_eq!(code, 4, "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("max_usd (--budget-usd) 2 exceeds"),
        "{refused}"
    );
}

/// `--mcp NAME=https://URL` reaches the harness's MCP configuration; a
/// header is a secret, so it needs a private home, and names a server.
#[test]
fn mcp_takes_an_http_server_and_its_headers() {
    let repo = Repo::new();
    let record = repo.dir.join("launch.json");
    let agent = fake_agent!().display().to_string();
    let command = format!("{agent} --record-launch {}", record.display());
    let out = repo.by(&[
        "run",
        "say hi",
        "--name",
        "web",
        "--harness",
        "claude-code-stream-json",
        "--command",
        &command,
        "--mcp",
        "search=https://mcp.example.invalid/mcp",
        "--yes",
    ]);
    assert!(record.is_file(), "{}\n{}", stdout(&out), stderr(&out));
    let launched: Value = serde_json::from_str(&fs::read_to_string(&record).unwrap()).unwrap();
    assert_eq!(
        launched["mcp_config"]["servers"],
        serde_json::json!(["search"]),
        "{launched}"
    );
    let header = repo.by(&[
        "run",
        "say hi",
        "--mcp",
        "search=https://mcp.example.invalid/mcp",
        "--mcp-header",
        "search:Authorization=@/nonexistent",
        "--harness",
        "claude-code-stream-json",
        "--command",
        &command,
        "--yes",
    ]);
    assert!(!header.status.success());
    assert!(
        stderr(&header).contains("--isolated"),
        "{}",
        stderr(&header)
    );
    let unknown = repo.by(&[
        "run",
        "say hi",
        "--mcp-header",
        "other:Authorization=VAR",
        "--harness",
        "claude-code-stream-json",
        "--command",
        &command,
    ]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(
        stderr(&unknown).contains("no --mcp other="),
        "{}",
        stderr(&unknown)
    );
}

#[test]
fn compare_try_and_pick_after_a_fan() {
    let repo = Repo::new();
    let out = repo.by_agent(&[
        "fan",
        "WRITE f.txt=x",
        "--harness",
        "gemini-cli,qwen-code",
        "--yes",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let (a, b) = ("write-f-txt-x-gemini-cli", "write-f-txt-x-qwen-code");
    let out = repo.by_agent(&["send", b, "WRITE g.txt=y", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));

    let table = stdout(&repo.by(&["compare", "--fan", "write-f-txt-x"]));
    let lines: Vec<&str> = table.lines().collect();
    assert!(
        lines[0].starts_with("BRANCH") && lines[0].contains("UNIQUE FILES"),
        "{table}"
    );
    assert!(
        lines[1].starts_with(a) && lines[1].contains(" none "),
        "{table}"
    );
    assert!(
        lines[2].starts_with(b) && lines[2].contains("g.txt"),
        "{table}"
    );
    let json = repo.json(&["compare", a, b, "--json"]);
    let attempts = json.as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[1]["turns"], 2);
    assert_eq!(attempts[1]["unique_files"], serde_json::json!(["g.txt"]));
    assert_eq!(attempts[0]["unique_files"], serde_json::json!([]));
    let diff = stdout(&repo.by(&["compare", "--diff", a, b]));
    assert!(diff.contains("+++ b/g.txt"), "{diff}");

    // Try one, swap to the other, and restore.
    let tried = repo.by(&["try", a]);
    assert!(tried.status.success(), "{}", stderr(&tried));
    assert!(
        stdout(&tried).contains("trying write-f-txt-x-gemini-cli"),
        "{}",
        stdout(&tried)
    );
    assert_eq!(fs::read_to_string(repo.root.join("f.txt")).unwrap(), "x\n");
    let swapped = repo.by(&["try", b]);
    assert!(stdout(&swapped).contains(&format!("turned off the try of {a}")));
    assert!(repo.root.join("g.txt").exists());
    let status = repo.json(&["try", "--status", "--json"]);
    assert_eq!(status["branch"], b);
    let off = repo.by(&["try", "--off"]);
    assert!(off.status.success(), "{}", stderr(&off));
    assert!(!repo.root.join("f.txt").exists() && !repo.root.join("g.txt").exists());
    assert_eq!(
        repo.git(&["status", "--porcelain", "--untracked-files=all"]),
        ""
    );
    fs::write(repo.root.join("dirty.txt"), "mine\n").unwrap();
    let dirty = repo.by(&["try", a]);
    assert!(
        stderr(&dirty).contains("uncommitted changes"),
        "{}",
        stderr(&dirty)
    );
    fs::remove_file(repo.root.join("dirty.txt")).unwrap();

    let picked = repo.by(&[
        "compare",
        "--fan",
        "write-f-txt-x",
        "--pick",
        b,
        "--discard-others",
        "--yes",
    ]);
    assert!(picked.status.success(), "{}", stderr(&picked));
    let text = stdout(&picked);
    assert!(text.contains(&format!("merged {b} into main")), "{text}");
    assert!(text.contains(&format!("removed {a}")), "{text}");
    assert_eq!(fs::read_to_string(repo.root.join("g.txt")).unwrap(), "y\n");
    let left = repo.json(&["ls", "--json"]);
    assert_eq!(left.as_array().unwrap().len(), 1);
    assert_eq!(left[0]["name"], b);
}

/// Just enough of a terminal to read ratatui's output: absolute cursor
/// moves, clears, carriage returns and newlines; colours and modes are
/// ignored, and every character is one cell wide. Bytes that end in the
/// middle of a character or an escape wait for the next read.
struct Screen {
    cells: Vec<Vec<char>>,
    row: usize,
    col: usize,
    pending: Vec<u8>,
    seen: Vec<String>,
}

impl Screen {
    fn new(rows: usize, cols: usize) -> Screen {
        Screen {
            cells: vec![vec![' '; cols]; rows],
            row: 0,
            col: 0,
            pending: Vec::new(),
            seen: Vec::new(),
        }
    }

    /// Takes the bytes read; returns the rows shown since the last call,
    /// each as it was when the cursor left it, then every row as it is.
    fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(bytes);
        let valid = match std::str::from_utf8(&self.pending) {
            Ok(_) => self.pending.len(),
            Err(e) => e.valid_up_to(),
        };
        let text = String::from_utf8(self.pending[..valid].to_vec()).unwrap();
        let used = self.apply(&text);
        self.pending.drain(..used);
        let mut rows = std::mem::take(&mut self.seen);
        rows.extend(self.cells.iter().map(|row| row.iter().collect::<String>()));
        rows
    }

    /// Applies what it can; returns how many bytes it used, stopping
    /// before an escape sequence that is not complete yet.
    fn apply(&mut self, text: &str) -> usize {
        let mut chars = text.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            match c {
                '\x1b' => match chars.next() {
                    None => return at,
                    Some((_, '[')) => {
                        let mut params = String::new();
                        let mut last = None;
                        for (_, c) in chars.by_ref() {
                            if ('@'..='~').contains(&c) {
                                last = Some(c);
                                break;
                            }
                            params.push(c);
                        }
                        if last.is_none() {
                            return at;
                        }
                        self.csi(&params, last);
                    }
                    Some((_, ']')) => {
                        let mut ended = false;
                        while let Some((_, c)) = chars.next() {
                            if c == '\x07'
                                || (c == '\x1b' && chars.next_if(|&(_, c)| c == '\\').is_some())
                            {
                                ended = true;
                                break;
                            }
                        }
                        if !ended {
                            return at;
                        }
                    }
                    Some(_) => {}
                },
                '\r' => {
                    self.leave();
                    self.col = 0;
                }
                '\n' => {
                    self.leave();
                    self.row += 1;
                }
                c if c.is_control() => {}
                c => {
                    if let Some(cell) = self
                        .cells
                        .get_mut(self.row)
                        .and_then(|r| r.get_mut(self.col))
                    {
                        *cell = c;
                    }
                    self.col += 1;
                }
            }
        }
        text.len()
    }

    /// Records the row the cursor is leaving.
    fn leave(&mut self) {
        if let Some(row) = self.cells.get(self.row) {
            self.seen.push(row.iter().collect());
        }
    }

    fn csi(&mut self, params: &str, last: Option<char>) {
        let numbers: Vec<usize> = params
            .split(';')
            .map(|n| n.trim_start_matches('?').parse().unwrap_or(0))
            .collect();
        match last {
            Some('H' | 'f') => {
                self.leave();
                self.row = numbers.first().copied().unwrap_or(1).max(1) - 1;
                self.col = numbers.get(1).copied().unwrap_or(1).max(1) - 1;
            }
            Some('J') if numbers.first() == Some(&2) || params.is_empty() => {
                self.leave();
                for row in &mut self.cells {
                    row.fill(' ');
                }
            }
            Some('K') => {
                if let Some(row) = self.cells.get_mut(self.row) {
                    for cell in row.iter_mut().skip(self.col) {
                        *cell = ' ';
                    }
                }
            }
            // Leaving the alternate screen shows the primary one again.
            Some('l') if params == "?1049" => {
                self.leave();
                for row in &mut self.cells {
                    self.seen.push(row.iter().collect());
                    row.fill(' ');
                }
            }
            _ => {}
        }
    }
}

/// [`sh_json`] for a reply whose JSON may itself hold `sh: `, such as a
/// child's last message: only a line that starts with it counts.
fn sh_line_json(reply: &str, n: usize) -> (i32, Value) {
    let start = reply
        .match_indices("sh: ")
        .map(|(at, _)| at)
        .filter(|at| *at == 0 || reply[..*at].ends_with('\n'))
        .nth(n)
        .unwrap_or_else(|| panic!("no command {n} in {reply}"));
    let (status, rest) = reply[start + 4..].split_once('\n').unwrap();
    let mut values = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
    (status.parse().unwrap(), values.next().unwrap().unwrap())
}

/// A child's prompt that runs until `go` exists, then writes `file`: a
/// child still running when its parent's turn ends, until released. It
/// also ends once `go`'s directory is gone, so a test that ends without
/// releasing it leaves nothing waiting.
fn held_child(go: &Path, file: &str) -> String {
    format!(
        "SH until [ -f {} ] || [ ! -d {} ]; do sleep 0.05; done; echo k > {file}",
        go.display(),
        go.parent().unwrap().display()
    )
}

/// `by run` in the background; on drop, releases what `go` holds and stops
/// it, so a failing test leaves nothing running.
struct Background {
    child: Option<std::process::Child>,
    go: std::path::PathBuf,
}

impl Drop for Background {
    fn drop(&mut self) {
        branchyard_support::best_effort("open the test gate", fs::write(&self.go, ""));
        if let Some(mut child) = self.child.take() {
            branchyard_support::best_effort("kill the test child", child.kill());
            branchyard_support::best_effort("reap the test child", child.wait());
        }
    }
}

/// The battery's depth2 and pysdk scenarios (M1), end to end through `by
/// run`: Claude Code moved its wait into a background task and ended its
/// turn ("I'll get a notification when they finish"). Branchyard closed the
/// session, the parent ended `no changes`, and its child was never
/// integrated. Now the parent waits on its child, `by run` keeps waiting,
/// and the parent's next turn starts when the child settles: here it
/// integrates the child.
#[test]
fn by_run_wakes_a_parent_whose_turn_ended_while_its_child_ran() {
    let mut repo = Repo::new();
    let go = repo.dir.join("go");
    let wake = repo.dir.join("wake.txt");
    fs::write(&wake, "SH by integrate kid --json\n").unwrap();
    repo.0.set_env("FAKE_ACP_WAKE", wake.to_str().unwrap());
    let agent = fake_agent!().display().to_string();
    let prompt = format!(
        "SH by spawn '{}' --name kid --json",
        held_child(&go, "kid.txt")
    );
    let mut running = Background {
        child: Some(
            repo.command(env!("CARGO_BIN_EXE_by"))
                .args(["run", &prompt, "--name", "root", "--delegate", "--yes"])
                .args(["--harness", "gemini-cli", "--command", &agent])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        ),
        go: go.clone(),
    };
    let state = wait::until("root's first turn to end", || {
        let out = repo.by(&["show", "root", "--json"]);
        let shown: Value = serde_json::from_slice(&out.stdout).ok()?;
        let state = shown["status"]["state"].as_str()?.to_owned();
        (state != "running").then_some(state)
    });
    assert_eq!(state, "waiting_on_children", "the parent's turn ended");
    assert_eq!(
        repo.json(&["show", "kid", "--json"])["status"]["state"],
        "running"
    );
    fs::write(&go, "").unwrap();
    let out = running.child.take().unwrap().wait_with_output().unwrap();
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let root = repo.json(&["show", "root", "--json"]);
    assert_eq!(root["turns"], 2, "{root}");
    assert_eq!(root["status"]["state"], "ready", "{root}");
    let kid = repo.json(&["show", "kid", "--json"]);
    assert_eq!(kid["status"]["state"], "merged", "{kid}");
    assert_eq!(kid["status"]["target"], "by/root");
    // The wake's prompt said what kid did; the woken turn integrated it.
    let log = stdout(&repo.by(&["log", "root"]));
    assert!(log.contains("<branchyard-wake>"), "{log}");
    let said = reply(&repo, "root");
    assert!(said.contains(r#""target": "by/root""#), "{said}");
    assert_eq!(repo.git(&["show", "by/root:kid.txt"]), "k\n");
}

/// A parked parent that may not be woken (its `--max-turns` is spent)
/// settles as its turn ended when its children do, and a sibling waiting
/// for it starts then, while a cousin still runs (so `by run`'s own sweep
/// for waiting branches, which runs once nothing does, cannot be what
/// started it): the settle goes through the one path every settle takes.
#[test]
fn a_parked_branch_settled_without_a_wake_starts_its_dependents() {
    let repo = Repo::new();
    let go = repo.dir.join("go");
    let hold = repo.dir.join("hold");
    let grandchild = repo.dir.join("gk.prompt");
    fs::write(&grandchild, held_child(&go, "gk.txt")).unwrap();
    let lead = repo.dir.join("lead.prompt");
    fs::write(
        &lead,
        format!(
            "SH by spawn \"$(cat {})\" --name gk --json",
            grandchild.display()
        ),
    )
    .unwrap();
    let prompt = [
        format!(
            "SH by spawn \"$(cat {})\" --name lead --max-turns 1 --json",
            lead.display()
        ),
        "SH by spawn 'WRITE s.txt=s' --name sib --depends-on lead --json".to_owned(),
        format!(
            "SH by spawn '{}' --name other --json",
            held_child(&hold, "other.txt")
        ),
        "SH until by inspect lead --json | grep -q waiting_on_children; do sleep 0.05; done"
            .to_owned(),
        format!("SH touch {}", go.display()),
    ]
    .join("\n");
    let agent = fake_agent!().display().to_string();
    let mut running = Background {
        child: Some(
            repo.command(env!("CARGO_BIN_EXE_by"))
                .args(["run", &prompt, "--name", "root", "--delegate=2", "--yes"])
                .args(["--harness", "gemini-cli", "--command", &agent])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        ),
        go: go.clone(),
    };
    // Releases `other` however the test ends, before `running` is stopped
    // (locals drop in reverse order).
    let _other = Background {
        child: None,
        go: hold.clone(),
    };
    wait::until("sib to start once lead settles", || {
        let out = repo.by(&["show", "sib", "--json"]);
        let shown: Value = serde_json::from_slice(&out.stdout).ok()?;
        let state = shown["status"]["state"].as_str()?.to_owned();
        (state == "ready").then_some(())
    });
    assert_eq!(
        repo.json(&["show", "other", "--json"])["status"]["state"],
        "running"
    );
    let lead = repo.json(&["show", "lead", "--json"]);
    assert_eq!(lead["turns"], 1, "{lead}");
    assert_eq!(lead["status"]["state"], "no_changes", "{lead}");
    let log = stdout(&repo.by(&["log", "lead"]));
    assert!(
        log.contains("max_turns is spent; it was not woken"),
        "{log}"
    );
    // Release `other` and let `by run` finish it, rather than kill `by run`
    // under a running harness. Bounded, so a regression fails rather than
    // hangs (`running` stops it on the way out).
    fs::write(&hold, "").unwrap();
    let status = wait::until("by run to finish", || {
        running.child.as_mut().unwrap().try_wait().unwrap()
    });
    assert!(status.success(), "{status}");
    assert_eq!(
        repo.json(&["show", "other", "--json"])["status"]["state"],
        "ready"
    );
}

/// A merged branch sent a turn that delegates and changes nothing parks
/// while its child runs, as any delegating turn does: it was left
/// `merged`, so `by wait` on it returned at once and it was never woken.
/// Once the child settles it is woken and, its wake changing nothing,
/// merged again.
#[test]
fn a_merged_branch_whose_turn_delegates_waits_on_its_children() {
    let repo = Repo::new();
    let go = repo.dir.join("go");
    let out = repo.by_agent(&[
        "run",
        "WRITE r.txt=r",
        "--name",
        "root",
        "--delegate",
        "--yes",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    repo.ok(&["merge", "root"]);
    let merged = repo.json(&["show", "root", "--json"])["status"].clone();
    assert_eq!(merged["state"], "merged", "{merged}");
    let prompt = format!(
        "SH by spawn '{}' --name kid --json",
        held_child(&go, "kid.txt")
    );
    let agent = fake_agent!().display().to_string();
    let mut running = Background {
        child: Some(
            repo.command(env!("CARGO_BIN_EXE_by"))
                .args(["send", "root", &prompt, "--command", &agent])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        ),
        go: go.clone(),
    };
    wait::until("root to spawn kid", || {
        repo.by(&["show", "kid", "--json"]).status.success()
    });
    let state = wait::until("root's delegating turn to end", || {
        let out = repo.by(&["show", "root", "--json"]);
        let shown: Value = serde_json::from_slice(&out.stdout).ok()?;
        let state = shown["status"]["state"].as_str()?.to_owned();
        (state != "running").then_some(state)
    });
    assert_eq!(state, "waiting_on_children");
    let waited = repo.by(&["wait", "root", "--timeout", "0.3", "--json"]);
    assert!(!waited.status.success(), "{}", stdout(&waited));
    assert!(
        stdout(&waited).contains(r#""timed_out": true"#),
        "{}",
        stdout(&waited)
    );
    fs::write(&go, "").unwrap();
    let status = wait::until("by send to finish", || {
        running.child.as_mut().unwrap().try_wait().unwrap()
    });
    assert!(status.success(), "{status}");
    let root = repo.json(&["show", "root", "--json"]);
    assert_eq!(root["turns"], 3, "woken once: {root}");
    assert_eq!(root["status"], merged, "{root}");
    let log = stdout(&repo.by(&["log", "root"]));
    assert!(log.contains("<branchyard-wake>"), "{log}");
}

/// `by wait` blocks until children settle, inside a harness and outside
/// one; with --timeout it gives up and says so (M1). The delegate skill
/// told agents to use `by inspect --wait`, which never existed.
#[test]
fn by_wait_blocks_until_children_settle() {
    let repo = Repo::new();
    let go = repo.dir.join("go");
    let prompt = [
        format!(
            "SH by spawn '{}' --name kid --json",
            held_child(&go, "kid.txt")
        ),
        "SH by wait --timeout 0.2 --json".to_owned(),
        format!("SH touch {}", go.display()),
        "SH by wait --json".to_owned(),
        "SH by wait kid --any --json".to_owned(),
    ]
    .join("\n");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    let (code, timed_out) = sh_line_json(&said, 1);
    assert_eq!(code, 1, "{said}");
    assert_eq!(timed_out["timed_out"], true);
    assert_eq!(timed_out["pending"], serde_json::json!(["kid"]));
    let (code, waited) = sh_line_json(&said, 3);
    assert_eq!(code, 0, "{said}");
    assert_eq!(waited["pending"], serde_json::json!([]));
    assert_eq!(waited["settled"][0]["name"], "kid");
    assert_eq!(waited["settled"][0]["status"]["state"], "ready");
    let (code, any) = sh_line_json(&said, 4);
    assert_eq!((code, any["settled"][0]["name"].as_str()), (0, Some("kid")));
    // Outside a harness, with the branches named.
    let outside = repo.json(&["wait", "kid", "--json"]);
    assert_eq!(outside["settled"][0]["status"]["state"], "ready");
    let unnamed = repo.by(&["wait"]);
    assert!(!unnamed.status.success());
    assert!(
        stderr(&unnamed).contains("needs the branches"),
        "{}",
        stderr(&unnamed)
    );
    let help = stdout(&repo.by(&["wait", "--help"]));
    assert!(
        help.contains("--any") && help.contains("--timeout"),
        "{help}"
    );
}

/// The dogfood's F3: an outer `timeout` that stopped `by wait` left it
/// printing nothing, though a branch had settled long before. Each branch
/// is printed as it settles (as text on stdout; with --json, as a line on
/// stderr, stdout keeping the one result), so what settled survives a wait
/// stopped from outside.
#[test]
fn by_wait_prints_each_branch_as_it_settles() {
    let repo = Repo::new();
    let go = repo.dir.join("go");
    let prompt = [
        "SH by spawn 'WRITE a.txt=a' --name a --json".to_owned(),
        format!("SH by spawn '{}' --name b --json", held_child(&go, "b.txt")),
    ]
    .join("\n");
    let agent = fake_agent!().display().to_string();
    let mut running = Background {
        child: Some(
            repo.command(env!("CARGO_BIN_EXE_by"))
                .args(["run", &prompt, "--name", "root", "--delegate", "--yes"])
                .args(["--harness", "gemini-cli", "--command", &agent])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        ),
        go: go.clone(),
    };
    wait::until("a to settle while b runs", || {
        let out = repo.by(&["show", "a", "--json"]);
        let shown: Value = serde_json::from_slice(&out.stdout).ok()?;
        (shown["status"]["state"] == "ready").then_some(())
    });
    for json in [true, false] {
        let out = repo.dir.join("wait.out");
        let err = repo.dir.join("wait.err");
        let mut args = vec!["wait", "a", "b"];
        if json {
            args.push("--json");
        }
        let mut waiting = repo
            .command(env!("CARGO_BIN_EXE_by"))
            .args(&args)
            .stdout(fs::File::create(&out).unwrap())
            .stderr(fs::File::create(&err).unwrap())
            .spawn()
            .unwrap();
        let shown = wait::until("by wait to print a", || {
            let shown = fs::read_to_string(if json { &err } else { &out }).ok()?;
            shown.contains("\n").then_some(shown)
        });
        // Stopped from outside, as an outer `timeout` would.
        waiting.kill().unwrap();
        waiting.wait().unwrap();
        match json {
            true => {
                let line: Value = serde_json::from_str(shown.lines().next().unwrap()).unwrap();
                assert_eq!(line["event"], "settled", "{shown}");
                assert_eq!(line["name"], "a", "{shown}");
                assert_eq!(line["status"]["state"], "ready", "{shown}");
                // Only what settled: the inspection is in the result on stdout.
                assert!(line.get("inspection").is_none(), "{shown}");
                assert!(!shown.contains("a.txt"), "{shown}");
                assert_eq!(fs::read_to_string(&out).unwrap(), "", "no result yet");
            }
            false => {
                assert!(
                    shown.contains("branch") && shown.contains(" a\n"),
                    "{shown}"
                );
                assert!(
                    !shown.contains("b.txt") && !shown.contains(" b\n"),
                    "{shown}"
                );
            }
        }
    }
    let help = stdout(&repo.by(&["wait", "--help"]));
    assert!(
        help.contains("Keep it under any limit of your own"),
        "{help}"
    );
    fs::write(&go, "").unwrap();
    // The final result is as it was: every branch, once.
    let waited = repo.json(&["wait", "a", "b", "--json"]);
    let names: Vec<&str> = waited["settled"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a", "b"], "{waited}");
    assert_eq!(waited["pending"], serde_json::json!([]));
    let status = wait::until("by run to finish", || {
        running.child.as_mut().unwrap().try_wait().unwrap()
    });
    assert!(status.success(), "{status}");
}

/// The battery's wait-since scenario: after `by send kid ...`, `by wait
/// kid` returned at once with the previous turn's `ready` and last
/// message. A wait waits for the turn the send started.
#[test]
fn by_wait_after_a_send_waits_for_the_sent_turn() {
    let repo = Repo::new();
    let go = repo.dir.join("go");
    let prompt = [
        "SH by spawn 'SH echo first' --name kid --wait --json".to_owned(),
        format!("SH by send kid '{}' --json", held_child(&go, "kid.txt")),
        "SH by wait kid --timeout 0.3 --json".to_owned(),
        format!("SH touch {}", go.display()),
        "SH by wait kid --json".to_owned(),
    ]
    .join("\n");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    let (code, sent) = sh_line_json(&said, 1);
    assert_eq!(code, 0, "{said}");
    assert_eq!(sent["name"], "kid", "{said}");
    assert_eq!(sent["status"]["state"], "running", "{said}");
    let (code, early) = sh_line_json(&said, 2);
    assert_eq!(code, 1, "{said}");
    assert_eq!(early["timed_out"], true, "{said}");
    assert_eq!(early["pending"], serde_json::json!(["kid"]), "{said}");
    let (code, waited) = sh_line_json(&said, 4);
    assert_eq!(code, 0, "{said}");
    assert_eq!(waited["settled"][0]["status"]["state"], "ready", "{said}");
    assert_eq!(waited["settled"][0]["turns"], 2, "{said}");
}

/// The battery's calc4, conflict3, envelope, graph and recovery scenarios
/// (M2): a check the children inherit runs the whole suite, which no child
/// passes alone, so each `by integrate` was refused; agents merged
/// siblings into each other, wrote per-test checks, or ran `git merge`
/// themselves around the gate. `by integrate a b` merges them together and
/// checks the result once.
#[test]
fn by_integrate_merges_siblings_together_and_checks_once() {
    let repo = Repo::new();
    let prompt = [
        "SH by spawn 'WRITE a.part=a' --name a --wait --json",
        "SH by spawn 'WRITE b.part=b' --name b --wait --json",
        "SH by integrate a --json",
        "SH by integrate a b --json",
        "SH by integrate b --json",
        "SH by spawn 'WRITE c.part=c' --name c",
    ]
    .join("\n");
    let out = repo.by_agent(&[
        "run",
        &prompt,
        "--name",
        "root",
        "--delegate",
        "--yes",
        "--check",
        "sh -c 'test -f a.part && test -f b.part'",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    let (code, alone) = sh_json(&said, 2);
    assert_eq!(
        (code, alone["error"]["kind"].as_str()),
        (1, Some("check_failed"))
    );
    let (code, together) = sh_json(&said, 3);
    assert_eq!(code, 0, "{said}");
    assert_eq!(together["target"], "by/root");
    let names: Vec<&str> = together["branches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["branch"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a", "b"]);
    // One move of the parent: two merges on its line, then nothing else.
    let head = together["commit"].as_str().unwrap();
    assert_eq!(
        repo.git(&["rev-parse", &format!("{head}^1^1")]).trim(),
        together["previous"].as_str().unwrap()
    );
    let (code, again) = sh_json(&said, 4);
    assert_eq!(
        (code, again["already"].as_bool()),
        (0, Some(true)),
        "{said}"
    );
    for name in ["a", "b"] {
        assert_eq!(
            repo.json(&["show", name, "--json"])["status"]["state"],
            "merged"
        );
    }
    // The spawn says which check the child inherits.
    assert!(
        said.contains(
            "its check, inherited from its parent: sh -c test -f a.part && test -f b.part"
        ),
        "{said}"
    );
    let help = stdout(&repo.by(&["spawn", "--help"]));
    assert!(help.contains("defaults to its parent's"), "{help}");
    assert!(help.contains("by integrate a b"), "{help}");
}

/// Every gate failure of a dogfood round was a rule the child never saw
/// until integration. `by check` runs the check it inherited on its work
/// as it is, merged into its parent's branch, before it finishes.
#[test]
fn by_check_runs_a_childs_check_on_its_current_work() {
    let repo = Repo::new();
    let prompt = [
        "SH by spawn 'SH by check --json; echo x > kid.part; by check --json' --name kid --wait --json",
        "SH by check kid --json",
    ]
    .join("\n");
    let out = repo.by_agent(&[
        "run",
        &prompt,
        "--name",
        "root",
        "--delegate",
        "--yes",
        "--check",
        "sh -c 'test -f kid.part && echo kid-part-found'",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    // The child, a leaf, checked itself: first without the file, then with
    // it, uncommitted.
    let kid = reply(&repo, "kid");
    let jsons: Vec<Value> = serde_json::Deserializer::from_str(kid.split_once('\n').unwrap().1)
        .into_iter::<Value>()
        .map(Result::unwrap)
        .collect();
    assert_eq!(jsons.len(), 2, "{kid}");
    assert_eq!(jsons[0]["outcome"], "failed", "{kid}");
    assert_eq!(jsons[0]["inherited_from"], "root");
    assert_eq!(jsons[0]["target"], "by/root");
    assert_eq!(jsons[1]["outcome"], "passed", "{kid}");
    assert!(jsons[1]["output_tail"]
        .as_str()
        .unwrap()
        .contains("kid-part-found"));
    // Its parent checks it too; nothing was integrated.
    // The last command's output: the spawn's quotes the child's own.
    let said = reply(&repo, "root");
    let last = said.rsplit("sh: ").next().unwrap();
    let (code, checked) = last.split_once('\n').unwrap();
    let checked: Value = serde_json::from_str(checked).unwrap();
    assert_eq!(
        (code, &checked["outcome"]),
        ("0", &serde_json::json!("passed")),
        "{said}"
    );
    assert_eq!(
        repo.json(&["show", "kid", "--json"])["status"]["state"],
        "ready"
    );

    // A person checks any branch; one whose check fails exits 1, with
    // the report.
    let out = repo.by(&["check", "root", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["outcome"], "failed");
    assert!(report.get("target").is_none(), "{report}");
    let text = stdout(&repo.ok(&["check", "kid"]));
    assert!(text.contains("passed"), "{text}");
    assert!(text.contains("inherited from root"), "{text}");
    let out = repo.by(&["check"]);
    assert!(stderr(&out).contains("check needs a branch outside a harness"));
}

/// `by check` merged into the parent's committed head while integrating
/// first snapshots the parent's uncommitted work: a parent whose edit
/// broke the check saw its child pass `by check` and fail integration.
/// Both now see the parent's work as it is.
#[test]
fn by_check_merges_into_the_parents_uncommitted_work_as_integrate_does() {
    let repo = Repo::new();
    let prompt = [
        "SH by spawn 'WRITE kid.txt=k' --name kid --wait --json",
        "SH by check kid --json",
        "SH echo x > broken",
        "SH by check kid --json",
        "SH by integrate kid --json",
    ]
    .join("\n");
    let out = repo.by_agent(&[
        "run",
        &prompt,
        "--name",
        "root",
        "--delegate",
        "--yes",
        "--check",
        "test ! -f broken",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    let (code, before) = sh_json(&said, 1);
    assert_eq!(
        (code, &before["outcome"]),
        (0, &serde_json::json!("passed")),
        "{said}"
    );
    let (code, after) = sh_json(&said, 3);
    assert_eq!(
        (code, &after["outcome"]),
        (1, &serde_json::json!("failed")),
        "{said}"
    );
    assert_eq!(after["target"], "by/root", "{said}");
    let (code, integrated) = sh_json(&said, 4);
    assert_eq!(
        (code, &integrated["error"]["kind"]),
        (1, &serde_json::json!("check_failed")),
        "{said}"
    );
}

/// A harness's tool timeout killed `by check` long before a whole-suite
/// check ended, and the check ran on in the engine for nobody. The broker
/// notices its caller is gone and kills the check's process group.
#[test]
fn a_by_check_whose_caller_is_killed_stops_its_check() {
    let repo = Repo::new();
    let pid = repo.dir.join("check.pid");
    let child_pid = repo.dir.join("check-child.pid");
    let blocked = repo.dir.join("check.block");
    let made = repo.command("mkfifo").arg(&blocked).output().unwrap();
    assert!(made.status.success(), "{}", stderr(&made));
    // Kill the caller only after the check records both PIDs, so this
    // exercises cancellation of a running check rather than its admission.
    let prompt = format!(
        "SH by check & c=$!; n=0; until [ -s '{0}' ] || [ $n -ge 600 ]; do sleep 0.05; \
         n=$((n+1)); done; kill $c; wait $c; echo caller=$?",
        pid.display()
    );
    // No writer opens this FIFO, so neither process can finish naturally
    // before cancellation. Record both PIDs before publishing readiness.
    let check = format!(
        "sh -c 'cat < {} & echo $! > {}; echo $$ > {}; wait'",
        blocked.display(),
        child_pid.display(),
        pid.display()
    );
    let out = repo.by_agent(&[
        "run",
        &prompt,
        "--name",
        "root",
        "--delegate",
        "--yes",
        "--check",
        &check,
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    assert!(said.contains("caller=143\n"), "{said}");
    // A separate /proc directory check and negated grep can call an exited
    // process alive when its stat file disappears between the two probes.
    for path in [&pid, &child_pid] {
        let pid: u32 = fs::read_to_string(path).unwrap().trim().parse().unwrap();
        wait::gone(pid);
    }
}

/// The battery's conflict3, envelope, depth2 and recovery scenarios (M3):
/// a child whose work its parent already contains (brought in by a sibling
/// that merged it, or by a `git merge` the parent ran) stayed `ready`
/// forever, and integrating it was an error. Status is now reconciled with
/// git: it is recorded as merged through the merge that brought it in.
#[test]
fn a_child_its_parent_already_contains_is_recorded_merged() {
    let repo = Repo::new();
    let prompt = [
        "SH by spawn 'WRITE bounds.txt=b' --name bounds --wait --json",
        "SH by spawn 'WRITE words.txt=w' --name words --base by/bounds --wait --json",
        "SH by integrate words --json",
        "SH by children --json",
        "SH by integrate bounds --json",
        "SH by spawn 'WRITE ids.txt=i' --name ids --wait --json",
        "SH git merge --no-edit -q by/ids",
    ]
    .join("\n");
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    let (code, merged) = sh_json(&said, 2);
    assert_eq!(code, 0, "{said}");
    let (_, children) = sh_json(&said, 3);
    let bounds = children["descendants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "bounds")
        .unwrap()
        .clone();
    assert_eq!(bounds["status"]["state"], "merged", "{children}");
    assert_eq!(bounds["status"]["commit"], merged["commit"]);
    let (code, again) = sh_json(&said, 4);
    assert_eq!(code, 0, "{said}");
    assert_eq!(again["already"], true);
    assert!(again["via"].as_str().unwrap().contains("Merge"), "{again}");
    // A merge the parent's harness ran itself is recorded when its turn
    // ends.
    let ids = repo.json(&["show", "ids", "--json"]);
    assert_eq!(ids["status"]["state"], "merged", "{ids}");
    assert_eq!(ids["status"]["target"], "by/root");
}

/// The Python module's `wait_any`, `wait_all` and `integrate(*names)` (M1,
/// M2): the battery's pysdk scenario waited in a background loop instead.
#[test]
fn the_python_module_waits_for_children_and_integrates_them_together() {
    let repo = Repo::new();
    let go = repo.dir.join("go");
    let script = format!(
        "import branchyard as b\n\
         b.spawn('WRITE a.part=a', name='a')\n\
         b.spawn('{held}', name='held')\n\
         first = b.wait_any('a', 'held')\n\
         print('first', [i.name for i in first.settled], first.pending)\n\
         try:\n    b.wait_all('held', timeout=0.2)\nexcept b.RunningError as e:\n    print('timed out', e.kind)\n\
         open('{go}', 'w').close()\n\
         done = b.wait_all()\n\
         print('all', sorted(i.name for i in done.settled), done.pending)\n\
         merged = b.integrate('a', 'held')\n\
         print('merged', merged.target, [m.branch for m in merged.branches])\n\
         again = b.integrate('a')\n\
         print('again', again.already)\n",
        held = held_child(&go, "held.part"),
        go = go.display(),
    );
    let file = repo.dir.join("orchestrate.py");
    fs::write(&file, script).unwrap();
    let prompt = format!("SH python3 {}", file.display());
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    for expected in [
        "first ['a'] ['held']",
        "timed out running",
        "merged by/root ['a', 'held']",
        "again True",
    ] {
        assert!(said.contains(expected), "{expected:?} missing from\n{said}");
    }
    // `wait_all()` waits for the children still running, and lists every
    // child when none is: `held` may see the go file and settle before the
    // wait reads the statuses, so either answer is right; nothing is pending.
    assert!(
        said.contains("all ['held'] []") || said.contains("all ['a', 'held'] []"),
        "wait_all() answer missing from\n{said}"
    );
}

/// The battery's wait-since scenario through the Python module: `wait`
/// after `send` waits for the sent turn, not the settled one before it.
#[test]
fn the_python_module_waits_for_the_turn_it_sent() {
    let repo = Repo::new();
    let go = repo.dir.join("go");
    let script = format!(
        "import branchyard as b\n\
         b.spawn('WRITE a.part=a', name='kid')\n\
         print('first', b.wait('kid').turns)\n\
         b.send('kid', '{held}')\n\
         try:\n    b.wait('kid', timeout=0.3)\nexcept b.RunningError as e:\n    print('timed out', e.kind)\n\
         open('{go}', 'w').close()\n\
         print('second', b.wait('kid').turns)\n",
        held = held_child(&go, "kid.part"),
        go = go.display(),
    );
    let file = repo.dir.join("send_wait.py");
    fs::write(&file, script).unwrap();
    let prompt = format!("SH python3 {}", file.display());
    let out = repo.by_agent(&["run", &prompt, "--name", "root", "--delegate", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "root");
    for expected in ["first 1", "timed out running", "second 2"] {
        assert!(said.contains(expected), "{expected:?} missing from\n{said}");
    }
}

/// `by spawn --model` gives the child its model: Claude Code's stream-json
/// driver launches it with `--model`, and `by inspect` and `by ls --json`
/// show it. A harness whose driver cannot choose a model refuses it.
#[test]
fn spawn_gives_a_child_its_model() {
    let repo = Repo::new();
    let record = repo.dir.join("launch.json");
    let agent = fake_agent!().display().to_string();
    let command = format!("{agent} --record-launch {}", record.display());
    let root = repo.by(&[
        "run",
        "say hi",
        "--name",
        "root",
        "--harness",
        "claude-code-stream-json",
        "--command",
        &command,
        "--delegate=2",
        "--yes",
    ]);
    assert!(record.is_file(), "{}\n{}", stdout(&root), stderr(&root));
    let launched = || -> Vec<String> {
        let launched: Value = serde_json::from_str(&fs::read_to_string(&record).unwrap()).unwrap();
        serde_json::from_value(launched["cmdline"].clone()).unwrap()
    };
    assert!(!launched().contains(&"--model".to_owned()));
    fs::remove_file(&record).unwrap();
    let spawned = repo.by(&[
        "spawn", "go", "--parent", "root", "--name", "kid", "--model", "haiku", "--yes", "--json",
    ]);
    assert!(
        record.is_file(),
        "{}\n{}",
        stdout(&spawned),
        stderr(&spawned)
    );
    let cmdline = launched();
    let at = cmdline
        .iter()
        .position(|a| a == "--model")
        .expect("--model");
    assert_eq!(cmdline[at + 1], "haiku", "{cmdline:?}");
    assert_eq!(repo.json(&["inspect", "kid", "--json"])["model"], "haiku");
    let text = stdout(&repo.by(&["inspect", "kid"]));
    assert!(
        text.lines()
            .any(|l| l.starts_with("model") && l.ends_with("haiku")),
        "{text}"
    );
    let listed = repo.json(&["ls", "--json"]);
    let kid = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "kid")
        .unwrap();
    assert_eq!(kid["model"], "haiku", "{listed}");
    let root = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "root")
        .unwrap();
    assert!(root.get("model").is_none(), "{listed}");

    // Gemini CLI's ACP profile takes one only in its settings.json, so not
    // without a home of its own.
    let out = repo.by_agent(&["run", "say hi", "--name", "acp", "--delegate=2", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let refused = repo.by(&[
        "spawn", "go", "--parent", "acp", "--model", "haiku", "--yes", "--json",
    ]);
    assert_eq!(refused.status.code(), Some(4));
    let refused: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(refused["error"]["kind"], "unsupported", "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("gemini-cli-acp cannot be given a model: Gemini CLI's settings.json"),
        "{refused}"
    );
}

/// A child naming no model keeps its parent's on its parent's harness
/// only, through `by spawn` end to end: a goose child of a lead run with a
/// model gets none, and so is not refused (goose cannot be given one),
/// while a gemini-cli child gets the lead's.
#[test]
fn a_spawned_child_keeps_its_parents_model_only_on_its_parents_harness() {
    let mut repo = Repo::new();
    let agent = fake_agent!().display().to_string();
    // `goose`, the goose-acp profile's command, is the fake agent too.
    let bin = repo.dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(&agent, bin.join("goose")).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    repo.0.set_env("PATH", &format!("{}:{path}", bin.display()));
    let spec = repo.dir.join("models.toml");
    fs::write(
        &spec,
        r#"
version = 1
name = "models"
root = "lead"

[seats.lead]
harness = "gemini-cli"
model = "gemini-2.5-pro"
isolated = true
delegates_to = ["same", "other"]
policy = { default = "allow" }

[seats.same]
description = "On the lead's harness."

[seats.other]
description = "On another harness."
harness = "goose"
"#,
    )
    .unwrap();
    let prompt = [
        "SH by spawn --seat same 'say same' --json",
        "SH by spawn --seat other 'say other' --json",
    ]
    .join("\n");
    let spec = spec.display().to_string();
    // The fake agent has no permission system of its own for the policy to
    // compose with; the root's seats inherit the opt-out.
    let out = repo.by(&[
        "rig",
        "run",
        &spec,
        &prompt,
        "--command",
        &agent,
        "--allow-unapproved-tools",
        "--json",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let said = reply(&repo, "models");
    let (code, same) = sh_json(&said, 0);
    assert_eq!(code, 0, "{said}");
    assert_eq!(same["profile"], "gemini-cli-acp", "{same}");
    assert_eq!(same["model"], "gemini-2.5-pro", "{same}");
    let (code, other) = sh_json(&said, 1);
    assert_eq!(code, 0, "{said}");
    assert_eq!(other["profile"], "goose-acp", "{other}");
    assert!(other.get("model").is_none(), "{other}");
    let shown = repo.json(&["inspect", "models-other", "--json"]);
    assert!(shown.get("model").is_none(), "{shown}");
    assert_eq!(
        repo.json(&["inspect", "models-same", "--json"])["model"],
        "gemini-2.5-pro"
    );
}

/// The names of the branches `by ls --json` printed.
fn names(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn an_inherited_root_is_used_only_in_its_repository_or_the_turns_worktree() {
    let outer = Repo::new();
    outer.by_agent(&["run", "WRITE b.txt=two", "--name", "outer"]);
    let worktree = outer.root.join(".branchyard/worktrees/outer");
    assert!(worktree.join("b.txt").is_file());
    let root = outer.root.to_str().unwrap();
    let inherit = |command: &mut Command| {
        command
            .env("BRANCHYARD_ROOT", root)
            .env("BRANCHYARD_WORKTREE", &worktree);
    };

    // In the turn's worktree and in the root's own tree, it is the yard.
    for cwd in [&worktree, &outer.root.join("sub")] {
        fs::create_dir_all(cwd).unwrap();
        let mut ls = outer.command(outer.by_path());
        ls.current_dir(cwd).args(["ls", "--json"]);
        inherit(&mut ls);
        let out = ls.output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        let list: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(names(&list), ["outer"], "in {}", cwd.display());
    }

    // In another repository, even one under the yard's `.branchyard/` (as
    // a test's scratch repository is under a turn's TMPDIR), and in a
    // directory there that is in no repository, it is refused: nothing is
    // created in either yard.
    let mut inner = branchyard_testkit::repo!();
    inner.set_env("BRANCHYARD_ROOT", root);
    inner.set_env("BRANCHYARD_WORKTREE", worktree.to_str().unwrap());
    let tmp = outer.root.join(".branchyard/tmp/outer/scratch");
    fs::create_dir_all(&tmp).unwrap();
    let agent = fake_agent(outer.by_path()).display().to_string();
    let run = [
        "run",
        "WRITE c.txt=leak",
        "--name",
        "leak",
        "--harness",
        "gemini-cli",
        "--command",
        &agent,
    ];
    for cwd in [&inner.root, &tmp] {
        let mut command = inner.command(inner.by_path());
        command.current_dir(cwd).args(run);
        let out = command.output().unwrap();
        assert_eq!(out.status.code(), Some(4), "in {}", cwd.display());
        let error = stderr(&out);
        assert!(error.contains("BRANCHYARD_ROOT is"), "{error}");
        assert!(error.contains("neither in that repository"), "{error}");
    }
    // Delegation reaches the yard through the same root: refused before
    // the token is looked at.
    let mut delegated = inner.command(inner.by_path());
    delegated
        .args(["inspect", "--json"])
        .env("BRANCHYARD_DELEGATION", "not-a-token");
    let out = delegated.output().unwrap();
    assert_eq!(out.status.code(), Some(4));
    assert!(
        stdout(&out).contains("neither in that repository"),
        "{}",
        stdout(&out)
    );
    assert_eq!(names(&outer.json(&["ls", "--json"])), ["outer"]);
    inner.remove_env("BRANCHYARD_ROOT");
    inner.remove_env("BRANCHYARD_WORKTREE");
    assert!(names(&inner.json(&["ls", "--json"])).is_empty());
}

/// A harness states its own status from its shell and from Python, and
/// every surface shows it beside the protocol's status: `by log` as a line,
/// `by log --json` as the activity, `by show` and `by inspect` as the latest
/// report; a blocked one reaches the parent's inbox as an escalation.
#[test]
fn a_harness_states_its_own_status_and_by_shows_it_beside_the_protocols() {
    let repo = Repo::new();
    let out = repo.by_agent(&[
        "run",
        "WRITE root.txt=r",
        "--name",
        "root",
        "--delegate=2",
        "--yes",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));

    let script = "import branchyard as b; r = b.report_status('blocked', 'needs the API key'); \
                  print('escalated', r.escalation.kind, r.report.state)";
    let kid_prompt = [
        "SH by report-status working 'reading the failing test' --link https://example.com/pull/7 --json".to_owned(),
        format!("SH python3 -c \"{script}\""),
    ]
    .join("\n");
    let kid = repo.json(&[
        "spawn",
        &kid_prompt,
        "--parent",
        "root",
        "--name",
        "kid",
        "--wait",
        "--yes",
        "--json",
    ]);
    // The claim is not the status: the protocol says the turn ended with
    // no changes.
    assert_eq!(kid["status"]["state"], "no_changes", "{kid}");
    let said = reply(&repo, "kid");
    assert!(said.contains("sh: 0"), "{said}");
    let (code, working) = sh_json(&said, 0);
    assert_eq!(code, 0, "{said}");
    assert_eq!(working["report"]["state"], "working");
    assert!(working.get("escalation").is_none(), "{working}");
    assert!(
        said.contains("escalated escalation blocked"),
        "the Python module returns the escalation: {said}"
    );

    // `by log`: one line each, the link when there is one.
    let log = stdout(&repo.by(&["log", "kid"]));
    assert!(
        log.contains("status working: reading the failing test (https://example.com/pull/7)"),
        "{log}"
    );
    assert!(log.contains("status blocked: needs the API key"), "{log}");
    // `by log --json`: the activity.
    let events = repo.json(&["log", "kid", "--json"]);
    let reports: Vec<&Value> = events
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["activity"] == "status_report")
        .collect();
    assert_eq!(reports.len(), 2, "{events}");
    assert_eq!(reports[0]["state"], "working");
    assert_eq!(reports[0]["summary"], "reading the failing test");
    assert_eq!(reports[0]["link"], "https://example.com/pull/7");
    assert_eq!(reports[1]["state"], "blocked");
    assert!(reports[1]["link"].is_null(), "{reports:?}");
    assert!(reports[1]["at_ms"].as_u64().unwrap() > 0);

    // `by show`: the latest, as JSON and as text.
    let shown = repo.json(&["show", "kid", "--json"]);
    assert_eq!(shown["reported"]["state"], "blocked", "{shown}");
    assert_eq!(shown["reported"]["summary"], "needs the API key");
    assert!(shown["reported"]["link"].is_null(), "{shown}");
    assert_eq!(shown["reported"]["at_ms"], reports[1]["at_ms"]);
    assert_eq!(shown["status"]["state"], "no_changes");
    let text = stdout(&repo.by(&["show", "kid"]));
    assert!(text.contains("reported"), "{text}");
    assert!(text.contains("blocked: needs the API key, "), "{text}");
    // `by inspect`, which is what the parent's tool returns.
    let inspected = repo.json(&["inspect", "kid", "--json"]);
    assert_eq!(inspected["reported"], shown["reported"], "{inspected}");
    let text = stdout(&repo.by(&["inspect", "kid"]));
    assert!(text.contains("blocked: needs the API key"), "{text}");
    // A branch that never reported has no `reported`.
    assert!(repo
        .json(&["show", "root", "--json"])
        .get("reported")
        .is_none());

    // Only the blocked one reached the parent's inbox.
    let inbox = repo.json(&["inbox", "--as", "root", "--json"]);
    let messages = inbox["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1, "{inbox}");
    assert_eq!(messages[0]["kind"], "escalation");
    assert_eq!(messages[0]["from"], "kid");
    assert_eq!(messages[0]["text"], "status blocked: needs the API key");

    // Outside a harness it needs --as, and bad input is refused.
    let without = repo.by(&["report-status", "working", "x", "--json"]);
    assert_eq!(without.status.code(), Some(2));
    let without: Value = serde_json::from_slice(&without.stdout).unwrap();
    assert!(
        without["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--as <branch>"),
        "{without}"
    );
    let long = repo.by(&[
        "report-status",
        "working",
        &"x".repeat(281),
        "--as",
        "kid",
        "--json",
    ]);
    assert_eq!(long.status.code(), Some(4));
    let long: Value = serde_json::from_slice(&long.stdout).unwrap();
    assert_eq!(long["error"]["kind"], "denied", "{long}");
    assert!(
        long["error"]["message"]
            .as_str()
            .unwrap()
            .contains("281 characters"),
        "{long}"
    );
    let bad = repo.by(&["report-status", "done", "x", "--as", "kid"]);
    assert_eq!(bad.status.code(), Some(2), "{}", stderr(&bad));
    assert!(stderr(&bad).contains("working"), "{}", stderr(&bad));
}

/// A parent gives `by spawn` a result contract; the child answers from its
/// shell and from Python, a result that does not match or a report with
/// none is refused, and every surface shows the parent the accepted result
/// as JSON: `by inspect`, `by wait`, `by log`.
#[test]
fn a_child_answers_in_the_shape_its_parent_asked_for_and_by_shows_it() {
    let repo = Repo::new();
    let out = repo.by_agent(&[
        "run",
        "WRITE root.txt=r",
        "--name",
        "root",
        "--delegate=2",
        "--yes",
    ]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));

    let schema = r#"{"type":"object","required":["files"],"properties":{"files":{"type":"array","items":{"type":"string"}}}}"#;
    let python = "import branchyard as b; c = b.inspect().result_contract; \
                  print('contract', c['required']); \
                  b.report('via python', result={'files': ['b.py', 'c.py']})";
    let kid_prompt = [
        r#"SH by report wrong --result '{"files": [1]}' --json"#.to_owned(),
        "SH by report none --json".to_owned(),
        r#"SH by report found --result '{"files": ["a.rs"]}' --json"#.to_owned(),
        format!("SH python3 -c \"{python}\""),
    ]
    .join("\n");
    let kid = repo.json(&[
        "spawn",
        &kid_prompt,
        "--parent",
        "root",
        "--name",
        "kid",
        "--result-schema",
        schema,
        "--result-required",
        "--wait",
        "--yes",
        "--json",
    ]);
    // The latest accepted result is the child's, with its contract.
    let answer = serde_json::json!({"files": ["b.py", "c.py"]});
    assert_eq!(kid["result"], answer, "{kid}");
    assert_eq!(kid["result_contract"]["required"], true, "{kid}");
    assert_eq!(
        kid["result_contract"]["schema"],
        serde_json::from_str::<Value>(schema).unwrap()
    );

    // The child's shell: two refusals naming the rule, one report.
    let said = reply(&repo, "kid");
    assert!(
        said.contains("result.files[0]: expected string, got number"),
        "{said}"
    );
    assert!(said.contains("requires a result"), "{said}");
    assert!(
        said.contains("contract True"),
        "Python reads the contract: {said}"
    );

    // `by inspect`, as JSON and as text.
    let inspected = repo.json(&["inspect", "kid", "--json"]);
    assert_eq!(inspected["result"], answer);
    let text = stdout(&repo.by(&["inspect", "kid"]));
    assert!(text.contains("result contract"), "{text}");
    assert!(text.contains(r#"{"files":["b.py","c.py"]}"#), "{text}");
    // `by wait`: the settled child carries its result.
    let waited = repo.json(&["wait", "kid", "--json"]);
    assert_eq!(waited["settled"][0]["result"], answer, "{waited}");
    // `by log`: one compact line each; `--json` the value.
    let log = stdout(&repo.by(&["log", "kid"]));
    assert!(log.contains(r#"result {"files":["a.rs"]}"#), "{log}");
    assert!(log.contains(r#"result {"files":["b.py","c.py"]}"#), "{log}");
    let events = repo.json(&["log", "kid", "--json"]);
    let results: Vec<&Value> = events
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["activity"] == "result")
        .map(|e| &e["value"])
        .collect();
    assert_eq!(
        results,
        [&serde_json::json!({"files": ["a.rs"]}), &answer],
        "{events}"
    );
    // A branch that was given no contract shows none.
    assert!(repo
        .json(&["inspect", "root", "--json"])
        .get("result_contract")
        .is_none());

    // Outside a harness: `--as`, a result from a file, and the same checks.
    let scratch = branchyard_testkit::Scratch::new("result");
    let file = scratch.path().join("result.json");
    fs::write(&file, r#"{"files": ["d.rs"]}"#).unwrap();
    let file = file.to_str().unwrap();
    let again = repo.json(&[
        "report",
        "again",
        "--as",
        "kid",
        "--result-file",
        file,
        "--json",
    ]);
    assert_eq!(again["kind"], "report", "{again}");
    assert_eq!(
        repo.json(&["inspect", "kid", "--json"])["result"],
        serde_json::json!({"files": ["d.rs"]})
    );
    let refused = repo.by(&[
        "report",
        "bad",
        "--as",
        "kid",
        "--result",
        r#"{"files": 3}"#,
        "--json",
    ]);
    assert_eq!(refused.status.code(), Some(4));
    let refused: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(refused["error"]["kind"], "denied", "{refused}");
    assert_eq!(
        refused["error"]["message"],
        "result.files: expected array, got number"
    );
    let not_json = repo.by(&[
        "report", "bad", "--as", "kid", "--result", "{nope", "--json",
    ]);
    let not_json: Value = serde_json::from_slice(&not_json.stdout).unwrap();
    assert!(
        not_json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--result is not JSON"),
        "{not_json}"
    );

    // A schema keyword outside the subset is refused at spawn, by name, and
    // a required flag needs its schema.
    let outside = repo.by(&[
        "spawn",
        "x",
        "--parent",
        "root",
        "--name",
        "bad",
        "--result-schema",
        r##"{"type": "string", "$ref": "#/a"}"##,
        "--yes",
        "--json",
    ]);
    assert_eq!(outside.status.code(), Some(4));
    let outside: Value = serde_json::from_slice(&outside.stdout).unwrap();
    assert_eq!(outside["error"]["kind"], "denied", "{outside}");
    assert_eq!(
        outside["error"]["message"],
        "result.schema uses `$ref`, which the contract does not support"
    );
    assert!(
        !repo.json(&["ls", "--json"]).to_string().contains("\"bad\""),
        "no child for a bad contract"
    );
    let lonely = repo.by(&["spawn", "x", "--parent", "root", "--result-required"]);
    assert_eq!(lonely.status.code(), Some(2), "{}", stderr(&lonely));
    assert!(
        stderr(&lonely).contains("--result-schema"),
        "{}",
        stderr(&lonely)
    );
}

/// `by kinds` lists the built-in message kinds and those a repository
/// declares as `[[messaging.kinds]]`; a bad kind fails the command naming
/// it, here and for every command that opens the repository.
#[test]
fn by_kinds_lists_built_in_and_configured_message_kinds() {
    let repo = Repo::new();
    let plain: Value = serde_json::from_str(&stdout(&repo.by(&["kinds", "--json"]))).unwrap();
    let names: Vec<&str> = plain
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "answer",
            "escalation",
            "handoff",
            "note",
            "question",
            "report"
        ]
    );
    fs::write(
        repo.root.join("branchyard.toml"),
        "[[messaging.kinds]]\nname = \"step\"\nschema_version = 3\n\
         description = \"a build step finished\"\n\
         [messaging.kinds.schema]\ntype = \"object\"\nrequired = [\"n\"]\n\
         [messaging.kinds.schema.properties.n]\ntype = \"integer\"\n",
    )
    .unwrap();
    assert!(repo.by(&["config", "validate"]).status.success());
    let kinds: Value = serde_json::from_str(&stdout(&repo.by(&["kinds", "--json"]))).unwrap();
    let step = kinds
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["name"] == "step")
        .expect("the configured kind is listed");
    assert_eq!(step["class"], "peer");
    assert_eq!(step["schema_version"], 3);
    assert_eq!(step["description"], "a build step finished");
    assert_eq!(step["schema"]["required"][0], "n");
    let text = stdout(&repo.by(&["kinds"]));
    assert!(
        text.lines()
            .any(|l| l.starts_with("step") && l.contains("peer") && l.contains("v3")),
        "{text}"
    );

    // A built-in name is refused, naming the kind.
    fs::write(
        repo.root.join("branchyard.toml"),
        "[[messaging.kinds]]\nname = \"report\"\n",
    )
    .unwrap();
    let out = repo.by(&["kinds"]);
    assert!(!out.status.success());
    let said = stderr(&out);
    assert!(
        said.contains("\"report\"") && said.contains("built-in"),
        "{said}"
    );
    // So is a schema keyword outside the supported subset.
    fs::write(
        repo.root.join("branchyard.toml"),
        "[[messaging.kinds]]\nname = \"ref\"\n[messaging.kinds.schema]\n\"$ref\" = \"#/x\"\n",
    )
    .unwrap();
    let said = stderr(&repo.by(&["kinds"]));
    assert!(said.contains("\"ref\"") && said.contains("$ref"), "{said}");
}
