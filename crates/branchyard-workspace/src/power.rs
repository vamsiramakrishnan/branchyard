//! What a power cut may take from a worktree, and putting it back.
//!
//! Git syncs the objects, references and index it writes
//! (`branchyard_support::child::GIT_DURABLE_ARGS`), but not the files it
//! checks out, nor those that make a directory a worktree. The second are
//! few and synced here, once a worktree is made. The first are as many as
//! the repository has: they are left to the operating system, and
//! [`Workspace::restore_unsynced`] finds the ones that did not get there.

use std::fs::File;
use std::path::{Path, PathBuf};

use branchyard_support::time::{system_time_ms, system_time_nanos};

use crate::git::{Git, GitError};
use crate::moving;
use crate::repo::Workspace;
use crate::stand_in::text_of;

/// `dir`'s own git directory, `<repository>/.git/worktrees/<id>` for a
/// linked worktree. Git is asked about a layout that [`git_dir_on_disk`] does
/// not know.
pub(crate) fn own_git_dir(dir: &Path) -> Result<PathBuf, GitError> {
    if let Some(own) = git_dir_on_disk(dir)? {
        return Ok(own);
    }
    let path = Git::new(dir)
        .args(["rev-parse", "--absolute-git-dir"])
        .run()?;
    Ok(PathBuf::from(path.trim_end_matches('\n')))
}

/// [`own_git_dir`] as gitrepository-layout(5) has it, since this is asked in
/// every turn and a process costs milliseconds. `None` for a layout that is
/// not one of those.
pub(crate) fn git_dir_on_disk(dir: &Path) -> Result<Option<PathBuf>, GitError> {
    let dot = dir.join(".git");
    if std::fs::symlink_metadata(&dot).is_ok_and(|dot| dot.is_file()) {
        if let Some(own) = text_of(&dot)?.strip_prefix("gitdir: ") {
            return Ok(Some(dir.join(own.trim_end_matches('\n'))));
        }
    }
    let is_one = |own: &&Path| own.join("HEAD").is_file() && own.join("objects").is_dir();
    let own = [dot.as_path(), dir].into_iter().find(is_one);
    Ok(own.map(Path::to_owned))
}

/// The directory that all the worktrees of `own`'s repository share: its
/// objects, references and configuration.
pub(crate) fn common_dir(own: &Path) -> Result<PathBuf, GitError> {
    let common = own.join("commondir");
    if !common.is_file() {
        return Ok(own.to_owned());
    }
    Ok(own.join(text_of(&common)?.trim_end_matches('\n')))
}

/// Sync what makes `dir` a worktree, and the configuration that records its
/// base.
pub(crate) fn sync_new(dir: &Path) -> Result<(), GitError> {
    let own = own_git_dir(dir)?;
    for file in [
        dir.join(".git"),
        own.join("gitdir"),
        own.join("commondir"),
        own.join("HEAD"),
        common_dir(&own)?.join("config"),
    ] {
        File::open(&file)
            .and_then(|f| f.sync_all())
            .map_err(GitError::Io)?;
    }
    Ok(())
}

/// Write the tree object of `entries`, NUL-ended lines as `git ls-tree -z`
/// prints them, and return its ID once it is on the disk.
pub fn mktree(dir: &Path, entries: impl Into<Vec<u8>>) -> Result<String, GitError> {
    let tree = Git::new(dir)
        .args(["mktree", "-z"])
        .stdin(entries)
        .run()?
        .trim()
        .to_owned();
    sync_objects(dir, [tree.as_str()])?;
    Ok(tree)
}

/// Sync every object `commit` has and none of `known` does: what
/// `git merge-tree` wrote for it.
pub fn sync_new_objects(dir: &Path, commit: &str, known: &[&str]) -> Result<(), GitError> {
    let listed = Git::new(dir)
        .args([
            "rev-list",
            "--objects",
            "--no-object-names",
            commit,
            "--not",
        ])
        .args(known)
        .run()?;
    sync_objects(dir, listed.lines())
}

/// Sync the loose objects `ids`: `git mktree` and `git merge-tree` read no
/// `core.fsync` (seen with git 2.43) and leave what they write to the
/// operating system. One in a pack was synced with it.
fn sync_objects<'a>(dir: &Path, ids: impl IntoIterator<Item = &'a str>) -> Result<(), GitError> {
    let objects = common_dir(&own_git_dir(dir)?)?.join("objects");
    for id in ids {
        let Some((fan, rest)) = id.split_at_checked(2) else {
            continue;
        };
        match File::open(objects.join(fan).join(rest)) {
            Ok(object) => object.sync_all().map_err(GitError::Io)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(GitError::Io(e)),
        }
    }
    Ok(())
}

/// A file as the index last saw it.
struct Seen {
    path: String,
    /// Nanoseconds since 1970.
    modified: u128,
    size: u64,
}

/// Parse `git ls-files -z --debug`: each path, a NUL, and five lines.
fn seen(listing: &str) -> Vec<Seen> {
    let mut found = Vec::new();
    let mut rest = listing;
    while let Some((path, after)) = rest.split_once('\0') {
        let mut lines = after.splitn(6, '\n');
        let (mut modified, mut size) = (None, None);
        for line in lines.by_ref().take(5) {
            let line = line.trim_start();
            if let Some(time) = line.strip_prefix("mtime: ") {
                modified = time.split_once(':').and_then(|(secs, nanos)| {
                    let (secs, nanos): (u128, u128) = (secs.parse().ok()?, nanos.parse().ok()?);
                    Some(secs * 1_000_000_000 + nanos)
                });
            } else if let Some(of) = line.strip_prefix("size: ") {
                size = of.split('\t').next().and_then(|n| n.parse().ok());
            }
        }
        if let (Some(modified), Some(size)) = (modified, size) {
            found.push(Seen {
                path: path.to_owned(),
                modified,
                size,
            });
        }
        rest = lines.next().unwrap_or_default();
    }
    found
}

