//! The commits that integrating a branch brings in, and whose they are.
//!
//! A child may merge a sibling's branch before either is integrated: the
//! engine tells it to when their work conflicts ([`crate::land`]).
//! Integrating the child then brings in the sibling's work too, as it was at
//! that time, and the sibling may have gone on since. What is wrong with such
//! a child alone can be the sibling's to put right: a path that only the
//! sibling may change ([`crate::scope`]), or a check that fails.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use branchyard_workspace::BranchName;

use crate::state::Record;
use crate::{git, Error, Yard};

/// The commits that a branch has and what it is integrated into does not.
pub(crate) struct Brings {
    head: String,
    /// What it is integrated into.
    into: Vec<String>,
    /// Each with its parents.
    commits: BTreeMap<String, Vec<String>>,
}

/// A sibling of a branch that has some of the commits which the branch
/// brings.
pub(crate) struct Sharing {
    pub record: Record,
    /// Where its git branch is now.
    pub head: String,
    /// What it has made and merged since it began.
    brings: Brings,
}

impl Brings {
    /// What `head` has that none of `into` has.
    pub fn new(root: &Path, head: &str, into: &[&str]) -> Result<Brings, Error> {
        let into: Vec<String> = into
            .iter()
            .filter(|commit| !commit.is_empty())
            .map(|commit| (*commit).to_owned())
            .collect();
        let mut list = vec!["rev-list", "--parents", head, "--not"];
        list.extend(into.iter().map(String::as_str));
        let commits = git::run(root, &list)?
            .lines()
            .filter_map(|line| {
                let mut ids = line.split(' ').map(str::to_owned);
                Some((ids.next()?, ids.collect()))
            })
            .collect();
        Ok(Brings {
            head: head.to_owned(),
            into,
            commits,
        })
    }

    pub fn head(&self) -> &str {
        &self.head
    }

    pub fn len(&self) -> usize {
        self.commits.len()
    }

    /// The newest commits that the branch and what it is integrated into both
    /// have: where it began, or what it has merged since.
    pub fn began(&self, root: &Path) -> Result<Vec<String>, Error> {
        if self.commits.is_empty() {
            return Ok(vec![self.head.clone()]);
        }
        let parents = self.commits.values().flatten().map(String::as_str);
        let before: BTreeSet<&str> = parents
            .filter(|commit| !self.commits.contains_key(*commit))
            .collect();
        if before.len() < 2 {
            return Ok(before.into_iter().map(str::to_owned).collect());
        }
        // Without those that came before another of them.
        let mut list = vec!["merge-base", "--independent"];
        list.extend(before);
        Ok(git::run(root, &list)?.lines().map(str::to_owned).collect())
    }

    /// Those made on the branch itself, the newest first. A branch that was
    /// fast-forwarded to another looks as if it had made that one's.
    fn made(&self) -> impl Iterator<Item = &str> {
        let mut next = Some(self.head.as_str());
        std::iter::from_fn(move || {
            let (commit, parents) = self.commits.get_key_value(next?)?;
            next = parents.first().map(String::as_str);
            Some(commit.as_str())
        })
    }

    /// Those that came by merging another branch.
    fn merged(&self) -> BTreeSet<&str> {
        let made: BTreeSet<&str> = self.made().collect();
        let all = self.commits.keys().map(String::as_str);
        all.filter(|commit| !made.contains(commit)).collect()
    }

    /// The siblings of `record`, whose branch this is of, that have some of
    /// these commits too, because one merged the other: not a fork of it, or a
    /// reviewer, that began with them.
    pub fn shared(&self, yard: &Yard, record: &Record) -> Result<Vec<Sharing>, Error> {
        let Some(parent) = &record.info.parent else {
            return Ok(Vec::new());
        };
        let (store, root) = (yard.store(), yard.root());
        let siblings = store.read(parent)?.info.children;
        // Whoever has any of them has one that comes before all the others.
        let first = self.commits.iter().filter(|(_, parents)| {
            let here = |parent: &String| self.commits.contains_key(parent);
            !parents.iter().any(here)
        });
        let mut having = BTreeMap::new();
        for (commit, _) in first {
            having.extend(git::branches_with(root, commit)?);
        }
        let mut shared = Vec::new();
        for (branch, head) in having {
            let name = BranchName::from_branch(&branch).map(|name| name.as_str().to_owned());
            let Some(name) =
                name.filter(|name| *name != record.info.name && siblings.contains(name))
            else {
                continue;
            };
            let Some(sibling) = store.backend().read(&name)? else {
                continue;
            };
            let mut into: Vec<&str> = self.into.iter().map(String::as_str).collect();
            into.push(&sibling.info.base);
            let brings = Brings::new(root, &head, &into)?;
            if brings.commits.keys().any(|c| self.commits.contains_key(c)) {
                shared.push(Sharing {
                    record: sibling,
                    head,
                    brings,
                });
            }
        }
        Ok(shared)
    }
}

