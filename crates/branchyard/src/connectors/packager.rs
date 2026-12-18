//! Where connector packages come from: the bundles a gateway serves, the
//! harness package of each (`anvil package harness`), and the index of a
//! grant (`anvil connectors index`). [`Packager`] is the seam; tests use a
//! fake, [`AnvilPackager`] runs Anvil's CLI.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// A bundle a gateway serves: a directory with a canonical `air.yaml` or
/// `air.json`, named by its path under the bundle root (the connector id).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bundle {
    /// The connector id: the bundle's path under the root, folded as the
    /// fleet folds it (`shipping/v2` is `shipping_v2`).
    pub id: String,
    pub path: PathBuf,
    /// The bundle's content hash (BLAKE3 of its files, hex), paired with
    /// the connector ID in the package cache.
    pub hash: String,
}

/// Packages connectors for harnesses.
pub trait Packager: Send + Sync + std::fmt::Debug {
    /// The bundles the gateway serves.
    fn served(&self) -> Result<Vec<Bundle>, String>;
    /// Write `bundle`'s harness package, gateway mode, into `out`, an empty
    /// directory: `SKILL.md`, `reference/`, the SDKs and the CLI.
    fn package(&self, bundle: &Bundle, out: &Path) -> Result<(), String>;
    /// Write the index of `bundles` for the grant in the JSON file
    /// `grants` (a list of grant entries) to `out`.
    fn index(&self, grants: &Path, bundles: &[Bundle], out: &Path) -> Result<(), String>;
    /// Write the composite of `bundles` into `out` (Anvil ADR-0031): one
    /// client over the connector packages already in `packages` (one
    /// directory per connector id), and flows, DAGs of calls across them.
    /// Asked only when a grant names two or more connectors. A packager
    /// that cannot compose writes nothing, and the connectors stay usable
    /// one by one.
    fn compose(&self, bundles: &[Bundle], packages: &Path, out: &Path) -> Result<(), String> {
        let _ = (bundles, packages, out);
        Ok(())
    }
}

/// Anvil's CLI, over the bundles found under `root`:
///
/// - `anvil package harness <bundle> --out <dir> --workspace <root> --connector <id>`
/// - `anvil connectors compose --out <dir> --skills-root <dir> --workspace <root> <bundle...>`
/// - `anvil connectors index --grants <file> --out INDEX.md --workspace <root> <bundle...>`
///
/// `--workspace` makes Anvil name each bundle by its fleet id (its folded
/// path under `root`), so the index matches grants for nested bundles.
#[derive(Clone, Debug)]
pub struct AnvilPackager {
    /// The command and any leading arguments, such as `["anvil"]` or
    /// `["node", "/opt/anvil/packages/cli/dist/bin-anvil.js"]`.
    pub command: Vec<String>,
    /// The bundle root the gateway serves (`anvil serve mcp <root> --fleet`).
    pub root: PathBuf,
}

impl AnvilPackager {
    fn run(&self, args: &[&str]) -> Result<(), String> {
        let (program, lead) = self
            .command
            .split_first()
            .ok_or("no anvil command is configured")?;
        let output = branchyard_support::child::command(program)
            .args(lead)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("could not run {program}: {e}"))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let last = stderr.trim().lines().last().unwrap_or("").trim();
        Err(format!(
            "anvil {} failed ({}){}",
            args.first().copied().unwrap_or(""),
            output.status,
            match last.is_empty() {
                true => String::new(),
                false => format!(": {last}"),
            }
        ))
    }
}

impl Packager for AnvilPackager {
    fn served(&self) -> Result<Vec<Bundle>, String> {
        discover(&self.root)
    }

    fn package(&self, bundle: &Bundle, out: &Path) -> Result<(), String> {
        let (path, out) = (bundle.path.display().to_string(), out.display().to_string());
        let root = self.root.display().to_string();
        // The connector id is the folded bundle path, as the fleet serves it.
        self.run(&[
            "package",
            "harness",
            &path,
            "--out",
            &out,
            "--workspace",
            &root,
            "--connector",
            &bundle.id,
        ])
    }

    fn index(&self, grants: &Path, bundles: &[Bundle], out: &Path) -> Result<(), String> {
        let (grants, out) = (grants.display().to_string(), out.display().to_string());
        let paths: Vec<String> = bundles
            .iter()
            .map(|b| b.path.display().to_string())
            .collect();
        let root = self.root.display().to_string();
        let mut args = vec![
            "connectors",
            "index",
            "--grants",
            &grants,
            "--out",
            &out,
            "--workspace",
            &root,
        ];
        args.extend(paths.iter().map(String::as_str));
        self.run(&args)
    }

    fn compose(&self, bundles: &[Bundle], packages: &Path, out: &Path) -> Result<(), String> {
        let (packages, out) = (packages.display().to_string(), out.display().to_string());
        let paths: Vec<String> = bundles
            .iter()
            .map(|b| b.path.display().to_string())
            .collect();
        let root = self.root.display().to_string();
        let mut args = vec![
            "connectors",
            "compose",
            "--out",
            &out,
            "--skills-root",
            &packages,
            "--workspace",
            &root,
        ];
        args.extend(paths.iter().map(String::as_str));
        self.run(&args)
    }
}

