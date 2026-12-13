//! A trusted scheduler delegates during a running turn. Docker and the ACP
//! harness are local process doubles, even when the issuer is a real AIPlex.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

use branchyard::{Branch, Spawn};

use super::*;

fn child(name: &str) -> Spawn {
    Spawn {
        name: Some(name.into()),
        prompt: "WRITE child.txt=child".into(),
        ..Spawn::default()
    }
}

fn refused<T: std::fmt::Debug>(outcome: Result<T, Error>) {
    assert!(
        matches!(&outcome, Err(Error::Denied(why)) if why.contains("SandboxPlex")),
        "expected a SandboxPlex refusal, got {outcome:?}"
    );
}

fn run_pair(f: &Fixture, bin: &std::path::Path, options: TaskOptions) -> (Branch, Branch) {
    // A managed child, like its parent, gets its command from the image.
    // The host has neither this program nor a required MCP server.
    let image = bin.join("image-bin");
    fs::create_dir(&image).unwrap();
    let program = "sandboxplex-image-only-agent";
    std::os::unix::fs::symlink(common::fake_agent(), image.join(program)).unwrap();
    let options = TaskOptions {
        delegation: Some(Envelope::default()),
        command: Some(vec![program.into()]),
        ..options
    };
    fs::create_dir(bin.join("instances")).unwrap();
    let yard = f.yard.clone();
    let repo = f.root.clone();
    let approved = options.clone();
    let scheduled = Arc::new(OnceLock::new());
    let observed = scheduled.clone();
    let parent = f
        .yard
        .task("WRITE parent.txt=parent")
        .options(options.clone())
        .name("parent")
        .on_event(move |event| {
            if !matches!(&event.activity, Activity::Sandbox(s) if matches!(**s, SandboxEvent::Started { .. })) {
                return;
            }
            // Reopening the same repository sees identical persisted state.
            // Only the yard holding the live parent may spend its reservation.
            let other = Yard::open(&repo).unwrap();
            let delegate = other.branch("parent").unwrap().delegate(approved.clone()).unwrap();
            refused(delegate.spawn(child("foreign")));

            let branch = yard.branch("parent").unwrap();
            let active = branch.delegate(approved.clone()).unwrap();
            let worker = active.spawn(child("child")).unwrap();
            let finished = active.wait(&worker.name, Duration::from_secs(60)).unwrap();
            if finished.status == BranchStatus::Ready {
                let mut changed = approved.clone();
                let Some(Provider::Container(container)) = changed.provider.as_mut() else {
                    panic!("expected a container");
                };
                container.image = format!("example.test/runtime@sha256:{}", "d".repeat(64));
                refused(yard.branch(&worker.name).unwrap().send("switch image", changed));
            }
            observed.set(()).unwrap();
        })
        .run()
        .unwrap();
    assert_eq!(parent.info().status, BranchStatus::Ready);
    assert!(
        scheduled.get().is_some(),
        "parent observer failed to finish"
    );
    assert_eq!(parent.wait_subtree().unwrap().len(), 1);
    assert!(!parent.info().worktree.join("child.txt").exists());
    let child_branch = f.yard.branch("child").unwrap();
    assert_eq!(child_branch.info().depth, 1);
    assert_eq!(child_branch.provider().unwrap(), parent.provider().unwrap());
    assert!(f.yard.branch("foreign").is_err());
    refused(
        parent
            .delegate(options.clone())
            .unwrap()
            .spawn(child("late")),
    );
    refused(parent.fork("fork", true, options.clone()));
    refused(parent.reincarnate(options.clone()));
    refused(child_branch.send("orphan", options));
    let mut creates = 0;
    for instance in fs::read_dir(bin.join("instances")).unwrap() {
        let path = instance.unwrap().path();
        let log = calls(&path);
        if log.iter().any(|call| call[3] == "create") {
            creates += 1;
            assert_deleted(&path, Native::Container);
        } else {
            // Recovery can look up an intent even after a denied reserve.
            assert!(log.iter().all(|call| call[3] == "ls"));
        }
        let commands = fs::read_to_string(path.join("calls.jsonl")).unwrap();
        assert!(!commands.contains("test-scheduler"));
        assert!(!commands.contains("BRANCHYARD_SANDBOXPLEX"));
    }
    assert_eq!(creates, 1 + allocations(&child_branch).len());
    (parent, child_branch)
}

fn lease(branch: &Branch) -> String {
    let events = branch.events().unwrap();
    events
        .iter()
        .find_map(|event| {
            let Activity::Sandbox(sandbox) = &event.activity else {
                return None;
            };
            let SandboxEvent::Started {
                origin:
                    SandboxOrigin::Fresh {
                        reason: Some(reference),
                    },
                ..
            } = &**sandbox
            else {
                return None;
            };
            let (id, _) = reference
                .strip_prefix("SandboxPlex lease=")?
                .split_once(" generation=")?;
            Some(id.into())
        })
        .unwrap()
}

