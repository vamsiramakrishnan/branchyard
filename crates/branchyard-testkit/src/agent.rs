#![allow(clippy::expect_used, clippy::panic)] // tests: a panic is the failure report
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use branchyard_support::LockExt;

/// The `fake-acp-agent` binary from branchyard-runtime, built once per
/// target directory and profile.
///
/// Cargo exposes a binary's path (`CARGO_BIN_EXE_*`) only to the tests of
/// its own package, and a macro such as `env!` expands in the consumer, so
/// the caller passes one path inside the build it is running in: the `by`
/// binary (`Path::new(env!("CARGO_BIN_EXE_by"))`), or any file under
/// `target/<profile>/`, such as the test executable
/// ([`fake_agent_here`]).
pub fn fake_agent(artifact: &Path) -> &'static Path {
    built("branchyard-runtime", "fake-acp-agent", artifact)
}

/// `fake_agent!()`: [`fake_agent`] for the `by` binary of the crate this
/// expands in (only the `branchyard-cli` tests have one). `env!` expands in
/// the caller, which is why this is a macro and not a function.
#[macro_export]
macro_rules! fake_agent {
    () => {
        $crate::fake_agent(::std::path::Path::new(env!("CARGO_BIN_EXE_by")))
    };
}

/// [`fake_agent`] for the running test executable.
pub fn fake_agent_here() -> &'static Path {
    fake_agent(&std::env::current_exe().expect("the path of the test executable"))
}

/// [`fake_agent_here`], built without coverage instrumentation; see
/// [`built_uninstrumented`] for when a test needs it.
pub fn fake_agent_here_uninstrumented() -> &'static Path {
    built_uninstrumented(
        "branchyard-runtime",
        "fake-acp-agent",
        &std::env::current_exe().expect("the path of the test executable"),
    )
}

/// Build `bin` of `package` into the target directory and profile of
/// `artifact` (a path inside `target/<profile>/`, or its `deps/`), once,
/// and return its path. A failed build fails the test with cargo's status.
/// Under `cargo llvm-cov` the binary is instrumented like the tests, so
/// what it runs counts toward its crate's coverage.
pub fn built(package: &str, bin: &str, artifact: &Path) -> &'static Path {
    build(package, bin, artifact, false)
}

/// [`built`], but never instrumented for coverage: for a helper the engine
/// runs in a sandbox with a cleaned environment, where an instrumented
/// binary (no `LLVM_PROFILE_FILE`) writes a `default_*.profraw` into its
/// working directory, which the engine then reports as a change the branch
/// made. Outside a coverage run it is the same binary as [`built`]'s.
pub fn built_uninstrumented(package: &str, bin: &str, artifact: &Path) -> &'static Path {
    build(package, bin, artifact, true)
}

/// The workspace's `Cargo.toml` in the checkout under test: the nearest
/// above the running test's package (`CARGO_MANIFEST_DIR`, which cargo
/// sets at run time) that declares `[workspace]`. Not this crate's
/// compile-time path: a target directory shared by several checkouts reuses
/// this crate built in another, whose directory may be gone.
fn workspace_manifest() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .and_then(|dir| {
            Path::new(&dir)
                .ancestors()
                .map(|d| d.join("Cargo.toml"))
                .find(|m| std::fs::read_to_string(m).is_ok_and(|t| t.contains("[workspace]")))
        })
        .unwrap_or_else(|| concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml").into())
}

fn build(package: &str, bin: &str, artifact: &Path, plain: bool) -> &'static Path {
    static BUILT: Mutex<BTreeMap<(PathBuf, String), &'static Path>> = Mutex::new(BTreeMap::new());
    let profile_dir = profile_dir(artifact);
    // Held across the build: concurrent tests wait for the one build.
    let mut built = BUILT.lock_recovering("testkit built binaries");
    let key = (profile_dir.clone(), format!("{package}/{bin}/{plain}"));
    if let Some(path) = built.get(&key) {
        return path;
    }
    let coverage = std::env::var_os("CARGO_LLVM_COV").is_some()
        || std::env::var_os("LLVM_PROFILE_FILE").is_some();
    if let Some(prebuilt) = resolve_prebuilt(bin, &profile_dir, plain && coverage) {
        let path: &'static Path = Box::leak(prebuilt.into_boxed_path());
        built.insert(key, path);
        return path;
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let run = std::env::var("NEXTEST_RUN_ID").ok();
    let path = build_with_cargo(
        &cargo,
        package,
        bin,
        &profile_dir,
        plain && coverage,
        run.as_deref(),
    );
    let path: &'static Path = Box::leak(path.into_boxed_path());
    built.insert(key, path);
    path
}

