//! The file guard: a local harness held, by the operating system, to the
//! file scope its permission preset names.
//!
//! A preset decides the tool calls a harness asks Branchyard about. Several
//! harnesses run a shell write without asking (Pi, Antigravity, DeepSeek
//! Harness, Hermes, OpenCode on its defaults), so for them `read-only` and
//! `edit-worktree` decided nothing about files. When a turn runs under one
//! of those presets on this host, the engine starts the harness under
//! Landlock ([`branchyard_runtime::LocalProvider::write_guard`]) with the
//! preset's write scope, and the harness and everything it starts can
//! write only there:
//!
//! - `edit-worktree`: the branch's worktree; its git directory and the
//!   common directory's `objects`, `refs` and `logs`, so a commit the
//!   harness makes lands; the harness's `HOME` (the private home when the
//!   branch is isolated, your own `HOME` otherwise); the branch's private
//!   temporary directory; `/dev`; the scratch areas the branch may reach.
//! - `read-only`: `HOME`, the temporary directory and `/dev`. Not the
//!   worktree, and not the git directory: a read-only turn makes no commit.
//!
//! Landlock lets a harness write everything beneath a path it may write,
//! and nothing can carve a path back out. So when your own `HOME` holds
//! the repository (`/home/you/project`, the usual place), a scope with
//! `HOME` in it would hold the whole repository too: the turn then runs
//! unguarded and records why ([`home_holds`]); `--isolated` gives it a
//! private `HOME` the guard can hold.
//!
//! Reads, execution and the network are not the guard's (the network is
//! the egress policy's, `docs/egress.md`), nor is any one command: inside
//! the scope a harness writes what it likes, and with your own `HOME` in
//! scope it can write your dotfiles. `full`, `--yes`, `--ask` and explicit
//! rules name no scope and run unguarded; a sandbox provider's harness has
//! the sandbox as its boundary. A host without Landlock runs the turn
//! unguarded and records why. What a turn got is the branch's
//! [`Guard`], which `by show`, `by inspect` and `--json` print. See
//! `docs/modes.md#the-file-guard`.
//!
//! A delegating harness needs nothing more: the `by` its shell runs (and
//! `by mcp`) only talks to the engine's broker over a Unix socket, which
//! Landlock's file rights do not cover, and the child's turn runs on a
//! thread of the engine, outside the parent's restriction, under its own
//! guard.

use std::fmt;
use std::path::{Path, PathBuf};

use branchyard_provision::GuardEnforce;
use serde::{Deserialize, Serialize};

use crate::state::Record;
use crate::{PolicyPreset, Provider, Provisioning, Yard};

/// How a turn's file guard was applied (`enforced`, `advisory`, or `refused`).
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardEnforcement {
    /// Landlock held the harness and its children to the preset's write scope.
    Enforced,
    /// No OS file guard held writes; the turn ran with an advisory note
    /// (or ran in a sandbox, or under a preset with no file scope).
    Advisory,
    /// File guard enforcement was `required`, the guard could not hold, and
    /// the turn was refused before starting the harness.
    Refused,
}

impl GuardEnforcement {
    /// The canonical string form (`enforced`, `advisory`, or `refused`).
    pub fn as_str(self) -> &'static str {
        match self {
            GuardEnforcement::Enforced => "enforced",
            GuardEnforcement::Advisory => "advisory",
            GuardEnforcement::Refused => "refused",
        }
    }
}

impl fmt::Display for GuardEnforcement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn default_enforced() -> GuardEnforcement {
    GuardEnforcement::Enforced
}

fn default_advisory() -> GuardEnforcement {
    GuardEnforcement::Advisory
}

/// Why a required file guard could not hold on this host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuardRefusalCause {
    /// `BRANCHYARD_GUARD=off` explicitly disabled the file guard.
    DisabledByEnv,
    /// The local `HOME` directory contains the repository or worktree, so a
    /// Landlock scope allowing writes to `HOME` cannot protect the repository.
    HomeHoldsRepo {
        /// The `HOME` path that holds the repository.
        home: PathBuf,
    },
    /// The host kernel or OS does not provide Landlock write confinement.
    HostUnavailable,
}

