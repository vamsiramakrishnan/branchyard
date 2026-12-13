//! The real scheduler HTTP client against a local service double, with the
//! same stand-in Docker CLI as the other native turn tests.

use std::env;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use branchyard_support::time::{now_ms, rfc3339};
use branchyard_testkit::{MockHttp, Response};

use super::*;

#[path = "sandboxplex/delegated.rs"]
mod delegated;

const URL: &str = "BRANCHYARD_SANDBOXPLEX_URL";
const TOKEN: &str = "BRANCHYARD_SANDBOXPLEX_TOKEN_FILE";
const STORAGE: &str = "BRANCHYARD_SANDBOXPLEX_STORAGE_MIB";
const LIFETIME: &str = "BRANCHYARD_SANDBOXPLEX_LIFETIME_SECONDS";

struct Settings;

impl Settings {
    // Called only under fixture's exclusive process environment lock.
    fn for_url(f: &Fixture, url: &str) -> Self {
        let path = f.dir.join("private-scheduler-token");
        fs::write(&path, "test-scheduler\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        env::set_var(URL, url);
        env::set_var(TOKEN, path);
        env::set_var(LIFETIME, "900");
        Self
    }

    // This fixture holds the same exclusive environment lock until Drop.
    fn with_storage(&self, value: &str) {
        env::set_var(STORAGE, value);
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        for name in [URL, TOKEN, LIFETIME, STORAGE] {
            env::remove_var(name);
        }
    }
}

fn lease_id() -> String {
    format!("sbx-{}", "a".repeat(64))
}

fn reservation(mut body: Value) -> Value {
    body["id"] = json!(lease_id());
    body["generation"] = json!(5);
    body["expires_at"] = json!(rfc3339(now_ms() + 800_000));
    body["state"] = json!("reserved");
    body
}

fn failed_turn(f: &Fixture, options: TaskOptions, name: &str) -> String {
    let branch = f
        .yard
        .task("WRITE forbidden.txt=forbidden")
        .options(options)
        .name(name)
        .run()
        .unwrap();
    assert!(!branch.info().worktree.join("forbidden.txt").exists());
    let BranchStatus::Failed { reason } = &branch.info().status else {
        panic!("expected failure: {:?}", branch.info().status)
    };
    reason.to_owned()
}

#[test]
fn rejects_implicit_trust_and_url_credentials_without_contacting_the_service() {
    let (_serial, f, bin, options) = fixture(Native::Container);
    let server = MockHttp::start(|_| panic!("invalid origin reached the control API"));
    for (name, origin) in [
        ("alias", format!("http://localhost:{}", server.port())),
        (
            "userinfo",
            format!("http://operator:secret-marker@{}", server.addr()),
        ),
        ("path", format!("{}/prefix", server.url())),
    ] {
        let _settings = Settings::for_url(&f, &origin);
        let reason = failed_turn(&f, options.clone(), name);
        assert!(reason.contains("HTTPS"), "{reason}");
        assert!(!reason.contains("secret-marker"));
    }
    assert!(calls(&bin).iter().all(|call| call[3] != "create"));
    server.finish();
}

#[test]
fn refuses_host_fallback_and_invalid_or_denied_reservations_before_create() {
    let (_serial, f, bin, options) = fixture(Native::Container);
    let index = AtomicUsize::new(0);
    let server = MockHttp::start(move |request| {
        assert_eq!(request.path, "/api/v1/sandboxes/reserve");
        assert_eq!(
            request.header("authorization"),
            Some("Bearer test-scheduler")
        );
        let mut lease = reservation(request.json());
        match index.fetch_add(1, Ordering::SeqCst) {
            0 => return Response::json(429, &json!({"error":"test-scheduler"})),
            1 => lease["state"] = json!("settled"),
            2 => lease["expires_at"] = json!(rfc3339(1)),
            3 => lease["memory_mib"] = json!(1),
            4 => lease["generation"] = json!(0),
            5 => lease["id"] = json!("../../not-a-lease"),
            _ => unreachable!(),
        }
        Response::json(200, &lease)
    });
    let _settings = Settings::for_url(&f, &server.url());
    assert!(matches!(
        f.yard.task("forbidden").options(f.options()).run(),
        Err(Error::Denied(_))
    ));
    assert!(calls(&bin).is_empty());
    let token = PathBuf::from(env::var_os(TOKEN).unwrap());
    fs::set_permissions(&token, fs::Permissions::from_mode(0o644)).unwrap();
    let reason = failed_turn(&f, options.clone(), "public-token");
    assert!(!reason.contains("private-scheduler-token"));
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(server.requests().is_empty());
    for index in 0..6 {
        let reason = failed_turn(&f, options.clone(), &format!("refused-{index}"));
        assert!(reason.contains("SandboxPlex"), "{reason}");
        assert!(!reason.contains("test-scheduler"), "{reason}");
        if index == 0 {
            assert!(reason.contains("capacity exhausted"), "{reason}");
        }
    }
    assert_eq!(server.requests().len(), 6);
    assert!(calls(&bin).iter().all(|call| call[3] != "create"));
    server.finish();
}

fn container_issuer(bin: &std::path::Path, fail_first_settlement: bool) -> MockHttp {
    let lease = Mutex::new(Value::Null);
    let destroyed = bin.to_owned();
    let unavailable = AtomicBool::new(fail_first_settlement);
    MockHttp::start(move |request| {
        assert_eq!(
            request.header("authorization"),
            Some("Bearer test-scheduler")
        );
        let mut lease = lease.lock_recovering("mock lease");
        match request.path.strip_prefix("/api/v1/sandboxes/").unwrap() {
            "reserve" => {
                assert!(!destroyed.join("docker.json").exists());
                *lease = reservation(request.json());
                assert_eq!(lease["image_digest"], format!("sha256:{}", "a".repeat(64)));
                assert_eq!(
                    lease["egress_digest"],
                    "sha256:140bedbf9c3f6d56a9846d2ba7088798683f4da0c248231336e6a05679e4fdfe"
                );
                assert_eq!(lease["provider"], "container");
                assert_eq!(lease["cpu_millis"], 1000);
                assert_eq!(lease["memory_mib"], 1024);
                assert_eq!(lease["lifetime_seconds"], 900);
            }
            "activate" => {
                let state: Value =
                    serde_json::from_slice(&fs::read(destroyed.join("docker.json")).unwrap())
                        .unwrap();
                assert_eq!(state["container"]["State"]["Running"], false);
                let body = request.json();
                assert_eq!(
                    body,
                    json!({"id":lease_id(),"generation":5,"runtime_id":"c".repeat(64)})
                );
                lease["state"] = json!("active");
                lease["runtime_id"] = body["runtime_id"].clone();
            }
            "settle" => {
                assert_deleted(&destroyed, Native::Container);
                assert_eq!(
                    request.json(),
                    json!({"id":lease_id(),"generation":5,"receipt":{
                        "id":lease_id(),"runtime_id":"c".repeat(64),"outcome":"destroyed"
                    }})
                );
                if unavailable.swap(false, Ordering::SeqCst) {
                    return Response::json(503, &json!({}));
                }
                lease["state"] = json!("settled");
                lease["receipt"] = request.json()["receipt"].clone();
            }
            path => {
                assert_eq!(path, format!("leases/{}", lease_id()));
                assert_eq!(request.method, "GET");
                assert_eq!(lease["state"], "active");
            }
        }
        Response::json(200, &lease)
    })
}

#[test]
fn verifies_lease_before_start_and_commands_and_retries_only_settlement_after_restart() {
    let (_serial, f, bin, options) = fixture(Native::Container);
    let server = container_issuer(&bin, true);
    let _settings = Settings::for_url(&f, &server.url());
    let branch = f
        .yard
        .task("WRITE returned.txt=work")
        .options(options)
        .name("managed")
        .run()
        .unwrap();
    assert_eq!(branch.info().status, BranchStatus::Ready);
    assert_eq!(
        fs::read_to_string(branch.info().worktree.join("returned.txt"))
            .unwrap()
            .trim(),
        "work"
    );
    let events = serde_json::to_string(&branch.events().unwrap()).unwrap();
    assert!(events.contains(&format!("SandboxPlex lease={} generation=5", lease_id())));
    assert!(!events.contains("test-scheduler"));
    let commands = calls(&bin);
    let init = commands
        .iter()
        .find(|call| call[3] == "create")
        .unwrap()
        .to_string();
    assert!(init.contains("exec sleep"));
    assert!(!init.contains("test-scheduler"));
    assert!(server.requests().iter().any(|req| req.method == "GET"));

    // Teardown succeeded but the receipt was not acknowledged. The durable
    // cleanup service must replay the exact settlement without relaunching.
    let registry = f.yard.services().unwrap();
    let intent = registry
        .all()
        .unwrap()
        .into_iter()
        .find(|service| {
            service.kind == services::KIND_SANDBOX && service.state == ServiceState::Live
        })
        .unwrap();
    registry
        .transition(
            &intent.id,
            intent.seq,
            ServiceState::Expired,
            Some("restart".into()),
            now_ms(),
        )
        .unwrap()
        .unwrap();
    let recovered = Yard::open(&f.root).unwrap();
    // Opening the yard already reclaims expired services. Repeating GC is
    // idempotent and must not deliver a third receipt.
    assert_eq!(
        registry.get(&intent.id).unwrap().unwrap().state,
        ServiceState::Reclaimed
    );
    assert!(recovered.reclaim_services().unwrap().is_empty());
    assert_eq!(
        calls(&bin)
            .iter()
            .filter(|call| call[3] == "create")
            .count(),
        1
    );
    let settlements: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|req| req.path.ends_with("/settle"))
        .collect();
    assert_eq!(settlements.len(), 2);
    assert_eq!(settlements[0].body, settlements[1].body);
    server.finish();
}

