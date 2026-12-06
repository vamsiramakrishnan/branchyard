//! Host-side git runs with inert configuration (`core.fsmonitor=false`,
//! `core.pager=cat`, `protocol.ext.allow=never`) so config planted in a
//! harness-writable repository or worktree never executes a host program
//! during status, diff, merge-tree, or commit. Hermetic: git, `/bin/sh`,
//! and the fake ACP agent.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report

use std::fs;
use std::path::Path;
use std::process::Command;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn write_marker_script(path: &Path, marker: &Path, body: &str) {
    let script = format!(
        "#!/bin/sh\necho triggered >> '{}'\n{body}\n",
        marker.display()
    );
    fs::write(path, script).unwrap();
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn raw_git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn host_git_ignores_planted_fsmonitor_pager_and_ext_protocol() {
    let repo = branchyard_testkit::repo!();
    let scratch = branchyard_testkit::Scratch::new("git-inert-config");

    let fsmonitor_marker = scratch.path().join("fsmonitor.ran");
    let pager_marker = scratch.path().join("pager.ran");
    let ext_marker = scratch.path().join("ext.ran");

    let fsmonitor_script = scratch.path().join("fsmonitor.sh");
    let pager_script = scratch.path().join("pager.sh");
    write_marker_script(&fsmonitor_script, &fsmonitor_marker, "exit 0");
    write_marker_script(&pager_script, &pager_marker, "cat");

    // Create a branch first so its worktree exists, then plant hostile config
    // in both the repository config and the worktree's own config.worktree.
    let first = repo.by_agent(&["run", "WRITE a.txt=one", "--name", "b1", "--yes"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let shown = repo.json(&["show", "b1", "--json"]);
    let worktree = std::path::PathBuf::from(shown["worktree"].as_str().unwrap());

    for args in [
        vec!["config", "extensions.worktreeConfig", "true"],
        vec![
            "config",
            "core.fsmonitor",
            fsmonitor_script.to_str().unwrap(),
        ],
        vec!["config", "core.pager", pager_script.to_str().unwrap()],
        vec!["config", "protocol.ext.allow", "always"],
    ] {
        let out = raw_git(&repo.root, &args);
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    for args in [
        vec![
            "config",
            "--worktree",
            "core.fsmonitor",
            fsmonitor_script.to_str().unwrap(),
        ],
        vec![
            "config",
            "--worktree",
            "core.pager",
            pager_script.to_str().unwrap(),
        ],
    ] {
        let out = raw_git(&worktree, &args);
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 1. Commit + status: a follow-up turn writes and commits inside the worktree.
    let second = repo.by_agent(&["send", "b1", "WRITE b.txt=two", "--yes"]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let _ = repo.ok(&["ls", "--json"]);
    let _ = repo.ok(&["show", "b1"]);

    // 2. Diff: runs host git diff against the branch candidate.
    let diff = repo.ok(&["diff", "b1"]);
    assert!(
        String::from_utf8_lossy(&diff.stdout).contains("b.txt"),
        "expected diff to include b.txt"
    );

    // 3. Merge-tree & merge: create a second branch and merge both cleanly.
    let third = repo.by_agent(&["run", "WRITE c.txt=three", "--name", "b2", "--yes"]);
    assert!(
        third.status.success(),
        "{}",
        String::from_utf8_lossy(&third.stderr)
    );
    let _ = repo.ok(&["compare", "b1", "b2"]);
    let merged = repo.ok(&["merge", "b1"]);
    assert!(merged.status.success());

    // Also run `git_command()` directly with `--paginate` and `merge-tree`
    // and `ext::` remote to cover pager enforcement even when pagination is
    // requested and `protocol.ext.allow=never` even when repo config allows it.
    let paged = branchyard_support::child::git_command()
        .arg("-C")
        .arg(&repo.root)
        .args(["--paginate", "diff", "HEAD~1", "HEAD"])
        .output()
        .unwrap();
    assert!(paged.status.success());

    let merge_tree = branchyard_support::child::git_command()
        .arg("-C")
        .arg(&repo.root)
        .args(["merge-tree", "--write-tree", "HEAD", "by/b2"])
        .output()
        .unwrap();
    assert!(
        merge_tree.status.success(),
        "{}",
        String::from_utf8_lossy(&merge_tree.stderr)
    );

    let ext_url = format!("ext::sh -c 'echo triggered >> {}'", ext_marker.display());
    let ext = branchyard_support::child::git_command()
        .arg("-C")
        .arg(&repo.root)
        .args(["ls-remote", &ext_url])
        .output()
        .unwrap();
    assert!(!ext.status.success(), "ext:: remote must be refused");

    assert!(
        !fsmonitor_marker.exists(),
        "planted core.fsmonitor script ran during host git operations"
    );
    assert!(
        !pager_marker.exists(),
        "planted core.pager script ran during host git operations"
    );
    assert!(
        !ext_marker.exists(),
        "ext:: remote command ran despite protocol.ext.allow=never"
    );

    let inert_pager = branchyard_support::child::git_command()
        .env_remove("GIT_PAGER")
        .arg("-C")
        .arg(&worktree)
        .args(["var", "GIT_PAGER"])
        .output()
        .unwrap();
    assert!(inert_pager.status.success());
    assert_eq!(
        String::from_utf8_lossy(&inert_pager.stdout).trim(),
        "cat",
        "git_command must resolve GIT_PAGER to cat despite planted core.pager"
    );

    // Negative control: raw git (without git_command's inert overrides) DOES
    // trigger planted core.fsmonitor and resolves GIT_PAGER to planted core.pager,
    // proving the fixture is live.
    let control_status = raw_git(&worktree, &["status", "--porcelain"]);
    assert!(control_status.status.success());
    assert!(
        fsmonitor_marker.exists(),
        "negative control: raw git status should have run planted core.fsmonitor"
    );
    let control_pager = Command::new("git")
        .env_remove("GIT_PAGER")
        .current_dir(&worktree)
        .args(["var", "GIT_PAGER"])
        .output()
        .unwrap();
    assert!(control_pager.status.success());
    assert_eq!(
        String::from_utf8_lossy(&control_pager.stdout).trim(),
        pager_script.to_str().unwrap(),
        "negative control: raw git should resolve GIT_PAGER to planted core.pager"
    );
}
