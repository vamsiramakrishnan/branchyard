//! How many `git` processes a `by` command starts: counted, not timed, so
//! the same on every machine. Each costs a few milliseconds a person waits
//! for, and a count that grows with the number of branches is a repository
//! that gets slower as it is used.
//!
//! Hermetic: the fake ACP agent, and a `git` first on `PATH` that writes a
//! line per call and runs the real one. Requires `git` and `sh`.

#![allow(clippy::unwrap_used)] // tests: a panic is the failure report
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use branchyard_testkit::{Repo, Scratch};

struct Counted {
    repo: Repo,
    log: PathBuf,
    /// Whether git packs its references before each command.
    packed: bool,
    _scratch: Scratch,
}

impl Counted {
    fn new() -> Counted {
        let mut repo = branchyard_testkit::repo!();
        let scratch = Scratch::new("work");
        let log = scratch.join("git.log");
        let path = std::env::var("PATH").unwrap();
        let real = std::env::split_paths(&path)
            .map(|dir| dir.join("git"))
            .find(|git| git.is_file())
            .unwrap();
        let shim = scratch.join("git");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real.display()
        );
        fs::write(&shim, script).unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        repo.set_env("PATH", &format!("{}:{path}", scratch.path().display()));
        Counted {
            repo,
            log,
            packed: false,
            _scratch: scratch,
        }
    }

    /// The `git` processes `by <args>` starts.
    fn cost(&self, args: &[&str]) -> usize {
        if self.packed {
            self.repo.git(&["pack-refs", "--all"]);
        }
        fs::write(&self.log, "").unwrap();
        let out = match args[0] {
            "run" => self.repo.by_agent(args),
            _ => self.repo.by(args),
        };
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        fs::read_to_string(&self.log).unwrap().lines().count()
    }

    fn run(&self, n: usize) -> usize {
        let (prompt, name) = (format!("WRITE f{n}.txt=1"), format!("b{n}"));
        self.cost(&["run", &prompt, "--name", &name])
    }

    /// A turn, and each command people repeat, on the newest branch.
    fn costs(&self, n: usize) -> [(&'static str, usize); 4] {
        let name = format!("b{n}");
        [
            ("run", self.run(n)),
            ("ls", self.cost(&["ls"])),
            ("show", self.cost(&["show", &name])),
            ("merge", self.cost(&["merge", &name])),
        ]
    }
}

#[test]
fn a_command_starts_as_many_git_processes_with_ten_branches_as_with_one() {
    let counted = Counted::new();
    let alone = counted.costs(1);
    for n in 2..10 {
        counted.run(n);
    }
    let among = counted.costs(10);
    assert_eq!(
        alone, among,
        "the cost of a command grows with the branches"
    );
    // The most each may start. Raising one is a decision: the change that
    // needs it says why. A merge leaves out what only the branch's worktree
    // has: with its last 3 it looks for that, to name it.
    let most = [("run", 52), ("ls", 10), ("show", 30), ("merge", 38)];
    let over = among
        .iter()
        .zip(&most)
        .any(|((_, cost), (_, most))| cost > most);
    assert!(!over, "started {among:?}, at most {most:?}");
}

/// Git packs its references by itself now and then, and from 2.54 on after a
/// handful of turns. What was in a file of each branch is in one file then.
#[test]
fn a_command_starts_as_many_git_processes_once_git_has_packed_its_references() {
    let mut counted = Counted::new();
    let before = counted.costs(1);
    counted.packed = true;
    assert_eq!(before, counted.costs(2));
}