impl GuardRefusalCause {
    /// Stable machine-readable cause name for error details.
    pub fn as_str(&self) -> &'static str {
        match self {
            GuardRefusalCause::DisabledByEnv => "disabled_by_env",
            GuardRefusalCause::HomeHoldsRepo { .. } => "home_holds_repo",
            GuardRefusalCause::HostUnavailable => "host_unavailable",
        }
    }
}

/// What held a branch's harness to its permission preset's file scope on
/// its last turn: `by show`'s `guard` line, `by log`'s `guard` event, and
/// the `guard` field of `by ls --json`, `by show --json` and `by inspect
/// --json`. Serialized as an object tagged by `kind`: `{"kind": "landlock",
/// "preset", "abi", "writable", "enforcement"}` or `{"kind": "none",
/// "reason", "enforcement"}`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Guard {
    /// Landlock held the harness, and every process it started, to writing
    /// beneath `writable` only.
    Landlock {
        /// The preset whose scope it is.
        preset: PolicyPreset,
        /// The kernel's Landlock ABI version.
        abi: u32,
        /// Where it could write, and everything beneath.
        writable: Vec<PathBuf>,
        /// How enforcement applied (`enforced`).
        #[serde(default = "default_enforced")]
        enforcement: GuardEnforcement,
    },
    /// Nothing below the harness held its writes, for this reason.
    #[serde(rename = "none")]
    Unguarded {
        /// Why: no preset with a file scope, a sandbox, or a host without
        /// Landlock (and what it said).
        reason: String,
        /// How enforcement applied (`advisory` when run unguarded, or
        /// `refused` when `required` blocked the turn).
        #[serde(default = "default_advisory")]
        enforcement: GuardEnforcement,
    },
}

impl Guard {
    /// How this guard state was enforced (`enforced`, `advisory`, or `refused`).
    pub fn enforcement(&self) -> GuardEnforcement {
        match self {
            Guard::Landlock { enforcement, .. } | Guard::Unguarded { enforcement, .. } => {
                *enforcement
            }
        }
    }

    /// One line for people, as `by show` and `by log` print it.
    pub fn describe(&self) -> String {
        match self {
            Guard::Landlock {
                preset,
                abi,
                enforcement,
                ..
            } => {
                format!(
                    "landlock ({preset}, ABI {abi}, {enforcement}): writes only in {}",
                    scope_words(*preset)
                )
            }
            Guard::Unguarded {
                reason,
                enforcement,
            } => format!("none ({enforcement}): {reason}"),
        }
    }
}

/// Where a preset's scope lets a harness write, in words.
fn scope_words(preset: PolicyPreset) -> &'static str {
    match preset {
        PolicyPreset::EditWorktree => {
            "its worktree, its git directory, HOME, its temporary directory and /dev"
        }
        _ => "HOME, its temporary directory and /dev; not its worktree",
    }
}

/// Whether `BRANCHYARD_GUARD=off` explicitly disabled the file guard.
fn env_guard_off() -> Option<String> {
    if std::env::var(branchyard_runtime::ENV_GUARD).is_ok_and(|v| v == "off") {
        Some(format!(
            "{}=off turns it off",
            branchyard_runtime::ENV_GUARD
        ))
    } else {
        None
    }
}

/// Whether this host can hold a local harness's writes, and its Landlock
/// ABI; why not otherwise (`BRANCHYARD_GUARD=off` turns it off). Detected
/// once per process. `by doctor`'s `host.landlock` row.
///
/// # Errors
///
/// The reason the guard is unavailable, as a turn records it.
pub fn support() -> Result<u32, String> {
    branchyard_runtime::LocalProvider::write_guard()
}

/// The first of `protected` that is `home` or lies beneath it, symlinks
/// resolved: a guard that lets a harness write in `home` lets it write
/// there too, since Landlock grants everything beneath a writable path.
/// `None` for a `home` that is not absolute, which the scope leaves out.
pub fn home_holds(home: &Path, protected: &[&Path]) -> Option<PathBuf> {
    if !home.is_absolute() {
        return None;
    }
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let home = real(home);
    protected
        .iter()
        .map(|path| real(path))
        .find(|path| path.starts_with(&home))
}