#[test]
#[ignore = "child process of the managed storage crash test"]
fn storage_turn_child() {
    let Some(root) = env::var_os("BY_STORAGE_ROOT") else {
        return;
    };
    let provider = serde_json::from_str(&env::var("BY_STORAGE_PROVIDER").unwrap()).unwrap();
    let completed = Yard::open(root)
        .unwrap()
        .task("WRITE guest.txt=unsaved")
        .name("crashed")
        .provider(provider)
        .harness("gemini-cli")
        .command(["storage-agent"])
        .unapproved_tools(true)
        .policy(Policy::allow_all())
        .on_event(|event| {
            // The agent has written to the guest. Exit without running
            // destructors, before the engine can copy the work back.
            if matches!(&event.activity, Activity::Harness(Event::MessageDelta { text, .. })
                if text.contains("wrote guest.txt"))
            {
                std::process::exit(86);
            }
        })
        .run()
        .unwrap();
    panic!(
        "expected exit after guest write, got {:?}",
        completed.info().status
    );
}

#[test]
fn crashed_storage_turn_recovers_guest_edits_before_cleanup() {
    let (_serial, f, bin, options) = fixture(Native::Container);
    let server = container_issuer(&bin, false);
    let settings = Settings::for_url(&f, &server.url());
    settings.with_storage("128");
    std::os::unix::fs::symlink(common::fake_agent(), bin.join("storage-agent")).unwrap();
    let mut command = std::process::Command::new(env::current_exe().unwrap());
    branchyard_testkit::hermetic(&mut command);
    for name in [URL, TOKEN, LIFETIME, STORAGE, "BRANCHYARD_REGISTRY"] {
        command.env(name, env::var_os(name).unwrap());
    }
    let mut child = command
        .args(["--ignored", "--exact"])
        .arg(common::child_test_name(
            module_path!(),
            "storage_turn_child",
        ))
        .env("BY_STORAGE_ROOT", &f.root)
        .env(
            "BY_STORAGE_PROVIDER",
            serde_json::to_string(&options.provider).unwrap(),
        )
        .spawn()
        .unwrap();
    let Ok(status) = wait::try_until_for(wait::DEFAULT_TIMEOUT, || child.try_wait().unwrap())
    else {
        child.kill().unwrap();
        child.wait().unwrap();
        panic!("the engine did not reach the guest write");
    };
    assert_eq!(status.code(), Some(86));
    let guest = bin.join("workspace/guest.txt");
    let worktree = f.yard.branch("crashed").unwrap().info().worktree.clone();
    assert_eq!(fs::read_to_string(guest).unwrap(), "unsaved\n");
    assert!(!worktree.join("guest.txt").exists());
    let before = server.requests();
    assert_eq!(before[0].json()["storage_mib"], 128);

    // A new worker's defaults must not replace the original receipt.
    settings.with_storage("256");
    let fresh = Yard::open(&f.root).unwrap();
    let branch = fresh.branch("crashed").unwrap();
    assert_eq!(branch.info().status, BranchStatus::Interrupted);
    assert_eq!(
        fs::read_to_string(worktree.join("guest.txt"))
            .as_deref()
            .ok(),
        Some("unsaved\n"),
        "managed recovery must preserve guest edits before destruction"
    );
    assert_deleted(&bin, Native::Container);
    assert!(fresh.recover().unwrap().is_empty());
    let requests = server.requests();
    let recovered = &requests[before.len()..];
    assert!(recovered.iter().any(|r| r.method == "GET"));
    assert_eq!(recovered.iter().filter(|r| r.method == "POST").count(), 1);
    assert!(recovered.last().unwrap().path.ends_with("/settle"));
    server.finish();
}

