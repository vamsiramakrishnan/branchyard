//! Exercise the admission boundary against the stateful Docker double. No
//! service, live runtime, clock sleeps or process-wide configuration required.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use branchyard_support::time::now_ms;
use serde_json::json;

use super::*;
use crate::{Admission, Grant};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct Allocator {
    expired: bool,
    offline: AtomicBool,
    activations: AtomicUsize,
    checks: AtomicUsize,
    settlements: AtomicUsize,
}

impl Admission for Allocator {
    fn reserve(&self, attempt: &str, request: &SandboxSpec) -> Result<Grant, ProviderError> {
        assert!(!attempt.is_empty());
        assert_eq!(request.image, spec().image);
        Ok(Grant {
            id: "lease-1".into(),
            generation: 7,
            expires_ms: if self.expired { 0 } else { now_ms() + 300_000 },
            issuer: "scheduler".into(),
        })
    }

    fn activate(&self, grant: &Grant, id: &str) -> Result<(), ProviderError> {
        assert_eq!(grant.generation, 7);
        assert_eq!(id, "c".repeat(64));
        self.activations.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn check(&self, grant: &Grant, id: &str) -> Result<(), ProviderError> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        if grant.generation != 7 || grant.issuer != "scheduler" || id != "c".repeat(64) {
            return Err(ProviderError::Runtime("stale lease".into()));
        }
        Ok(())
    }

    fn settle(&self, grant: &Grant, id: Option<&str>) -> Result<(), ProviderError> {
        assert_eq!(grant.id, "lease-1");
        assert_eq!(grant.generation, 7);
        assert_eq!(
            id.map(str::to_owned),
            (!self.expired).then(|| "c".repeat(64))
        );
        self.settlements.fetch_add(1, Ordering::SeqCst);
        if self.offline.load(Ordering::SeqCst) {
            return Err(ProviderError::Runtime("no acknowledgement".into()));
        }
        Ok(())
    }
}

fn open(f: &Fixture, config: Config) -> Result<ContainerProvider, ProviderError> {
    Ok(
        ContainerProvider::new(config, f.scratch.path().join("receipts"))?
            .with_binary(f.scratch.path().join("docker")),
    )
}

fn command(f: &Fixture) -> ExecSpec {
    ExecSpec {
        argv: vec!["true".into()],
        cwd: f.scratch.path().into(),
        ..ExecSpec::default()
    }
}

#[test]
fn managed_mode_cannot_adopt_a_standalone_worker_or_weaken_isolation() -> TestResult {
    let f = Fixture::new()?;
    let control = Arc::new(Allocator::default());
    for config in [
        Config {
            runtime: Runtime::Runc,
            ..Config::default()
        },
        Config {
            network: Network::Unrestricted,
            ..Config::default()
        },
    ] {
        let provider = open(&f, config)?.with_admission(control.clone());
        assert!(provider.ensure(&spec()).is_err());
    }
    assert!(!f.scratch.path().join("calls.jsonl").exists());
    let managed = open(&f, Config::default())?.with_admission(control.clone());
    assert!(managed.admission_reference("test").is_err());
    f.provider.ensure(&spec())?;
    assert_eq!(f.provider.admission_reference("test")?, None);
    assert_eq!(f.provider.image_receipt("test")?, spec().image);
    assert!(managed.admission_reference("test").is_err());
    assert!(managed.ensure(&spec()).is_err());
    assert!(managed.exec("test", &command(&f)).is_err());
    assert_eq!(control.activations.load(Ordering::SeqCst), 0);
    f.provider.destroy("test")?;
    Ok(())
}

#[test]
fn expired_admission_never_creates_a_runtime_and_releases_as_not_started() -> TestResult {
    let f = Fixture::new()?;
    let control = Arc::new(Allocator {
        expired: true,
        ..Allocator::default()
    });
    let managed = open(&f, Config::default())?.with_admission(control.clone());
    let error = managed.ensure(&spec()).unwrap_err();
    assert!(error.to_string().contains("admission expired"));
    assert!(f
        .calls()?
        .iter()
        .all(|call| !call.iter().any(|arg| arg == "create")));
    assert_eq!(control.activations.load(Ordering::SeqCst), 0);
    assert!(f.receipt_path().exists());
    managed.destroy("test")?;
    assert_eq!(control.settlements.load(Ordering::SeqCst), 1);
    assert!(!f.receipt_path().exists());
    Ok(())
}

#[test]
fn every_exec_requires_the_current_generation_issuer_and_immutable_id() -> TestResult {
    let f = Fixture::new()?;
    let control = Arc::new(Allocator::default());
    let managed = open(&f, Config::default())?.with_admission(control.clone());
    managed.ensure(&spec())?;
    assert_eq!(
        managed.admission_reference("test")?.as_deref(),
        Some("SandboxPlex lease=lease-1 generation=7")
    );
    assert!(managed.ensure(&spec()).is_err());
    assert!(f.provider.ensure(&spec()).is_err());
    assert!(f.provider.exec("test", &command(&f)).is_err());
    let receipt: Value = serde_json::from_slice(&fs::read(f.receipt_path())?)?;
    for (field, value) in [
        ("generation", json!(6)),
        ("issuer", json!("another-scheduler")),
    ] {
        let mut changed = receipt.clone();
        changed["grant"][field] = value;
        fs::write(f.receipt_path(), serde_json::to_vec(&changed)?)?;
        assert!(
            matches!(managed.exec("test", &command(&f)), Err(ProviderError::Runtime(reason)) if reason == "stale lease")
        );
    }
    fs::write(f.receipt_path(), serde_json::to_vec(&receipt)?)?;
    f.mode("replaced")?;
    assert!(managed.exec("test", &command(&f)).is_err());
    assert_eq!(control.checks.load(Ordering::SeqCst), 2);
    assert!(f
        .calls()?
        .iter()
        .all(|call| !call.iter().any(|arg| arg == "--interactive")));
    f.mode("")?;
    let mut process = managed.exec("test", &command(&f))?;
    assert!(process.wait()?.success());
    process.teardown();
    assert_eq!(control.checks.load(Ordering::SeqCst), 3);
    assert_eq!(control.activations.load(Ordering::SeqCst), 1);
    managed.stop("test")?;
    assert!(managed.exec("test", &command(&f)).is_err());
    assert_eq!(control.checks.load(Ordering::SeqCst), 3);
    managed.destroy("test")?;
    Ok(())
}

