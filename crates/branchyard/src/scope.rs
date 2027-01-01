//! Ownership scopes: the repository paths a delegated child may change.
//!
//! A parent splits work by ownership. It gives each child the paths it
//! owns (`by spawn --owns`, a plan's `owns`), and the child's changes
//! anywhere else are refused when it is integrated (`strays_of`), before
//! anything moves. Siblings that own disjoint paths then cannot conflict,
//! and no child reaches past its assignment.
//!
//! A scope is set by the parent, in the child's grant, never by the child.
//! Each branch keeps its own entries, and a path is in a branch's scope
//! only when every scope from the branch up to the root covers it
//! (`chain`). A child given none is bounded by its parent's, and a scope
//! only narrows from parent to child, exactly. A spawn whose entries cannot
//! overlap its parent's scope at all is refused (`check_overlap`). The
//! child is told its scope in its instructions every turn
//! (`assignment`).
//!
//! An entry is a repository-relative path or a glob ([`normalize`]):
//!
//! - a path without glob characters (`src/parser`, `docs/api.md`) is that
//!   file, or that directory and everything below it;
//! - a glob (`src/**/*.rs`, `tests/parser_*.rs`) matches with `*` and `?`
//!   inside one path component and `**` across components.
//!
//! What counts is what the child would bring into its parent. A path the
//! child changed whose content is already its parent's is not its change, nor
//! is a sibling's work it merged to reconcile with. While that sibling is not
//! integrated, the child is integrated only together with it.
//!
//! Not guaranteed: a scope bounds what is integrated, not what a harness
//! writes in its own worktree, where a shell can write anywhere. The
//! refusal comes at integration, and `by check` reports it before then.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use branchyard_workspace::Git;

use crate::history::Brings;
use crate::state::{Record, Store};
use crate::{git, Error, Yard};

/// Characters that make an entry a glob.
const META: &[char] = &['*', '?', '['];

/// Paths a refusal names before it says how many more there are.
const NAMED: usize = 8;

fn is_glob(entry: &str) -> bool {
    entry.contains(META)
}

/// One entry as it is stored: trimmed and relative to the repository, with
/// a leading `./` and trailing `/` removed. Refused when it is empty,
/// absolute, leaves the repository, or is not a usable glob.
pub fn normalize(entry: &str) -> Result<String, Error> {
    let mut text = entry.trim();
    while let Some(rest) = text.strip_prefix("./") {
        text = rest;
    }
    let text = text.trim_end_matches('/');
    let refuse = |why: &str| {
        Err(Error::Denied(format!(
            "owned path {entry:?} {why}; name a file, a directory or a glob relative to \
             the repository, such as src/parser or tests/parser_*.rs"
        )))
    };
    if text.is_empty() || text == "." {
        return refuse("is empty");
    }
    if text.starts_with('/') {
        return refuse("is absolute");
    }
    if text.contains('\\') {
        return refuse("uses \\; separate components with /");
    }
    if text
        .split('/')
        .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return refuse("must stay inside the repository, with no empty, . or .. component");
    }
    if is_glob(text) {
        if let Err(error) = glob::Pattern::new(text) {
            return Err(Error::Denied(format!(
                "owned path {entry:?} is not a usable glob: {error}"
            )));
        }
    }
    Ok(text.to_owned())
}

/// Every entry [`normalize`]d, without duplicates, in the order given.
pub fn normalize_all(entries: &[String]) -> Result<Vec<String>, Error> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for entry in entries {
        let entry = normalize(entry)?;
        if seen.insert(entry.clone()) {
            out.push(entry);
        }
    }
    Ok(out)
}

fn options() -> glob::MatchOptions {
    glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    }
}

/// Whether `entry` covers repository path `path`.
fn entry_covers(entry: &str, path: &str) -> bool {
    match is_glob(entry) {
        false => {
            path == entry
                || path
                    .strip_prefix(entry)
                    .is_some_and(|rest| rest.starts_with('/'))
        }
        true => glob::Pattern::new(entry).is_ok_and(|p| p.matches_with(path, options())),
    }
}

/// Whether one scope covers `path`. An empty scope covers every path.
pub fn covers(scope: &[String], path: &str) -> bool {
    scope.is_empty() || scope.iter().any(|entry| entry_covers(entry, path))
}

