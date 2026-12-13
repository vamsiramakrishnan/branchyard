//! Protocol tests against a local allocator and a stateful kubectl double.
//! No node, kubelet, network enforcement or scheduler is exercised here.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;

use branchyard_sandbox::{Admission, Grant, ProviderError};

use super::*;

#[derive(Default)]
struct Allocator {
    state: PathBuf,
    receipt: PathBuf,
    reserves: AtomicUsize,
    activations: AtomicUsize,
    checks: AtomicUsize,
    settlements: AtomicUsize,
    refused: AtomicBool,
    expired: AtomicBool,
    inactive: AtomicBool,
    lose_settlement: AtomicBool,
}

impl Allocator {
    fn new(fixture: &Fixture) -> Arc<Self> {
        Arc::new(Self {
            state: fixture.scratch.join("state.json"),
            receipt: fixture.receipt(),
            ..Self::default()
        })
    }

    fn receipt(&self) -> Value {
        serde_json::from_slice(&fs::read(&self.receipt).unwrap()).unwrap()
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(&self.state).unwrap()).unwrap()
    }

    fn active(&self, grant: &Grant, id: &str) -> Result<(), ProviderError> {
        assert_eq!(id, "pod-uid");
        assert_eq!(grant.generation, 7);
        assert_eq!(grant.issuer, "allocator");
        assert_eq!(grant.id, "hold-1");
        assert_eq!(self.receipt()["pod_uid"], id);
        assert_eq!(self.receipt()["reservation"]["submitted"], true);
        if self.inactive.load(SeqCst) {
            return Err(ProviderError::Runtime("inactive generation".into()));
        }
        Ok(())
    }
}

impl Admission for Allocator {
    fn reserve(&self, attempt: &str, requested: &SandboxSpec) -> Result<Grant, ProviderError> {
        self.reserves.fetch_add(1, SeqCst);
        assert_eq!(self.receipt()["owner"], attempt);
        assert_eq!(self.receipt()["version"], 2);
        assert_eq!(self.receipt()["image"].as_str(), requested.image.as_deref());
        assert_eq!(self.state()["counter"], 0);
        if self.refused.load(SeqCst) {
            return Err(ProviderError::Runtime("budget exhausted".into()));
        }
        Ok(Grant {
            id: "hold-1".into(),
            generation: 7,
            issuer: "allocator".into(),
            expires_ms: if self.expired.load(SeqCst) {
                0
            } else {
                branchyard_support::time::now_ms() + 120_000
            },
        })
    }

    fn activate(&self, grant: &Grant, id: &str) -> Result<(), ProviderError> {
        self.activations.fetch_add(1, SeqCst);
        assert!(self.receipt()["sandbox_uid"].is_string());
        assert_eq!(self.receipt()["node"]["uid"], "node-uid");
        self.active(grant, id)
    }

    fn check(&self, grant: &Grant, id: &str) -> Result<(), ProviderError> {
        self.checks.fetch_add(1, SeqCst);
        self.active(grant, id)
    }

    fn settle(&self, grant: &Grant, id: Option<&str>) -> Result<(), ProviderError> {
        self.settlements.fetch_add(1, SeqCst);
        assert_eq!(grant.id, "hold-1");
        assert_eq!(self.receipt()["reservation"]["grant"]["generation"], 7);
        assert_eq!(id, (!self.expired.load(SeqCst)).then_some("pod-uid"));
        assert_eq!(self.state()["objects"], json!({}));
        if self.lose_settlement.swap(false, SeqCst) {
            return Err(ProviderError::Runtime("settlement response lost".into()));
        }
        Ok(())
    }
}

fn reopen(f: &Fixture) -> AgentSandboxProvider {
    let mut provider = AgentSandboxProvider::new(
        f.provider.control.config.clone(),
        f.scratch.join("receipts"),
    )
    .unwrap();
    provider.control.binary = f.provider.control.binary.clone();
    provider
}

fn managed() -> (Fixture, Arc<Allocator>) {
    let mut f = Fixture::new(Network::Deny);
    let allocator = Allocator::new(&f);
    f.provider = f
        .provider
        .with_admission(allocator.clone())
        .with_storage_mib(2048);
    (f, allocator)
}

