//! Fail-open Straitjacket (`ctx`) context sidecar integration.
//!
//! Provides two cohesive bridges without introducing any extra proxy hop or
//! worktree pollution:
//!
//! 1. **Lossless offload (`offload_text`)**: when oversized check logs,
//!    pre-land review diffs, or child wake messages exceed Branchyard's inline
//!    display cap, offloads the full text to `ctx intake - --name <label> --json`
//!    (with `CTX_PRIVATE_LEDGERS_ALL=1`) and returns a compact retrieval handle
//!    (`ctx get <ref_id>`). Strictly fail-open: returns `None` when
//!    `BRANCHYARD_CONTEXT_SIDECAR=off`, when `ctx` is not installed, or on any
//!    subprocess error or timeout.
//! 2. **Atomic window telemetry (`write_window_file`)**: writes per-branch
//!    context-window fullness from Branchyard's model gateway atomically
//!    (mode `0600`, sibling temp + rename) to `.branchyard/context/<branch>-window.json`,
//!    exported to local turns via `CTX_WINDOW_FILE`.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use branchyard_support::best_effort;
use serde_json::Value;

/// Environment variable that disables Straitjacket sidecar offloading when set
/// to `"off"` (case-insensitive).
pub(crate) const ENV_SIDECAR: &str = "BRANCHYARD_CONTEXT_SIDECAR";

/// Environment variable injected into local harness turns so Straitjacket keeps
/// all session ledgers outside the branch's git worktree.
pub(crate) const ENV_PRIVATE_LEDGERS: &str = "CTX_PRIVATE_LEDGERS_ALL";

/// Environment variable naming Straitjacket's CAS/state root directory.
/// Propagated explicitly to local turns (including `--isolated` private homes)
/// and `ctx intake` subprocesses so every branch shares the engine's store.
pub(crate) const ENV_STATE_HOME: &str = "CTX_STATE_HOME";

/// Environment variable naming the per-branch private JSON file where
/// Branchyard's model gateway publishes context-window pressure for Straitjacket.
pub(crate) const ENV_WINDOW_FILE: &str = "CTX_WINDOW_FILE";

/// Maximum wall-clock time allowed for a single `ctx intake` offload call
/// (covering both stdout reading and child exit) before killing its process
/// group and falling back to inline truncation.
const OFFLOAD_TIMEOUT: Duration = Duration::from_secs(3);

/// Monotonic counter for unique atomic temp filenames within this process.
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// A lossless reference to oversized text stored in Straitjacket (`ctx`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OffloadedHandle {
    /// Retrieval address returned by `ctx intake --json` (for example
    /// `run:<id>#stdout` or `blob:<id>`).
    pub ref_id: String,
    /// Bounded digest preview produced by `ctx intake`.
    pub digest_preview: String,
    /// Byte length of the full stored payload.
    pub total_bytes: usize,
}

/// Resolve Straitjacket's state root in the engine's real environment, matching
/// Straitjacket's own precedence: `CTX_STATE_HOME`, else `$XDG_STATE_HOME/ctx`,
/// else `$HOME/.local/state/ctx`.
pub(crate) fn effective_ctx_state_home() -> Option<PathBuf> {
    effective_ctx_state_home_from(
        std::env::var_os(ENV_STATE_HOME).as_deref(),
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn effective_ctx_state_home_from(
    ctx_state_home: Option<&OsStr>,
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(value) = ctx_state_home.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(value));
    }
    if let Some(value) = xdg_state_home.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(value).join("ctx"));
    }
    home.filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".local").join("state").join("ctx"))
}

/// Whether `record` runs on the local host provider and can therefore read
/// handles written to the host Straitjacket CAS store.
pub(crate) fn is_local_record(record: &crate::state::Record) -> bool {
    record.info.provider == "local" && crate::Provider::is_local(record.provider.as_ref())
}

/// Whether Straitjacket sidecar offloading is enabled and `ctx` is on `PATH`.
pub(crate) fn enabled() -> bool {
    if std::env::var(ENV_SIDECAR).is_ok_and(|value| value.trim().eq_ignore_ascii_case("off")) {
        return false;
    }
    crate::harness::find_on_path("ctx").is_some()
}

/// Active Straitjacket run/session identifier for `X-AIPlex-Tags` (`sj_run`),
/// read from `SJ_RUN`, `STRAITJACKET_RUN`, or a non-`"default"`
/// `CTX_SESSION_ID` when `BRANCHYARD_CONTEXT_SIDECAR` is not `"off"`.
pub(crate) fn active_run_id() -> Option<String> {
    active_run_id_from(
        std::env::var(ENV_SIDECAR).ok().as_deref(),
        std::env::var("SJ_RUN").ok().as_deref(),
        std::env::var("STRAITJACKET_RUN").ok().as_deref(),
        std::env::var("CTX_SESSION_ID").ok().as_deref(),
    )
}

