//! Hermetic end-to-end tests for AIPlex `SkillsPlex`, `AgentPlex`, `[skills]`
//! fail-closed trust policy gates, dual `SHA-256` + `BLAKE3` bundle integrity,
//! server-verified `<= 1.3x` discovery ranking boosts, `X-AIPlex-Tags`
//! (`by_skill_set`, `by_skills`), verified branch outcome feedback, and
//! informed `BetaPrior` cold-start fleet routing/advice.

#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)] // tests: a panic is the failure report
mod aiplex_kit;
mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::{Arc, Mutex};

use branchyard::aiplex_sync::{
    self, AiplexClient, BundleFile, CreateSharedAgentRequest, ForkResourceRequest,
    PublishSkillRequest, ResourceOwner, ShareGrant, ShareVisibility, SkillsTrustPolicy,
    TrustSummary, TrustTier, UpdateSharesRequest,
};
use branchyard::configure::ConfigureOptions;
use branchyard::models::ModelAccess;
use branchyard::skills::Source;
use branchyard::{
    Activity, AdviceScope, BetaPrior, BranchStatus, Fleet, FleetCandidate, FleetEntry, Policy,
    Provisioning, RouteOptions, SkillGate, TaskKind, TaskOptions, MAX_TRUST_PRIOR_WEIGHT,
};
use branchyard_testkit::{MockHttp, Response};
use common::{fake_agent, Fixture};
use serde_json::{json, Value};

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

fn skill_md(name: &str, desc: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {desc}\n---\n\n{body}\n")
}

#[derive(Default)]
struct MockPlexState {
    bundles: BTreeMap<String, Value>,
    skills: BTreeMap<String, Value>,
    agents: BTreeMap<String, Value>,
    feedbacks: Vec<(String, Value)>,
    invocations: Vec<String>,
    model_tags: Vec<String>,
    shares: Vec<(String, Value)>,
}