/// Whether every scope in `chain` covers `path`: whether `path` is in the
/// scope of the branch the chain is for.
pub fn in_scope(chain: &[Vec<String>], path: &str) -> bool {
    chain.iter().all(|scope| covers(scope, path))
}

/// The directory every path `entry` matches lies under: the entry itself
/// for a path, and a glob's components before the first with a glob
/// character. Empty for a glob that starts with one.
fn literal_dir(entry: &str) -> String {
    match is_glob(entry) {
        false => entry.to_owned(),
        true => entry
            .split('/')
            .take_while(|c| !c.contains(META))
            .collect::<Vec<_>>()
            .join("/"),
    }
}

/// Whether `outer` is `inner` or one of its ancestors, as directories.
fn is_dir_prefix(outer: &str, inner: &str) -> bool {
    outer.is_empty() || inner == outer || inner.starts_with(&format!("{outer}/"))
}

/// Whether some path could be covered by both `entry` and `scope`: false
/// only when their directories are disjoint, so no path lies under both.
pub fn may_overlap(entry: &str, scope: &[String]) -> bool {
    if scope.is_empty() {
        return true;
    }
    let mine = literal_dir(entry);
    scope.iter().any(|other| {
        let theirs = literal_dir(other);
        is_dir_prefix(&mine, &theirs) || is_dir_prefix(&theirs, &mine)
    })
}

/// The scopes bounding `record`, its own first, then each ancestor's that
/// has one: a path is in its scope when all of them cover it. Empty when
/// none has a scope, and every path is in scope.
pub(crate) fn chain(store: &Store, record: &Record) -> Result<Vec<Vec<String>>, Error> {
    let mut chain = Vec::new();
    let mut seen = BTreeSet::new();
    let mut current = Some(record.clone());
    while let Some(branch) = current {
        if !seen.insert(branch.info.name.clone()) {
            break;
        }
        if let Some(owns) = branch
            .grant
            .as_ref()
            .map(|g| &g.owns)
            .filter(|o| !o.is_empty())
        {
            chain.push(owns.clone());
        }
        current = match &branch.info.parent {
            Some(parent) => Some(store.read(parent)?),
            None => None,
        };
    }
    Ok(chain)
}

/// Refuse a child's `owns` when an entry could not overlap the scope its
/// parent works under (`parent_chain`): no path it names could ever be
/// integrated.
pub(crate) fn check_overlap(
    parent: &str,
    owns: &[String],
    parent_chain: &[Vec<String>],
) -> Result<(), Error> {
    for entry in owns {
        if let Some(scope) = parent_chain.iter().find(|s| !may_overlap(entry, s)) {
            return Err(Error::Denied(format!(
                "a child of {parent} may not own {entry}: it lies outside {parent}'s scope \
                 ({}), so none of its changes could be integrated; give it paths inside that \
                 scope",
                scope.join(", ")
            )));
        }
    }
    Ok(())
}

/// What a branch would bring into its parent's from outside the paths it
/// owns: changes of its own, or ones that came with a sibling's work.
pub(crate) struct Stray {
    chain: Vec<Vec<String>>,
    /// The paths that it changed itself, each with the commit that has it as
    /// it was before.
    changed: BTreeMap<String, String>,
    /// The siblings that own the others. It has work of theirs that its
    /// parent's branch does not, so it goes in with them, or after them.
    pub of: Vec<String>,
}

impl Stray {
    /// The paths it owns, in one line.
    pub fn scope(&self) -> String {
        describe(&self.chain)
    }

    /// The paths that it changed itself, outside those. None when all that is
    /// wrong is that the siblings [`Stray::of`] are not integrated.
    pub fn paths(&self) -> Vec<String> {
        self.changed.keys().cloned().collect()
    }

    /// The command that takes a file of [`Stray::paths`] back to what it was.
    pub fn undo(&self) -> String {
        let mut files: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (path, before) in &self.changed {
            files.entry(before).or_default().push(path);
        }
        let several = files.len() > 1;
        let commands = files.into_iter().map(|(before, paths)| match several {
            true => format!("`git checkout {before} -- FILE` ({})", paths.join(", ")),
            false => format!("`git checkout {before} -- FILE`"),
        });
        commands.collect::<Vec<_>>().join(", ")
    }

    /// Why integrating `branch` is refused.
    pub fn refusal(&self, branch: &str) -> Error {
        match self.changed.is_empty() {
            true => Error::Denied(format!(
                "{branch} {}; nothing was integrated",
                needs(branch, &self.of)
            )),
            false => refusal(branch, &self.chain, &self.paths()),
        }
    }
}

