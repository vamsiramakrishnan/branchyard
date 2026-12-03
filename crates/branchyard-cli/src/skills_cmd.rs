//! `by skills ls|trust|untrust|add|remove`, and the decisions every new
//! local branch takes about its repository's skills and your own. See
//! docs/knowledge-skills.md.
//!
//! `ls` shows the built-in skills, the repository's
//! (`.agents/skills/<name>/SKILL.md`) at HEAD with whether you trusted
//! them, and your own (`~/.config/branchyard/skills/<name>/`, the local
//! `user` source) with any withheld by name; with a branch, or inside a
//! harness for its own, the set fixed when that branch was created, staged
//! or withheld and why. `trust` records the set digest at HEAD; `untrust`
//! forgets it. `add` copies a skill directory into your folder and `remove`
//! deletes one; a harness on a branch can do neither.
//!
//! Trust is per user, per repository root and per set digest, kept in the
//! trust file `by workspace trust` uses (`trusted-workspaces.json`, or
//! `BRANCHYARD_TRUST_FILE`), in its `skills` map. A new branch stages the
//! repository's skills at its base commit only when their set digest is
//! the one trusted ([`gate`]); a change withholds them until trusted again.
//! A harness on a branch (`BRANCHYARD_BRANCH` set) can never trust them,
//! and a server stages them only when its operator allows them
//! (`allow_repository_skills`), so `--remote` is refused.

use std::path::{Path, PathBuf};

use branchyard::registry::{self, SkillRecord, SkillState};
use branchyard::skills::{self, Found, RepositorySet, UserSet, REPOSITORY_SKILLS};
use branchyard::skills::{SkillEntry, Source};
use branchyard::{BranchSkills, SkillGate, Yard};
use branchyard_workspace::Git;
use serde::Serialize;
use serde_json::{json, Value};

use crate::args::SkillsAction;
use crate::commands::{self, print, Failure, Outcome, Target};
use crate::errors::Report;
use crate::setup_cmd::plural;
use crate::workspace_cmd::{self, in_harness, TrustSection};

/// What a person decided about the repository's skills at HEAD.
enum Trust {
    Trusted,
    Untrusted,
    /// Trusted once, as set `trusted`, and changed since.
    Changed {
        trusted: String,
    },
}

/// The repository's skills at HEAD, and what was decided about them.
enum AtHead {
    /// No skill directory.
    Nothing,
    /// Skills that cannot be used, and why.
    Refused(String),
    Skills {
        set: RepositorySet,
        trust: Trust,
    },
}

/// One skill as `ls` lists it; its description only when read from a
/// commit, as a branch's record keeps none.
#[derive(Serialize)]
struct Listed {
    label: String,
    name: String,
    digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

impl Listed {
    fn new(entry: &SkillEntry, description: Option<&str>) -> Listed {
        Listed {
            label: entry.label(),
            name: entry.name.clone(),
            digest: entry.digest.clone(),
            description: description.map(str::to_owned),
        }
    }

    fn at_head(set: &RepositorySet) -> Vec<Listed> {
        set.skills
            .iter()
            .map(|skill| Listed::new(&skill.entry(Source::Repository), Some(&skill.description)))
            .collect()
    }

