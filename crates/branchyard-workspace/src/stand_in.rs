//! Git directories of ours, through which git looks at folders that an agent
//! can write.
//!
//! Git does what a repository's configuration says, and that can be to run a
//! program: for a file that it compares, to hear what changed, to fetch a
//! commit that is missing. An agent can write the `.git` of its worktree, the
//! git directory which that names, and every repository inside. What it may
//! not run in its sandbox, git would then run outside of it.
//!
//! So a look gives git a directory that we wrote, and the agent's index. Links
//! in it lead to the agent's references and objects. Its configuration is the
//! one of the person's repository, or, for a repository inside, one of ours.

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{symlink, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Instant;

use branchyard_support::time;
use rustix::fs::OFlags;

use crate::git::{failed, Git, GitError};
use crate::power::common_dir;
use crate::repo::unique_suffix;

/// For opening a file where an agent can write: fail if it is a symbolic
/// link.
pub(crate) const NO_LINK: i32 = OFlags::NOFOLLOW.bits() as i32;

/// Nor wait for somebody to write into it, if it is a named pipe.
const NO_WAIT: i32 = OFlags::NONBLOCK.bits() as i32;

/// What the names of the folders with our git directories start with.
const PREFIX: &str = "branchyard-look-";

/// How old such a folder is that a killed process left, in milliseconds.
const STRAY: u64 = 60 * 60 * 1000;

/// The settings of a repository that say how it keeps its files. None can name
/// a program.
const KEPT: &str = r"^(core\.(autocrlf|checkstat|eol|excludesfile|filemode|ignorecase|precomposeunicode|sparsecheckout|sparsecheckoutcone|symlinks|trustctime)|extensions\.(objectformat|refstorage)|index\.sparse)$";

/// The stand-ins of one look, removed when this is dropped.
pub(crate) struct StandIns {
    /// Their folder, in the git directory of the person's repository. An
    /// agent that is held to its worktree cannot write there, and a setting
    /// that the person has for all repositories below a folder still counts.
    at: PathBuf,
    made: Cell<usize>,
    until: Instant,
}

impl StandIns {
    /// None yet, for the repository whose git directory is `common`. What
    /// runs through them ends at `until`.
    pub(crate) fn new(common: &Path, until: Instant) -> io::Result<StandIns> {
        for entry in fs::read_dir(common)?.flatten() {
            let ours = entry.file_name().to_string_lossy().starts_with(PREFIX);
            let made = || time::system_time_ms(entry.metadata().ok()?.modified().ok()?);
            if ours && made().is_some_and(|made| time::now_ms().saturating_sub(made) > STRAY) {
                branchyard_support::cleanup_dir(entry.path());
            }
        }
        let at = common.join(format!("{PREFIX}{}", unique_suffix()));
        fs::create_dir(&at)?;
        let made = Cell::new(0);
        Ok(StandIns { at, made, until })
    }

    /// When what runs through them ends.
    pub(crate) fn until(&self) -> Instant {
        self.until
    }

    /// A new one at `at` in their folder, with the `HEAD` of the git directory
    /// `own` and for its index, and for the files in `folder`, if there are any.
    fn make(&self, at: &Path, own: &Path, folder: Option<&Path>) -> Result<StandIn, GitError> {
        let at = self.at.join(at);
        fs::create_dir_all(at.join("info"))?;
        // Git takes no link for it.
        fs::write(at.join("HEAD"), text_of(&own.join("HEAD"))?)?;
        // What the index goes on from, if git keeps it in two parts.
        for entry in fs::read_dir(own)? {
            let name = entry?.file_name();
            if name.as_bytes().starts_with(b"sharedindex.") {
                link(own, &at, &name)?;
            }
        }
        Ok(StandIn {
            folder: folder.unwrap_or(&at).to_owned(),
            at,
            index: own.join("index"),
            leaves_out_filters: true,
            until: self.until,
        })
    }

    /// One for the worktree at `folder` of the repository at `common`, which
    /// keeps the git directory `own` for it.
    pub(crate) fn of_worktree(
        &self,
        common: &Path,
        own: &Path,
        folder: &Path,
    ) -> Result<StandIn, GitError> {
        // Git writes the index through this one, to finish a move.
        let index = own.join("index");
        if fs::symlink_metadata(&index).is_ok_and(|index| !index.is_file()) {
            return Err(GitError::Parse(format!("{} is no file", index.display())));
        }
        // A setting of the person's may go by where git keeps its worktrees.
        let at = own.strip_prefix(common).unwrap_or(Path::new("worktrees"));
        let mut stand_in = self.make(at, own, Some(folder))?;
        fs::write(stand_in.at.join("commondir"), common.as_os_str().as_bytes())?;
        link(own, &stand_in.at, "reftable")?;
        // The person's filters run, and none that only this worktree has.
        let filters = stand_in.settings(&own.join("config.worktree"), r"^filter\.")?;
        stand_in.leaves_out_filters = !filters.is_empty();
        let sparse = stand_in.sparse(own)?;
        fs::write(stand_in.at.join("config.worktree"), sparse)?;
        Ok(stand_in)
    }

    /// One for a repository inside a worktree, with the git directory `own`:
    /// for the files in `folder`, or for its commits alone. No filter of
    /// anyone's runs: what a program of the person's does, a setting in this
    /// repository may decide.
    pub(crate) fn of_repository(
        &self,
        own: &Path,
        folder: Option<&Path>,
    ) -> Result<StandIn, GitError> {
        let common = common_dir(own)?;
        let at = self.made.replace(self.made.get() + 1).to_string();
        let stand_in = self.make(Path::new(&at), own, folder)?;
        // Where it has worktrees of its own, each has a `HEAD`.
        for name in [
            "objects",
            "refs",
            "packed-refs",
            "reftable",
            "shallow",
            "worktrees",
        ] {
            link(&common, &stand_in.at, name)?;
        }
        link(&common, &stand_in.at, "info/exclude")?;
        fs::create_dir(stand_in.at.join("logs"))?;
        link(own, &stand_in.at, "logs/HEAD")?;
        fs::write(stand_in.at.join("info/attributes"), "* -filter\n")?;
        let ours = "[core]\n\trepositoryformatversion = 1\n\tbare = false\n";
        let kept = stand_in.kept(&common.join("config"))?;
        let config = [ours.as_bytes(), &kept, &stand_in.sparse(own)?].concat();
        fs::write(stand_in.at.join("config"), config)?;
        Ok(stand_in)
    }
}

impl Drop for StandIns {
    fn drop(&mut self) {
        branchyard_support::cleanup_dir(&self.at);
    }
}

/// A git directory that stands in for one which an agent can write.
pub(crate) struct StandIn {
    at: PathBuf,
    folder: PathBuf,
    index: PathBuf,
    leaves_out_filters: bool,
    until: Instant,
}

impl StandIn {
    /// The git directory.
    pub(crate) fn git_dir(&self) -> &Path {
        &self.at
    }

    /// The folder with the files.
    pub(crate) fn folder(&self) -> &Path {
        &self.folder
    }

    /// The index, which is the one of the git directory that it stands in for.
    pub(crate) fn index(&self) -> &Path {
        &self.index
    }

    /// Whether a filter may have given files in the folder their form that does
    /// not run here.
    pub(crate) fn leaves_out_filters(&self) -> bool {
        self.leaves_out_filters
    }

    /// Git in the folder, by this git directory. It runs no hook: a person may
    /// keep theirs in the repository, and an agent can write those.
    pub(crate) fn git(&self) -> Git {
        Git::new(&self.folder)
            .no_hooks()
            .until(self.until)
            .env("GIT_DIR", &self.at)
            .env("GIT_WORK_TREE", &self.folder)
            .env("GIT_INDEX_FILE", &self.index)
    }

    /// What the git directory `own` says for its worktree alone, as for one that
    /// has only some of the files.
    fn sparse(&self, own: &Path) -> Result<Vec<u8>, GitError> {
        link(own, &self.at, "info/sparse-checkout")?;
        self.kept(&own.join("config.worktree"))
    }

    /// The settings [`KEPT`] of the configuration in `file`, for one of ours.
    fn kept(&self, file: &Path) -> Result<Vec<u8>, GitError> {
        let mut kept = Vec::new();
        for setting in self.settings(file, KEPT)? {
            let mut parts = setting.splitn(2, |byte| *byte == b'\n');
            let name = String::from_utf8_lossy(parts.next().unwrap_or_default());
            let (section, key) = name.split_once('.').unwrap_or((&name, ""));
            kept.extend(format!("[{section}]\n\t{key} = \"").bytes());
            // One with no value is on.
            for byte in parts.next().unwrap_or(b"true") {
                match byte {
                    b'\n' => kept.extend(b"\\n"),
                    b'"' | b'\\' => kept.extend([b'\\', *byte]),
                    _ => kept.push(*byte),
                }
            }
            kept.extend(b"\"\n");
        }
        Ok(kept)
    }

    /// The settings of the configuration in `file` whose names fit `names`.
    fn settings(&self, file: &Path, names: &str) -> Result<Vec<Vec<u8>>, GitError> {
        if !file.exists() {
            return Ok(Vec::new());
        }
        let asked = self.git().args(["config", "-z", "--file"]).arg(file);
        settings(asked.args(["--get-regexp", names]))
    }
}

/// What `asked`, a `git config` that ends each thing it prints with a NUL,
/// finds.
pub(crate) fn settings(asked: Git) -> Result<Vec<Vec<u8>>, GitError> {
    let (out, args) = asked.output()?;
    // Exit 1 is git's "none", and its answer when there is no such file.
    if !matches!(out.status.code(), Some(0 | 1)) {
        return Err(failed(args, &out));
    }
    let all = out.stdout.split(|byte| *byte == 0);
    Ok(all
        .filter(|one| !one.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

/// Make `to` lead to `name` in the git directory `from` as it does there, if
/// that has it.
fn link(from: &Path, to: &Path, name: impl AsRef<OsStr>) -> io::Result<()> {
    let name = Path::new(name.as_ref());
    match fs::symlink_metadata(from.join(name)) {
        Ok(_) => symlink(from.join(name), to.join(name)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// The text of the small file at `path`, where an agent can write. Fails for
/// one that is not small.
pub(crate) fn text_of(path: &Path) -> io::Result<String> {
    const SMALL: usize = 64 * 1024;
    let read = || {
        let mut options = File::options();
        let options = options.read(true).custom_flags(NO_LINK | NO_WAIT);
        let file = options.open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("it is no file"));
        }
        let mut text = Vec::new();
        file.take(SMALL as u64).read_to_end(&mut text)?;
        match text.len() < SMALL {
            true => String::from_utf8(text).map_err(io::Error::other),
            false => Err(io::Error::other("it is too long")),
        }
    };
    read().map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}