#[test]
fn failed_cleanup_or_lost_acknowledgement_preserves_the_grant_for_recovery() -> TestResult {
    let f = Fixture::new()?;
    let control = Arc::new(Allocator::default());
    let original = open(&f, Config::default())?.with_admission(control.clone());
    original.ensure(&spec())?;
    let saved = fs::read(f.receipt_path())?;
    f.mode("delete-fail")?;
    assert!(original.destroy("test").is_err());
    assert_eq!(control.settlements.load(Ordering::SeqCst), 0);
    f.mode("")?;
    // Even without the original service the worker must remove the runtime,
    // keep its grant and refuse to assume the hold was released.
    assert!(f.provider.destroy("test").is_err());
    assert!(f.provider.inspect("test")?.is_none());
    assert_eq!(fs::read(f.receipt_path())?, saved);
    control.offline.store(true, Ordering::SeqCst);
    assert!(original.destroy("test").is_err());
    assert_eq!(fs::read(f.receipt_path())?, saved);
    control.offline.store(false, Ordering::SeqCst);
    let recovered = open(&f, Config::default())?.with_admission(control.clone());
    recovered.destroy("test")?;
    recovered.destroy("test")?;
    assert_eq!(control.settlements.load(Ordering::SeqCst), 2);
    assert!(!f.receipt_path().exists());
    Ok(())
}

#[test]
fn inspection_rejects_deadline_or_isolation_drift_before_admitting_guest_commands() -> TestResult {
    let f = Fixture::new()?;
    let managed = open(&f, Config::default())?.with_admission(Arc::new(Allocator::default()));
    managed.ensure(&spec())?;
    let receipt: crate::receipt::Receipt = serde_json::from_slice(&fs::read(f.receipt_path())?)?;
    let docker: Value = serde_json::from_slice(&fs::read(f.scratch.path().join("docker.json"))?)?;
    let inspected = &docker["container"];
    let grant = receipt.grant.as_ref().ok_or("missing lease")?;
    assert!(receipt
        .init_script()
        .contains(&format!("{} - now", grant.expires_ms / 1000 - 1)));
    assert_eq!(crate::verify::verify(inspected, &receipt)?, receipt.volumes);

    // Docker may also list the /tmp tmpfs under actual mounts. It is not
    // an anonymous volume and must not be included in the cleanup set.
    let mut tmpfs = inspected.clone();
    tmpfs["Mounts"]
        .as_array_mut()
        .ok_or("missing mounts")?
        .push(json!({"Type":"tmpfs","Destination":"/tmp"}));
    assert_eq!(crate::verify::verify(&tmpfs, &receipt)?, receipt.volumes);
    assert!(crate::verify::object(json!([inspected, tmpfs])).is_err());

    // Modify one property at a time, keeping the owner and Docker ID valid.
    for (field, value, expected) in [
        ("/Config/Entrypoint", json!(["bash"]), "deadline command"),
        (
            "/Config/Cmd",
            json!(["-c", "exec tail -f /dev/null"]),
            "deadline command",
        ),
        (
            "/HostConfig/SecurityOpt",
            json!(null),
            "missing security options",
        ),
        ("/HostConfig/SecurityOpt", json!([]), "no-new-privileges"),
        ("/HostConfig/Tmpfs", json!({}), "temporary filesystem"),
        ("/HostConfig/Mounts", json!([]), "volume creation settings"),
        (
            "/HostConfig/Mounts/0/Target",
            json!("/other"),
            "missing private volume",
        ),
        ("/HostConfig/Mounts/0/Type", json!("bind"), "not anonymous"),
        ("/Mounts/0/Name", json!("shared"), "not an anonymous volume"),
        (
            "/Mounts/0/Name",
            json!("a".repeat(64)),
            "volume identities changed",
        ),
        (
            "/NetworkSettings/Networks",
            json!(null),
            "no inspected network",
        ),
    ] {
        let mut altered = inspected.clone();
        *altered.pointer_mut(field).ok_or("invalid test pointer")? = value;
        let error = crate::verify::verify(&altered, &receipt).unwrap_err();
        assert!(error.to_string().contains(expected), "{field}: {error}");
    }
    let mut altered = inspected.clone();
    altered["HostConfig"]["Binds"] = json!(["/host:/guest"]);
    let error = crate::verify::verify(&altered, &receipt).unwrap_err();
    assert!(error.to_string().contains("unexpected host access"));
    managed.destroy("test")?;
    Ok(())
}