#[test]
fn rejects_a_stale_activation_or_revoked_command_and_still_destroys_the_runtime() {
    for stale_activation in [true, false] {
        let (_serial, f, bin, options) = fixture(Native::Container);
        let lease = Mutex::new(Value::Null);
        let server = MockHttp::start(move |request| {
            let mut lease = lease.lock_recovering("mock lease");
            match request.path.strip_prefix("/api/v1/sandboxes/").unwrap() {
                "reserve" => *lease = reservation(request.json()),
                "activate" => {
                    lease["state"] = json!("active");
                    lease["runtime_id"] = request.json()["runtime_id"].clone();
                    if stale_activation {
                        let mut stale = lease.clone();
                        stale["generation"] = json!(6);
                        return Response::json(200, &stale);
                    }
                }
                "settle" => {
                    lease["receipt"] = request.json()["receipt"].clone();
                    lease["state"] = json!("settled");
                }
                path => {
                    assert_eq!(path, format!("leases/{}", lease_id()));
                    lease["state"] = json!("canceling");
                }
            }
            Response::json(200, &lease)
        });
        let _settings = Settings::for_url(&f, &server.url());
        let reason = failed_turn(&f, options, "fenced");
        assert!(reason.contains("SandboxPlex"), "{reason}");
        let started = calls(&bin).iter().any(|call| call[3] == "start");
        assert_eq!(started, !stale_activation);
        assert_deleted(&bin, Native::Container);
        let requests = server.requests();
        assert!(requests.last().unwrap().path.ends_with("/settle"));
        assert_eq!(
            requests.last().unwrap().json()["receipt"]["outcome"],
            "destroyed"
        );
        server.finish();
    }
}