    fn fixed(skills: &BranchSkills) -> Vec<Listed> {
        skills
            .entries
            .iter()
            .map(|e| Listed::new(e, None))
            .collect()
    }
}

/// The trust file's key for the repository at `root`.
fn key(root: &Path) -> String {
    workspace_cmd::canonical(root).display().to_string()
}

/// The first 12 characters of a digest or commit.
fn short(text: &str) -> &str {
    text.get(..12).unwrap_or(text)
}

/// Your own skills folder: `skills/` beside the user configuration file
/// (`~/.config/branchyard/skills/`).
pub(crate) fn user_skills_dir() -> PathBuf {
    skills::user_dir(&crate::setup_io::user_file())
}

/// The folder a branch created here reads your own skills from: yours,
/// outside any branch; none for a harness on a branch, whose children
/// inherit their parent's.
pub(crate) fn user_skills_for_new_branch() -> Option<PathBuf> {
    match in_harness() {
        Some(_) => None,
        None => Some(user_skills_dir()),
    }
}

fn at_head(root: &Path) -> Result<AtHead, Failure> {
    Ok(match skills::read(root, "HEAD")? {
        Found::Nothing => AtHead::Nothing,
        Found::Refused(why) => AtHead::Refused(why),
        Found::Skills(set) => {
            let trust = match workspace_cmd::trusted_digest(TrustSection::Skills, &key(root))? {
                Some(digest) if digest == set.digest => Trust::Trusted,
                Some(digest) => Trust::Changed { trusted: digest },
                None => Trust::Untrusted,
            };
            AtHead::Skills { set, trust }
        }
    })
}

/// Whether a new branch of the repository at `root` stages its skills:
/// the set digest you trusted, or withheld and why. A harness can never
/// trust them, and a trust file that cannot be read withholds them rather
/// than stopping the run (`by skills ls` reports it).
pub(crate) fn gate(root: &Path) -> SkillGate {
    if in_harness().is_some() {
        return SkillGate::Withheld(
            "a harness running on a branch cannot trust repository skills; a person trusts \
             them with by skills trust, outside any branch"
                .into(),
        );
    }
    match workspace_cmd::trusted_digest(TrustSection::Skills, &key(root)) {
        Ok(Some(digest)) => SkillGate::Trusted(digest),
        Ok(None) => SkillGate::Withheld(
            "you have not trusted this repository's skills; review them with by skills ls, \
             then run by skills trust"
                .into(),
        ),
        Err(failure) => SkillGate::Withheld(format!(
            "your trust decisions could not be read ({failure}); by skills ls says why"
        )),
    }
}

/// `by skills ACTION`.
pub fn main(target: &Target, action: &SkillsAction, json: bool) -> Outcome {
    if let Target::Remote(_) = target {
        return Err(Report::usage(
            "by skills reads a local repository's skills and your trust decisions; a server \
             stages a repository's skills only when its operator allows them \
             (allow_repository_skills)",
        )
        .next("run by skills without --remote")
        .into());
    }
    match action {
        SkillsAction::Ls { branch } => {
            let yard = commands::open()?;
            match branch.clone().or_else(in_harness) {
                Some(branch) => ls_branch(&yard, &branch, json),
                None => ls_here(&yard, json),
            }
        }
        SkillsAction::Trust => trust(json),
        SkillsAction::Untrust => untrust(json),
        SkillsAction::Add { path, name } => add(path, name.as_deref(), json),
        SkillsAction::Remove { name } => remove(name, json),
        SkillsAction::List { source, state } => list(source.as_deref(), state.as_deref(), json),
        SkillsAction::Pull {
            name,
            version,
            digest,
            backend,
        } => pull(
            name,
            version.as_deref(),
            digest.as_deref(),
            backend.as_deref(),
            json,
        ),
        SkillsAction::Publish {
            path,
            name,
            version,
            visibility,
            group,
            agent,
            shares,
            backend,
        } => publish(
            PublishCmd {
                path,
                name: name.as_deref(),
                version,
                visibility,
                group: group.as_deref(),
                agent: agent.as_deref(),
                shares,
                backend: backend.as_deref(),
            },
            json,
        ),
        SkillsAction::Share {
            name,
            visibility,
            grants,
            backend,
        } => share(
            name,
            visibility.as_deref(),
            grants,
            backend.as_deref(),
            json,
        ),
        SkillsAction::Fork {
            name,
            new_name,
            version,
            visibility,
            backend,
        } => fork(
            name,
            new_name,
            version.as_deref(),
            visibility.as_deref(),
            backend.as_deref(),
            json,
        ),
        SkillsAction::Search {
            words,
            plain,
            limit,
        } => search(words, *plain, *limit, json),
        SkillsAction::Show { id, references } => show(id, *references, json),
        SkillsAction::Usage { since } => usage(*since, json),
        SkillsAction::Index { out, skills } => index(out, skills, json),
    }
}

// ---------------------------------------------------------------------------
// The registry (docs/skill-registry.md, R2): list, search, show, usage, index.
// ---------------------------------------------------------------------------

/// The skills a turn started here may see: the repository's set at HEAD
/// with whether a turn would mount it, the person's own folder, and shared
/// AIPlex skills cached under `.branchyard/aiplex-skills/`.
struct Here {
    root: PathBuf,
    repository: Option<(RepositorySet, Option<String>)>,
    user: UserSet,
    aiplex: branchyard::AiplexSet,
}

impl Here {
    fn read() -> Result<Here, Failure> {
        let yard = commands::open()?;
        let root = workspace_cmd::canonical(yard.root());
        let repository = match at_head(&root)? {
            AtHead::Nothing => None,
            AtHead::Refused(reason) => {
                eprintln!("by: the repository's skills at HEAD are refused: {reason}");
                None
            }
            AtHead::Skills { set, trust } => {
                let withheld = match trust {
                    Trust::Trusted => None,
                    Trust::Untrusted => Some(
                        "you have not trusted this repository's skills; review them with by \
                         skills ls, then run by skills trust"
                            .to_owned(),
                    ),
                    Trust::Changed { trusted } => Some(format!(
                        "changed since you trusted set {}; review them, then by skills trust",
                        short(&trusted)
                    )),
                };
                Some((set, withheld))
            }
        };
        let repo_skills = repository
            .as_ref()
            .map(|(set, withheld)| registry::RepositorySkills {
                set,
                withheld: withheld.as_deref(),
            });
        let user = registry::user_skills(&user_skills_dir(), repo_skills);
        let aiplex = registry::aiplex_skills(
            &branchyard::aiplex_sync::cache_dir(&root),
            &yard.skills_policy(),
            repo_skills,
            Some(&user),
        );
        Ok(Here {
            root,
            repository,
            user,
            aiplex,
        })
    }

    fn repository(&self) -> Option<registry::RepositorySkills<'_>> {
        self.repository
            .as_ref()
            .map(|(set, withheld)| registry::RepositorySkills {
                set,
                withheld: withheld.as_deref(),
            })
    }

    /// The trusted set, which a turn stages; `None` for one it withholds.
    fn staged(&self) -> Option<&RepositorySet> {
        match &self.repository {
            Some((set, None)) => Some(set),
            _ => None,
        }
    }

    fn records(&self) -> Result<Vec<SkillRecord>, Failure> {
        Ok(registry::records_with_aiplex(
            self.repository(),
            Some(&self.user),
            Some(&self.aiplex),
        )?)
    }

    /// The tree a turn here would mount, under a scratch home, with `chosen`
    /// named (`None`: every built-in skill).
    fn tree(&self, out: &Path, chosen: Option<&[String]>) -> Result<registry::Index, Failure> {
        registry::write_index_with_aiplex(
            out,
            chosen,
            self.staged(),
            Some(&self.user),
            Some(&self.aiplex),
        )
        .map_err(|e| match e {
            branchyard::Error::State(why) if why.contains("is not a built-in skill") => {
                Report::usage(why)
                    .next("by skills list --source built_in names the built-in skills")
                    .into()
            }
            other => other.into(),
        })
    }
}

/// `by skills list [--source S] [--state S]`.
fn list(source: Option<&str>, state: Option<&str>, json: bool) -> Outcome {
    let here = Here::read()?;
    let records: Vec<SkillRecord> = here
        .records()?
        .into_iter()
        .filter(|r| source.is_none_or(|s| r.source.as_str() == s))
        .filter(|r| state.is_none_or(|s| r.state.as_str() == s))
        .collect();
    if json {
        return print(&to_json(&json!({
            "root": here.root,
            "skills": records,
        })));
    }
    let width = records
        .iter()
        .map(|r| r.label.len())
        .max()
        .unwrap_or(5)
        .max(5);
    let mut text = format!(
        "{:<width$}  {:<10}  {:<9}  {:<12}  description\n",
        "skill", "source", "state", "digest"
    );
    for r in &records {
        let desc = match (&r.trust, &r.owner) {
            (Some(trust), owner) => {
                let owner_note = owner
                    .as_ref()
                    .filter(|o| !o.is_empty())
                    .map(|o| format!(", owner={}", o.display_label()))
                    .unwrap_or_default();
                format!(
                    "{} [tier={}, uses={}, principals={}{owner_note}]",
                    r.description, trust.tier, trust.deduplicated_uses, trust.distinct_principals
                )
            }
            (None, _) => r.description.clone(),
        };
        text.push_str(&format!(
            "{:<width$}  {:<10}  {:<9}  {:<12}  {desc}\n",
            r.label,
            r.source.as_str(),
            r.state.as_str(),
            short(&r.digest),
        ));
        if let Some(reason) = &r.reason {
            text.push_str(&format!("{:<width$}  {reason}\n", ""));
        }
    }
    let ready = records
        .iter()
        .filter(|r| r.state == SkillState::Ready)
        .count();
    text.push_str(&format!(
        "{} ready of {}: a turn started here mounts the ready skills where linking is free and \
         names the chosen ones in its index; the rest are found by search\n",
        ready,
        plural(records.len(), "skill")
    ));
    print(&text)
}