/// What is said of `branch`, which has work of the siblings `of` that its
/// parent's branch does not have.
pub(crate) fn needs(branch: &str, of: &[String]) -> String {
    format!(
        "has merged the work of {}, which is not integrated yet: integrate them at once \
         (`by integrate {} {branch}`)",
        of.join(", "),
        of.join(" ")
    )
}

/// What `record`'s candidate would bring into `target`, a commit of its
/// parent's branch, that is not its to change ([`strays_of`]); `earlier` are
/// the candidates merged before it in the same integration.
pub(crate) fn strays(
    yard: &Yard,
    record: &Record,
    target: &str,
    earlier: &[String],
) -> Result<Option<Stray>, Error> {
    match &record.info.candidate {
        Some(candidate) => strays_of(yard, record, &candidate.commit, target, earlier),
        None => Ok(None),
    }
}

/// [`strays`] of `head`, the work of `record`, committed on its branch or not.
///
/// A sibling's work that `head` has merged is no change of its own, though the
/// sibling may have gone on since, and undoing it is one: integrated with both,
/// their parent's branch would lose that work without a conflict. So this
/// tells what `head` changed in what it merged from what it merged.
pub(crate) fn strays_of(
    yard: &Yard,
    record: &Record,
    head: &str,
    target: &str,
    earlier: &[String],
) -> Result<Option<Stray>, Error> {
    let (store, root) = (yard.store(), yard.root());
    let base = record.info.base.as_str();
    let bounds = chain(&store, record)?;
    if bounds.is_empty() || base.is_empty() {
        return Ok(None);
    }
    let outside = |path: &str| !in_scope(&bounds, path);
    let mut into = vec![base, target];
    into.extend(earlier.iter().map(String::as_str));
    let brings = Brings::new(root, head, &into)?;
    let mut changed = changes(root, &brings, &into, outside)?;
    // To have a sibling's work and undo it takes two.
    if changed.is_empty() && brings.len() < 2 {
        return Ok(None);
    }
    let mut of = BTreeSet::new();
    let siblings = brings.shared(yard, record)?;
    if !siblings.is_empty() {
        let mut owners = Vec::new();
        for sibling in &siblings {
            owners.push((&sibling.record.info.name, chain(&store, &sibling.record)?));
        }
        into.extend(siblings.iter().map(|sibling| sibling.head.as_str()));
        let own = changes(root, &Brings::new(root, head, &into)?, &into, outside)?;
        for (path, before) in std::mem::replace(&mut changed, own) {
            let mut theirs = owners.iter().filter(|(_, owns)| in_scope(owns, &path));
            if changed.contains_key(&path) {
                continue;
            }
            match theirs.next() {
                Some((name, _)) => {
                    of.insert((*name).clone());
                    of.extend(theirs.map(|(name, _)| (*name).clone()));
                }
                // None of them may change it either.
                None => {
                    changed.insert(path, before);
                }
            }
        }
    }
    Ok((!changed.is_empty() || !of.is_empty()).then(|| Stray {
        chain: bounds,
        changed,
        of: of.into_iter().collect(),
    }))
}

/// A commit that a branch has merged, or is integrated into.
struct Version {
    commit: String,
    /// The paths that differ in it from where the branch began.
    changed: BTreeSet<String>,
    /// The paths that differ in it from what the branch has now.
    differs: BTreeSet<String>,
}