/// The siblings whose branches `record`'s candidate has merged, and whose work
/// `target`, the commit that it is integrated into, does not have.
pub(crate) fn merged_siblings(
    yard: &Yard,
    record: &Record,
    target: &str,
) -> Result<Vec<String>, Error> {
    let Some(candidate) = &record.info.candidate else {
        return Ok(Vec::new());
    };
    let into = [record.info.base.as_str(), target];
    let brings = Brings::new(yard.root(), &candidate.commit, &into)?;
    if brings.len() < 2 {
        return Ok(Vec::new());
    }
    let merged = brings.merged();
    let has = |sibling: &&Sharing| {
        let proposed = sibling.record.info.candidate.as_ref().map(|c| &c.commit);
        sibling.brings.made().any(|commit| merged.contains(commit))
            // A branch that merges another before it has a commit of its own is
            // fast-forwarded: only that one's candidate tells whose work it is.
            || proposed.is_some_and(|c| *c != candidate.commit && brings.commits.contains_key(c))
    };
    let shared = brings.shared(yard, record)?;
    let theirs = shared.iter().filter(has);
    Ok(theirs.map(|s| s.record.info.name.clone()).collect())
}

#[cfg(test)]
mod tests {
    use branchyard_testkit::Repo;

    use super::*;

    fn at(repo: &Repo, rev: &str) -> String {
        repo.git(&["rev-parse", rev]).trim().to_owned()
    }

    fn commit(repo: &Repo, branch: &str) -> String {
        repo.git(&["switch", "--quiet", branch]);
        repo.git(&["commit", "--quiet", "--allow-empty", "-m", branch]);
        at(repo, "HEAD")
    }

    /// `main` goes on while `a` and `b`, begun at the same commit, work.
    fn siblings() -> (Repo, [String; 4]) {
        let repo = Repo::init("by");
        let start = at(&repo, "main");
        let [a, b, main] = ["a", "b", "main"].map(|branch| {
            if branch != "main" {
                repo.git(&["branch", branch, &start]);
            }
            commit(&repo, branch)
        });
        (repo, [start, a, b, main])
    }

    #[test]
    fn a_branch_is_told_from_what_it_merged() {
        let (repo, [start, a, b, main]) = siblings();
        repo.git(&["switch", "--quiet", "b"]);
        let merge = |branch: &str| {
            repo.git(&["merge", "--quiet", "--no-edit", "--no-ff", branch]);
            at(&repo, "HEAD")
        };
        let (with_main, with_a) = (merge("main"), merge("a"));
        let head = commit(&repo, "b");

        let brings = Brings::new(&repo.root, &head, &[&start, &main]).unwrap();
        assert_eq!(brings.len(), 5, "without the commit of main");
        let made: Vec<&str> = brings.made().collect();
        assert_eq!(made, [&*head, &*with_a, &*with_main, &*b]);
        assert_eq!(brings.merged(), BTreeSet::from([&*a]));
        assert_eq!(brings.began(&repo.root).unwrap(), [main]);
    }

    #[test]
    fn a_branch_may_have_begun_at_a_commit_its_target_lacks() {
        let (repo, [start, a, _, main]) = siblings();
        repo.git(&["switch", "--quiet", "-c", "c", "a"]);
        repo.git(&["merge", "--quiet", "--no-edit", "main"]);
        let head = at(&repo, "HEAD");

        let brings = Brings::new(&repo.root, &head, &[&a, &main]).unwrap();
        assert_eq!(brings.len(), 1);
        let began = BTreeSet::from_iter(brings.began(&repo.root).unwrap());
        assert_eq!(began, BTreeSet::from([a, main]));

        let nothing = Brings::new(&repo.root, &start, &[&start, ""]).unwrap();
        assert_eq!(nothing.len(), 0);
        assert_eq!(nothing.began(&repo.root).unwrap(), [start]);
    }
}