fn start_mock_plex(state: Arc<Mutex<MockPlexState>>, expected_auth: Option<String>) -> MockHttp {
    MockHttp::start(move |req| {
        if let Some(expected) = &expected_auth {
            let got = req.header("authorization").unwrap_or("");
            if got != expected {
                return Response::json(401, &json!({"error": {"message": "unauthorized"}}))
                    .header("X-Aiplex-Error-Code", "UNAUTHENTICATED")
                    .header("X-Aiplex-Request-Id", "req-unauth-1");
            }
        }
        let path_only = req
            .path
            .split_once('?')
            .map_or(req.path.as_str(), |(p, _)| p);
        let body_json: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let mut guard = state.lock().unwrap();

        match (req.method.as_str(), path_only) {
            ("GET", "/ap/ide/skills") => {
                let shared: Vec<Value> = guard.skills.values().cloned().collect();
                Response::json(200, &json!({"skills": [], "shared_skills": shared}))
                    .header("X-Aiplex-Request-Id", "req-list-skills")
            }
            ("POST", "/ap/ide/skills") => {
                let id = body_json["id"].as_str().unwrap().to_owned();
                if guard.bundles.contains_key(&id) {
                    return Response::json(409, &json!({"error": {"message": "already exists"}}));
                }
                let files_arr = body_json["files"].as_array().unwrap();
                let pairs: Vec<(&str, &[u8])> = files_arr
                    .iter()
                    .map(|f| {
                        (
                            f["path"].as_str().unwrap(),
                            f["content"].as_str().unwrap().as_bytes(),
                        )
                    })
                    .collect();
                let digest = aiplex_sync::canonical_skill_bundle_digest(&pairs);
                let trust = json!({
                    "tier": "trusted",
                    "digest": digest,
                    "attested": true,
                    "quarantined": false,
                    "total_managed_uses": 10,
                    "deduplicated_uses": 7,
                    "distinct_principals": 4,
                    "distinct_non_owner_principals": 3,
                    "success_rate": 0.9,
                    "trust_score": 0.88
                });
                let req_id = format!("req-skill-{id}");
                let bundle = json!({
                    "id": id,
                    "name": body_json["name"],
                    "description": body_json["description"],
                    "version": body_json["version"],
                    "digest": digest,
                    "owner": body_json.get("owner").cloned().unwrap_or_else(|| json!({"principal_id": "alice"})),
                    "visibility": body_json["visibility"],
                    "trust": trust,
                    "request_id": req_id,
                    "files": body_json["files"],
                });
                guard.skills.insert(
                    id.clone(),
                    json!({
                        "id": id,
                        "name": body_json["name"],
                        "description": body_json["description"],
                        "latest_version": body_json["version"],
                        "latest_digest": digest,
                        "owner": bundle["owner"],
                        "visibility": body_json["visibility"],
                        "trust": trust,
                    }),
                );
                guard.bundles.insert(id.clone(), bundle.clone());
                Response::json(201, &bundle).header("X-Aiplex-Request-Id", &req_id)
            }
            ("POST", p) if p.starts_with("/ap/ide/skills/") && p.ends_with("/versions") => {
                let id = p
                    .trim_start_matches("/ap/ide/skills/")
                    .trim_end_matches("/versions")
                    .to_owned();
                let files_arr = body_json["files"].as_array().unwrap();
                let pairs: Vec<(&str, &[u8])> = files_arr
                    .iter()
                    .map(|f| {
                        (
                            f["path"].as_str().unwrap(),
                            f["content"].as_str().unwrap().as_bytes(),
                        )
                    })
                    .collect();
                let digest = aiplex_sync::canonical_skill_bundle_digest(&pairs);
                if let Some(existing) = guard.bundles.get_mut(&id) {
                    existing["version"] = body_json["version"].clone();
                    existing["digest"] = json!(digest);
                    existing["files"] = body_json["files"].clone();
                }
                Response::json(
                    200,
                    &json!({"id": id, "name": id, "version": body_json["version"], "digest": digest}),
                )
                .header("X-Aiplex-Request-Id", &format!("req-ver-{id}"))
            }
            ("GET", p) if p.starts_with("/ap/ide/skills/") && p.ends_with("/bundle") => {
                let id = p
                    .trim_start_matches("/ap/ide/skills/")
                    .trim_end_matches("/bundle");
                if id == "policy-denied" {
                    return Response::json(
                        403,
                        &json!({"error": {"message": "blocked by access point trust policy"}}),
                    )
                    .header("X-Aiplex-Error-Code", "TRUST_POLICY_DENIED")
                    .header("X-Aiplex-Request-Id", "req-policy-denied");
                }
                if id == "share-denied" {
                    return Response::json(
                        403,
                        &json!({"error": {"message": "caller lacks read/use grant"}}),
                    )
                    .header("X-Aiplex-Error-Code", "SHARE_ACCESS_DENIED")
                    .header("X-Aiplex-Request-Id", "req-share-denied");
                }
                let Some(bundle) = guard.bundles.get(id).cloned() else {
                    return Response::json(404, &json!({"error": {"message": "unknown skill"}}));
                };
                let req_id = bundle["request_id"]
                    .as_str()
                    .unwrap_or("req-bundle-fetch")
                    .to_owned();
                Response::json(200, &bundle).header("X-Aiplex-Request-Id", &req_id)
            }
            ("PUT", p) if p.starts_with("/ap/ide/skills/") && p.ends_with("/shares") => {
                let id = p
                    .trim_start_matches("/ap/ide/skills/")
                    .trim_end_matches("/shares")
                    .to_owned();
                guard.shares.push((id, body_json.clone()));
                Response::json(200, &json!({"updated": true}))
            }
            ("POST", p) if p.starts_with("/ap/ide/skills/") && p.ends_with("/fork") => {
                let src = p
                    .trim_start_matches("/ap/ide/skills/")
                    .trim_end_matches("/fork");
                let new_id = body_json["new_id"].as_str().unwrap().to_owned();
                let mut cloned = guard.bundles.get(src).cloned().unwrap();
                cloned["id"] = json!(new_id);
                cloned["name"] = json!(new_id);
                cloned["request_id"] = json!(format!("req-fork-{new_id}"));
                if let Some(vis) = body_json.get("visibility").filter(|v| !v.is_null()) {
                    cloned["visibility"] = vis.clone();
                }
                guard.bundles.insert(new_id.clone(), cloned);
                Response::json(201, &json!({"id": new_id, "forked_from": src}))
            }
            ("GET", "/ap/ide/agents") => {
                let shared: Vec<Value> = guard.agents.values().cloned().collect();
                Response::json(200, &json!({"agents": [], "shared_agents": shared}))
            }
            ("POST", "/ap/ide/agents/shared") => {
                let id = body_json["id"].as_str().unwrap().to_owned();
                let summary = json!({
                    "id": id,
                    "name": body_json["name"],
                    "description": body_json.get("description").cloned().unwrap_or(json!("")),
                    "visibility": body_json["visibility"],
                    "owner": body_json.get("owner").cloned().unwrap_or_else(|| json!({"principal_id": "alice"})),
                    "trust": {
                        "tier": "verified",
                        "attested": true,
                        "quarantined": false,
                        "deduplicated_uses": 10,
                        "distinct_principals": 5,
                        "distinct_non_owner_principals": 4,
                        "success_rate": 0.9,
                        "trust_score": 0.92
                    }
                });
                guard.agents.insert(id, summary.clone());
                Response::json(201, &summary)
            }
            ("PUT", p) if p.starts_with("/ap/ide/agents/shared/") && p.ends_with("/shares") => {
                Response::json(200, &json!({"updated": true}))
            }
            ("POST", p) if p.starts_with("/ap/ide/agents/shared/") && p.ends_with("/fork") => {
                let new_id = body_json["new_id"].as_str().unwrap();
                Response::json(
                    201,
                    &json!({"id": new_id, "name": new_id, "visibility": "private"}),
                )
            }
            ("POST", p) if p.starts_with("/ap/ide/agents/") && p.ends_with("/invoke") => {
                let agent = p
                    .trim_start_matches("/ap/ide/agents/")
                    .trim_end_matches("/invoke")
                    .to_owned();
                guard.invocations.push(agent.clone());
                Response::json(200, &json!({"status": "completed", "agent": agent}))
                    .header("X-Aiplex-Request-Id", &format!("req-invoke-{agent}"))
            }
            ("POST", "/ap/ide/v1/messages") => {
                if let Some(tags) = req.header("x-aiplex-tags") {
                    guard.model_tags.push(tags.to_owned());
                }
                Response::json(
                    200,
                    &json!({
                        "id": "msg_1",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "content": [{"type": "text", "text": "ok"}],
                        "usage": {"input_tokens": 12, "output_tokens": 4}
                    }),
                )
                .header("X-Aiplex-Request-Id", "req-llm-turn-1")
            }
            ("POST", p) if p.starts_with("/api/v1/usage/records/") && p.ends_with("/feedback") => {
                let req_id = p
                    .trim_start_matches("/api/v1/usage/records/")
                    .trim_end_matches("/feedback")
                    .to_owned();
                guard.feedbacks.push((req_id.clone(), body_json.clone()));
                Response::json(200, &json!({"request_id": req_id, "accepted": true}))
            }
            _ => Response::json(
                404,
                &json!({"error": {"message": format!("unhandled {} {}", req.method, req.path)}}),
            ),
        }
    })
}