/// The paths among those that `outside` picks at which a branch brings a
/// change of its own, each with the commit that has it as it was before.
/// `into` is what the branch is integrated into, all of it together, and what
/// `brings` was made with; the first is where the branch began.
///
/// The branch has a path as others made it when it has the version of one that
/// changed it, or, when none did, the one that it began with. That holds for
/// what it had merged by then, and for what there is by now.
fn changes(
    root: &Path,
    brings: &Brings,
    into: &[&str],
    outside: impl Fn(&str) -> bool,
) -> Result<BTreeMap<String, String>, Error> {
    let (Some(base), head) = (into.first().copied(), brings.head()) else {
        return Ok(BTreeMap::new());
    };
    let differing = |from: &str, to: &str| -> Result<BTreeSet<String>, Error> {
        Ok(git::changed_paths(root, from, to)?.into_iter().collect())
    };
    let since = differing(base, head)?;
    let version = |commit: &str| -> Result<Version, Error> {
        Ok(Version {
            commit: commit.to_owned(),
            changed: differing(base, commit)?,
            differs: differing(commit, head)?,
        })
    };
    let as_in = |versions: &[Version], path: &String| {
        let mut changed = versions.iter().filter(|v| v.changed.contains(path));
        match changed.next() {
            Some(first) => std::iter::once(first)
                .chain(changed)
                .any(|v| !v.differs.contains(path)),
            None => !since.contains(path),
        }
    };
    let began = match brings.began(root)? {
        began if began.is_empty() || began == [base] => vec![Version {
            commit: base.to_owned(),
            changed: BTreeSet::new(),
            differs: since.clone(),
        }],
        began => began.iter().map(|c| version(c)).collect::<Result<_, _>>()?,
    };
    let mut found = BTreeMap::new();
    let mut several = BTreeSet::new();
    for path in began.iter().flat_map(|version| &version.differs) {
        if !outside(path) || as_in(&began, path) {
            continue;
        }
        let mut changed = began.iter().filter(|v| v.changed.contains(path));
        match (changed.next(), changed.next()) {
            (Some(_), Some(_)) => several.insert(path.clone()),
            (one, _) => {
                let before = one.map_or(base, |version| &version.commit);
                found.insert(path.clone(), before.to_owned()).is_none()
            }
        };
    }
    // What they make of a path together is not what any of them has.
    if !several.is_empty() {
        if let Some(together) = together(root, base, &began) {
            let differs = differing(&together, head)?;
            several.retain(|path| differs.contains(path));
            found.extend(several.into_iter().map(|path| (path, together.clone())));
        }
    }
    if !found.is_empty() {
        let now = into
            .iter()
            .map(|c| version(c))
            .collect::<Result<Vec<_>, _>>()?;
        found.retain(|path, _| !as_in(&now, path));
    }
    Ok(found)
}

/// `versions` merged, as a commit that no ref names. `None` when they
/// conflict, or this git cannot merge without a worktree (before 2.38): then
/// nothing is said of the paths that several of them changed.
fn together(root: &Path, base: &str, versions: &[Version]) -> Option<String> {
    let mut made = base.to_owned();
    for version in versions {
        let next = version.commit.as_str();
        let merge = ["merge-tree", "--write-tree", "--no-messages", &made, next];
        let (out, _) = branchyard_support::best_effort(
            "merge in memory for a scope check",
            Git::new(root).args(merge).output(),
        )?;
        if !out.status.success() {
            return None;
        }
        let tree = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let commit = [
            "-c",
            "user.name=branchyard",
            "-c",
            "user.email=branchyard@local",
            "commit-tree",
            &tree,
            "-p",
            &made,
            "-p",
            next,
            "-m",
            "branchyard scope check merge",
        ];
        let committed = branchyard_support::best_effort(
            "commit a merge made in memory for a scope check",
            Git::new(root).no_hooks().args(commit).run(),
        )?;
        made = committed.trim().to_owned();
    }
    Some(made)
}