#[test]
fn rejects_network_exceptions_warm_pool_missing_storage_and_other_runtimes_locally() {
    let (mut f, allocator) = managed();
    for forbidden in [
        Config {
            network: Network::Unrestricted,
            ..config()
        },
        Config {
            runtime: Runtime::Microvm,
            ..config()
        },
        Config {
            warm_pool: Some(1),
            ..config()
        },
        Config {
            store: Some(store("test")),
            ..config()
        },
        Config {
            credential_proxy: Some(CredentialSidecar::default()),
            ..config()
        },
        Config {
            egress: egress_hosts(),
            ..config()
        },
        Config {
            egress: Egress {
                gateway: Some(gateway()),
                ..Egress::default()
            },
            ..config()
        },
    ] {
        f.provider.control.config = forbidden;
        assert!(f.provider.ensure(&spec()).is_err());
    }
    f.provider.control.config = config();
    assert!(reopen(&f).with_storage_mib(64).ensure(&spec()).is_err());
    assert!(reopen(&f)
        .with_admission(allocator.clone())
        .ensure(&spec())
        .is_err());
    assert!(f.calls().is_empty());
    assert_eq!(allocator.reserves.load(SeqCst), 0);
    assert!(!f.receipt().exists());
}

#[test]
fn reserve_activate_check_and_retry_settlement_in_order_across_restarts() {
    let (f, allocator) = managed();
    f.edit(|s| s["lose_create_response"] = true.into());
    let requested = spec().resources(Resources {
        cpus: Some(2),
        memory_mib: Some(3072),
    });
    f.provider.ensure(&requested).unwrap();
    assert_eq!(
        f.provider
            .admission_reference("allocation")
            .unwrap()
            .as_deref(),
        Some("SandboxPlex lease=hold-1 generation=7")
    );
    assert!(f.provider.ensure(&requested).is_err());
    assert!(reopen(&f).ensure(&requested).is_err());
    assert!(reopen(&f).destroy("allocation").is_err());
    assert_eq!(allocator.reserves.load(SeqCst), 1);
    assert_eq!(allocator.activations.load(SeqCst), 1);
    let pod = object(&f, "pod");
    let runtime = &pod["spec"]["containers"][0];
    let expected = json!({"cpu":"2", "memory":"3072Mi", "ephemeral-storage":"2048Mi"});
    assert_eq!(runtime["resources"]["requests"], expected);
    assert_eq!(runtime["resources"]["limits"], expected);
    assert_eq!(pod["spec"]["volumes"][0]["emptyDir"]["sizeLimit"], "2048Mi");
    assert_eq!(pod["spec"]["volumes"][1]["emptyDir"]["sizeLimit"], "2048Mi");
    assert_eq!(pod["spec"]["volumes"][2]["emptyDir"]["sizeLimit"], "256Mi");
    assert_eq!(pod["spec"]["volumes"][4]["emptyDir"]["sizeLimit"], "64Mi");
    assert_eq!(pod["spec"]["restartPolicy"], "Never");
    assert!((1..120).contains(&pod["spec"]["activeDeadlineSeconds"].as_u64().unwrap()));
    let expiry = receipt_json(&f)["reservation"]["grant"]["expires_ms"]
        .as_u64()
        .unwrap();
    let command = runtime["command"][5].as_str().unwrap();
    assert!(command.contains(&format!("{} - now", expiry / 1000 - 1)));
    assert!(command.contains("exec sleep"));
    f.edit(|state| {
        let pod = &mut state["objects"][format!("pod/{}", f.name())];
        let resources = &mut pod["spec"]["containers"][0]["resources"];
        resources["requests"]["ephemeral-storage"] = "2Gi".into();
        resources["limits"]["ephemeral-storage"] = "2Gi".into();
        pod["spec"]["volumes"][0]["emptyDir"]["sizeLimit"] = "2Gi".into();
    });
    let mut process = f
        .provider
        .exec(
            "allocation",
            &ExecSpec {
                argv: vec!["true".into()],
                cwd: f.scratch.path().to_path_buf(),
                ..ExecSpec::default()
            },
        )
        .unwrap();
    assert!(process.wait().unwrap().success());
    assert!(process.teardown().is_empty());
    allocator.inactive.store(true, SeqCst);
    let before = f
        .calls()
        .iter()
        .filter(|call| call["operation"] == "exec")
        .count();
    assert!(true_in(&f)
        .unwrap_err()
        .to_string()
        .contains("inactive generation"));
    assert_eq!(
        f.calls()
            .iter()
            .filter(|call| call["operation"] == "exec")
            .count(),
        before
    );
    assert_eq!(allocator.checks.load(SeqCst), 2);

    allocator.lose_settlement.store(true, SeqCst);
    assert!(f.provider.stop("allocation").is_err());
    assert!(f.receipt().exists());
    assert!(f.state()["objects"].as_object().unwrap().is_empty());
    let recovered = reopen(&f).with_admission(allocator.clone());
    assert!(recovered.inspect("allocation").unwrap().is_none());
    recovered.destroy("allocation").unwrap();
    recovered.destroy("allocation").unwrap();
    assert_eq!(allocator.settlements.load(SeqCst), 2);
    assert!(!f.receipt().exists());
    assert!(recovered.admission_reference("allocation").is_err());
}