/// Why a turn whose `HOME` holds the repository runs unguarded.
fn held_by_home(home: &Path) -> String {
    format!(
        "your HOME ({}) holds this repository, and a guard that lets the harness write in HOME \
         would let it write the repository too; --isolated gives it a private HOME the guard \
         can hold",
        home.display()
    )
}

/// Refuse at admission (`run`, `send`, `fork`, `spawn`) when file guard
/// enforcement is `required` for a local turn whose preset names a file scope
/// (`read-only` or `edit-worktree`) and the guard cannot hold.
pub(crate) fn check(
    yard: &Yard,
    preset: Option<PolicyPreset>,
    provision: Option<&Provisioning>,
    provider: Option<&Provider>,
    isolated: bool,
    worktree: Option<&Path>,
) -> Result<(), crate::Error> {
    if provision.and_then(|p| p.guard).unwrap_or_default() != GuardEnforce::Required {
        return Ok(());
    }
    if crate::placement::sandboxed(provider) {
        return Ok(());
    }
    if preset.filter(|p| *p != PolicyPreset::Full).is_none() {
        return Ok(());
    }
    if let Some(why) = env_guard_off() {
        return Err(crate::Error::GuardUnavailable {
            cause: GuardRefusalCause::DisabledByEnv,
            reason: why,
        });
    }
    if !isolated {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let mut protected = vec![yard.root()];
            if let Some(wt) = worktree {
                protected.push(wt);
            }
            if home_holds(&home, &protected).is_some() {
                let reason = held_by_home(&home);
                return Err(crate::Error::GuardUnavailable {
                    cause: GuardRefusalCause::HomeHoldsRepo { home },
                    reason,
                });
            }
        }
    }
    if let Err(why) = support() {
        return Err(crate::Error::GuardUnavailable {
            cause: GuardRefusalCause::HostUnavailable,
            reason: why,
        });
    }
    Ok(())
}

/// What `by` says before a local run under `preset` (`isolated`: with a
/// private `HOME`; `holding_home`: your own `HOME`, when it holds the
/// repository, see [`home_holds`]): `Ok` the guard's line, `Err` the note
/// that the guard cannot hold this run; `None` when the preset names no
/// file scope.
pub fn banner(
    preset: Option<PolicyPreset>,
    isolated: bool,
    holding_home: Option<&Path>,
) -> Option<Result<String, String>> {
    let preset = preset.filter(|p| *p != PolicyPreset::Full)?;
    if let Some(why) = env_guard_off() {
        return Some(Err(format!(
            "no file guard on this host ({why}): --permissions {preset} decides only the tool \
             calls the harness asks Branchyard about"
        )));
    }
    if let (Some(home), false) = (holding_home, isolated) {
        return Some(Err(format!(
            "no file guard for this run: {}; --permissions {preset} decides only the tool calls \
             the harness asks Branchyard about",
            held_by_home(home)
        )));
    }
    Some(match support() {
        Ok(_) => {
            let home = match isolated {
                true => "its private HOME",
                false => "your own HOME",
            };
            Ok(match preset {
                PolicyPreset::EditWorktree => format!(
                    "landlock ({preset}): the harness can write only in its worktree, its git \
                     directory, {home}, its temporary directory and /dev"
                ),
                _ => format!(
                    "landlock ({preset}): the harness can write only in {home}, its temporary \
                     directory and /dev, not its worktree"
                ),
            })
        }
        Err(why) => Err(format!(
            "no file guard on this host ({why}): --permissions {preset} decides only the tool \
             calls the harness asks Branchyard about"
        )),
    })
}

/// Why `plan` refused a turn before starting its harness, paired with the
/// refused [`Guard`] object to record on the branch and in its turn log.
pub(crate) struct GuardRefusal {
    pub guard: Guard,
    pub message: String,
}