/// Directories skipped while looking for bundles.
const SKIP: &[&str] = &["node_modules", "target", "dist"];
/// How deep under the root a bundle may be.
const DEPTH: usize = 4;

/// Discover the bundle at `root` or the bundles beneath it, sorted by ID.
/// A directory that holds `air.yaml` or `air.json` ends the search there.
pub fn discover(root: &Path) -> Result<Vec<Bundle>, String> {
    if !root.is_dir() {
        return Err(format!(
            "the bundle root {} is not a directory",
            root.display()
        ));
    }
    let mut out = Vec::new();
    walk(root, root, 0, &mut out)?;
    out.sort_by(|a, b| a.id.cmp(&b.id));
    for pair in out.windows(2) {
        if pair[0].id == pair[1].id {
            return Err(format!(
                "connector ID {} is ambiguous: {} and {} fold to the same name",
                pair[0].id,
                pair[0].path.display(),
                pair[1].path.display()
            ));
        }
    }
    Ok(out)
}

fn walk(root: &Path, dir: &Path, depth: usize, out: &mut Vec<Bundle>) -> Result<(), String> {
    if dir.join("air.yaml").is_file() || dir.join("air.json").is_file() {
        // Anvil names an explicitly selected single bundle by its directory,
        // even if the generated runtime beneath it embeds another AIR file.
        let rel = if dir == root {
            std::path::absolute(root)
                .map_err(|e| format!("resolve {}: {e}", root.display()))?
                .file_name()
                .ok_or("the bundle root has no directory name")?
                .to_string_lossy()
                .into_owned()
        } else {
            dir.strip_prefix(root)
                .map_err(|e| e.to_string())?
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/")
        };
        let id = branchyard_provision::connectors::fold_connector(&rel);
        if branchyard_provision::connectors::check_connector(&id).is_ok() {
            out.push(Bundle {
                // At a repository root the yard writes its database and
                // packages beside the AIR. Anvil also keeps private state.
                hash: hash_tree(dir, &[".branchyard", ".anvil"])?,
                id,
                path: dir.to_path_buf(),
            });
        }
        return Ok(());
    }
    if depth >= DEPTH {
        return Ok(());
    }
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| format!("read {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || SKIP.contains(&name.as_str()) {
            continue;
        }
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            walk(root, &entry.path(), depth + 1, out)?;
        }
    }
    Ok(())
}

/// BLAKE3 over a directory's regular files: each relative path, length and
/// content, in path order. Links are not followed.
pub fn hash_dir(dir: &Path) -> Result<String, String> {
    hash_tree(dir, &[])
}