/// `paths`, the first [`NAMED`] of them, then how many more.
pub(crate) fn named(paths: &[String]) -> String {
    let shown: Vec<&str> = paths.iter().take(NAMED).map(String::as_str).collect();
    match paths.len().saturating_sub(NAMED) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

/// `chain` as one line: the branch's own entries, then each ancestor's
/// scope it works within.
pub(crate) fn describe(chain: &[Vec<String>]) -> String {
    let mut parts = chain.iter().map(|scope| scope.join(", "));
    match parts.next() {
        None => "the whole repository".into(),
        Some(own) => {
            let within: Vec<String> = parts.collect();
            match within.is_empty() {
                true => own,
                false => format!("{own}, within {}", within.join("; within ")),
            }
        }
    }
}

/// Why `branch`'s integration was refused: `paths` it changed outside the
/// scope `chain` bounds it by.
fn refusal(branch: &str, chain: &[Vec<String>], paths: &[String]) -> Error {
    Error::Denied(format!(
        "{branch} changed {} outside the paths it owns ({}): {}; nothing was integrated. \
         Send it a turn to undo or move those changes (`by send {branch} \"<prompt>\"`), or \
         make them yourself",
        match paths.len() {
            1 => "1 file".to_owned(),
            n => format!("{n} files"),
        },
        describe(chain),
        named(paths)
    ))
}

/// What a branch bounded by `chain` is told in its instructions every
/// turn; `None` without a scope.
pub(crate) fn assignment(chain: &[Vec<String>]) -> Option<String> {
    if chain.is_empty() {
        return None;
    }
    let list = |scope: &[String]| {
        scope
            .iter()
            .map(|e| format!("`{e}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut text = format!(
        "## The paths you own\n\
         Your parent gave you ownership of {}.",
        list(&chain[0])
    );
    for scope in &chain[1..] {
        text.push_str(&format!(" You work within {}, too.", list(scope)));
    }
    text.push_str(
        " Change files only there: when your parent integrates your work, a change \
         anywhere else is refused and nothing of yours lands. If the task needs a change \
         outside them, do not make it; say what and why in your final message, and your \
         parent will make it or give it to whoever owns it.",
    );
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|e| (*e).to_owned()).collect()
    }

    #[test]
    fn entries_are_normalized_and_bad_ones_refused() {
        assert_eq!(normalize("./src/parser/").unwrap(), "src/parser");
        assert_eq!(normalize("  tests/*.rs ").unwrap(), "tests/*.rs");
        for bad in [
            "", ".", "/etc", "../x", "src/../x", "src//x", "a\\b", "src/[x",
        ] {
            assert!(normalize(bad).is_err(), "{bad:?} should be refused");
        }
        assert_eq!(
            normalize_all(&owned(&["src", "./src/", "docs"])).unwrap(),
            owned(&["src", "docs"])
        );
    }

    #[test]
    fn a_path_covers_its_tree_and_a_glob_its_matches() {
        let scope = owned(&["src/parser", "tests/parser_*.rs", "docs/**/*.md"]);
        for path in [
            "src/parser",
            "src/parser/lex.rs",
            "src/parser/deep/x.rs",
            "tests/parser_lex.rs",
            "docs/a.md",
            "docs/api/b.md",
        ] {
            assert!(covers(&scope, path), "{path} should be covered");
        }
        for path in [
            "src/parsers.rs",
            "src/main.rs",
            "tests/parser/x.rs",
            "docs/a.txt",
        ] {
            assert!(!covers(&scope, path), "{path} should not be covered");
        }
        assert!(covers(&[], "anything/at/all"));
    }

    #[test]
    fn a_chain_covers_a_path_only_when_every_scope_does() {
        let chain = vec![owned(&["src/**/*.rs"]), owned(&["src/parser"])];
        assert!(in_scope(&chain, "src/parser/lex.rs"));
        assert!(!in_scope(&chain, "src/main.rs"), "outside the parent's");
        assert!(!in_scope(&chain, "src/parser/README.md"), "outside its own");
        assert!(in_scope(&[], "x"));
    }

    #[test]
    fn disjoint_entries_cannot_overlap() {
        let parent = owned(&["src/parser"]);
        assert!(may_overlap("src/parser/lex.rs", &parent));
        assert!(
            may_overlap("src", &parent),
            "an ancestor directory overlaps"
        );
        assert!(
            may_overlap("**/*.rs", &parent),
            "a glob from the root may match"
        );
        assert!(may_overlap("src/*/x.rs", &parent));
        assert!(!may_overlap("docs", &parent));
        assert!(!may_overlap("src/printer/**", &parent));
        assert!(check_overlap(
            "lead",
            &owned(&["src/parser/a"]),
            std::slice::from_ref(&parent)
        )
        .is_ok());
        let refused = check_overlap("lead", &owned(&["docs"]), &[parent]).unwrap_err();
        assert!(
            refused.to_string().contains("outside lead's scope"),
            "{refused}"
        );
    }

    #[test]
    fn the_assignment_and_refusal_name_the_scope() {
        assert_eq!(assignment(&[]), None);
        let chain = vec![owned(&["src/parser"]), owned(&["src"])];
        let text = assignment(&chain).unwrap();
        assert!(text.contains("`src/parser`"), "{text}");
        assert!(text.contains("within `src`"), "{text}");
        let paths: Vec<String> = (0..10).map(|i| format!("f{i}")).collect();
        let error = refusal("child", &chain, &paths).to_string();
        assert!(error.contains("10 files"), "{error}");
        assert!(error.contains("src/parser, within src"), "{error}");
        assert!(error.contains("and 2 more"), "{error}");
    }
}