fn active_run_id_from(
    sidecar: Option<&str>,
    sj_run: Option<&str>,
    straitjacket_run: Option<&str>,
    ctx_session: Option<&str>,
) -> Option<String> {
    if sidecar.is_some_and(|v| v.trim().eq_ignore_ascii_case("off")) {
        return None;
    }
    for explicit in [sj_run, straitjacket_run] {
        if let Some(id) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(id.to_owned());
        }
    }
    ctx_session
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
        .map(str::to_owned)
}

/// Offload oversized `content` to Straitjacket (`ctx intake - --name <label> --json`)
/// in `worktree` with private ledgers enabled and `CTX_STATE_HOME` pinned to
/// the engine's resolved store. Returns `None` if disabled, if `ctx` is
/// unavailable, or if intake fails or exceeds [`OFFLOAD_TIMEOUT`].
pub(crate) fn offload_text(worktree: &Path, label: &str, content: &str) -> Option<OffloadedHandle> {
    if !enabled() || content.is_empty() || !worktree.is_dir() {
        return None;
    }
    let ctx_bin = crate::harness::find_on_path("ctx")?;
    offload_with_bin(
        &ctx_bin,
        &["intake", "-", "--name", label, "--json"],
        worktree,
        content,
        OFFLOAD_TIMEOUT,
    )
}

