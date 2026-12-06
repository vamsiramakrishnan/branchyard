//! `by skills` through the built `by`, against temporary repositories and
//! the fake ACP agent: `ls` with no skills, with a set not trusted, trusted,
//! changed since it was trusted and forgotten; the uncommitted note; `trust`
//! refused inside a harness, without skills and for a set the engine
//! refuses; `--remote` refused; and new branches staging the repository's
//! skills only once trusted, as their `Provisioned` records and `by skills
//! ls BRANCH` say. `add` copying a skill into the person's own folder
//! (under its own name or `--name`), replacing one, refusing a built-in's
//! name, a directory without a `SKILL.md` and a harness on a branch;
//! `remove` deleting one; `ls` listing the folder. Hermetic; requires
//! `git` and `sh`.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
use std::fs;
use std::path::PathBuf;
use std::process::Output;

use serde_json::Value;

const STYLE: &str = "---\nname: style-guide\ndescription: Write prose the way this team \
                     does.\n---\n\nUse short sentences.\n";

/// The kit's repository, plus what this file adds.
struct Repo(branchyard_testkit::Repo);

impl std::ops::Deref for Repo {
    type Target = branchyard_testkit::Repo;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Repo {
    /// A repository whose first commit holds the style-guide skill.
    fn with_skill() -> Repo {
        Repo(branchyard_testkit::repo!(&[
            ("a.txt", "one\n"),
            (".agents/skills/style-guide/SKILL.md", STYLE)
        ]))
    }

    fn without_skills() -> Repo {
        Repo(branchyard_testkit::repo!())
    }

    fn trust_file(&self) -> PathBuf {
        self.dir.join("user/trusted-workspaces.json")
    }

    /// Write `text` to the skill's SKILL.md and commit it.
    fn commit_skill(&self, text: &str) {
        fs::write(self.skill_md(), text).unwrap();
        self.git(&["commit", "-qam", "change the skill"]);
    }

    fn skill_md(&self) -> PathBuf {
        self.root.join(".agents/skills/style-guide/SKILL.md")
    }

    /// `by <args>` as a harness on `branch` would run it.
    fn in_harness(&self, branch: &str, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_by"))
            .args(args)
            .env("BRANCHYARD_BRANCH", branch)
            .output()
            .unwrap()
    }

    /// The `provisioned` activity of `branch`'s first turn, from `by log
    /// --json`.
    fn provisioned(&self, branch: &str) -> Value {
        let log = self.json(&["log", branch, "--json"]);
        log.as_array()
            .unwrap()
            .iter()
            .find(|e| e["activity"] == "provisioned")
            .cloned()
            .unwrap_or_else(|| panic!("{branch} recorded no provisioned activity: {log}"))
    }

    /// Each branch cache's staged repository skills directory that exists:
    /// `<state>/capabilities/<branch hash>/.branchyard/capabilities/repository`.
    fn staged_repository_dirs(&self) -> Vec<PathBuf> {
        let caches = self.root.join(".branchyard/capabilities");
        let mut found: Vec<PathBuf> = fs::read_dir(&caches)
            .unwrap_or_else(|e| panic!("{}: {e}", caches.display()))
            .map(|entry| {
                entry
                    .unwrap()
                    .path()
                    .join(".branchyard/capabilities/repository")
            })
            .filter(|dir| dir.exists())
            .collect();
        found.sort();
        found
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
    let value: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("stdout is not JSON ({e}):\n{}", stdout(out)));
    value["error"].clone()
}

#[test]
fn ls_shows_the_built_in_skills_and_no_repository_skills() {
    let repo = Repo::without_skills();
    let shown = repo.json(&["skills", "ls", "--json"]);
    assert_eq!(shown["repository"]["state"], "none", "{shown}");
    assert_eq!(shown["repository"]["skills"], serde_json::json!([]));
    assert_eq!(shown["uncommitted"], false);
    let built_in = shown["built_in"].as_array().unwrap();
    assert!(!built_in.is_empty(), "{shown}");
    assert!(built_in.iter().all(|e| e["layer"] == "built_in"), "{shown}");
    assert_eq!(built_in[0]["digest"].as_str().unwrap().len(), 64);

    let text = stdout(&repo.ok(&["skills", "ls"]));
    assert!(
        text.contains(&format!("built-in    {} skills: ", built_in.len())),
        "{text}"
    );
    assert!(
        text.contains(
            "repository  none: no .agents/skills/<name>/SKILL.md at HEAD (docs/knowledge-skills.md)"
        ),
        "{text}"
    );
}

#[test]
fn trust_follows_the_set_at_head_through_a_change_and_untrust() {
    let repo = Repo::with_skill();
    let shown = repo.json(&["skills", "ls", "--json"]);
    let repository = &shown["repository"];
    assert_eq!(repository["state"], "untrusted", "{shown}");
    let first_set = repository["set"].as_str().unwrap().to_owned();
    assert_eq!(first_set.len(), 64);
    assert_eq!(
        repository["commit"].as_str().unwrap(),
        repo.git(&["rev-parse", "HEAD"]).trim()
    );
    let skill = &repository["skills"][0];
    assert_eq!(skill["label"], "repository:style-guide");
    assert_eq!(skill["name"], "style-guide");
    assert_eq!(skill["description"], "Write prose the way this team does.");
    assert_eq!(skill["digest"].as_str().unwrap().len(), 64);
    let text = stdout(&repo.ok(&["skills", "ls"]));
    assert!(
        text.contains(&format!(
            "repository  1 skill at commit {} in .agents/skills, set {}\n  \
             repository:style-guide  {}  Write prose the way this team does.\n",
            &repository["commit"].as_str().unwrap()[..12],
            &first_set[..12],
            &skill["digest"].as_str().unwrap()[..12]
        )),
        "{text}"
    );
    assert!(
        text.contains(
            "trust       not trusted: new branches here withhold them; review them, then by \
             skills trust\n"
        ),
        "{text}"
    );

    let trusted = repo.json(&["skills", "trust", "--json"]);
    assert_eq!(trusted["set"], first_set.as_str());
    assert_eq!(trusted["trusted"], true);
    assert_eq!(
        trusted["skills"],
        serde_json::json!(["repository:style-guide"])
    );
    assert_eq!(
        trusted["trust_file"],
        repo.trust_file().display().to_string()
    );
    let file: Value =
        serde_json::from_str(&fs::read_to_string(repo.trust_file()).unwrap()).unwrap();
    let root = fs::canonicalize(&repo.root).unwrap().display().to_string();
    assert_eq!(file["skills"][&root]["digest"], first_set.as_str());
    assert_eq!(
        repo.json(&["skills", "ls", "--json"])["repository"]["state"],
        "trusted"
    );
    let text = stdout(&repo.ok(&["skills", "trust"]));
    assert_eq!(
        text,
        format!(
            "trusted 1 repository skill at commit {} (set {}): repository:style-guide\nnew \
             branches of {root} stage them; after a change, run by skills trust again\n",
            &trusted["commit"].as_str().unwrap()[..12],
            &first_set[..12]
        )
    );

    fs::write(repo.skill_md(), STYLE.replace("short", "plain")).unwrap();
    let out = repo.ok(&["skills", "ls", "--json"]);
    assert_eq!(
        stderr(&out),
        "by: .agents/skills has uncommitted changes; only committed skills count\n"
    );
    let shown: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(shown["uncommitted"], true);
    assert_eq!(shown["repository"]["state"], "trusted");

    repo.git(&["commit", "-qam", "change the skill"]);
    let shown = repo.json(&["skills", "ls", "--json"]);
    assert_eq!(shown["repository"]["state"], "changed", "{shown}");
    assert_eq!(shown["repository"]["trusted_set"], first_set.as_str());
    assert_ne!(shown["repository"]["set"], first_set.as_str());
    let text = stdout(&repo.ok(&["skills", "ls"]));
    assert!(
        text.contains(&format!(
            "trust       changed since you trusted set {}: new branches here withhold them; \
             review them, then by skills trust\n",
            &first_set[..12]
        )),
        "{text}"
    );
    repo.ok(&["skills", "trust"]);
    assert_eq!(
        repo.json(&["skills", "ls", "--json"])["repository"]["state"],
        "trusted"
    );

    let removed = repo.json(&["skills", "untrust", "--json"]);
    assert_eq!(removed["removed"], true);
    assert_eq!(removed["root"], root.as_str());
    assert_eq!(
        repo.json(&["skills", "ls", "--json"])["repository"]["state"],
        "untrusted"
    );
    assert_eq!(
        stdout(&repo.ok(&["skills", "untrust"])),
        format!("{root}'s repository skills were not trusted\n")
    );
    repo.ok(&["skills", "trust"]);
    assert_eq!(
        stdout(&repo.ok(&["skills", "untrust"])),
        format!("{root}'s repository skills are no longer trusted; new branches withhold them\n")
    );
    assert_eq!(
        repo.json(&["skills", "untrust", "--json"])["removed"],
        false
    );
}

#[test]
fn a_harness_on_a_branch_can_never_trust_skills() {
    let repo = Repo::with_skill();
    let out = repo.in_harness("some-branch", &["skills", "trust"]);
    assert_eq!(out.status.code(), Some(4));
    assert_eq!(
        stderr(&out),
        "by: a harness running on a branch cannot trust repository skills; trusting is a \
         person's decision, made outside any branch\n  next: run by skills trust in your own \
         terminal\n"
    );
    let out = repo.in_harness("some-branch", &["skills", "trust", "--json"]);
    assert_eq!(out.status.code(), Some(4));
    let error = envelope(&out);
    assert_eq!(error["kind"], "denied");
    assert_eq!(error["exit"], 4);
    assert!(!repo.trust_file().exists());
}

#[test]
fn trust_refuses_a_repository_without_skills_and_a_set_the_engine_refuses() {
    let repo = Repo::without_skills();
    let root = fs::canonicalize(&repo.root).unwrap().display().to_string();
    let out = repo.by(&["skills", "trust"]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(
        stderr(&out),
        format!(
            "by: {root} has no skills to trust at HEAD\n  next: add \
             .agents/skills/<name>/SKILL.md and commit it (docs/knowledge-skills.md)\n"
        )
    );
    let error = envelope(&repo.by(&["skills", "trust", "--json"]));
    assert_eq!(error["kind"], "config");
    assert_eq!(error["exit"], 3);

    let repo = Repo::with_skill();
    repo.commit_skill(&STYLE.replace("name: style-guide", "name: other"));
    let commit = repo.git(&["rev-parse", "HEAD"]);
    let reason = format!(
        "the repository's skills at {} are refused: skill style-guide: SKILL.md names \
         \"other\"; the name must be its directory's",
        &commit[..12]
    );
    let out = repo.by(&["skills", "trust"]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(
        stderr(&out),
        format!("by: {reason}\n  next: fix it and commit, then by skills trust\n")
    );
    assert!(!repo.trust_file().exists());
    let shown = repo.json(&["skills", "ls", "--json"]);
    assert_eq!(shown["repository"]["state"], "refused");
    assert_eq!(shown["repository"]["reason"], reason.as_str());
    let text = stdout(&repo.ok(&["skills", "ls"]));
    assert!(
        text.contains(&format!(
            "repository  refused: {reason}; fix it and commit, then by skills trust\n"
        )),
        "{text}"
    );
}

#[test]
fn skills_refuses_remote() {
    let repo = Repo::with_skill();
    let token = repo.dir.join("token");
    fs::write(&token, "secret\n").unwrap();
    let out = repo.by(&[
        "--remote",
        "http://127.0.0.1:1",
        "--token-file",
        token.to_str().unwrap(),
        // Named, so no server is asked which repositories it serves.
        "--repo",
        "app",
        "skills",
        "ls",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    let error = envelope(&out);
    assert_eq!(error["kind"], "usage");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("only when its operator allows them (allow_repository_skills)"),
        "{error}"
    );
    assert_eq!(
        error["next"],
        serde_json::json!(["run by skills without --remote"])
    );
}

#[test]
fn new_branches_stage_the_repository_skills_only_once_trusted() {
    let repo = Repo::with_skill();
    let out = repo.by_agent(&["run", "WRITE f.txt=1", "--name", "untrusted"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let provisioned = repo.provisioned("untrusted");
    let skills = &provisioned["skills"];
    let reason = skills["withheld"]["reason"].as_str().unwrap();
    assert!(reason.contains("by skills ls"), "{provisioned}");
    assert!(reason.contains("by skills trust"), "{provisioned}");
    assert_eq!(
        skills["withheld"]["entries"][0]["name"], "style-guide",
        "{provisioned}"
    );
    let entries = skills["entries"].as_array().unwrap();
    assert!(!entries.is_empty(), "{provisioned}");
    assert!(
        entries.iter().all(|e| e["layer"] == "built_in"),
        "{provisioned}"
    );
    assert!(repo.staged_repository_dirs().is_empty());
    let shown = repo.json(&["skills", "ls", "untrusted", "--json"]);
    assert_eq!(shown["branch"], "untrusted");
    assert_eq!(shown["repository"]["state"], "withheld", "{shown}");
    assert_eq!(shown["repository"]["reason"], reason);
    assert_eq!(
        shown["repository"]["skills"][0]["label"],
        "repository:style-guide"
    );
    let log = stdout(&repo.ok(&["log", "untrusted"]));
    assert!(
        log.contains(&format!("repository skills withheld: {reason}")),
        "{log}"
    );

    repo.ok(&["skills", "trust"]);
    let out = repo.by_agent(&["run", "WRITE g.txt=1", "--name", "trusted"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let provisioned = repo.provisioned("trusted");
    let skills = &provisioned["skills"];
    assert!(skills.get("withheld").is_none(), "{provisioned}");
    let entries = skills["entries"].as_array().unwrap();
    let ours = entries
        .iter()
        .find(|e| e["layer"] == "repository")
        .unwrap_or_else(|| panic!("no repository entry: {provisioned}"));
    assert_eq!(ours["name"], "style-guide");
    assert!(
        provisioned["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == ".branchyard/capabilities/repository/style-guide/SKILL.md"),
        "{provisioned}"
    );
    let staged = repo.staged_repository_dirs();
    assert_eq!(staged.len(), 1, "{staged:?}");
    assert_eq!(
        fs::read_to_string(staged[0].join("style-guide/SKILL.md")).unwrap(),
        STYLE
    );

    let shown = repo.json(&["skills", "ls", "trusted", "--json"]);
    assert_eq!(shown["repository"]["state"], "staged", "{shown}");
    assert!(shown["repository"].get("reason").is_none());
    assert_eq!(
        shown["repository"]["skills"][0]["label"],
        "repository:style-guide"
    );
    assert_eq!(shown["repository"]["skills"][0]["digest"], ours["digest"]);
    let text = stdout(&repo.ok(&["skills", "ls", "trusted"]));
    assert!(text.starts_with("branch      trusted\n"), "{text}");
    assert!(text.contains("state       staged\n"), "{text}");
    let log = stdout(&repo.ok(&["log", "trusted"]));
    assert!(log.contains("repository:style-guide"), "{log}");

    let out = repo.in_harness("trusted", &["skills", "ls", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let own: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(own, shown);
}

const TONE: &str = "---\nname: tone\ndescription: Keep the tone dry.\n---\n\nNo exclamation \
                    marks.\n";

/// A skill directory `name` under the test's directory, with `text` as its
/// SKILL.md and one reference.
fn skill_dir(repo: &Repo, name: &str, text: &str) -> PathBuf {
    let dir = repo.dir.join("bundles").join(name);
    fs::create_dir_all(dir.join("references")).unwrap();
    fs::write(dir.join("SKILL.md"), text).unwrap();
    fs::write(dir.join("references/words.md"), "# Words\n\nSay less.\n").unwrap();
    dir
}

#[test]
fn add_and_remove_keep_the_persons_own_skills_folder() {
    let repo = Repo::without_skills();
    let folder = repo.dir.join("user/skills");
    let text = stdout(&repo.ok(&["skills", "ls"]));
    assert!(
        text.contains(&format!(
            "user        none: no {}/<name>/SKILL.md (by skills add PATH, by memory add --mine)\n",
            folder.display()
        )),
        "{text}"
    );
    let shown = repo.json(&["skills", "ls", "--json"]);
    assert_eq!(shown["user"]["skills"], serde_json::json!([]));
    assert_eq!(shown["user"]["dir"], folder.display().to_string());

    let tone = skill_dir(&repo, "tone", TONE);
    let added = repo.json(&["skills", "add", tone.to_str().unwrap(), "--json"]);
    assert_eq!(added["label"], "user:tone", "{added}");
    assert_eq!(added["name"], "tone");
    assert_eq!(added["replaced"], false);
    assert_eq!(added["dir"], folder.join("tone").display().to_string());
    assert_eq!(added["digest"].as_str().unwrap().len(), 64);
    assert_eq!(
        fs::read_to_string(folder.join("tone/references/words.md")).unwrap(),
        "# Words\n\nSay less.\n"
    );
    let text = stdout(&repo.ok(&["skills", "ls"]));
    assert!(
        text.contains(&format!(
            "user        1 skill in {}\n  user:tone  {}  Keep the tone dry.\n",
            folder.display(),
            &added["digest"].as_str().unwrap()[..12]
        )),
        "{text}"
    );
    let shown = repo.json(&["skills", "ls", "--json"]);
    assert_eq!(shown["user"]["skills"][0]["label"], "user:tone");
    assert_eq!(
        shown["user"]["skills"][0]["description"],
        "Keep the tone dry."
    );
    assert_eq!(shown["user"]["withheld"], serde_json::json!([]));

    // Again: replaced. Under another name: the frontmatter follows.
    let out = repo.ok(&["skills", "add", tone.to_str().unwrap()]);
    assert!(
        stdout(&out).starts_with("replaced user:tone ("),
        "{}",
        stdout(&out)
    );
    let other = repo.json(&[
        "skills",
        "add",
        tone.to_str().unwrap(),
        "--name",
        "dry-tone",
        "--json",
    ]);
    assert_eq!(other["label"], "user:dry-tone");
    assert!(fs::read_to_string(folder.join("dry-tone/SKILL.md"))
        .unwrap()
        .starts_with("---\nname: dry-tone\ndescription: Keep the tone dry.\n---\n"));
    assert_ne!(other["digest"], added["digest"]);

    // A built-in's name, a directory without a SKILL.md, a bad name.
    let out = repo.by(&["skills", "add", tone.to_str().unwrap(), "--name", "docx"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr(&out).contains("docx is a built-in skill's name, which is reserved\n  next: install it under another name with --name"),
        "{}",
        stderr(&out)
    );
    let out = repo.by(&["skills", "add", repo.dir.to_str().unwrap(), "--json"]);
    assert_eq!(out.status.code(), Some(2));
    let error = envelope(&out);
    assert_eq!(error["kind"], "usage");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("is not a skill directory"),
        "{error}"
    );
    let out = repo.by(&[
        "skills",
        "add",
        tone.to_str().unwrap(),
        "--name",
        "Not Good",
    ]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr(&out).contains("is not a skill name"),
        "{}",
        stderr(&out)
    );

    // A bad bundle in the folder is listed as withheld, by name.
    fs::create_dir_all(folder.join("bad")).unwrap();
    fs::write(
        folder.join("bad/SKILL.md"),
        "---\nname: other\ndescription: d\n---\n",
    )
    .unwrap();
    let shown = repo.json(&["skills", "ls", "--json"]);
    assert_eq!(shown["user"]["withheld"][0]["name"], "bad", "{shown}");
    let text = stdout(&repo.ok(&["skills", "ls"]));
    assert!(
        text.contains("  withheld bad: skill bad: SKILL.md names \"other\""),
        "{text}"
    );

    let out = repo.ok(&["skills", "remove", "tone"]);
    assert_eq!(
        stdout(&out),
        format!(
            "removed user:tone from {}; new branches you start here no longer stage it\n",
            folder.display()
        )
    );
    assert!(!folder.join("tone").exists());
    assert!(folder.join("dry-tone").is_dir());
    let out = repo.by(&["skills", "remove", "tone", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    let error = envelope(&out);
    assert_eq!(error["kind"], "usage");
    assert_eq!(
        error["next"],
        serde_json::json!(["by skills ls lists your skills under user"])
    );
    assert_eq!(
        repo.json(&["skills", "remove", "dry-tone", "--json"])["removed"],
        true
    );

    for args in [
        vec!["skills", "add", tone.to_str().unwrap()],
        vec!["skills", "remove", "tone"],
    ] {
        let out = repo.in_harness("some-branch", &args);
        assert_eq!(out.status.code(), Some(4), "{args:?}");
        assert!(
            stderr(&out).starts_with("by: a harness running on a branch cannot "),
            "{}",
            stderr(&out)
        );
        assert!(stderr(&out).contains("what a turn may see is decided by people"));
    }
    assert!(!folder.join("tone").exists());
}

#[cfg(unix)]
#[test]
fn add_refuses_a_symlink_in_the_source_bundle_and_keeps_the_installed_skill() {
    let repo = Repo::without_skills();
    let folder = repo.dir.join("user/skills");
    let tone = skill_dir(&repo, "tone", TONE);
    repo.ok(&["skills", "add", tone.to_str().unwrap()]);
    let before = fs::read_to_string(folder.join("tone/SKILL.md")).unwrap();
    std::os::unix::fs::symlink("/etc/hostname", tone.join("references/link.md")).unwrap();
    let out = repo.by(&["skills", "add", tone.to_str().unwrap(), "--json"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(envelope(&out)["message"]
        .as_str()
        .unwrap()
        .contains("symbolic link"));
    assert_eq!(
        fs::read_to_string(folder.join("tone/SKILL.md")).unwrap(),
        before
    );
    assert!(!folder.join("tone/references/link.md").exists());
}

/// R2's registry commands: `list` with every source and state, `search`
/// through the turn's own ranker, `show` with references, `index` writing
/// the tree a turn would mount, and `usage` from a turn's `skill` events;
/// `usage` and `index` refused inside a harness.
#[test]
fn list_search_show_index_and_usage_read_the_registry() {
    let repo = Repo::with_skill();
    let tone = skill_dir(&repo, "tone", TONE);
    repo.ok(&["skills", "add", tone.to_str().unwrap()]);

    // Before trust: the repository's skill is available, not ready.
    let listed = repo.json(&["skills", "list", "--json"]);
    let rows = listed["skills"].as_array().unwrap();
    let find = |label: &str| {
        rows.iter()
            .find(|r| r["label"] == label)
            .unwrap_or_else(|| panic!("no {label} in {listed}"))
    };
    assert_eq!(find("pptx")["state"], "ready");
    assert_eq!(find("pptx")["source"], "built_in");
    assert_eq!(find("repository:style-guide")["state"], "available");
    assert!(find("repository:style-guide")["reason"]
        .as_str()
        .unwrap()
        .contains("by skills trust"));
    assert_eq!(find("user:tone")["state"], "ready");
    assert_eq!(find("user:tone")["description"], "Keep the tone dry.");
    let text = stdout(&repo.ok(&["skills", "list", "--source", "user"]));
    assert!(text.contains("user:tone"), "{text}");
    assert!(!text.contains("pptx"), "{text}");
    let text = stdout(&repo.ok(&["skills", "list", "--state", "available"]));
    assert!(text.contains("repository:style-guide"), "{text}");
    assert!(!text.contains("user:tone"), "{text}");

    repo.ok(&["skills", "trust"]);
    let listed = repo.json(&["skills", "list", "--state", "ready", "--json"]);
    assert!(listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["label"] == "repository:style-guide"));

    // Search runs the turn's own ranker over the tree a turn would mount.
    let found = repo.json(&["skills", "search", "prose", "team", "writes", "--json"]);
    let hits = found["hits"].as_array().unwrap();
    assert!(
        hits.iter().any(|h| h["id"] == "repository:style-guide"),
        "{found}"
    );
    assert!(found["mounted"].as_u64().unwrap() > 19, "{found}");
    let text = stdout(&repo.ok(&["skills", "search", "word", "document"]));
    assert!(text.starts_with("skill      docx: "), "{text}");
    let out = repo.by(&["skills", "search", "qzxvwk", "--json"]);
    assert!(!out.status.success());
    assert_eq!(envelope(&out)["kind"], "unknown_skill");

    // Show: the entry, and with --references its level-3 documents.
    let shown = repo.json(&["skills", "show", "calculate", "--references", "--json"]);
    assert_eq!(shown["source"], "built_in");
    assert_eq!(shown["state"], "ready");
    assert!(shown["references"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r.as_str().unwrap().starts_with("references/")));
    let text = stdout(&repo.ok(&["skills", "show", "user:tone", "--references"]));
    assert!(text.contains("source       user\n"), "{text}");
    assert!(text.contains("references   1 file"), "{text}");
    assert!(text.contains("  references/words.md\n"), "{text}");
    let out = repo.by(&["skills", "show", "nope"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("no skill nope here"),
        "{}",
        stderr(&out)
    );

    // Index: the tree, with only find-tools named and the rest counted.
    let out_dir = repo.dir.join("tree");
    let index = repo.json(&[
        "skills",
        "index",
        "--out",
        out_dir.to_str().unwrap(),
        "--skill",
        "find-tools",
        "--json",
    ]);
    assert_eq!(index["chosen"], serde_json::json!(["find-tools"]));
    let mounted = index["mounted"].as_array().unwrap();
    assert!(
        mounted.iter().any(|m| m == "repository:style-guide"),
        "{index}"
    );
    assert!(mounted.iter().any(|m| m == "user:tone"), "{index}");
    assert!(mounted.iter().any(|m| m == "pptx"), "{index}");
    let tree = PathBuf::from(index["tree"].as_str().unwrap());
    let text = fs::read_to_string(tree.join("INDEX.md")).unwrap();
    assert!(text.contains("- find-tools:"), "{text}");
    assert!(
        text.contains(&format!("- ...{} more:", mounted.len())),
        "{text}"
    );
    assert!(tree.join("bin/tools").is_file());
    assert!(tree
        .join("skills/repository/style-guide/SKILL.md")
        .is_file());
    let out = repo.by(&[
        "skills",
        "index",
        "--out",
        out_dir.to_str().unwrap(),
        "--skill",
        "nope",
    ]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("not a built-in skill"),
        "{}",
        stderr(&out)
    );

    // Usage: a turn that searched and opened through its tree.
    let search = "python3 $BRANCHYARD_ROOT/.branchyard/capabilities/*/.branchyard/tools/bin/tools";
    let prompt = format!("SH {search} search word document\nSH {search} show docx\nSH {search} search qzxvwk\nWRITE u.txt=1");
    let out = repo.by_agent(&["run", &prompt, "--name", "used"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let usage = repo.json(&["skills", "usage", "--json"]);
    assert_eq!(usage["searches"], 2, "{usage}");
    assert_eq!(usage["opens"], 1, "{usage}");
    assert_eq!(
        usage["searches_unopened"], 1,
        "the last search had no open: {usage}"
    );
    assert_eq!(usage["skills"][0]["id"], "docx", "{usage}");
    assert_eq!(usage["skills"][0]["opened"], 1);
    assert_eq!(usage["skills"][0]["found"], 1);
    let text = stdout(&repo.ok(&["skills", "usage", "--since", "1d"]));
    assert!(
        text.starts_with(
            "2 searches (1 with no open after), 1 open, 0 script runs in the last 1d\n"
        ),
        "{text}"
    );
    let log = stdout(&repo.ok(&["log", "used"]));
    assert!(log.contains("skill search (2 terms) → docx"), "{log}");
    assert!(log.contains("skill opened docx (level 2, "), "{log}");
    let json = repo.json(&["log", "used", "--json"]);
    let skill_events: Vec<&Value> = json
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["activity"] == "skill")
        .collect();
    assert_eq!(skill_events.len(), 3, "{json}");
    assert_eq!(skill_events[0]["skill"]["type"], "searched");
    assert_eq!(skill_events[1]["skill"]["type"], "opened");
    assert_eq!(skill_events[1]["skill"]["level"], 2);
    assert_eq!(skill_events[1]["skill"]["source"], "built_in");
    assert_eq!(skill_events[1]["skill"]["digest"], find("docx")["digest"]);

    // A harness on a branch may read the registry, not the record or a tree of its own.
    for refused in [
        vec!["skills", "usage"],
        // hygiene-allow: tmp refused before anything is written there
        vec!["skills", "index", "--out", "/tmp/nowhere"],
    ] {
        let out = repo.in_harness("used", &refused);
        assert!(!out.status.success(), "{refused:?}");
        assert!(stderr(&out).contains("cannot"), "{}", stderr(&out));
    }
    let out = repo.in_harness("used", &["skills", "list", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn aiplex_skills_cli_publish_share_pull_fork_ls_list_and_show() {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use branchyard::aiplex_sync::canonical_skill_bundle_digest;
    use branchyard_testkit::{MockHttp, Response};
    use serde_json::json;

    #[derive(Default)]
    struct PlexMock {
        bundles: BTreeMap<String, Value>,
        shares: Vec<(String, Value)>,
    }

    let state = Arc::new(Mutex::new(PlexMock::default()));
    let state_srv = state.clone();
    let mock = MockHttp::start(move |req| {
        if req.header("authorization") != Some("Bearer aiplex-cli-test-token-01") {
            return Response::json(401, &json!({"error": {"message": "unauthorized"}}))
                .header("X-Aiplex-Error-Code", "UNAUTHENTICATED");
        }
        let path_only = req
            .path
            .split_once('?')
            .map_or(req.path.as_str(), |(p, _)| p);
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let mut guard = state_srv.lock().unwrap();

        match (req.method.as_str(), path_only) {
            ("POST", "/ap/ide/skills") => {
                let id = body["id"].as_str().unwrap().to_owned();
                let files_arr = body["files"].as_array().unwrap();
                let pairs: Vec<(&str, &[u8])> = files_arr
                    .iter()
                    .map(|f| {
                        (
                            f["path"].as_str().unwrap(),
                            f["content"].as_str().unwrap().as_bytes(),
                        )
                    })
                    .collect();
                let digest = canonical_skill_bundle_digest(&pairs);
                let trust = json!({
                    "tier": "trusted",
                    "digest": digest,
                    "attested": true,
                    "quarantined": false,
                    "total_managed_uses": 18,
                    "deduplicated_uses": 14,
                    "distinct_principals": 6,
                    "distinct_non_owner_principals": 5,
                    "success_rate": 0.93,
                    "trust_score": 0.89
                });
                let bundle = json!({
                    "id": id,
                    "name": body["name"],
                    "description": body["description"],
                    "version": body["version"],
                    "digest": digest,
                    "visibility": body["visibility"],
                    "owner": {
                        "principal_id": "alice",
                        "group": body["owner"]["group"].as_str().unwrap_or(""),
                        "agent_id": body["owner"]["agent_id"].as_str().unwrap_or("")
                    },
                    "trust": trust,
                    "request_id": "req-cli-bundle-1",
                    "files": body["files"]
                });
                guard.bundles.insert(id.clone(), bundle.clone());
                Response::json(
                    201,
                    &json!({
                        "id": id,
                        "name": bundle["name"],
                        "version": bundle["version"],
                        "digest": bundle["digest"],
                        "visibility": bundle["visibility"],
                        "owner": bundle["owner"],
                        "trust": bundle["trust"],
                        "request_id": "req-cli-pub-1"
                    }),
                )
            }
            ("PUT", p) if p.starts_with("/ap/ide/skills/") && p.ends_with("/shares") => {
                let id = p
                    .trim_start_matches("/ap/ide/skills/")
                    .trim_end_matches("/shares")
                    .to_owned();
                guard.shares.push((id.clone(), body.clone()));
                Response::json(
                    200,
                    &json!({"id": id, "visibility": body["visibility"], "grants": body["grants"]}),
                )
            }
            ("GET", p) if p.starts_with("/ap/ide/skills/") && p.ends_with("/bundle") => {
                let id = p
                    .trim_start_matches("/ap/ide/skills/")
                    .trim_end_matches("/bundle");
                match guard.bundles.get(id) {
                    Some(b) => Response::json(200, b),
                    None => Response::json(404, &json!({"error": {"message": "not found"}})),
                }
            }
            ("POST", p) if p.starts_with("/ap/ide/skills/") && p.ends_with("/fork") => {
                let src_id = p
                    .trim_start_matches("/ap/ide/skills/")
                    .trim_end_matches("/fork");
                let new_id = body["new_id"].as_str().unwrap().to_owned();
                let mut forked = guard.bundles.get(src_id).cloned().unwrap();
                let mut files = forked["files"].as_array().cloned().unwrap();
                for f in &mut files {
                    if f["path"] == "SKILL.md" {
                        let c = f["content"].as_str().unwrap();
                        f["content"] = Value::String(c.replacen(
                            &format!("name: {src_id}"),
                            &format!("name: {new_id}"),
                            1,
                        ));
                    }
                }
                let pairs: Vec<(&str, &[u8])> = files
                    .iter()
                    .map(|f| {
                        (
                            f["path"].as_str().unwrap(),
                            f["content"].as_str().unwrap().as_bytes(),
                        )
                    })
                    .collect();
                let digest = canonical_skill_bundle_digest(&pairs);
                forked["id"] = Value::String(new_id.clone());
                forked["name"] = Value::String(new_id.clone());
                forked["digest"] = Value::String(digest.clone());
                forked["trust"]["digest"] = Value::String(digest.clone());
                forked["files"] = Value::Array(files);
                guard.bundles.insert(new_id.clone(), forked.clone());
                Response::json(
                    201,
                    &json!({
                        "id": new_id,
                        "name": new_id,
                        "version": forked["version"],
                        "digest": digest,
                        "visibility": body.get("visibility").cloned().unwrap_or_else(|| json!("private")),
                        "owner": forked["owner"],
                        "trust": forked["trust"]
                    }),
                )
            }
            _ => Response::json(404, &json!({"error": {"message": "unhandled route"}})),
        }
    });

    let repo = Repo::without_skills();
    let tok_file = repo.dir.join("plex.tok");
    fs::write(&tok_file, "aiplex-cli-test-token-01\n").unwrap();
    fs::write(
        repo.root.join("branchyard.toml"),
        format!(
            "[secrets]\nAIPLEX_TOKEN = \"@{}\"\n\n\
             [models.backends.plex]\napi = \"anthropic\"\ncontrol_plane = \"aiplex\"\n\
             url = \"{}/ap/ide\"\nkey = \"AIPLEX_TOKEN\"\n\n\
             [[models.routes]]\nmodel = \"*\"\nbackends = [\"plex\"]\n\n\
             [skills]\nbackend = \"plex\"\nmin_trust_tier = \"trusted\"\nmin_verified_uses = 10\n",
            tok_file.display(),
            mock.url()
        ),
    )
    .unwrap();
    repo.ok(&["config", "trust"]);

    // Create a local skill bundle to publish.
    let bundle_dir = repo.dir.join("mig-check");
    fs::create_dir_all(&bundle_dir).unwrap();
    fs::write(
        bundle_dir.join("SKILL.md"),
        "---\nname: mig-check\ndescription: Audit schema migrations safely.\n---\n\nCheck lock timeouts.\n",
    )
    .unwrap();

    // 1. Publish with --visibility shared, --group eng, --agent reviewer, --share ...
    let pub_json = repo.json(&[
        "skills",
        "publish",
        bundle_dir.to_str().unwrap(),
        "--version",
        "1.2.0",
        "--visibility",
        "shared",
        "--group",
        "eng",
        "--agent",
        "reviewer",
        "--share",
        "group:eng:read,use",
        "--json",
    ]);
    assert_eq!(pub_json["id"], "mig-check", "{pub_json}");
    assert_eq!(pub_json["version"], "1.2.0");
    assert_eq!(pub_json["visibility"], "shared");
    assert_eq!(pub_json["owner"]["group"], "eng");
    assert_eq!(pub_json["owner"]["agent_id"], "reviewer");

    // 2. Share with --visibility tenant and --grant principal:bob:read,use,fork
    let share_json = repo.json(&[
        "skills",
        "share",
        "mig-check",
        "--visibility",
        "tenant",
        "--grant",
        "principal:bob:read,use,fork",
        "--json",
    ]);
    assert_eq!(share_json["id"], "mig-check");
    assert_eq!(share_json["visibility"], "tenant");
    assert_eq!(state.lock().unwrap().shares.len(), 1);

    // 3. Pull into `.branchyard/aiplex-skills/mig-check`
    let pull_json = repo.json(&["skills", "pull", "mig-check", "--json"]);
    assert_eq!(pull_json["label"], "aiplex:mig-check", "{pull_json}");
    assert_eq!(pull_json["trust"]["tier"], "trusted");
    assert_eq!(pull_json["trust"]["deduplicated_uses"], 14);
    assert!(repo
        .root
        .join(".branchyard/aiplex-skills/mig-check/aiplex-meta.json")
        .is_file());
    // Tracked git status stays clean because `.branchyard/` is ignored.
    let status = repo.git(&["status", "--porcelain"]);
    assert!(
        !status.contains("aiplex-skills"),
        "cached skills must not pollute git: {status}"
    );

    // 4. Fork `mig-check` -> `team-mig-check`
    let fork_json = repo.json(&[
        "skills",
        "fork",
        "mig-check",
        "team-mig-check",
        "--visibility",
        "shared",
        "--json",
    ]);
    assert_eq!(fork_json["forked_from"], "mig-check", "{fork_json}");
    assert_eq!(fork_json["label"], "aiplex:team-mig-check", "{fork_json}");

    // 5. `by skills ls` (text + JSON), `by skills list --source aiplex`, and `by skills show`
    let ls_text = stdout(&repo.ok(&["skills", "ls"]));
    assert!(ls_text.contains("aiplex:mig-check"), "{ls_text}");
    assert!(ls_text.contains("tier=trusted"), "{ls_text}");
    assert!(ls_text.contains("uses=14"), "{ls_text}");
    assert!(ls_text.contains("principals=6"), "{ls_text}");
    assert!(ls_text.contains("owner=alice"), "{ls_text}");

    let ls_json = repo.json(&["skills", "ls", "--json"]);
    assert_eq!(
        ls_json["aiplex"]["skills"].as_array().unwrap().len(),
        2,
        "{ls_json}"
    );

    let list_aiplex = repo.json(&["skills", "list", "--source", "aiplex", "--json"]);
    let arr = list_aiplex["skills"].as_array().unwrap();
    assert_eq!(arr.len(), 2, "{list_aiplex}");
    assert_eq!(arr[0]["label"], "aiplex:mig-check");
    assert_eq!(arr[0]["trust"]["tier"], "trusted");
    assert_eq!(arr[0]["owner"]["group"], "eng");

    let show_text = stdout(&repo.ok(&["skills", "show", "aiplex:mig-check"]));
    assert!(
        show_text.contains("trust        tier=trusted"),
        "{show_text}"
    );
    assert!(
        show_text.contains("owner        alice group:eng agent:reviewer"),
        "{show_text}"
    );

    // 6. Harness on a branch cannot pull/share/fork into host cache.
    for args in [
        vec!["skills", "pull", "mig-check"],
        vec!["skills", "share", "mig-check", "--visibility", "shared"],
        vec!["skills", "fork", "mig-check", "other-name"],
    ] {
        let out = repo.in_harness("b1", &args);
        assert!(!out.status.success(), "{args:?}");
        assert!(stderr(&out).contains("cannot"), "{}", stderr(&out));
    }
}