#[test]
fn no_managed_adoption_of_a_standalone_allocation() {
    let (f, allocator) = managed();
    let standalone = reopen(&f);
    standalone.ensure(&spec()).unwrap();
    assert!(f.provider.ensure(&spec()).is_err());
    assert!(true_in(&f).is_err());
    assert!(f.provider.destroy("allocation").is_err());
    assert_eq!(allocator.reserves.load(SeqCst), 0);
    standalone.destroy("allocation").unwrap();
}

#[test]
fn denied_and_expired_attempts_create_no_resources_and_only_a_grant_is_settled() {
    for refused in [false, true] {
        let (f, allocator) = managed();
        allocator.refused.store(refused, SeqCst);
        allocator.expired.store(!refused, SeqCst);
        let error = f.provider.ensure(&spec()).unwrap_err();
        assert!(error.to_string().contains(if refused {
            "budget exhausted"
        } else {
            "admission expired"
        }));
        assert!(f.calls().iter().all(|call| call["operation"] != "create"));
        assert!(reopen(&f).ensure(&spec()).is_err());
        assert!(f.provider.ensure(&spec()).is_err());
        assert_eq!(allocator.reserves.load(SeqCst), 1);
        f.provider.destroy("allocation").unwrap();
        assert_eq!(allocator.settlements.load(SeqCst), usize::from(!refused));
        assert_eq!(allocator.activations.load(SeqCst), 0);
    }
}

#[test]
fn unresolved_submission_cannot_be_settled_as_never_started() {
    let (f, allocator) = managed();
    f.edit(|s| s["uncertain_create"] = true.into());
    assert!(f.provider.ensure(&spec()).is_err());
    assert_eq!(receipt_json(&f)["reservation"]["submitted"], true);
    let recovered = reopen(&f).with_admission(allocator.clone());
    assert!(recovered
        .destroy("allocation")
        .unwrap_err()
        .to_string()
        .contains("reconcile"));
    assert_eq!(allocator.settlements.load(SeqCst), 0);
    assert!(f.receipt().exists());
}

#[test]
fn failed_activation_and_lost_uid_write_are_recoverable_without_replay() {
    let (f, allocator) = managed();
    allocator.inactive.store(true, SeqCst);
    f.edit(|s| s["no_fqdn_api"] = true.into());
    assert!(f
        .provider
        .ensure(&spec())
        .unwrap_err()
        .to_string()
        .contains("inactive generation"));
    assert_eq!(allocator.activations.load(SeqCst), 1);
    assert!(touched(&f, "fqdnnetworkpolicies").is_empty());
    allocator.inactive.store(false, SeqCst);
    assert!(true_in(&f)
        .unwrap_err()
        .to_string()
        .contains("activation was not confirmed"));
    assert_eq!(allocator.checks.load(SeqCst), 0);
    assert!(f.calls().iter().all(|call| call["operation"] != "exec"));

    // Replay cleanup from the durable submission intent, as if the worker
    // died before persisting either UID. No second reserve or activation.
    let mut receipt = receipt_json(&f);
    for key in ["sandbox_uid", "pod_uid", "node"] {
        receipt[key] = Value::Null;
    }
    fs::write(f.receipt(), serde_json::to_vec(&receipt).unwrap()).unwrap();
    let recovered = reopen(&f).with_admission(allocator.clone());
    recovered.destroy("allocation").unwrap();
    assert_eq!(allocator.reserves.load(SeqCst), 1);
    assert_eq!(allocator.activations.load(SeqCst), 1);
    assert_eq!(allocator.settlements.load(SeqCst), 1);
}

#[test]
fn refuses_discovery_failure_fqdn_policy_and_foreign_resources_before_reserve() {
    let (f, allocator) = managed();
    f.edit(|s| s["discovery_failed"] = true.into());
    assert!(f.provider.ensure(&spec()).is_err());
    f.edit(|s| {
        s["discovery_failed"] = false.into();
        s["extra_fqdn_policies"] =
            json!([{"metadata":{"name":"foreign"},"spec":{"podSelector":{}}}]);
    });
    assert!(f
        .provider
        .ensure(&spec())
        .unwrap_err()
        .to_string()
        .contains("FQDNNetworkPolicy"));
    f.edit(|s| {
        s["extra_fqdn_policies"] = json!([]);
        s["objects"][format!("pod/{}", f.name())] = json!({"metadata":{"name":f.name()}});
    });
    assert!(f
        .provider
        .ensure(&spec())
        .unwrap_err()
        .to_string()
        .contains("pre-existing"));
    assert_eq!(allocator.reserves.load(SeqCst), 0);
    assert!(!f.receipt().exists());
}