fn build_with_cargo(
    cargo: &std::ffi::OsStr,
    package: &str,
    bin: &str,
    profile_dir: &Path,
    plain_under_coverage: bool,
    run: Option<&str>,
) -> PathBuf {
    let target_dir = profile_dir
        .parent()
        .unwrap_or_else(|| panic!("{} has no target directory", profile_dir.display()));
    let mut command = Command::new(cargo);
    command
        .args(["build", "--quiet", "--offline", "--manifest-path"])
        .arg(workspace_manifest())
        .args(["-p", package, "--bin", bin]);
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(is_package_variable) {
            command.env_remove(name);
        }
    }
    // A plain build under `cargo llvm-cov` goes to a target directory of its
    // own: cargo's fingerprint does not see the RUSTC_WRAPPER that
    // instruments, so it would reuse the instrumented binary in the shared one.
    let (target_dir, built_dir) = if plain_under_coverage {
        command.env_remove("RUSTC_WRAPPER");
        for flags in ["CARGO_ENCODED_RUSTFLAGS", "RUSTFLAGS"] {
            command.env_remove(flags);
        }
        let own = target_dir.join("uninstrumented");
        let profile = profile_dir.file_name().unwrap_or("debug".as_ref());
        let built_dir = own.join(profile);
        (own, built_dir)
    } else {
        (target_dir.to_path_buf(), profile_dir.to_path_buf())
    };
    command.env("CARGO_TARGET_DIR", &target_dir);
    match profile_dir.file_name().and_then(|n| n.to_str()) {
        Some("debug") => {}
        Some("release") => {
            command.arg("--release");
        }
        Some(other) => {
            command.args(["--profile", other]);
        }
        None => panic!("unexpected build location {}", profile_dir.display()),
    }
    let path = built_dir.join(bin);
    // Under nextest each test is a process of its own, so the map above only
    // spares a test its second build. A cargo invocation holds the target
    // directory's lock even when it builds nothing, and the processes of one
    // run would queue on it, so the first to build records the run, and the
    // others of that run take the binary as built.
    if !run.is_some_and(|run| built_in_run(&path, run)) {
        let status = command
            .status()
            .unwrap_or_else(|e| panic!("run cargo to build {bin}: {e}"));
        assert!(
            status.success(),
            "building {bin} of {package} failed: {status}"
        );
        if let Some(run) = run {
            record_run(&path, run);
        }
    }
    assert!(path.is_file(), "{} was not built", path.display());
    path
}

fn resolve_prebuilt_with(
    bin: &str,
    profile_dir: &Path,
    plain_under_coverage: bool,
    prebuilt_flag: Option<&str>,
    prebuilt_bin_dir: Option<&Path>,
    prebuilt_plain_bin_dir: Option<&Path>,
) -> Option<PathBuf> {
    if plain_under_coverage {
        let dir = prebuilt_plain_bin_dir?;
        let candidate = dir.join(bin);
        assert!(
            candidate.is_file(),
            "BY_TEST_PREBUILT_PLAIN_BIN_DIR is set to {}, but {} is missing",
            dir.display(),
            candidate.display()
        );
        return Some(candidate);
    }
    if let Some(dir) = prebuilt_bin_dir {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
        let in_profile = profile_dir.join(bin);
        if in_profile.is_file() {
            return Some(in_profile);
        }
        panic!(
            "BY_TEST_PREBUILT_BIN_DIR is set to {}, but neither {} nor {} exists",
            dir.display(),
            candidate.display(),
            in_profile.display()
        );
    }
    if prebuilt_flag == Some("1") {
        let candidate = profile_dir.join(bin);
        assert!(
            candidate.is_file(),
            "BY_TEST_PREBUILT_BINS=1 is set, but prebuilt binary {} is missing",
            candidate.display()
        );
        return Some(candidate);
    }
    None
}