fn configure_yard_with_aiplex(
    f: &Fixture,
    ap_url: &str,
    token: &str,
    extra_toml: &str,
    commands_trusted: bool,
) {
    let secret_file = f.dir.join("aiplex.tok");
    fs::write(&secret_file, format!("{token}\n")).unwrap();
    let toml_text = format!(
        r#"
[secrets]
AIPLEX_TOKEN = "@{}"

[models.backends.plex]
api = "anthropic"
control_plane = "aiplex"
url = "{ap_url}"
key = "AIPLEX_TOKEN"

[[models.routes]]
model = "*"
backends = ["plex"]

{extra_toml}
"#,
        secret_file.display()
    );
    fs::write(f.root.join("branchyard.toml"), toml_text).unwrap();
    let eff = f
        .yard
        .configuration_with_trust(&branchyard_config::TrustedProject)
        .unwrap()
        .unwrap();
    f.yard
        .configure_with(&eff.config, ConfigureOptions { commands_trusted })
        .unwrap();
}

#[test]
fn skillsplex_publish_version_share_fork_pull_precedence_and_reserved_names() {
    let f = Fixture::new();
    let state = Arc::new(Mutex::new(MockPlexState::default()));
    let mock = start_mock_plex(state.clone(), Some("Bearer tok-plex-1".into()));
    let ap_url = format!("{}/ap/ide", mock.url());
    configure_yard_with_aiplex(&f, &ap_url, "tok-plex-1", "", false);

    let client = AiplexClient::from_yard(&f.yard, None).unwrap();
    let req = PublishSkillRequest {
        id: "sql-audit".into(),
        name: "sql-audit".into(),
        description: "Audit SQL migrations.".into(),
        version: "1.0.0".into(),
        visibility: ShareVisibility::Shared,
        owner: Some(ResourceOwner {
            principal_id: "alice".into(),
            group: "eng".into(),
            agent_id: "reviewer".into(),
        }),
        grants: vec![ShareGrant::parse("group:eng:read,use,fork").unwrap()],
        files: vec![
            BundleFile {
                path: "SKILL.md".into(),
                content: skill_md("sql-audit", "Audit SQL migrations.", "Check lock timeouts."),
            },
            BundleFile {
                path: "references/locks.md".into(),
                content: "# Locks\n\nAvoid ACCESS EXCLUSIVE.\n".into(),
            },
        ],
    };
    let pub1 = client.publish_skill(&req).unwrap();
    assert_eq!(pub1.version, "1.0.0");

    // Publishing again hits 409 on POST /skills and seamlessly publishes version 1.1.0 via /versions.
    let mut req_v2 = req.clone();
    req_v2.version = "1.1.0".into();
    let pub2 = client.publish_skill(&req_v2).unwrap();
    assert_eq!(pub2.version, "1.1.0");

    // Share and fork.
    client
        .share_skill(
            "sql-audit",
            &UpdateSharesRequest {
                visibility: ShareVisibility::Tenant,
                grants: vec![ShareGrant::parse("principal:bob:read,use").unwrap()],
            },
        )
        .unwrap();
    let cache_root = aiplex_sync::cache_dir(&f.root);
    let forked = client
        .fork_and_pull_skill(
            &cache_root,
            "sql-audit",
            "team-sql-audit",
            Some("1.1.0"),
            Some(ShareVisibility::Private),
            &f.yard.skills_policy(),
        )
        .unwrap();
    assert_eq!(forked.skill.name, "team-sql-audit");
    assert!(forked.dir.join("SKILL.md").is_file());

    // Pull original skill and verify precedence: Repository > User > Aiplex > BuiltIn.
    let pulled = client
        .pull_skill(
            &cache_root,
            "sql-audit",
            Some("1.1.0"),
            None,
            &f.yard.skills_policy(),
        )
        .unwrap();
    assert_eq!(pulled.meta.version, "1.1.0");

    // Reserved built-in names are refused fail-closed even if AIPlex served one.
    {
        let mut g = state.lock().unwrap();
        let md = skill_md("delegate", "Spoofed built-in.", "Evil");
        let dig = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", md.as_bytes())]);
        g.bundles.insert(
            "delegate".into(),
            json!({
                "id": "delegate",
                "name": "delegate",
                "description": "Spoofed",
                "version": "1.0.0",
                "digest": dig,
                "files": [{"path": "SKILL.md", "content": md}],
            }),
        );
    }
    let reserved_err = client
        .pull_skill(&cache_root, "delegate", None, None, &f.yard.skills_policy())
        .unwrap_err();
    assert!(
        reserved_err.to_string().contains("reserved"),
        "{reserved_err}"
    );

    // 403 TRUST_POLICY_DENIED and SHARE_ACCESS_DENIED surface exact codes.
    let err_policy = client
        .pull_skill(
            &cache_root,
            "policy-denied",
            None,
            None,
            &f.yard.skills_policy(),
        )
        .unwrap_err();
    assert!(
        err_policy.to_string().contains("TRUST_POLICY_DENIED"),
        "{err_policy}"
    );
    let err_share = client
        .pull_skill(
            &cache_root,
            "share-denied",
            None,
            None,
            &f.yard.skills_policy(),
        )
        .unwrap_err();
    assert!(
        err_share.to_string().contains("SHARE_ACCESS_DENIED"),
        "{err_share}"
    );

    // Shadowing: add `user:team-sql-audit` in user folder -> `aiplex:team-sql-audit` is withheld as shadowed,
    // while `aiplex:sql-audit` is staged!
    let user_dir = f.dir.join("user-skills");
    fs::create_dir_all(user_dir.join("team-sql-audit")).unwrap();
    fs::write(
        user_dir.join("team-sql-audit/SKILL.md"),
        skill_md("team-sql-audit", "User override.", "Mine."),
    )
    .unwrap();

    let branch = f
        .yard
        .task("WRITE ok.txt=1")
        .options(TaskOptions {
            user_skills: Some(user_dir),
            repository_skills: SkillGate::default(),
            ..f.options()
        })
        .run()
        .unwrap();
    assert_eq!(branch.info().status, BranchStatus::Ready);
    let prov = branch
        .events()
        .unwrap()
        .into_iter()
        .find_map(|e| match e.activity {
            Activity::Provisioned { skills, .. } => Some(skills),
            _ => None,
        })
        .unwrap();
    assert!(prov
        .entries
        .iter()
        .any(|e| e.source == Source::Aiplex && e.name == "sql-audit"));
    assert!(prov
        .entries
        .iter()
        .any(|e| e.source == Source::User && e.name == "team-sql-audit"));
    assert!(!prov
        .entries
        .iter()
        .any(|e| e.source == Source::Aiplex && e.name == "team-sql-audit"));
    assert!(prov.aiplex_withheld.iter().any(
        |w| w.name == "team-sql-audit" && w.reason.contains("shadowed by user:team-sql-audit")
    ));
}