/// The turn's guard: the write scope to start a local harness with (`None`:
/// unguarded) and what to record. `home` is the harness's `HOME`; `None`
/// for a harness in a sandbox, which is its own boundary.
pub(crate) fn plan(
    yard: &Yard,
    record: &Record,
    preset: Option<PolicyPreset>,
    home: Option<&Path>,
    enforce: GuardEnforce,
) -> Result<(Option<Vec<PathBuf>>, Guard), GuardRefusal> {
    let advisory = |reason: String| {
        Ok((
            None,
            Guard::Unguarded {
                reason,
                enforcement: GuardEnforcement::Advisory,
            },
        ))
    };
    let Some(home) = home else {
        return advisory(format!(
            "the harness runs in a sandbox ({}), which is its boundary",
            record.info.provider
        ));
    };
    let preset =
        match preset {
            None => return advisory(
                "no permission preset names a file scope (--yes, --ask and explicit rules name \
                 none)"
                    .into(),
            ),
            Some(PolicyPreset::Full) => {
                return advisory("the full preset allows every tool and names no file scope".into())
            }
            Some(preset) => preset,
        };
    let unavailable = |reason: String| {
        if enforce == GuardEnforce::Required {
            Err(GuardRefusal {
                guard: Guard::Unguarded {
                    reason: reason.clone(),
                    enforcement: GuardEnforcement::Refused,
                },
                message: format!(
                    "the file guard is required, but {reason}; the harness was not started \
                     (docs/modes.md#the-file-guard)"
                ),
            })
        } else {
            advisory(reason)
        }
    };
    if let Some(why) = env_guard_off() {
        return unavailable(format!("this host cannot hold it: {why}"));
    }
    if home_holds(home, &[yard.root(), &record.info.worktree]).is_some() {
        return unavailable(held_by_home(home));
    }
    let abi = match support() {
        Ok(abi) => abi,
        Err(why) => return unavailable(format!("this host cannot hold it: {why}")),
    };
    let writable = scope(yard, record, preset, home).map_err(|reason| GuardRefusal {
        guard: Guard::Unguarded {
            reason: reason.clone(),
            enforcement: GuardEnforcement::Refused,
        },
        message: format!(
            "could not work out where its harness may write: {reason}; the harness was not started"
        ),
    })?;
    Ok((
        Some(writable.clone()),
        Guard::Landlock {
            preset,
            abi,
            writable,
            enforcement: GuardEnforcement::Enforced,
        },
    ))
}