fn hash_tree(dir: &Path, skip_at_root: &[&str]) -> Result<String, String> {
    let mut files = Vec::new();
    collect(dir, dir, &mut files, skip_at_root)?;
    files.sort();
    let mut hasher = blake3::Hasher::new();
    for rel in files {
        let bytes = fs::read(dir.join(&rel)).map_err(|e| format!("read {rel}: {e}"))?;
        hasher.update(rel.as_bytes());
        hasher.update(&[0]);
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// [`hash_dir`], remembered for this process by what a stat of every file
/// says (its path, size and modification time): a directory whose files
/// are as they were is not read again. Returns the digest and whether it
/// came from the memory. A store is read-only and content-addressed, so a
/// turn pays one hash per entry per process, then a walk of stats. A file
/// rewritten in place with its size and time kept would not be seen; that
/// is not a defence against a writer, only against a host that holds
/// another bundle than the one a manifest admitted.
pub(crate) fn hash_dir_cached(dir: &Path) -> Result<(String, bool), String> {
    use branchyard_support::LockExt as _;
    static REMEMBERED: std::sync::OnceLock<std::sync::Mutex<HashMap<PathBuf, (String, String)>>> =
        std::sync::OnceLock::new();
    let memory = REMEMBERED.get_or_init(Default::default);
    let print = fingerprint(dir)?;
    if let Some((seen, digest)) = memory.lock_recovering("hashed bundles").get(dir) {
        if *seen == print {
            return Ok((digest.clone(), true));
        }
    }
    let digest = hash_dir(dir)?;
    memory
        .lock_recovering("hashed bundles")
        .insert(dir.to_path_buf(), (print, digest.clone()));
    Ok((digest, false))
}

/// What a stat of every file [`hash_dir`] reads says, hashed.
fn fingerprint(dir: &Path) -> Result<String, String> {
    let mut files = Vec::new();
    collect(dir, dir, &mut files, &[])?;
    files.sort();
    let mut hasher = blake3::Hasher::new();
    for rel in files {
        let meta = fs::metadata(dir.join(&rel)).map_err(|e| format!("stat {rel}: {e}"))?;
        let modified = meta
            .modified()
            .ok()
            .and_then(branchyard_support::time::system_time_nanos)
            .unwrap_or(0);
        hasher.update(rel.as_bytes());
        hasher.update(&[0]);
        hasher.update(&meta.len().to_le_bytes());
        hasher.update(&modified.to_le_bytes());
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn collect(
    root: &Path,
    dir: &Path,
    out: &mut Vec<String>,
    skip_at_root: &[&str],
) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if kind.is_dir() {
            if name == "node_modules" || name == ".git" || skip_at_root.contains(&name.as_str()) {
                continue;
            }
            collect(root, &entry.path(), out, &[])?;
        } else if kind.is_file() {
            let rel = entry
                .path()
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .into_owned();
            out.push(rel);
        }
    }
    Ok(())
}

/// Copy a directory tree: directories, regular files with their modes,
/// and nothing else (links are skipped).
pub(crate) fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|e| format!("create {}: {e}", to.display()))?;
    for entry in fs::read_dir(from).map_err(|e| format!("read {}: {e}", from.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target)
                .map_err(|e| format!("copy {}: {e}", entry.path().display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundles_are_found_by_their_air_file_and_hashed_by_content() {
        let root = tempfile::tempdir().unwrap();
        let mk = |rel: &str, file: &str, body: &str| {
            let dir = root.path().join(rel);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(file), body).unwrap();
        };
        mk("github", "air.yaml", "service: github");
        mk("github/nested", "air.yaml", "not a separate bundle");
        mk("shipping/v2", "air.json", "{}");
        mk("notes", "README.md", "no air file");
        mk(".hidden", "air.yaml", "skipped");
        let found = discover(root.path()).unwrap();
        let ids: Vec<&str> = found.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, ["github", "shipping_v2"]);
        let before = found[0].hash.clone();
        mk("github", "air.yaml", "service: github2");
        assert_ne!(discover(root.path()).unwrap()[0].hash, before);
        assert!(discover(&root.path().join("missing")).is_err());
    }

    #[test]
    fn an_explicit_bundle_root_is_served_once_as_anvils_fleet_names_it() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().join("payments.v2");
        fs::create_dir_all(root.join("runtime")).unwrap();
        // Generated bundles may embed the same AIR in their runtime.
        fs::write(root.join("air.yaml"), "service: payments").unwrap();
        fs::write(root.join("runtime/air.json"), "{}").unwrap();
        let bundles = discover(&root).unwrap();
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].id, "payments_v2");
        assert_eq!(bundles[0].path, root);
    }

    #[test]
    fn a_repository_bundle_ignores_yard_state_but_tracks_its_sources() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().join("payments");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("air.json"), "{}").unwrap();
        let served_hash = || discover(&root.join(".")).unwrap().remove(0).hash;
        let admitted = served_hash();
        for path in [
            ".branchyard/state.db",
            ".branchyard/state.db-wal",
            ".branchyard/connectors/cache/payments@old/harness.json",
            ".branchyard/tools-publish-cache/payments@old/harness.json",
            ".anvil/approvals.jsonl",
        ] {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, "first").unwrap();
            assert_eq!(served_hash(), admitted, "{path}");
            fs::write(&file, "changed").unwrap();
            assert_eq!(served_hash(), admitted, "{path}");
        }
        // A published store entry still accounts for every packaged file.
        assert_ne!(hash_dir(&root).unwrap(), admitted);
        let mut configured = admitted;
        for source in [".config", "src/.branchyard/config", "src/.anvil/config"] {
            let file = root.join(source);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "active").unwrap();
            let changed = served_hash();
            assert_ne!(changed, configured, "{source}");
            configured = changed;
        }
        fs::write(root.join("air.json"), r#"{"service":"payments"}"#).unwrap();
        assert_ne!(served_hash(), configured);
    }

    #[test]
    fn two_bundle_paths_cannot_share_a_fleet_connector_id() {
        let root = tempfile::tempdir().unwrap();
        for name in ["team/orders", "team_orders"] {
            let dir = root.path().join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("air.yaml"), "service: orders").unwrap();
        }
        let error = discover(root.path()).unwrap_err();
        assert!(error.contains("team_orders"), "{error}");
        assert!(error.contains("team/orders"), "{error}");
    }

    #[test]
    fn a_directory_is_hashed_once_until_a_file_in_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "one").unwrap();
        let (first, remembered) = hash_dir_cached(dir.path()).unwrap();
        assert!(!remembered);
        assert_eq!(first, hash_dir(dir.path()).unwrap());
        let (again, remembered) = hash_dir_cached(dir.path()).unwrap();
        assert!(remembered, "a second look reads no file");
        assert_eq!(again, first);
        // A different size is seen.
        fs::write(dir.path().join("a"), "three").unwrap();
        let (changed, remembered) = hash_dir_cached(dir.path()).unwrap();
        assert!(!remembered);
        assert_ne!(changed, first);
        // So is a new file.
        fs::write(dir.path().join("b"), "").unwrap();
        let (added, remembered) = hash_dir_cached(dir.path()).unwrap();
        assert!(!remembered);
        assert_ne!(added, changed);
    }
}