impl Workspace {
    /// Write again the files a power cut emptied: shorter than the index
    /// says, though not written since it said so. A file anyone changed has
    /// a later time and is left alone. With `booted_ms`, when the machine
    /// started, nothing is looked at unless the index was last written
    /// before then. The restored paths.
    pub fn restore_unsynced(&self, booted_ms: Option<u64>) -> Result<Vec<String>, GitError> {
        moving::finish(&self.path)?;
        if let Some(booted_ms) = booted_ms {
            let index = std::fs::metadata(own_git_dir(&self.path)?.join("index"));
            let written = index.and_then(|m| m.modified()).map_err(GitError::Io)?;
            if system_time_ms(written).is_some_and(|written| written >= booted_ms) {
                return Ok(Vec::new());
            }
        }
        let listing = Git::new(&self.path)
            .args(["ls-files", "-z", "--debug"])
            .run()?;
        let mut lost: Vec<String> = seen(&listing)
            .into_iter()
            .filter(|file| {
                let now = std::fs::symlink_metadata(self.path.join(&file.path));
                now.is_ok_and(|now| {
                    now.is_file()
                        && now.len() < file.size
                        && now.modified().ok().and_then(system_time_nanos) == Some(file.modified)
                })
            })
            .map(|file| file.path)
            .collect();
        lost.sort();
        if !lost.is_empty() {
            Git::new(&self.path)
                .no_hooks()
                .args(["checkout-index", "--force", "--index", "-z", "--stdin"])
                .stdin(lost.join("\0"))
                .run()?;
        }
        Ok(lost)
    }
}

#[allow(clippy::unwrap_used)] // tests: a panic is the failure report
#[cfg(test)]
mod tests {
    use super::*;
    use branchyard_testkit::Scratch;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Git::new(dir).args(args).run().unwrap();
        out.trim_end_matches('\n').to_owned()
    }

    /// The directories read from the files are the ones git names: in a
    /// repository, its git directory, a linked worktree, one with a relative
    /// link, a directory below the top, a bare repository and a submodule.
    #[test]
    fn the_git_directories_are_the_ones_git_names() {
        let scratch = Scratch::new("git-dirs");
        let (repo, linked) = (scratch.join("repo"), scratch.join("linked"));
        std::fs::create_dir_all(repo.join("below")).unwrap();
        git(&repo, &["init", "-q"]);
        let author = ["-c", "user.name=t", "-c", "user.email=t@example.test"];
        let first = ["commit", "-q", "--allow-empty", "-m", "first"];
        git(&repo, &[&author[..], &first[..]].concat());
        let to = linked.to_str().unwrap();
        git(&repo, &["worktree", "add", "-q", "--detach", to]);
        let bare = scratch.join("bare.git");
        let from = repo.to_str().unwrap();
        let into = bare.to_str().unwrap();
        git(&repo, &["clone", "-q", "--bare", from, into]);
        let allow = ["-c", "protocol.file.allow=always"];
        let add = ["submodule", "add", "-q", from, "sub"];
        git(&repo, &[&allow[..], &add[..]].concat());
        let relative = scratch.join("relative");
        std::fs::create_dir(&relative).unwrap();
        std::fs::write(relative.join(".git"), "gitdir: ../repo/.git\n").unwrap();

        for dir in [
            repo.clone(),
            repo.join(".git"),
            linked,
            relative,
            repo.join("below"),
            bare,
            repo.join("sub"),
        ] {
            let own = own_git_dir(&dir).unwrap();
            let common = dir.join(git(&dir, &["rev-parse", "--git-common-dir"]));
            let same = |a: &Path, b: &Path| {
                assert_eq!(a.canonicalize().unwrap(), b.canonicalize().unwrap());
            };
            let named = git(&dir, &["rev-parse", "--absolute-git-dir"]);
            same(&own, Path::new(&named));
            same(&common_dir(&own).unwrap(), &common);
        }
    }

    /// An agent can write both files that name them, as long as it likes. They
    /// are read no further than a path goes.
    #[test]
    fn a_file_that_names_a_git_directory_is_not_read_to_its_end() {
        let scratch = Scratch::new("git-dirs-long");
        let own = scratch.join("own");
        std::fs::create_dir(&own).unwrap();
        let (dot, commondir) = (scratch.join(".git"), own.join("commondir"));
        let text = [
            format!("gitdir: {}\n", own.display()),
            "../common\n".to_owned(),
        ];
        for (file, text) in [&dot, &commondir].into_iter().zip(text) {
            std::fs::write(file, text).unwrap();
        }
        assert_eq!(own_git_dir(scratch.path()).unwrap(), own);
        assert_eq!(common_dir(&own).unwrap(), own.join("../common"));
        for file in [&commondir, &dot] {
            // A terabyte that takes no space on the disk.
            let file = std::fs::File::options().write(true).open(file).unwrap();
            file.set_len(1 << 40).unwrap();
        }
        let too_long = |e: GitError| assert!(e.to_string().ends_with("it is too long"), "{e}");
        too_long(git_dir_on_disk(scratch.path()).unwrap_err());
        too_long(common_dir(&own).unwrap_err());
    }
}