#[test]
fn requires_positive_storage_and_exact_reservation_before_launch() {
    let (_serial, f, bin, options) = fixture(Native::Container);
    let index = AtomicUsize::new(0);
    let server = MockHttp::start(move |request| {
        assert_eq!(request.path, "/api/v1/sandboxes/reserve");
        let mut lease = reservation(request.json());
        assert_eq!(lease["storage_mib"], 128);
        match index.fetch_add(1, Ordering::SeqCst) {
            0 => lease["storage_mib"] = Value::Null,
            1 => lease["storage_mib"] = json!(129),
            2 => lease["provider"] = json!("agent-sandbox"),
            3 => lease["parent_generation"] = json!(1),
            _ => unreachable!(),
        }
        Response::json(200, &lease)
    });
    let settings = Settings::for_url(&f, &server.url());
    for (n, value) in ["", "0", "-1", "1Mi", "4294967296"].iter().enumerate() {
        settings.with_storage(value);
        let reason = failed_turn(&f, options.clone(), &format!("invalid-{n}"));
        assert!(reason.contains(STORAGE), "{reason}");
    }
    assert!(server.requests().is_empty());
    settings.with_storage("128");
    for n in 0..4 {
        let reason = failed_turn(&f, options.clone(), &format!("mismatch-{n}"));
        assert!(reason.contains("mismatched"), "{reason}");
    }
    assert_eq!(server.requests().len(), 4);
    assert!(calls(&bin).iter().all(|call| call[3] != "create"));
    server.finish();
}

#[test]
fn managed_kubernetes_requires_storage_before_contacting_either_service() {
    let (_serial, f, bin, options) = fixture(Native::Gke(AgentSandboxRuntime::Gvisor));
    let server = MockHttp::start(|_| panic!("missing storage reached the issuer"));
    let _settings = Settings::for_url(&f, &server.url());
    let reason = failed_turn(&f, options, "missing-storage");
    assert!(reason.contains(STORAGE), "{reason}");
    assert!(calls(&bin).is_empty());
    server.finish();
}