/// Where a harness under `preset` may write, as the module documentation
/// lists it.
fn scope(
    yard: &Yard,
    record: &Record,
    preset: PolicyPreset,
    home: &Path,
) -> Result<Vec<PathBuf>, String> {
    let store = yard.store();
    let mut paths = Vec::new();
    if preset == PolicyPreset::EditWorktree {
        let worktree = &record.info.worktree;
        paths.push(worktree.clone());
        let git_dir = crate::git::run(
            worktree,
            &["rev-parse", "--path-format=absolute", "--git-dir"],
        )
        .map(|dir| PathBuf::from(dir.trim()))
        .map_err(|e| format!("could not find its git directory: {e}"))?;
        let common = crate::git::common_dir(worktree)
            .map_err(|e| format!("could not find its repository's git directory: {e}"))?;
        if git_dir != common {
            paths.extend(["objects", "refs", "logs"].map(|dir| common.join(dir)));
        }
        paths.push(git_dir);
        // A local harness writes its scratch areas in place.
        if let Ok(areas) = crate::storage::authorized_scratch(yard, &record.info.name) {
            paths.extend(
                areas
                    .iter()
                    .map(|area| crate::storage::scratch_dir(&store, &area.name)),
            );
        }
    }
    if home.is_absolute() {
        paths.push(home.to_path_buf());
    }
    paths.push(store.tmp(&record.info.name));
    paths.push(PathBuf::from("/dev"));
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guard_serializes_tagged_by_kind_and_enforcement() {
        let held = Guard::Landlock {
            preset: PolicyPreset::EditWorktree,
            abi: 7,
            writable: vec!["/w".into(), "/dev".into()],
            enforcement: GuardEnforcement::Enforced,
        };
        assert_eq!(
            serde_json::to_value(&held).unwrap(),
            serde_json::json!({
                "kind": "landlock",
                "preset": "edit-worktree",
                "abi": 7,
                "writable": ["/w", "/dev"],
                "enforcement": "enforced"
            })
        );
        let none = Guard::Unguarded {
            reason: "why".into(),
            enforcement: GuardEnforcement::Advisory,
        };
        assert_eq!(
            serde_json::to_value(&none).unwrap(),
            serde_json::json!({"kind": "none", "reason": "why", "enforcement": "advisory"})
        );
        // Legacy records written before `enforcement` existed default cleanly.
        let back: Guard = serde_json::from_value(serde_json::json!({
            "kind": "none",
            "reason": "why"
        }))
        .unwrap();
        assert_eq!(back, none);
        let legacy_landlock: Guard = serde_json::from_value(serde_json::json!({
            "kind": "landlock",
            "preset": "edit-worktree",
            "abi": 7,
            "writable": ["/w", "/dev"]
        }))
        .unwrap();
        assert_eq!(legacy_landlock, held);

        let refused = Guard::Unguarded {
            reason: "blocked".into(),
            enforcement: GuardEnforcement::Refused,
        };
        assert_eq!(
            serde_json::to_value(&refused).unwrap(),
            serde_json::json!({"kind": "none", "reason": "blocked", "enforcement": "refused"})
        );
    }

    #[test]
    fn a_guard_describes_itself() {
        let held = Guard::Landlock {
            preset: PolicyPreset::ReadOnly,
            abi: 3,
            writable: Vec::new(),
            enforcement: GuardEnforcement::Enforced,
        };
        assert_eq!(
            held.describe(),
            "landlock (read-only, ABI 3, enforced): writes only in HOME, its temporary directory \
             and /dev; not its worktree"
        );
        let none = Guard::Unguarded {
            reason: "the full preset allows every tool and names no file scope".into(),
            enforcement: GuardEnforcement::Advisory,
        };
        assert_eq!(
            none.describe(),
            "none (advisory): the full preset allows every tool and names no file scope"
        );
        let refused = Guard::Unguarded {
            reason: "BRANCHYARD_GUARD=off turns it off".into(),
            enforcement: GuardEnforcement::Refused,
        };
        assert_eq!(
            refused.describe(),
            "none (refused): BRANCHYARD_GUARD=off turns it off"
        );
    }

    #[test]
    fn a_home_holds_what_lies_beneath_it_and_only_that() {
        let home = Path::new("/home/alice");
        let project = Path::new("/home/alice/project");
        assert_eq!(home_holds(home, &[project]), Some(project.to_path_buf()));
        assert_eq!(home_holds(home, &[home]), Some(home.to_path_buf()));
        // Components, not characters: /home/alicia is not beneath it.
        assert_eq!(home_holds(home, &[Path::new("/home/alicia/p")]), None);
        assert_eq!(home_holds(home, &[Path::new("/srv/project")]), None);
        assert_eq!(home_holds(Path::new("/"), &[project]), Some(project.into()));
        // A HOME the scope leaves out holds nothing.
        assert_eq!(home_holds(Path::new(""), &[project]), None);
        assert_eq!(home_holds(Path::new("home"), &[project]), None);
    }

    #[test]
    fn only_a_preset_with_a_scope_has_a_banner() {
        assert_eq!(banner(None, false, None), None);
        assert_eq!(banner(Some(PolicyPreset::Full), true, None), None);
        // Hosts differ: either the guard's line or the note, never empty.
        match banner(Some(PolicyPreset::EditWorktree), false, None) {
            Some(Ok(line)) => {
                assert!(line.starts_with("landlock (edit-worktree)"), "{line}");
                assert!(line.contains("your own HOME"), "{line}");
            }
            Some(Err(note)) => assert!(note.starts_with("no file guard on this host"), "{note}"),
            None => panic!("edit-worktree has a scope"),
        }
        if let Some(Ok(line)) = banner(Some(PolicyPreset::ReadOnly), true, None) {
            assert!(line.contains("its private HOME"), "{line}");
            assert!(line.contains("not its worktree"), "{line}");
        }
        // Your own HOME holding the repository: no guard claimed, even
        // without querying Landlock; a private HOME is held when supported.
        let home = Path::new("/home/alice");
        if env_guard_off().is_none() {
            let note = banner(Some(PolicyPreset::EditWorktree), false, Some(home))
                .unwrap()
                .unwrap_err();
            assert!(
                note.starts_with("no file guard for this run: your HOME (/home/alice) holds"),
                "{note}"
            );
            assert!(note.contains("--isolated"), "{note}");
        }
        if support().is_ok() {
            assert!(matches!(
                banner(Some(PolicyPreset::EditWorktree), true, Some(home)),
                Some(Ok(_))
            ));
        }
    }
}