/// `by skills search WORDS... [--plain] [--limit N]`.
fn search(words: &[String], plain: bool, limit: usize, json: bool) -> Outcome {
    let here = Here::read()?;
    // The tree `search` ranks over: a fresh private directory (0700, a name
    // nothing else holds), removed when it drops.
    let scratch = tempfile::Builder::new()
        .prefix("by-skills-search-")
        .tempdir()
        .map_err(|e| {
            Report::new("io", format!("could not make a scratch directory: {e}"))
                .next("check the temporary directory's permissions")
        })?;
    let index = here.tree(scratch.path(), None)?;
    let hits = registry::search(&index.tree, words, limit, plain)?;
    if hits.is_empty() {
        return Err(Report::new(
            "unknown_skill",
            format!(
                "no skill, reference or helper matches {:?} among the {} a turn here mounts",
                words.join(" "),
                plural(index.chosen.len() + index.mounted.len(), "skill")
            ),
        )
        .next("by skills list")
        .into());
    }
    if json {
        return print(&to_json(&json!({
            "words": words,
            "plain": plain,
            "mounted": index.chosen.len() + index.mounted.len(),
            "hits": hits,
        })));
    }
    let mut text = String::new();
    for hit in &hits {
        text.push_str(&format!("{:<10} {}", hit.kind, hit.id));
        if !hit.description.is_empty() {
            text.push_str(&format!(": {}", hit.description));
        }
        text.push('\n');
    }
    print(&text)
}

/// `by skills show ID [--references]`.
fn show(id: &str, references: bool, json: bool) -> Outcome {
    let here = Here::read()?;
    let record = here
        .records()?
        .into_iter()
        .find(|r| r.label == id || r.label.strip_prefix("skill:") == Some(id))
        .ok_or_else(|| {
            Report::new("unknown_skill", format!("no skill {id} here")).next(
                "by skills list names them as a tree does: pptx, repository:NAME, user:NAME, aiplex:NAME",
            )
        })?;
    if json {
        let mut value = serde_json::to_value(&record).unwrap_or_default();
        if let Some(object) = value.as_object_mut().filter(|_| !references) {
            object.remove("references");
        }
        return print(&to_json(&value));
    }
    let mut text = format!(
        "skill        {}\nsource       {}\nstate        {}\ndigest       {}\ndescription  {}\nfiles        {} ({} bytes)\n",
        record.label,
        record.source.as_str(),
        record.state.as_str(),
        record.digest,
        record.description,
        record.files,
        record.size
    );
    if let Some(version) = &record.version {
        text.push_str(&format!("version      {version}\n"));
    }
    if let Some(adig) = &record.aiplex_digest {
        text.push_str(&format!("aiplex       {adig}\n"));
    }
    if let Some(owner) = record.owner.as_ref().filter(|o| !o.is_empty()) {
        text.push_str(&format!("owner        {}\n", owner.display_label()));
    }
    if let Some(vis) = &record.visibility {
        text.push_str(&format!("visibility   {vis}\n"));
    }
    if let Some(trust) = &record.trust {
        text.push_str(&format!(
            "trust        tier={}, deduplicated_uses={}, distinct_principals={}, attested={}\n",
            trust.tier, trust.deduplicated_uses, trust.distinct_principals, trust.attested
        ));
    }
    if let Some(reason) = &record.reason {
        text.push_str(&format!("reason       {reason}\n"));
    }
    if references {
        match record.references.is_empty() {
            true => text.push_str("references   none\n"),
            false => {
                text.push_str(&format!(
                    "references   {} (bin/tools show {}/references/FILE.md prints one)\n",
                    plural(record.references.len(), "file"),
                    record.label
                ));
                for reference in &record.references {
                    text.push_str(&format!("  {reference}\n"));
                }
            }
        }
    }
    print(&text)
}

/// `by skills usage [--since WINDOW]`.
fn usage(since: Option<std::time::Duration>, json: bool) -> Outcome {
    refuse_in_harness("read the record of every branch's skill use")?;
    let yard = commands::open()?;
    let since_ms = since.map(|window| {
        branchyard_support::time::now_ms()
            .saturating_sub(u64::try_from(window.as_millis()).unwrap_or(u64::MAX))
    });
    let usage = registry::usage(&yard, since_ms)?;
    if json {
        return print(&to_json(&serde_json::to_value(&usage).unwrap_or_default()));
    }
    let mut text = format!(
        "{} ({} with no open after), {}, {}{}\n",
        match usage.searches {
            1 => "1 search".to_owned(),
            n => format!("{n} searches"),
        },
        usage.searches_unopened,
        plural(usize::try_from(usage.opens).unwrap_or(usize::MAX), "open"),
        plural(
            usize::try_from(usage.invocations).unwrap_or(usize::MAX),
            "script run"
        ),
        match since {
            Some(window) => format!(
                " in the last {}",
                branchyard_support::time::human_duration(window)
            ),
            None => String::new(),
        }
    );
    if !usage.skills.is_empty() {
        let width = usage
            .skills
            .iter()
            .map(|s| s.id.len())
            .max()
            .unwrap_or(5)
            .max(5);
        text.push_str(&format!(
            "{:<width$}  {:>5}  {:>6}  {:>7}\n",
            "skill", "found", "opened", "scripts"
        ));
        for skill in &usage.skills {
            text.push_str(&format!(
                "{:<width$}  {:>5}  {:>6}  {:>7}\n",
                skill.id, skill.found, skill.opened, skill.invoked
            ));
        }
    }
    print(&text)
}