#[test]
fn drifted_limits_deadlines_and_policy_never_reach_guest_or_admission_check() {
    let (f, allocator) = managed();
    f.provider.ensure(&spec()).unwrap();
    let original = f.state();
    let path = format!("pod/{}", f.name());
    for (field, value) in [
        (
            "/spec/containers/0/resources/requests/ephemeral-storage",
            json!("3Gi"),
        ),
        (
            "/spec/containers/0/resources/limits/ephemeral-storage",
            json!("1Gi"),
        ),
        ("/spec/activeDeadlineSeconds", json!(500)),
        (
            "/spec/containers/0/command/5",
            json!("exec tail -f /dev/null"),
        ),
        ("/spec/volumes/1/emptyDir/sizeLimit", json!("8Gi")),
    ] {
        f.edit(|s| {
            *s = original.clone();
            *s["objects"][&path].pointer_mut(field).unwrap() = value;
        });
        assert!(true_in(&f).is_err(), "drift allowed at {field}");
    }
    f.edit(|s| {
        *s = original.clone();
        s["objects"][&path]["spec"]["volumes"][0]["emptyDir"]["medium"] = "Memory".into();
    });
    assert!(true_in(&f).is_err());
    f.edit(|s| {
        *s = original.clone();
        s["objects"][&path]["spec"]["containers"][0]["resources"]["limits"]["extra"] = "1".into();
    });
    assert!(true_in(&f).is_err());
    f.edit(|s| {
        *s = original.clone();
        s["objects"][format!("sandbox/{}", f.name())]["spec"]["podTemplate"]["spec"]
            ["containers"][0]["startupProbe"] = json!({"exec":{"command":["true"]}});
    });
    assert!(true_in(&f)
        .unwrap_err()
        .to_string()
        .contains("probe command"));
    f.edit(|s| {
        *s = original.clone();
        s["extra_fqdn_policies"] =
            json!([{"metadata":{"name":f.name()},"spec":{"podSelector":{}}}]);
    });
    assert!(true_in(&f).is_err());
    assert_eq!(allocator.checks.load(SeqCst), 0);
    assert!(f.calls().iter().all(|call| call["operation"] != "exec"));
    f.provider.destroy("allocation").unwrap();
}

#[test]
fn replacement_or_second_pod_prevents_dispatch_cascade_and_settlement() {
    let (f, allocator) = managed();
    f.provider.ensure(&spec()).unwrap();
    let path = format!("pod/{}", f.name());
    let original = f.state();
    f.edit(|s| s["objects"][&path]["metadata"]["uid"] = "foreign".into());
    assert!(true_in(&f).is_err());
    assert!(f.provider.destroy("allocation").is_err());
    f.edit(|s| {
        *s = original.clone();
        let mut second = s["objects"][&path].clone();
        second["metadata"]["name"] = "extra".into();
        second["metadata"]["uid"] = "extra-uid".into();
        second["metadata"]["labels"] = json!({});
        s["objects"]["pod/extra"] = second;
    });
    assert!(true_in(&f).is_err());
    assert!(f.provider.destroy("allocation").is_err());
    assert!(f.calls().iter().all(|call| call["operation"] != "delete"));
    assert_eq!(allocator.settlements.load(SeqCst), 0);
    assert_eq!(allocator.checks.load(SeqCst), 0);
    assert!(f.receipt().exists());

    f.edit(|s| {
        *s = original;
        s["objects"]
            .as_object_mut()
            .unwrap()
            .remove(&format!("sandbox/{}", f.name()));
    });
    f.provider.destroy("allocation").unwrap();
    assert_eq!(allocator.settlements.load(SeqCst), 1);
}

#[test]
fn a_corrupt_grant_or_submission_marker_cannot_authorize_or_close_an_allocation() {
    let (f, allocator) = managed();
    f.provider.ensure(&spec()).unwrap();
    let original = receipt_json(&f);
    for (field, value) in [
        ("/reservation/grant/generation", json!(9)),
        ("/reservation/grant/expires_ms", json!(0)),
        ("/reservation/storage_mib", json!(4096)),
        ("/reservation/submitted", json!(false)),
        ("/reservation", Value::Null),
    ] {
        let mut corrupt = original.clone();
        *corrupt.pointer_mut(field).unwrap() = value;
        fs::write(f.receipt(), serde_json::to_vec(&corrupt).unwrap()).unwrap();
        assert!(true_in(&f).is_err());
        assert!(f.provider.destroy("allocation").is_err());
    }
    assert_eq!(allocator.settlements.load(SeqCst), 0);
    assert_eq!(allocator.checks.load(SeqCst), 0);
    fs::write(f.receipt(), serde_json::to_vec(&original).unwrap()).unwrap();
    f.provider.destroy("allocation").unwrap();
}