fn successful_pair(parent: &Branch, child: &Branch) -> (String, String) {
    assert_eq!(child.info().status, BranchStatus::Ready);
    assert_eq!(
        fs::read_to_string(child.info().worktree.join("child.txt"))
            .unwrap()
            .trim(),
        "child"
    );
    assert!(!child.info().worktree.join("parent.txt").exists());
    let ids = (lease(parent), lease(child));
    assert_ne!(ids.0, ids.1);
    ids
}

// AIPlex replays the same fixture through its HTTP handler in
// TestSandboxSchedulerContract. Compare the actual POST before the mock
// adds response fields. Attempt IDs and the remaining child TTL vary per run.
fn check_reservation(body: &Value, is_parent: bool) {
    let pair: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tools/sandbox_contract.json"
    )))
    .unwrap();
    assert_eq!(pair["version"], 1);
    let mut expected = pair[if is_parent { "parent" } else { "child" }].clone();
    assert!(body["attempt_id"].as_str().is_some_and(|id| !id.is_empty()));
    expected["attempt_id"] = body["attempt_id"].clone();
    if !is_parent {
        let seconds = body["lifetime_seconds"].as_u64().unwrap();
        assert!((1..800).contains(&seconds));
        expected["lifetime_seconds"] = json!(seconds);
    }
    assert_eq!(body, &expected, "SandboxPlex reservation wire contract");
}

#[test]
fn child_needs_a_live_parent_and_exact_binding() {
    for stale in [false, true] {
        let (_serial, f, bin, options) = fixture(Native::Container);
        let leases = Mutex::new(HashMap::<String, Value>::new());
        let service = MockHttp::start(move |request| {
            let mut leases = leases.lock_recovering("delegated leases");
            let route = request.path.strip_prefix("/api/v1/sandboxes/").unwrap();
            if route == "reserve" {
                let body = request.json();
                check_reservation(&body, leases.is_empty());
                let mut result = reservation(body);
                assert_eq!(result["storage_mib"], 128);
                if leases.is_empty() {
                    assert!(result["parent_id"].is_null());
                    assert!(result["parent_generation"].is_null());
                } else {
                    let parent = &leases[&lease_id()];
                    assert_eq!(parent["state"], "active");
                    assert_eq!(result["parent_id"], parent["id"]);
                    assert_eq!(result["parent_generation"], parent["generation"]);
                    result["id"] = json!(format!("sbx-{}", "b".repeat(64)));
                    result["expires_at"] = json!(rfc3339(now_ms() + 700_000));
                    if stale {
                        result["parent_generation"] = json!(4);
                    }
                }
                let id = result["id"].as_str().unwrap().to_owned();
                assert!(leases.insert(id, result.clone()).is_none());
                return Response::json(200, &result);
            }
            if let Some(id) = route.strip_prefix("leases/") {
                return Response::json(200, &leases[id]);
            }
            let body = request.json();
            let id = body["id"].as_str().unwrap();
            let lease = leases.get_mut(id).unwrap();
            match route {
                "activate" => {
                    lease["state"] = json!("active");
                    lease["runtime_id"] = body["runtime_id"].clone();
                }
                "settle" => {
                    lease["state"] = json!("settled");
                    lease["receipt"] = body["receipt"].clone();
                }
                _ => panic!("unexpected route {route}"),
            }
            Response::json(200, lease)
        });
        let settings = Settings::for_url(&f, &service.url());
        settings.with_storage("128");
        let (parent, delegated) = run_pair(&f, &bin, options.clone());
        let settled = service
            .requests()
            .into_iter()
            .filter(|r| r.path.ends_with("/settle"))
            .map(|r| r.json()["id"].clone())
            .collect::<Vec<_>>();
        if stale {
            assert!(
                matches!(&delegated.info().status, BranchStatus::Failed { reason } if reason.contains("SandboxPlex"))
            );
            assert_eq!(settled, [json!(lease_id())]);
            assert!(allocations(&delegated).is_empty());
        } else {
            let (parent_id, child_id) = successful_pair(&parent, &delegated);
            assert_eq!(settled, [json!(child_id), json!(parent_id)]);
        }
        service.finish();

        // A scheduler restart with no operator configuration must fail
        // closed before any new work reaches Docker or a host process.
        drop(settings);
        let fresh = Yard::open(&f.root).unwrap();
        refused(fresh.branch("parent").unwrap().send("retry", f.options()));
        refused(
            fresh
                .branch("parent")
                .unwrap()
                .delegate(options)
                .unwrap()
                .spawn(child("offline")),
        );
    }
}

#[test]
#[ignore = "tools/qualify_sandboxplex.py starts and configures a loopback AIPlex"]
fn local_aiplex() {
    assert_eq!(env::var("BRANCHYARD_TEST_SANDBOXPLEX").as_deref(), Ok("1"));
    let origin = env::var(URL).unwrap();
    let address: std::net::SocketAddr = origin.strip_prefix("http://").unwrap().parse().unwrap();
    assert!(address.ip().is_loopback());
    assert_eq!(env::var(STORAGE).as_deref(), Ok("128"));
    let (_serial, f, bin, options) = fixture(Native::Container);
    let (parent, child) = run_pair(&f, &bin, options);
    let (parent_id, child_id) = successful_pair(&parent, &child);
    println!("SANDBOXPLEX_LEASES {parent_id} {child_id}");
}