/// `by skills index --out DIR [--skill NAME]...`.
fn index(out: &Path, chosen: &[String], json: bool) -> Outcome {
    refuse_in_harness("write a tool tree outside its turn")?;
    let here = Here::read()?;
    let index = here.tree(out, (!chosen.is_empty()).then_some(chosen))?;
    if json {
        return print(&to_json(&serde_json::to_value(&index).unwrap_or_default()));
    }
    print(&format!(
        "wrote {}: {} named in INDEX.md, {} mounted and counted\nrank it: python3 tools/skill_eval.py rank --tree {}\n",
        index.tree.display(),
        plural(index.chosen.len(), "chosen skill"),
        index.mounted.len(),
        index.tree.display()
    ))
}

/// `by skills add PATH [--name NAME]`: copy the skill directory into your
/// folder, replacing one of the same name.
fn add(path: &Path, name: Option<&str>, json: bool) -> Outcome {
    refuse_in_harness("add a skill to your folder")?;
    let skill_md = path.join("SKILL.md");
    let text = std::fs::read_to_string(&skill_md).map_err(|e| {
        Report::usage(format!(
            "{} is not a skill directory: {}: {e}",
            path.display(),
            skill_md.display()
        ))
        .next("point at the directory holding SKILL.md")
    })?;
    let front = skills::frontmatter(&text).map_err(|why| {
        Report::usage(format!("{}: SKILL.md {why}", path.display()))
            .next("give SKILL.md frontmatter with a name and a description")
    })?;
    let name = name.unwrap_or(&front.name);
    if skills::reserved(name) {
        return Err(Report::usage(format!(
            "{name} is a built-in skill's name, which is reserved"
        ))
        .next("install it under another name with --name")
        .into());
    }
    let skill = match name == front.name {
        true => skills::read_directory(name, path),
        // Installed under another name: the frontmatter is rewritten to it.
        false => skills::read_directory(&front.name, path).and_then(|skill| {
            let files = skill
                .files
                .into_iter()
                .map(|(file, content)| match file.as_str() {
                    "SKILL.md" => (file, rename_frontmatter(&content, &front.name, name)),
                    _ => (file, content),
                })
                .collect();
            skills::Skill::new(name, files)
        }),
    }
    .map_err(|why| Report::usage(why).next("fix the skill, then by skills add again"))?;
    let dir = user_skills_dir();
    let target = dir.join(&skill.name);
    let replaced = target.exists();
    let fail = |what: &str, e: std::io::Error| {
        Report::new("io", format!("could not {what} {}: {e}", target.display()))
            .next("check the folder's permissions")
    };
    install(&dir, &skill.name, &skill.files).map_err(|(what, e)| fail(what, e))?;
    let entry = skill.entry(Source::User);
    if json {
        return print(&to_json(&json!({
            "name": skill.name,
            "label": entry.label(),
            "digest": skill.digest,
            "description": skill.description,
            "dir": target,
            "replaced": replaced,
        })));
    }
    print(&format!(
        "{} {} ({}) in {}: {}\nnew branches you start here stage it, after the repository's \
         skills and before the built-in ones\n",
        if replaced { "replaced" } else { "added" },
        entry.label(),
        short(&skill.digest),
        target.display(),
        skill.description
    ))
}

/// Put `files` in `dir/name`, replacing a skill of that name. The new
/// skill is written whole to a sibling directory first and moved into
/// place; the old one is removed only once that worked, so a failure
/// leaves the old skill as it was. The error says which step failed.
fn install(
    dir: &Path,
    name: &str,
    files: &[(String, String)],
) -> Result<(), (&'static str, std::io::Error)> {
    let target = dir.join(name);
    let staging = dir.join(format!(".{name}.new"));
    let old = dir.join(format!(".{name}.old"));
    let clear = |path: &Path| match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(("replace", e)),
        _ => Ok(()),
    };
    clear(&staging)?;
    clear(&old)?;
    let written = (|| {
        for (file, content) in files {
            let file = staging.join(file);
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent).map_err(|e| ("create", e))?;
            }
            std::fs::write(&file, content).map_err(|e| ("write", e))?;
        }
        Ok(())
    })();
    if let Err(failure) = written {
        branchyard_support::best_effort(
            "remove the staging directory",
            std::fs::remove_dir_all(&staging),
        );
        return Err(failure);
    }
    let had_old = std::fs::symlink_metadata(&target).is_ok();
    if had_old {
        std::fs::rename(&target, &old).map_err(|e| ("replace", e))?;
    }
    if let Err(e) = std::fs::rename(&staging, &target) {
        if had_old {
            branchyard_support::best_effort(
                "restore the old skill",
                std::fs::rename(&old, &target),
            );
        }
        return Err(("replace", e));
    }
    clear(&old)
}