/// Spawn `bin` with `args` in its own process group, feed `content` on stdin,
/// and enforce `timeout` strictly across BOTH stdout reading AND process exit.
fn offload_with_bin(
    bin: &Path,
    args: &[&str],
    worktree: &Path,
    content: &str,
    timeout: Duration,
) -> Option<OffloadedHandle> {
    let mut cmd = branchyard_support::child::command(bin);
    cmd.args(args)
        .current_dir(worktree)
        .env(ENV_PRIVATE_LEDGERS, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(state_home) = effective_ctx_state_home() {
        cmd.env(ENV_STATE_HOME, state_home);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let deadline = Instant::now() + timeout;
    let mut child = cmd.spawn().ok()?;
    let pid = child.id();

    let mut stdin = child.stdin.take()?;
    let mut stdout = child.stdout.take()?;
    let payload = content.as_bytes().to_vec();
    let writer = std::thread::Builder::new()
        .name("by-ctx-stdin".into())
        .spawn(move || {
            best_effort(
                "write payload to ctx intake stdin",
                stdin.write_all(&payload),
            );
            drop(stdin);
        })
        .ok()?;

    let (tx, rx) = mpsc::channel();
    let reader = std::thread::Builder::new()
        .name("by-ctx-stdout".into())
        .spawn(move || {
            let mut buf = Vec::new();
            let res = stdout.read_to_end(&mut buf).map(|_| buf);
            best_effort("deliver ctx intake output", tx.send(res));
        })
        .ok()?;

    let remaining = deadline.saturating_duration_since(Instant::now());
    let raw = match rx.recv_timeout(remaining) {
        Ok(Ok(bytes)) => bytes,
        _ => {
            terminate_process_group(pid, &mut child);
            return None;
        }
    };

    let status = match child.try_wait() {
        Ok(Some(status)) => status,
        Ok(None) => {
            let (tx_exit, rx_exit) = mpsc::channel();
            let waiter = std::thread::Builder::new()
                .name("by-ctx-wait".into())
                .spawn(move || {
                    let res = child.wait();
                    best_effort("deliver ctx intake exit status", tx_exit.send(res));
                })
                .ok()?;
            let wait_remaining = deadline.saturating_duration_since(Instant::now());
            match rx_exit.recv_timeout(wait_remaining) {
                Ok(Ok(status)) => {
                    best_effort("join ctx intake waiter", waiter.join().map_err(|_| "panic"));
                    status
                }
                _ => {
                    branchyard_support::kill_group(pid);
                    branchyard_support::kill_process(pid);
                    return None;
                }
            }
        }
        Err(_) => {
            terminate_process_group(pid, &mut child);
            return None;
        }
    };

    best_effort("join ctx intake writer", writer.join().map_err(|_| "panic"));
    best_effort("join ctx intake reader", reader.join().map_err(|_| "panic"));
    if !status.success() {
        return None;
    }
    parse_intake_receipt(&raw, content.len())
}

/// Kill `child` and its entire process group, then reap `child`.
fn terminate_process_group(pid: u32, child: &mut std::process::Child) {
    branchyard_support::kill_group(pid);
    branchyard_support::kill_process(pid);
    best_effort("kill timed-out ctx intake", child.kill());
    best_effort("reap timed-out ctx intake", child.wait());
}

/// Parse the JSON receipt printed by `ctx intake --json`.
fn parse_intake_receipt(raw: &[u8], fallback_bytes: usize) -> Option<OffloadedHandle> {
    let doc: Value = serde_json::from_slice(raw).ok()?;
    let ref_id = doc.get("address")?.as_str()?.trim();
    if ref_id.is_empty() {
        return None;
    }
    let digest_preview = doc
        .get("digest")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let total_bytes = doc
        .get("bytes")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(fallback_bytes);
    Some(OffloadedHandle {
        ref_id: ref_id.to_owned(),
        digest_preview,
        total_bytes,
    })
}

/// Atomically write `doc` as JSON to `path` (owner-only mode `0600` on Unix)
/// using a sibling temporary file and rename.
pub(crate) fn write_window_file(path: &Path, doc: &Value) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "window file has no parent"))?;
    fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        best_effort(
            "restrict context window directory permissions",
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700)),
        );
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("window.json");
    let tmp = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let bytes = serde_json::to_vec(doc)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

    let write_result = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(&bytes)?;
        file.flush()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        best_effort("remove temporary window file", fs::remove_file(&tmp));
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        best_effort("remove temporary window file", fs::remove_file(&tmp));
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn effective_ctx_state_home_follows_straitjacket_precedence() {
        assert_eq!(
            effective_ctx_state_home_from(
                Some(OsStr::new("/explicit/ctx")),
                Some(OsStr::new("/xdg")),
                Some(OsStr::new("/home/u")),
            ),
            Some(PathBuf::from("/explicit/ctx"))
        );
        assert_eq!(
            effective_ctx_state_home_from(
                Some(OsStr::new("")),
                Some(OsStr::new("/xdg")),
                Some(OsStr::new("/home/u")),
            ),
            Some(PathBuf::from("/xdg/ctx"))
        );
        assert_eq!(
            effective_ctx_state_home_from(None, None, Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.local/state/ctx"))
        );
        assert_eq!(effective_ctx_state_home_from(None, None, None), None);
    }

    #[test]
    fn parse_intake_receipt_reads_address_digest_and_bytes() {
        let raw = br#"{
            "schema": "ctx.intake/v1",
            "kind": "text",
            "address": "run:57430e4b2d65#stdout",
            "bytes": 12345,
            "digest": "[ctx run:57430e4b2d65]"
        }"#;
        let handle = parse_intake_receipt(raw, 99).unwrap();
        assert_eq!(handle.ref_id, "run:57430e4b2d65#stdout");
        assert_eq!(handle.digest_preview, "[ctx run:57430e4b2d65]");
        assert_eq!(handle.total_bytes, 12345);
        assert_eq!(parse_intake_receipt(b"not json", 10), None);
        assert_eq!(parse_intake_receipt(br#"{"address": "  "}"#, 10), None);
    }

    #[test]
    fn write_window_file_writes_atomically_with_owner_only_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("context/branch-window.json");
        let doc = json!({
            "window_pct": 12.5,
            "context_tokens": 25000,
            "context_limit": 200000,
            "input_tokens": 5000,
            "cache_read_tokens": 20000,
            "output_tokens": 300,
            "model": "claude-sonnet-4-6",
            "api": "anthropic",
            "request_id": "req-1"
        });
        write_window_file(&target, &doc).unwrap();
        let read: Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        assert_eq!(read, doc);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn offload_timeout_enforces_deadline_on_stdout_eof_sleep_and_grandchild_holder() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let timeout = Duration::from_millis(200);

        // (a) Prints receipt, closes stdout, then sleeps 10s before exiting.
        let eof_then_sleep = dir.path().join("eof-sleep.sh");
        fs::write(
            &eof_then_sleep,
            "#!/bin/sh\ncat >/dev/null\nprintf '{\"address\":\"run:abc#stdout\",\"bytes\":4}'\nexec 1>&-\nsleep 10\n",
        )
        .unwrap();
        fs::set_permissions(&eof_then_sleep, fs::Permissions::from_mode(0o755)).unwrap();

        let started = Instant::now();
        let result = offload_with_bin(&eof_then_sleep, &[], dir.path(), "data", timeout);
        assert_eq!(result, None);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stdout-EOF-then-sleep exceeded deadline: {:?}",
            started.elapsed()
        );

        // (b) Spawns a grandchild holding stdout open for 10s, then exits immediately.
        let grandchild = dir.path().join("grandchild-hold.sh");
        fs::write(
            &grandchild,
            "#!/bin/sh\ncat >/dev/null\n(sleep 10) &\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&grandchild, fs::Permissions::from_mode(0o755)).unwrap();

        let started = Instant::now();
        let result = offload_with_bin(&grandchild, &[], dir.path(), "data", timeout);
        assert_eq!(result, None);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "grandchild holding stdout exceeded deadline: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn active_run_id_prefers_sj_run_skips_default_session_and_honors_off() {
        assert_eq!(active_run_id_from(None, None, None, None), None);
        assert_eq!(active_run_id_from(None, None, None, Some("default")), None);
        assert_eq!(
            active_run_id_from(None, None, None, Some("sess-99")),
            Some("sess-99".to_owned())
        );
        assert_eq!(
            active_run_id_from(None, Some("sj-1"), Some("sj-2"), Some("sess-99")),
            Some("sj-1".to_owned())
        );
        assert_eq!(
            active_run_id_from(Some("off"), Some("sj-1"), None, Some("sess-99")),
            None
        );
    }
}