fn resolve_prebuilt(bin: &str, profile_dir: &Path, plain_under_coverage: bool) -> Option<PathBuf> {
    let flag = std::env::var("BY_TEST_PREBUILT_BINS").ok();
    let bin_dir = std::env::var_os("BY_TEST_PREBUILT_BIN_DIR").map(PathBuf::from);
    let plain_dir = std::env::var_os("BY_TEST_PREBUILT_PLAIN_BIN_DIR").map(PathBuf::from);
    resolve_prebuilt_with(
        bin,
        profile_dir,
        plain_under_coverage,
        flag.as_deref(),
        bin_dir.as_deref(),
        plain_dir.as_deref(),
    )
}

/// Whether `name` is one of the variables cargo sets for the package under
/// test (`CARGO_MANIFEST_DIR`, `CARGO_PKG_NAME`, `OUT_DIR` and the like). A
/// build script that tracks one, as ring's tracks `CARGO_MANIFEST_DIR`,
/// reruns when cargo is started with a different value, so a build started
/// from a test with them set, and the next one started from a shell, rebuild
/// that crate and every crate above it, each time.
fn is_package_variable(name: &str) -> bool {
    [
        "CARGO_PKG_",
        "CARGO_MANIFEST_",
        "CARGO_CRATE_",
        "CARGO_BIN_",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
        || matches!(
            name,
            "OUT_DIR" | "CARGO_PRIMARY_PACKAGE" | "CARGO_TARGET_TMPDIR" | "CARGO_RUSTC_CURRENT_DIR"
        )
}

/// The file beside `binary` that names the nextest run which last built it.
fn run_marker(binary: &Path) -> PathBuf {
    let name = binary.file_name().unwrap_or_default().to_string_lossy();
    binary.with_file_name(format!(".{name}.nextest-run"))
}

/// Whether a process of nextest run `run` has built `binary`.
fn built_in_run(binary: &Path, run: &str) -> bool {
    binary.is_file() && std::fs::read_to_string(run_marker(binary)).is_ok_and(|text| text == run)
}

/// Record that nextest run `run` built `binary`. Written whole and renamed
/// into place, so a reader sees this run or the one before. Without the
/// record a later test builds again, which is slower, not wrong.
fn record_run(binary: &Path, run: &str) {
    let marker = run_marker(binary);
    let staged = marker.with_extension(std::process::id().to_string());
    branchyard_support::best_effort(
        "record the nextest run that built a test binary",
        std::fs::write(&staged, run).and_then(|()| std::fs::rename(&staged, &marker)),
    );
}

/// `target/<profile>` for a path inside it (directly, or in `deps/`).
fn profile_dir(artifact: &Path) -> PathBuf {
    let dir = artifact
        .parent()
        .unwrap_or_else(|| panic!("{} has no parent directory", artifact.display()));
    if dir.file_name().is_some_and(|n| n == "deps") {
        dir.parent().expect("deps has a parent").to_path_buf()
    } else {
        dir.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_profile_directory_is_found_from_a_binary_or_a_test_executable() {
        assert_eq!(profile_dir(Path::new("/t/debug/by")), Path::new("/t/debug"));
        assert_eq!(
            profile_dir(Path::new("/t/debug/deps/cli-1a2b")),
            Path::new("/t/debug")
        );
    }

    /// One process of a nextest run records the build; the others of that
    /// run skip cargo, and a process of another run builds again.
    #[test]
    fn a_binary_counts_as_built_only_for_the_run_that_recorded_it() {
        let scratch = crate::Scratch::new("testkit-run-marker");
        let binary = scratch.path().join("fake-acp-agent");
        assert!(!built_in_run(&binary, "run-a"), "no binary yet");
        std::fs::write(&binary, "#!/bin/sh\n").unwrap();
        assert!(!built_in_run(&binary, "run-a"), "built, but by no run");
        record_run(&binary, "run-a");
        assert!(built_in_run(&binary, "run-a"));
        assert!(!built_in_run(&binary, "run-b"));
        record_run(&binary, "run-b");
        assert!(built_in_run(&binary, "run-b"));
        assert!(!built_in_run(&binary, "run-a"));
        assert_eq!(
            std::fs::read_dir(scratch.path()).unwrap().count(),
            2,
            "the binary and its one marker, no staged file left"
        );
    }

    /// What cargo sets for the package under test is left out of a nested
    /// build; what configures the build itself is kept.
    #[test]
    fn a_nested_build_drops_the_package_variables_of_the_test() {
        for name in [
            "CARGO_MANIFEST_DIR",
            "CARGO_MANIFEST_PATH",
            "CARGO_PKG_NAME",
            "CARGO_PKG_VERSION_MAJOR",
            "CARGO_CRATE_NAME",
            "CARGO_BIN_EXE_by",
            "OUT_DIR",
            "CARGO_TARGET_TMPDIR",
        ] {
            assert!(is_package_variable(name), "{name}");
        }
        for name in [
            "CARGO",
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "CARGO_INCREMENTAL",
            "CARGO_PROFILE_TEST_DEBUG",
            "CARGO_LLVM_COV",
            "RUSTFLAGS",
            "PATH",
        ] {
            assert!(!is_package_variable(name), "{name}");
        }
    }

    /// The workspace is found from where cargo runs the test, not from where
    /// this crate was compiled.
    #[test]
    fn the_workspace_is_the_one_the_test_runs_in() {
        let here = std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it for a test");
        let manifest = workspace_manifest();
        assert_eq!(
            manifest.canonicalize().unwrap(),
            Path::new(&here)
                .join("../../Cargo.toml")
                .canonicalize()
                .unwrap()
        );
        assert!(std::fs::read_to_string(&manifest)
            .unwrap()
            .contains("[workspace]"));
    }

    #[test]
    fn prebuilt_binaries_resolve_from_profile_or_helper_dirs() {
        let scratch = crate::Scratch::new("testkit-prebuilt");
        let profile = scratch.path().join("profile");
        let helpers = scratch.path().join("helpers");
        let plain = scratch.path().join("plain");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::create_dir_all(&helpers).unwrap();
        std::fs::create_dir_all(&plain).unwrap();

        let p_bin = profile.join("fake-acp-agent");
        let h_bin = helpers.join("branchyard-bridge");
        let u_bin = plain.join("fake-acp-agent");
        std::fs::write(&p_bin, "p").unwrap();
        std::fs::write(&h_bin, "h").unwrap();
        std::fs::write(&u_bin, "u").unwrap();

        assert_eq!(
            resolve_prebuilt_with("fake-acp-agent", &profile, false, Some("1"), None, None),
            Some(p_bin.clone())
        );
        assert_eq!(
            resolve_prebuilt_with(
                "branchyard-bridge",
                &profile,
                false,
                Some("1"),
                Some(&helpers),
                None
            ),
            Some(h_bin)
        );
        assert_eq!(
            resolve_prebuilt_with(
                "fake-acp-agent",
                &profile,
                false,
                Some("1"),
                Some(&helpers),
                None
            ),
            Some(p_bin)
        );
        assert_eq!(
            resolve_prebuilt_with(
                "fake-acp-agent",
                &profile,
                true,
                Some("1"),
                Some(&helpers),
                Some(&plain)
            ),
            Some(u_bin)
        );
        assert_eq!(
            resolve_prebuilt_with("fake-acp-agent", &profile, true, Some("1"), None, None),
            None
        );
        assert_eq!(
            resolve_prebuilt_with("fake-acp-agent", &profile, false, None, None, None),
            None
        );
    }

    #[test]
    #[should_panic(expected = "BY_TEST_PREBUILT_BINS=1 is set, but prebuilt binary")]
    fn missing_prebuilt_binary_fails_closed() {
        let scratch = crate::Scratch::new("testkit-prebuilt-miss");
        let _ = resolve_prebuilt_with(
            "fake-acp-agent",
            scratch.path(),
            false,
            Some("1"),
            None,
            None,
        );
    }

    #[test]
    #[should_panic(expected = "BY_TEST_PREBUILT_PLAIN_BIN_DIR is set")]
    fn missing_plain_prebuilt_binary_fails_closed() {
        let scratch = crate::Scratch::new("testkit-prebuilt-plain-miss");
        let _ = resolve_prebuilt_with(
            "fake-acp-agent",
            scratch.path(),
            true,
            Some("1"),
            None,
            Some(scratch.path()),
        );
    }

    #[test]
    #[should_panic(expected = "BY_TEST_PREBUILT_BIN_DIR is set")]
    fn missing_helper_dir_prebuilt_binary_fails_closed() {
        let scratch = crate::Scratch::new("testkit-prebuilt-dir-miss");
        let _ = resolve_prebuilt_with(
            "fake-acp-agent",
            scratch.path(),
            false,
            Some("1"),
            Some(scratch.path()),
            None,
        );
    }

    #[cfg(unix)]
    #[test]
    fn build_with_cargo_invokes_fake_cargo_records_run_and_separates_plain_builds() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = crate::Scratch::new("testkit-build-cargo");
        let target = scratch.path().join("target");
        let log = scratch.path().join("cargo.log");
        let fake_cargo = scratch.path().join("fake-cargo");
        let script = format!(
            "#!/bin/sh\n\
             set -eu\n\
             if [ -n \"${{CARGO_MANIFEST_DIR+x}}\" ]; then exit 2; fi\n\
             echo \"$*\" >> \"{}\"\n\
             profile=debug\n\
             bin=\"\"\n\
             while [ $# -gt 0 ]; do\n\
               case \"$1\" in\n\
                 --release) profile=release; shift ;;\n\
                 --profile) profile=\"$2\"; shift 2 ;;\n\
                 --bin) bin=\"$2\"; shift 2 ;;\n\
                 *) shift ;;\n\
               esac\n\
             done\n\
             mkdir -p \"${{CARGO_TARGET_DIR}}/${{profile}}\"\n\
             printf '#!/bin/sh\\n' > \"${{CARGO_TARGET_DIR}}/${{profile}}/${{bin}}\"\n",
            log.display()
        );
        std::fs::write(&fake_cargo, script).expect("write fake cargo");
        std::fs::set_permissions(&fake_cargo, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake cargo");

        let debug_profile = target.join("debug");
        let first = build_with_cargo(
            fake_cargo.as_os_str(),
            "branchyard-runtime",
            "fake-bin",
            &debug_profile,
            false,
            Some("run-1"),
        );
        assert_eq!(first, debug_profile.join("fake-bin"));
        assert!(first.is_file());
        assert_eq!(
            std::fs::read_to_string(&log).expect("log").lines().count(),
            1
        );

        let cached = build_with_cargo(
            fake_cargo.as_os_str(),
            "branchyard-runtime",
            "fake-bin",
            &debug_profile,
            false,
            Some("run-1"),
        );
        assert_eq!(cached, first);
        assert_eq!(
            std::fs::read_to_string(&log).expect("log").lines().count(),
            1,
            "second call in same NEXTEST_RUN_ID must skip cargo"
        );

        let plain = build_with_cargo(
            fake_cargo.as_os_str(),
            "branchyard-runtime",
            "fake-bin",
            &debug_profile,
            true,
            Some("run-1"),
        );
        assert_eq!(plain, target.join("uninstrumented/debug/fake-bin"));
        assert!(plain.is_file());
        assert_eq!(
            std::fs::read_to_string(&log).expect("log").lines().count(),
            2
        );

        let release_profile = target.join("release");
        let released = build_with_cargo(
            fake_cargo.as_os_str(),
            "branchyard-runtime",
            "fake-bin",
            &release_profile,
            false,
            None,
        );
        assert_eq!(released, release_profile.join("fake-bin"));
        assert!(released.is_file());

        let custom_profile = target.join("custom");
        let custom = build_with_cargo(
            fake_cargo.as_os_str(),
            "branchyard-runtime",
            "fake-bin",
            &custom_profile,
            false,
            None,
        );
        assert_eq!(custom, custom_profile.join("fake-bin"));
        assert!(custom.is_file());

        let recorded = std::fs::read_to_string(&log).expect("read log");
        assert!(recorded.contains("--release"), "{recorded}");
        assert!(recorded.contains("--profile custom"), "{recorded}");
    }
}