/// `text`, a `SKILL.md`, with its frontmatter `name: from` line naming `to`.
fn rename_frontmatter(text: &str, from: &str, to: &str) -> String {
    let mut out = String::new();
    let mut in_front = false;
    let mut renamed = false;
    for (at, line) in text.split_inclusive('\n').enumerate() {
        let trimmed = line.trim_end();
        if at == 0 && trimmed == "---" {
            in_front = true;
        } else if in_front && matches!(trimmed, "---" | "...") {
            in_front = false;
        } else if in_front && !renamed {
            let value = line.strip_prefix("name:").map(str::trim);
            if value.is_some_and(|v| v.trim_matches(['"', '\'']) == from) {
                out.push_str(&format!("name: {to}\n"));
                renamed = true;
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

/// `by skills remove NAME`: delete the skill from your folder.
fn remove(name: &str, json: bool) -> Outcome {
    refuse_in_harness("remove a skill from your folder")?;
    let dir = user_skills_dir();
    if let Err(why) = skills::Skill::new(name, Vec::new()) {
        if why.contains("is not a skill name") {
            return Err(Report::usage(why)
                .next("by skills ls lists your skills under user")
                .into());
        }
    }
    let target = dir.join(name);
    if !target.join("SKILL.md").is_file() {
        return Err(
            Report::usage(format!("no skill {name} in {}", dir.display()))
                .next("by skills ls lists your skills under user")
                .into(),
        );
    }
    std::fs::remove_dir_all(&target).map_err(|e| {
        Report::new("io", format!("could not remove {}: {e}", target.display()))
            .next("check the folder's permissions")
    })?;
    if json {
        return print(&to_json(
            &json!({ "name": name, "dir": target, "removed": true }),
        ));
    }
    print(&format!(
        "removed user:{name} from {}; new branches you start here no longer stage it\n",
        dir.display()
    ))
}

/// A harness on a branch decides nothing about what a turn may see.
fn refuse_in_harness(what: &str) -> Result<(), Failure> {
    match in_harness() {
        Some(_) => Err(Report::new(
            "denied",
            format!(
                "a harness running on a branch cannot {what}; what a turn may see is decided by \
                 people, outside any branch"
            ),
        )
        .next("run the command in your own terminal")
        .into()),
        None => Ok(()),
    }
}

/// Your own skills as a new branch here would read them, for `ls`.
fn user_here(json: bool, dir: &Path) -> (Value, String) {
    let set: UserSet = skills::read_user(dir);
    let listed: Vec<Listed> = set
        .skills
        .iter()
        .map(|skill| Listed::new(&skill.entry(Source::User), Some(&skill.description)))
        .collect();
    let value = match json {
        true => json!({ "dir": dir, "skills": listed, "withheld": set.withheld }),
        false => Value::Null,
    };
    let mut text = match listed.is_empty() && set.withheld.is_empty() {
        true => format!(
            "user        none: no {}/<name>/SKILL.md (by skills add PATH, by memory add --mine)\n",
            dir.display()
        ),
        false => format!(
            "user        {} in {}\n",
            plural(listed.len(), "skill"),
            dir.display()
        ),
    };
    text.push_str(&skill_lines(&listed));
    for withheld in &set.withheld {
        text.push_str(&format!(
            "  withheld {}: {}\n",
            withheld.name, withheld.reason
        ));
    }
    (value, text)
}

fn to_json(value: &Value) -> String {
    format!("{value:#}\n")
}

/// Say on standard error when `.agents/skills` has changes not committed:
/// only committed skills count. Whether it has.
fn note_uncommitted(root: &Path) -> Result<bool, Failure> {
    let status = Git::new(root)
        .args(["status", "--porcelain", "--", REPOSITORY_SKILLS])
        .run()
        .map_err(|e| {
            Report::new(
                "git",
                format!("could not read the status of {REPOSITORY_SKILLS}: {e}"),
            )
        })?;
    let uncommitted = !status.trim().is_empty();
    if uncommitted {
        eprintln!("by: {REPOSITORY_SKILLS} has uncommitted changes; only committed skills count");
    }
    Ok(uncommitted)
}

/// The built-in skills' line: how many, and their names.
fn built_in_line(built_in: &[SkillEntry]) -> String {
    let names: Vec<&str> = built_in.iter().map(|e| e.name.as_str()).collect();
    format!(
        "built-in    {} skills: {}\n",
        built_in.len(),
        names.join(", ")
    )
}

/// One indented line per skill: its label, short digest and, when known,
/// its description.
fn skill_lines(skills: &[Listed]) -> String {
    let width = skills.iter().map(|s| s.label.len()).max().unwrap_or(0);
    skills
        .iter()
        .map(|s| {
            let line = format!("  {:<width$}  {}", s.label, short(&s.digest));
            match &s.description {
                Some(text) => format!("{line}  {text}\n"),
                None => format!("{line}\n"),
            }
        })
        .collect()
}

/// Shared AIPlex skills cached under `.branchyard/aiplex-skills/`, for `ls`.
fn aiplex_here(
    json: bool,
    dir: &Path,
    policy: &branchyard::aiplex_sync::SkillsTrustPolicy,
) -> (Value, String) {
    let set = skills::read_aiplex(dir, policy);
    let skills_json: Vec<Value> = set
        .skills
        .iter()
        .map(|item| {
            let entry = item.entry();
            json!({
                "label": entry.label(),
                "name": entry.name,
                "digest": entry.digest,
                "aiplex_digest": item.meta.aiplex_digest,
                "version": item.meta.version,
                "description": item.skill.description,
                "owner": item.meta.owner,
                "visibility": item.meta.visibility,
                "trust": item.meta.trust,
            })
        })
        .collect();
    let mut withheld_all = set.withheld.clone();
    for tampered in &set.tampered {
        withheld_all.push(skills::WithheldSkill {
            name: tampered.name.clone(),
            reason: tampered.reason.clone(),
        });
    }
    let value = match json {
        true => json!({
            "dir": dir,
            "skills": skills_json,
            "withheld": withheld_all,
        }),
        false => Value::Null,
    };
    let mut text = match set.skills.is_empty() && withheld_all.is_empty() {
        true => format!(
            "aiplex      none: no {}/<name>/SKILL.md (by skills pull NAME)\n",
            dir.display()
        ),
        false => format!(
            "aiplex      {} in {}\n",
            plural(set.skills.len(), "skill"),
            dir.display()
        ),
    };
    let width = set
        .skills
        .iter()
        .map(|s| s.entry().label().len())
        .max()
        .unwrap_or(0);
    for item in &set.skills {
        let label = item.entry().label();
        let owner_part = item
            .meta
            .owner
            .as_ref()
            .filter(|o| !o.is_empty())
            .map(|o| format!(", owner={}", o.display_label()))
            .unwrap_or_default();
        let trust_part = match &item.meta.trust {
            Some(t) => format!(
                " [tier={}, uses={}, principals={}{owner_part}]",
                t.tier, t.deduplicated_uses, t.distinct_principals
            ),
            None if !owner_part.is_empty() => format!(" [{}]", owner_part.trim_start_matches(", ")),
            None => String::new(),
        };
        text.push_str(&format!(
            "  {:<width$}  {}  {}{trust_part}\n",
            label,
            short(&item.skill.digest),
            item.skill.description
        ));
    }
    for withheld in &withheld_all {
        text.push_str(&format!(
            "  withheld {}: {}\n",
            withheld.name, withheld.reason
        ));
    }
    (value, text)
}

fn ls_here(yard: &Yard, json: bool) -> Outcome {
    let root = workspace_cmd::canonical(yard.root());
    let uncommitted = note_uncommitted(&root)?;
    let built_in = skills::built_in()?;
    let head = at_head(&root)?;
    let trust_file = workspace_cmd::trust_file();
    let user_dir = user_skills_dir();
    let (user_json, user_text) = user_here(json, &user_dir);
    let aiplex_dir = branchyard::aiplex_sync::cache_dir(&root);
    let (aiplex_json, aiplex_text) = aiplex_here(json, &aiplex_dir, &yard.skills_policy());
    if json {
        let repository = match &head {
            AtHead::Nothing => json!({ "state": "none", "skills": [] }),
            AtHead::Refused(reason) => {
                json!({ "state": "refused", "reason": reason, "skills": [] })
            }
            AtHead::Skills { set, trust } => {
                let (state, trusted_set) = match trust {
                    Trust::Trusted => ("trusted", None),
                    Trust::Untrusted => ("untrusted", None),
                    Trust::Changed { trusted } => ("changed", Some(trusted)),
                };
                let mut value = json!({
                    "state": state,
                    "commit": set.commit,
                    "set": set.digest,
                    "skills": Listed::at_head(set),
                });
                if let Some(trusted) = trusted_set {
                    value["trusted_set"] = json!(trusted);
                }
                value
            }
        };
        return print(&to_json(&json!({
            "root": root,
            "built_in": built_in,
            "repository": repository,
            "user": user_json,
            "aiplex": aiplex_json,
            "uncommitted": uncommitted,
            "trust_file": trust_file,
        })));
    }
    let mut text = format!("root        {}\n", root.display());
    text.push_str(&built_in_line(&built_in));
    text.push_str(&user_text);
    text.push_str(&aiplex_text);
    match &head {
        AtHead::Nothing => text.push_str(&format!(
            "repository  none: no {REPOSITORY_SKILLS}/<name>/SKILL.md at HEAD \
             (docs/knowledge-skills.md)\n"
        )),
        AtHead::Refused(reason) => text.push_str(&format!(
            "repository  refused: {reason}; fix it and commit, then by skills trust\n"
        )),
        AtHead::Skills { set, trust } => {
            text.push_str(&format!(
                "repository  {} at commit {} in {REPOSITORY_SKILLS}, set {}\n",
                plural(set.skills.len(), "skill"),
                short(&set.commit),
                short(&set.digest)
            ));
            text.push_str(&skill_lines(&Listed::at_head(set)));
            let state = match trust {
                Trust::Trusted => format!(
                    "trusted ({}): new branches here stage them",
                    trust_file.display()
                ),
                Trust::Untrusted => "not trusted: new branches here withhold them; review them, \
                                     then by skills trust"
                    .to_owned(),
                Trust::Changed { trusted } => format!(
                    "changed since you trusted set {}: new branches here withhold them; review \
                     them, then by skills trust",
                    short(trusted)
                ),
            };
            text.push_str(&format!("trust       {state}\n"));
        }
    }
    print(&text)
}

/// `by skills pull <name> [--version VER] [--digest DIGEST] [--backend NAME]`.
fn pull(
    name: &str,
    version: Option<&str>,
    digest: Option<&str>,
    backend: Option<&str>,
    json: bool,
) -> Outcome {
    refuse_in_harness("pull a shared skill into this repository's cache")?;
    skills::check_name(name).map_err(|why| Report::usage(why).next("pass a valid skill name"))?;
    let yard = commands::open()?;
    let root = workspace_cmd::canonical(yard.root());
    let client = branchyard::aiplex_sync::AiplexClient::from_yard(&yard, backend)?;
    let policy = yard.skills_policy();
    let pulled = client.pull_skill(
        &branchyard::aiplex_sync::cache_dir(&root),
        name,
        version,
        digest,
        &policy,
    )?;
    let label = pulled.skill.entry(Source::Aiplex).label();
    if json {
        return print(&to_json(&json!({
            "name": pulled.skill.name,
            "label": label,
            "version": pulled.meta.version,
            "digest": pulled.skill.digest,
            "aiplex_digest": pulled.meta.aiplex_digest,
            "description": pulled.skill.description,
            "owner": pulled.meta.owner,
            "visibility": pulled.meta.visibility,
            "trust": pulled.meta.trust,
            "request_id": pulled.meta.request_id,
            "dir": pulled.dir,
            "backend": client.backend_name(),
        })));
    }
    let tier = pulled
        .meta
        .trust
        .as_ref()
        .map_or("unverified", |t| t.tier.as_str());
    print(&format!(
        "pulled {label}@{} ({}, aiplex {}, tier={tier}) into {}\n",
        pulled.meta.version,
        short(&pulled.skill.digest),
        short(&pulled.meta.aiplex_digest),
        pulled.dir.display()
    ))
}

struct PublishCmd<'a> {
    path: &'a Path,
    name: Option<&'a str>,
    version: &'a str,
    visibility: &'a str,
    group: Option<&'a str>,
    agent: Option<&'a str>,
    shares: &'a [String],
    backend: Option<&'a str>,
}

/// `by skills publish <path> ...`: validate a local skill bundle and publish it
/// to AIPlex SkillsPlex.
fn publish(cmd: PublishCmd<'_>, json: bool) -> Outcome {
    let skill_md = cmd.path.join("SKILL.md");
    let text = std::fs::read_to_string(&skill_md).map_err(|e| {
        Report::usage(format!(
            "{} is not a skill directory: {}: {e}",
            cmd.path.display(),
            skill_md.display()
        ))
        .next("point at the directory holding SKILL.md")
    })?;
    let front = skills::frontmatter(&text).map_err(|why| {
        Report::usage(format!("{}: SKILL.md {why}", cmd.path.display()))
            .next("give SKILL.md frontmatter with a name and a description")
    })?;
    let name = cmd.name.unwrap_or(&front.name);
    if skills::reserved(name) {
        return Err(Report::usage(format!(
            "{name} is a built-in skill's name, which is reserved"
        ))
        .next("publish it under another name with --name")
        .into());
    }
    let skill = match name == front.name {
        true => skills::read_directory(name, cmd.path),
        false => skills::read_directory(&front.name, cmd.path).and_then(|skill| {
            let files = skill
                .files
                .into_iter()
                .map(|(file, content)| match file.as_str() {
                    "SKILL.md" => (file, rename_frontmatter(&content, &front.name, name)),
                    _ => (file, content),
                })
                .collect();
            skills::Skill::new(name, files)
        }),
    }
    .map_err(|why| Report::usage(why).next("fix the skill, then run by skills publish again"))?;
    let visibility = cmd
        .visibility
        .parse::<branchyard::aiplex_sync::ShareVisibility>()
        .map_err(|why| Report::usage(why).next("use --visibility private, shared, or tenant"))?;
    let mut grants = Vec::new();
    for spec in cmd.shares {
        grants.push(
            branchyard::aiplex_sync::ShareGrant::parse(spec).map_err(|why| {
                Report::usage(why).next(
                    "write --share <principal|group|agent|client>:<subject>:<read,use,fork,invoke,manage>",
                )
            })?,
        );
    }
    let yard = commands::open()?;
    if in_harness().is_some() && yard.models().is_none() {
        return Err(Report::new(
            "denied",
            "a harness running on a branch does not have direct access to host [models] \
             credentials",
        )
        .next("run by skills publish --agent <id> outside the branch or via the host SDK")
        .into());
    }
    let client = branchyard::aiplex_sync::AiplexClient::from_yard(&yard, cmd.backend)?;
    let agent_id = cmd
        .agent
        .map(str::to_owned)
        .or_else(in_harness)
        .unwrap_or_default();
    let owner = branchyard::aiplex_sync::ResourceOwner {
        principal_id: String::new(),
        group: cmd.group.unwrap_or_default().to_owned(),
        agent_id,
    };
    let files: Vec<branchyard::aiplex_sync::BundleFile> = skill
        .files
        .iter()
        .map(|(path, content)| branchyard::aiplex_sync::BundleFile {
            path: path.clone(),
            content: content.clone(),
        })
        .collect();
    let local_aiplex_digest = branchyard::aiplex_sync::canonical_skill_bundle_digest(
        &skill
            .files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_bytes()))
            .collect::<Vec<_>>(),
    );
    let req = branchyard::aiplex_sync::PublishSkillRequest {
        id: skill.name.clone(),
        name: skill.name.clone(),
        description: skill.description.clone(),
        version: cmd.version.to_owned(),
        visibility,
        owner: (!owner.is_empty()).then_some(owner),
        grants,
        files,
    };
    let published = client.publish_skill(&req)?;
    let effective_digest = if published.digest.is_empty() {
        local_aiplex_digest
    } else {
        published.digest.clone()
    };
    if json {
        return print(&to_json(&json!({
            "id": published.id,
            "name": published.name,
            "version": published.version,
            "digest": skill.digest,
            "aiplex_digest": effective_digest,
            "visibility": published.visibility.unwrap_or(visibility),
            "owner": published.owner.or(req.owner),
            "trust": published.trust,
            "request_id": published.request_id,
            "backend": client.backend_name(),
        })));
    }
    print(&format!(
        "published aiplex:{}@{} ({}) to backend {}\n",
        published.id,
        published.version,
        short(&effective_digest),
        client.backend_name()
    ))
}

/// `by skills share <name> [--visibility VIS] [--grant SPEC]... [--backend NAME]`.
fn share(
    name: &str,
    visibility: Option<&str>,
    grant_specs: &[String],
    backend: Option<&str>,
    json: bool,
) -> Outcome {
    refuse_in_harness("change sharing grants on AIPlex")?;
    skills::check_name(name).map_err(|why| Report::usage(why).next("pass a valid skill name"))?;
    if visibility.is_none() && grant_specs.is_empty() {
        return Err(Report::usage(
            "by skills share requires --visibility, at least one --grant, or both",
        )
        .next("pass --visibility shared or --grant group:eng:read,use")
        .into());
    }
    let vis = visibility
        .map(str::parse::<branchyard::aiplex_sync::ShareVisibility>)
        .transpose()
        .map_err(|why| Report::usage(why).next("use --visibility private, shared, or tenant"))?
        .unwrap_or(branchyard::aiplex_sync::ShareVisibility::Shared);
    let mut grants = Vec::new();
    for spec in grant_specs {
        grants.push(
            branchyard::aiplex_sync::ShareGrant::parse(spec).map_err(|why| {
                Report::usage(why).next(
                    "write --grant <principal|group|agent|client>:<subject>:<read,use,fork,invoke,manage>",
                )
            })?,
        );
    }
    let yard = commands::open()?;
    let client = branchyard::aiplex_sync::AiplexClient::from_yard(&yard, backend)?;
    let req = branchyard::aiplex_sync::UpdateSharesRequest {
        visibility: vis,
        grants: grants.clone(),
    };
    let response = client.share_skill(name, &req)?;
    if json {
        return print(&to_json(&json!({
            "id": name,
            "visibility": vis,
            "grants": grants,
            "backend": client.backend_name(),
            "response": response,
        })));
    }
    print(&format!(
        "updated shares for aiplex:{name} on backend {}\n",
        client.backend_name()
    ))
}

/// `by skills fork <name> <new-name> [--version VER] [--visibility VIS] [--backend NAME]`.
fn fork(
    name: &str,
    new_name: &str,
    version: Option<&str>,
    visibility: Option<&str>,
    backend: Option<&str>,
    json: bool,
) -> Outcome {
    refuse_in_harness("fork and cache a shared skill on AIPlex")?;
    skills::check_name(name).map_err(|why| Report::usage(why).next("pass a valid skill name"))?;
    skills::check_name(new_name)
        .map_err(|why| Report::usage(why).next("pass a valid destination skill name"))?;
    let vis = visibility
        .map(str::parse::<branchyard::aiplex_sync::ShareVisibility>)
        .transpose()
        .map_err(|why| Report::usage(why).next("use --visibility private, shared, or tenant"))?;
    let yard = commands::open()?;
    let root = workspace_cmd::canonical(yard.root());
    let client = branchyard::aiplex_sync::AiplexClient::from_yard(&yard, backend)?;
    let policy = yard.skills_policy();
    let pulled = client.fork_and_pull_skill(
        &branchyard::aiplex_sync::cache_dir(&root),
        name,
        new_name,
        version,
        vis,
        &policy,
    )?;
    let label = pulled.skill.entry(Source::Aiplex).label();
    if json {
        return print(&to_json(&json!({
            "forked_from": name,
            "name": pulled.skill.name,
            "label": label,
            "version": pulled.meta.version,
            "digest": pulled.skill.digest,
            "aiplex_digest": pulled.meta.aiplex_digest,
            "visibility": pulled.meta.visibility,
            "owner": pulled.meta.owner,
            "trust": pulled.meta.trust,
            "dir": pulled.dir,
            "backend": client.backend_name(),
        })));
    }
    print(&format!(
        "forked aiplex:{name} -> {label}@{} into {}\n",
        pulled.meta.version,
        pulled.dir.display()
    ))
}

fn ls_branch(yard: &Yard, branch: &str, json: bool) -> Outcome {
    let fixed = yard.branch_skills(branch)?;
    let built_in = skills::built_in()?;
    if json {
        let repository = match &fixed {
            None => json!({ "state": "none", "skills": [] }),
            Some(fixed) => {
                let mut value = json!({
                    "state": if fixed.withheld.is_some() { "withheld" } else { "staged" },
                    "commit": fixed.commit,
                    "set": fixed.digest,
                    "skills": Listed::fixed(fixed),
                });
                if let Some(reason) = &fixed.withheld {
                    value["reason"] = json!(reason);
                }
                value
            }
        };
        return print(&to_json(&json!({
            "branch": branch,
            "built_in": built_in,
            "repository": repository,
        })));
    }
    let mut text = format!("branch      {branch}\n");
    text.push_str(&built_in_line(&built_in));
    match &fixed {
        None => text.push_str(&format!(
            "repository  none: the commit it started from has no {REPOSITORY_SKILLS}\n"
        )),
        Some(fixed) => text.push_str(&branch_set(fixed)),
    }
    print(&text)
}

/// The text of a branch's repository skills.
fn branch_set(fixed: &BranchSkills) -> String {
    let mut text = format!(
        "repository  {} from commit {}, set {}, fixed when the branch was created\n",
        plural(fixed.entries.len(), "skill"),
        short(&fixed.commit),
        short(&fixed.digest)
    );
    text.push_str(&skill_lines(&Listed::fixed(fixed)));
    match &fixed.withheld {
        None => text.push_str("state       staged\n"),
        Some(reason) => text.push_str(&format!("state       withheld: {reason}\n")),
    }
    text
}

fn trust(json: bool) -> Outcome {
    if in_harness().is_some() {
        return Err(Report::new(
            "denied",
            "a harness running on a branch cannot trust repository skills; trusting is a \
             person's decision, made outside any branch",
        )
        .next("run by skills trust in your own terminal")
        .into());
    }
    let root = workspace_cmd::canonical(commands::open()?.root());
    note_uncommitted(&root)?;
    let set = match at_head(&root)? {
        AtHead::Nothing => {
            return Err(Report::new(
                "config",
                format!("{} has no skills to trust at HEAD", root.display()),
            )
            .next(format!(
                "add {REPOSITORY_SKILLS}/<name>/SKILL.md and commit it (docs/knowledge-skills.md)"
            ))
            .into())
        }
        AtHead::Refused(reason) => {
            return Err(Report::new("config", reason)
                .next("fix it and commit, then by skills trust")
                .into())
        }
        AtHead::Skills { set, .. } => set,
    };
    workspace_cmd::record_trust(TrustSection::Skills, &key(&root), &set.digest)?;
    let labels: Vec<String> = set.entries().iter().map(SkillEntry::label).collect();
    if json {
        return print(&to_json(&json!({
            "root": root,
            "commit": set.commit,
            "set": set.digest,
            "skills": labels,
            "trusted": true,
            "trust_file": workspace_cmd::trust_file(),
        })));
    }
    print(&format!(
        "trusted {} at commit {} (set {}): {}\nnew branches of {} stage them; after a change, run \
         by skills trust again\n",
        plural(labels.len(), "repository skill"),
        short(&set.commit),
        short(&set.digest),
        labels.join(", "),
        root.display()
    ))
}

fn untrust(json: bool) -> Outcome {
    let root = workspace_cmd::canonical(commands::open()?.root());
    let removed = workspace_cmd::forget_trust(TrustSection::Skills, &key(&root))?;
    if json {
        return print(&to_json(&json!({ "root": root, "removed": removed })));
    }
    match removed {
        true => print(&format!(
            "{}'s repository skills are no longer trusted; new branches withhold them\n",
            root.display()
        )),
        false => print(&format!(
            "{}'s repository skills were not trusted\n",
            root.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, text: &str) -> (String, String) {
        (name.to_owned(), text.to_owned())
    }

    #[test]
    fn a_failure_midway_leaves_the_old_skill_intact_and_no_staging() {
        let scratch = branchyard_testkit::Scratch::new("skills-install");
        let dir = scratch.path();
        install(dir, "s", &[file("SKILL.md", "old\n")]).unwrap();
        // `x` is a file, then a directory: the second write cannot be made.
        let broken = [file("SKILL.md", "new\n"), file("x", "1"), file("x/y", "2")];
        assert!(install(dir, "s", &broken).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join("s/SKILL.md")).unwrap(),
            "old\n"
        );
        assert!(!dir.join(".s.new").exists() && !dir.join(".s.old").exists());
        install(
            dir,
            "s",
            &[file("SKILL.md", "new\n"), file("references/a.md", "a")],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("s/SKILL.md")).unwrap(),
            "new\n"
        );
        assert!(dir.join("s/references/a.md").is_file());
        assert!(!dir.join(".s.new").exists() && !dir.join(".s.old").exists());
    }
}