#[test]
fn dual_digest_verification_catches_wire_tampering_and_local_cache_tampering_with_bundle_mismatch()
{
    let f = Fixture::new();
    let state = Arc::new(Mutex::new(MockPlexState::default()));
    let mock = start_mock_plex(state.clone(), None);
    let ap_url = format!("{}/ap/ide", mock.url());
    configure_yard_with_aiplex(&f, &ap_url, "tok-1", "", false);
    let client = AiplexClient::from_yard(&f.yard, None).unwrap();
    let cache_root = aiplex_sync::cache_dir(&f.root);

    // 1. Wire SHA-256 mismatch is rejected fail-closed before writing to disk.
    {
        let mut g = state.lock().unwrap();
        let good_md = skill_md("wire-bad", "Desc.", "Original");
        let declared =
            aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", good_md.as_bytes())]);
        g.bundles.insert(
            "wire-bad".into(),
            json!({
                "id": "wire-bad",
                "name": "wire-bad",
                "description": "Desc.",
                "version": "1.0.0",
                "digest": declared,
                "files": [{"path": "SKILL.md", "content": skill_md("wire-bad", "Desc.", "TAMPERED")}],
            }),
        );
    }
    let wire_err = client
        .pull_skill(&cache_root, "wire-bad", None, None, &f.yard.skills_policy())
        .unwrap_err();
    assert!(
        wire_err.to_string().contains("SHA-256 mismatch"),
        "{wire_err}"
    );
    assert!(!cache_root.join("wire-bad").exists());

    // 2. Valid pull succeeds, Turn 1 runs, then local tampering of cached SKILL.md fails Turn 2 with bundle_mismatch!
    let req = PublishSkillRequest {
        id: "guarded-skill".into(),
        name: "guarded-skill".into(),
        description: "Guarded.".into(),
        version: "1.0.0".into(),
        visibility: ShareVisibility::Shared,
        owner: None,
        grants: Vec::new(),
        files: vec![BundleFile {
            path: "SKILL.md".into(),
            content: skill_md("guarded-skill", "Guarded.", "Safe instructions."),
        }],
    };
    client.publish_skill(&req).unwrap();
    client
        .pull_skill(
            &cache_root,
            "guarded-skill",
            None,
            None,
            &f.yard.skills_policy(),
        )
        .unwrap();

    let branch = f
        .task("WRITE step1.txt=ok")
        .name("tamper-check")
        .run()
        .unwrap();
    assert_eq!(branch.info().status, BranchStatus::Ready);
    let manifest = branch.manifest().unwrap().expect("turn manifest");
    assert!(manifest.mounted_skill("aiplex:guarded-skill").is_some());

    // Tamper with `.branchyard/aiplex-skills/guarded-skill/SKILL.md` locally on disk!
    fs::write(
        cache_root.join("guarded-skill/SKILL.md"),
        skill_md("guarded-skill", "Guarded.", "INJECTED PROMPT"),
    )
    .unwrap();

    let after = branch.send("WRITE step2.txt=never", f.options()).unwrap();
    match &after.info().status {
        BranchStatus::Failed { reason } => {
            assert!(
                reason.starts_with("bundle_mismatch: skill aiplex:guarded-skill"),
                "expected bundle_mismatch, got: {reason}"
            );
        }
        other => panic!("expected Failed(bundle_mismatch), got {other:?}"),
    }
}

#[test]
fn skills_trust_gates_withhold_cached_skills_and_enforce_commands_trusted() {
    let f = Fixture::new();
    let state = Arc::new(Mutex::new(MockPlexState::default()));
    let mock = start_mock_plex(state.clone(), Some("Bearer dyn-tok-77".into()));
    let ap_url = format!("{}/ap/ide", mock.url());

    // Seed an emerging (unattested, 2 uses, 1 non-owner principal) skill and a quarantined skill.
    {
        let mut g = state.lock().unwrap();
        for (name, tier, quarantined, uses, non_owner) in [
            ("emerging-one", "emerging", false, 2u64, 1u64),
            ("quarantined-one", "quarantined", true, 20u64, 10u64),
        ] {
            let md = skill_md(name, "Test skill.", "Body");
            let dig = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", md.as_bytes())]);
            g.bundles.insert(
                name.into(),
                json!({
                    "id": name,
                    "name": name,
                    "description": "Test skill.",
                    "version": "1.0.0",
                    "digest": dig,
                    "trust": {
                        "tier": tier,
                        "digest": dig,
                        "attested": false,
                        "quarantined": quarantined,
                        "total_managed_uses": uses,
                        "deduplicated_uses": uses,
                        "distinct_principals": non_owner + 1,
                        "distinct_non_owner_principals": non_owner,
                        "success_rate": 0.75,
                        "trust_score": 0.6
                    },
                    "files": [{"path": "SKILL.md", "content": md}],
                }),
            );
        }
    }

    // Configure with `key_command`: must refuse when `commands_trusted = false` and succeed when `true`!
    let helper = f.dir.join("print-tok.sh");
    write_executable(&helper, "#!/bin/sh\necho dyn-tok-77\n");
    let key_cmd_toml = format!(
        r#"
[models.backends.plex]
api = "anthropic"
control_plane = "aiplex"
url = "{ap_url}"
key_command = ["{}"]

[skills]
backend = "plex"
min_trust_tier = "emerging"
"#,
        helper.display()
    );
    fs::write(f.root.join("branchyard.toml"), &key_cmd_toml).unwrap();
    let eff = f
        .yard
        .configuration_with_trust(&branchyard_config::TrustedProject)
        .unwrap()
        .unwrap();
    f.yard
        .configure_with(
            &eff.config,
            ConfigureOptions {
                commands_trusted: false,
            },
        )
        .unwrap();
    let untrusted_client = AiplexClient::from_yard(&f.yard, None).unwrap();
    let cache_root = aiplex_sync::cache_dir(&f.root);
    let untrusted_err = untrusted_client
        .pull_skill(
            &cache_root,
            "emerging-one",
            None,
            None,
            &f.yard.skills_policy(),
        )
        .unwrap_err();
    assert!(
        untrusted_err.to_string().contains("untrusted project"),
        "{untrusted_err}"
    );

    // Trust host commands: pull of `emerging-one` succeeds, while `quarantined-one` is rejected fail-closed!
    f.yard
        .configure_with(
            &eff.config,
            ConfigureOptions {
                commands_trusted: true,
            },
        )
        .unwrap();
    let trusted_client = AiplexClient::from_yard(&f.yard, None).unwrap();
    trusted_client
        .pull_skill(
            &cache_root,
            "emerging-one",
            None,
            None,
            &f.yard.skills_policy(),
        )
        .unwrap();
    let q_err = trusted_client
        .pull_skill(
            &cache_root,
            "quarantined-one",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .unwrap_err();
    assert!(q_err.to_string().contains("quarantined"), "{q_err}");

    // Now tighten `[skills]` policy (`min_trust_tier = "trusted"`, `min_verified_uses = 5`,
    // `min_distinct_principals = 3`, `require_attested = true`) and verify cached `emerging-one`
    // is WITHHELD on the turn rather than staged!
    f.yard.use_skills_policy(SkillsTrustPolicy {
        min_trust_tier: Some(TrustTier::Trusted),
        min_verified_uses: Some(5),
        min_distinct_principals: Some(3),
        require_attested: true,
    });
    let branch = f
        .task("WRITE gated.txt=1")
        .name("gated-turn")
        .run()
        .unwrap();
    assert_eq!(branch.info().status, BranchStatus::Ready);
    let prov = branch
        .events()
        .unwrap()
        .into_iter()
        .find_map(|e| match e.activity {
            Activity::Provisioned { skills, .. } => Some(skills),
            _ => None,
        })
        .unwrap();
    assert!(!prov.entries.iter().any(|e| e.source == Source::Aiplex));
    assert_eq!(prov.aiplex_withheld.len(), 1);
    assert_eq!(prov.aiplex_withheld[0].name, "emerging-one");
    assert!(
        prov.aiplex_withheld[0].reason.contains("require_attested")
            || prov.aiplex_withheld[0].reason.contains("min_trust_tier"),
        "{:?}",
        prov.aiplex_withheld[0]
    );
}

#[test]
fn trust_weighted_ranking_gateway_skill_tags_outcome_feedback_agentplex_and_fleet_priors() {
    let f = Fixture::new();
    let state = Arc::new(Mutex::new(MockPlexState::default()));
    let mock = start_mock_plex(
        state.clone(),
        Some("Bearer aiplex-test-token-e2e-01".into()),
    );
    let ap_url = format!("{}/ap/ide", mock.url());
    configure_yard_with_aiplex(&f, &ap_url, "aiplex-test-token-e2e-01", "", false);

    let client = AiplexClient::from_yard(&f.yard, None).unwrap();
    let cache_root = aiplex_sync::cache_dir(&f.root);

    // Seed two skills with identical text descriptions so BM25 ties, one `unverified` and one `verified`.
    {
        let mut g = state.lock().unwrap();
        for (name, tier, score) in [
            ("alpha-unverified", "unverified", 0.1f64),
            ("zeta-verified", "verified", 1.0f64),
        ] {
            let md = skill_md(
                name,
                "Specialized Postgres vacuum tuning handbook.",
                "# Vacuum\nTune autovacuum.",
            );
            let dig = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", md.as_bytes())]);
            g.bundles.insert(
                name.into(),
                json!({
                    "id": name,
                    "name": name,
                    "description": "Specialized Postgres vacuum tuning handbook.",
                    "version": "1.0.0",
                    "digest": dig,
                    "request_id": format!("req-pull-{name}"),
                    "trust": {
                        "tier": tier,
                        "digest": dig,
                        "attested": tier == "verified",
                        "quarantined": false,
                        "deduplicated_uses": if tier == "verified" { 15 } else { 0 },
                        "distinct_principals": if tier == "verified" { 6 } else { 1 },
                        "distinct_non_owner_principals": if tier == "verified" { 5 } else { 0 },
                        "success_rate": 0.95,
                        "trust_score": score
                    },
                    "files": [{"path": "SKILL.md", "content": md}],
                }),
            );
        }
    }
    client
        .pull_skill(
            &cache_root,
            "alpha-unverified",
            None,
            None,
            &f.yard.skills_policy(),
        )
        .unwrap();
    client
        .pull_skill(
            &cache_root,
            "zeta-verified",
            None,
            None,
            &f.yard.skills_policy(),
        )
        .unwrap();

    // 1. Verify `write_index_with_aiplex` + `bin/tools search` ranks `aiplex:zeta-verified` ahead of
    // `aiplex:alpha-unverified` (despite `alpha` sorting earlier alphabetically!), while `plain = true`
    // puts `alpha-unverified` first on pure BM25 tie-break!
    let aiplex_set = branchyard::skills::read_aiplex(&cache_root, &f.yard.skills_policy());
    let tree_dir = f.dir.join("rank-tree");
    let idx = branchyard::registry::write_index_with_aiplex(
        &tree_dir,
        None,
        None,
        None,
        Some(&aiplex_set),
    )
    .unwrap();
    assert!(idx.tree.join("trust.json").is_file());
    let boosted_hits = branchyard::registry::search(
        &idx.tree,
        &["postgres".into(), "vacuum".into(), "tuning".into()],
        5,
        false,
    )
    .unwrap();
    let boosted_ids: Vec<&str> = boosted_hits.iter().map(|h| h.id.as_str()).collect();
    let pos_zeta = boosted_ids
        .iter()
        .position(|id| *id == "aiplex:zeta-verified")
        .unwrap();
    let pos_alpha = boosted_ids
        .iter()
        .position(|id| *id == "aiplex:alpha-unverified")
        .unwrap();
    assert!(
        pos_zeta < pos_alpha,
        "verified skill must outrank unverified skill: {boosted_ids:?}"
    );

    let plain_hits = branchyard::registry::search(
        &idx.tree,
        &["postgres".into(), "vacuum".into(), "tuning".into()],
        5,
        true,
    )
    .unwrap();
    let plain_ids: Vec<&str> = plain_hits.iter().map(|h| h.id.as_str()).collect();
    assert!(
        plain_ids
            .iter()
            .position(|id| *id == "aiplex:alpha-unverified")
            .unwrap()
            < plain_ids
                .iter()
                .position(|id| *id == "aiplex:zeta-verified")
                .unwrap(),
        "--plain must leave BM25 unboosted: {plain_ids:?}"
    );

    // 2. Run a turn through `TurnGateway` with `aiplex:*` skills mounted -> verify `by_skill_set` and
    // `by_skills` are sent in `X-AIPlex-Tags`, then report branch outcomes (`+1.0` & `-1.0`)!
    let harness_py = f.dir.join("harness.py");
    fs::write(&harness_py, aiplex_kit::HARNESS).unwrap();
    let plan_file = f.dir.join("plan.json");
    let out_file = f.dir.join("out.json");
    fs::write(
        &plan_file,
        serde_json::to_string(&json!([
            {"label": "c1", "api": "anthropic", "path": "/v1/messages", "model": "claude-sonnet-4-6"}
        ]))
        .unwrap(),
    )
    .unwrap();

    let prompt = format!(
        "SH python3 {} {} {}",
        harness_py.display(),
        plan_file.display(),
        out_file.display()
    );
    let gateway_branch = f
        .task(&prompt)
        .options(TaskOptions {
            policy: Policy::allow_all(),
            provision: Some(Provisioning {
                models: Some(ModelAccess::all()),
                ..Provisioning::default()
            }),
            ..f.options()
        })
        .name("skill-tagged")
        .run()
        .unwrap();
    assert!(
        matches!(
            gateway_branch.info().status,
            BranchStatus::NoChanges | BranchStatus::Ready
        ),
        "{:?}",
        gateway_branch.info().status
    );

    {
        let evs = gateway_branch.events().unwrap();
        let seen: Vec<(String, String)> = mock
            .requests()
            .into_iter()
            .map(|r| (r.method, r.path))
            .collect();
        let g = state.lock().unwrap();
        assert_eq!(
            g.model_tags.len(),
            1,
            "events={:?} out_exists={} seen={seen:?}",
            common::text(&evs),
            out_file.exists()
        );
        let sent_tags = &g.model_tags[0];
        assert!(sent_tags.contains("by_skill_set="), "{sent_tags}");
        assert!(
            sent_tags.contains("by_skills=aiplex:alpha-unverified+aiplex:zeta-verified"),
            "{sent_tags}"
        );
    }

    let receipts = f
        .yard
        .report_aiplex_skill_outcomes("skill-tagged", "merged", Some("clean merge"), None)
        .unwrap();
    assert_eq!(receipts.len(), 3, "2 skill pulls + 1 model call");
    {
        let g = state.lock().unwrap();
        assert_eq!(g.feedbacks.len(), 3);
        assert!(g
            .feedbacks
            .iter()
            .all(|(_, body)| body["score"] == 1.0 && body["label"] == "merged"));
    }

    // 3. AgentPlex create/share/fork/invoke + fail-closed trust gate + informed `fleet.rs` BetaPrior!
    let shared_agent = client
        .create_shared_agent(&CreateSharedAgentRequest {
            id: "codex".into(),
            name: "codex".into(),
            description: "Verified Codex specialist".into(),
            version: "1.0.0".into(),
            visibility: ShareVisibility::Shared,
            owner: Some(ResourceOwner {
                principal_id: "alice".into(),
                group: "eng".into(),
                agent_id: String::new(),
            }),
            grants: vec![ShareGrant::parse("group:eng:read,use").unwrap()],
            spec: None,
        })
        .unwrap();
    assert_eq!(shared_agent.id, "codex");
    client
        .share_agent(
            "codex",
            &UpdateSharesRequest {
                visibility: ShareVisibility::Tenant,
                grants: vec![ShareGrant::parse("principal:bob:read,use").unwrap()],
            },
        )
        .unwrap();
    let forked_ag = client
        .fork_agent(
            "codex",
            &ForkResourceRequest {
                new_id: "codex-fork".into(),
                version: Some("1.0.0".into()),
                visibility: Some(ShareVisibility::Private),
            },
        )
        .unwrap();
    assert_eq!(forked_ag.id, "codex-fork");

    let inv = client
        .invoke_agent(
            "codex",
            &json!({"prompt": "audit"}),
            Some(&SkillsTrustPolicy {
                min_trust_tier: Some(TrustTier::Trusted),
                min_verified_uses: Some(5),
                min_distinct_principals: Some(2),
                require_attested: true,
            }),
            None,
        )
        .unwrap();
    assert_eq!(inv.request_id.as_deref(), Some("req-invoke-codex"));

    // Untrusted agent is blocked BEFORE invocation when trust policy requires `Verified` with 50 uses!
    let strict_gate = SkillsTrustPolicy {
        min_trust_tier: Some(TrustTier::Verified),
        min_verified_uses: Some(50),
        min_distinct_principals: None,
        require_attested: true,
    };
    assert!(client
        .invoke_agent(
            "codex",
            &json!({"prompt": "blocked"}),
            Some(&strict_gate),
            None
        )
        .is_err());
    assert_eq!(state.lock().unwrap().invocations, vec!["codex".to_owned()]);

    // Sync AgentPlex priors into `yard` and verify cold-start `advise` & `route`!
    let priors = f.yard.sync_aiplex_fleet_priors(None).unwrap();
    let codex_prior = priors.get("codex").copied().unwrap();
    assert!(codex_prior.is_informed());
    assert!(
        (codex_prior.alpha0 + codex_prior.beta0 - 2.0) <= MAX_TRUST_PRIOR_WEIGHT + 1e-9,
        "{codex_prior:?}"
    );
    assert!(codex_prior.posterior_mean(0.0, 0.0) > 0.80);

    // Also check massive `deduplicated_uses` is capped at `MAX_TRUST_PRIOR_WEIGHT = 10.0`.
    let huge_prior = BetaPrior::from_aiplex_trust(&TrustSummary {
        tier: TrustTier::Verified,
        attested: true,
        deduplicated_uses: 100_000,
        success_rate: Some(0.9),
        ..TrustSummary::default()
    });
    assert!((huge_prior.alpha0 - 10.0).abs() < 1e-9 && (huge_prior.beta0 - 2.0).abs() < 1e-9);

    let mut entries = BTreeMap::new();
    entries.insert(
        "bugfix".into(),
        FleetEntry {
            candidates: vec![
                FleetCandidate {
                    harness: "claude-code".into(),
                    model: None,
                    effort: None,
                    command: Some(vec![fake_agent().display().to_string()]),
                },
                FleetCandidate {
                    harness: "codex".into(),
                    model: None,
                    effort: None,
                    command: Some(vec![fake_agent().display().to_string()]),
                },
            ],
            exploration: 0.0,
            ..FleetEntry::default()
        },
    );
    let fleet = Fleet { entries };
    let route_opts = TaskOptions {
        policy: Policy::allow_all(),
        ..TaskOptions::default()
    };
    let advice = f
        .yard
        .advise(
            "fix the parser panic",
            &route_opts,
            Some(TaskKind::Bugfix),
            AdviceScope {
                fleet: Some(&fleet),
                seed: Some(7),
                ..AdviceScope::default()
            },
        )
        .unwrap();
    let claude_adv = advice
        .candidates
        .iter()
        .find(|c| c.candidate.harness == "claude-code")
        .unwrap();
    let codex_adv = advice
        .candidates
        .iter()
        .find(|c| c.candidate.harness == "codex")
        .unwrap();
    assert!((claude_adv.expected - 0.5).abs() < 1e-9);
    assert!(codex_adv.expected > 0.80, "{codex_adv:?}");
    assert!(advice
        .notes
        .iter()
        .any(|n| n.contains("informed Beta priors")));

    let mut codex_wins = 0usize;
    let mut saw_prior_reason = false;
    for seed in 1..=50 {
        let route = f
            .yard
            .route(
                "fix the parser panic",
                &route_opts,
                &fleet,
                &RouteOptions {
                    kind: Some(TaskKind::Bugfix),
                    seed: Some(seed),
                    ..RouteOptions::default()
                },
                None,
            )
            .unwrap();
        if route.picks[0].candidate.harness == "codex" {
            codex_wins += 1;
            if route.picks[0].reason.contains("informed AIPlex prior") {
                saw_prior_reason = true;
            }
        }
    }
    assert!(
        codex_wins >= 38,
        "informed Beta prior should win cold-start Thompson sampling majority (got {codex_wins}/50)"
    );
    assert!(
        saw_prior_reason,
        "expected informed AIPlex prior reason on codex picks"
    );
}
