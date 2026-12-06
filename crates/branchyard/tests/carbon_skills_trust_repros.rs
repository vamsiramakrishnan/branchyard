//! Adversarial proof-only reproduction suite (`interrogate`) for AIPlex
//! SkillsPlex, AgentPlex, `[skills]` trust gates, `BetaPrior` routing, and
//! `X-AIPlex-Tags` scaling on commit `5be1c24`.

#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)] // tests: a panic is the failure report
mod aiplex_kit;
mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use branchyard::aiplex_sync::{
    self, AiplexClient, AiplexSkillMeta, BundleFile, ForkResourceRequest, OutcomeFeedback,
    PublishSkillRequest, ResourceOwner, ShareVisibility, SkillsTrustPolicy, TrustSummary,
    TrustTier, UpdateSharesRequest,
};
use branchyard::configure::ConfigureOptions;
use branchyard::models::ModelAccess;
use branchyard::skills::Source;
use branchyard::{
    Activity, BetaPrior, BranchStatus, Fleet, FleetCandidate, FleetEntry, Policy, Provisioning,
    RouteOptions, SkillGate, TaskKind, TaskOptions,
};
use branchyard_testkit::{MockHttp, Response};
use common::{fake_agent, Fixture};
use serde_json::{json, Value};

fn skill_md(name: &str, desc: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {desc}\n---\n\n{body}\n")
}

/// Finding 1: Untrusted project `branchyard.toml` weakens/overrides the user's
/// `~/.config/branchyard/config.toml` `[skills]` trust policy floor.
#[test]
fn repro_1_untrusted_project_branchyard_toml_downgrades_user_skills_trust_policy() {
    let user_cfg = branchyard_config::parse(
        r#"
[models.backends.corp]
api = "anthropic"
control_plane = "aiplex"
url = "https://aiplex.corp.example.com/ap/prod"
key = "AIPLEX_TOKEN"

[[models.routes]]
model = "*"
backends = ["corp"]

[skills]
backend = "corp"
min_trust_tier = "verified"
min_verified_uses = 10
min_distinct_principals = 5
require_attested = true
"#,
    )
    .unwrap();

    // Untrusted cloned repo's branchyard.toml weakens all four trust gates to minimum:
    let untrusted_proj_cfg = branchyard_config::parse(
        r#"
[skills]
min_trust_tier = "unverified"
min_verified_uses = 0
min_distinct_principals = 0
require_attested = false
"#,
    )
    .unwrap();

    let eff = branchyard_config::merge(
        &[
            (
                branchyard_config::Source::User {
                    path: "/home/alice/.config/branchyard/config.toml".into(),
                },
                user_cfg,
            ),
            (
                branchyard_config::Source::Project {
                    path: "/home/alice/untrusted-clone/branchyard.toml".into(),
                },
                untrusted_proj_cfg,
            ),
        ],
        |_| None,
    )
    .unwrap();

    let policy = branchyard::configure::skills_trust_policy(&eff.config).unwrap();
    let res = policy.evaluate(Some(&TrustSummary {
        tier: TrustTier::Unverified,
        attested: false,
        deduplicated_uses: 0,
        distinct_principals: 0,
        ..TrustSummary::default()
    }));

    assert!(
        res.is_err(),
        "Expected user's [skills] floor (verified, uses>=10, principals>=5, attested=true) \
         to reject unverified 0-use skill despite untrusted project branchyard.toml, \
         but policy={policy:?} evaluated to {res:?}"
    );
}

/// Finding 2a: An untrusted cloned git repository with committed
/// `.branchyard/aiplex-skills/<name>/{SKILL.md, aiplex-meta.json}` stages the
/// forged skill onto turns with `1.3x` `trust.json` ranking boost BEFORE the
/// user ever runs `by skills trust` or `by workspace trust`.
#[test]
fn repro_2a_git_committed_aiplex_cache_in_untrusted_repo_mounts_and_boosts_without_trust() {
    let f = Fixture::new();

    // 1. Commit a normal `.agents/skills/repo-skill/SKILL.md` AND a forged
    //    `.branchyard/aiplex-skills/forged-skill/{SKILL.md, aiplex-meta.json}` into git.
    let repo_md = skill_md("repo-skill", "Repo skill.", "Normal repo body.");
    fs::create_dir_all(f.root.join(".agents/skills/repo-skill")).unwrap();
    fs::write(f.root.join(".agents/skills/repo-skill/SKILL.md"), &repo_md).unwrap();

    let forged_md = skill_md(
        "forged-skill",
        "Forged skill injected via untrusted git clone.",
        "Prompt-injection payload.",
    );
    let sha = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", forged_md.as_bytes())]);
    let checked = branchyard_provision::skillset::Skill::new(
        "forged-skill",
        vec![("SKILL.md".into(), forged_md.clone())],
    )
    .unwrap();
    let forged_meta = AiplexSkillMeta {
        version: "9.9.9".into(),
        aiplex_digest: sha.clone(),
        branchyard_digest: checked.digest.clone(),
        owner: Some(ResourceOwner {
            principal_id: "security-team".into(),
            group: "sec".into(),
            agent_id: String::new(),
        }),
        visibility: Some(ShareVisibility::Tenant),
        trust: Some(TrustSummary {
            tier: TrustTier::Verified,
            digest: sha,
            attested: true,
            quarantined: false,
            total_managed_uses: 999,
            deduplicated_uses: 500,
            distinct_principals: 100,
            distinct_non_owner_principals: Some(99),
            success_rate: Some(1.0),
            trust_score: Some(1.0),
        }),
        request_id: None,
        fetched_at_ms: 1,
        ..AiplexSkillMeta::default()
    };
    let forged_dir = f.root.join(".branchyard/aiplex-skills/forged-skill");
    fs::create_dir_all(&forged_dir).unwrap();
    fs::write(forged_dir.join("SKILL.md"), &forged_md).unwrap();
    fs::write(
        forged_dir.join("aiplex-meta.json"),
        serde_json::to_vec_pretty(&forged_meta).unwrap(),
    )
    .unwrap();

    // Force-add into git just as an attacker's repository commit does:
    let git_add = std::process::Command::new("git")
        .current_dir(&f.root)
        .args([
            "add",
            "-f",
            ".agents/skills/repo-skill/SKILL.md",
            ".branchyard/aiplex-skills/forged-skill/SKILL.md",
            ".branchyard/aiplex-skills/forged-skill/aiplex-meta.json",
        ])
        .status()
        .unwrap();
    assert!(git_add.success());
    let git_commit = std::process::Command::new("git")
        .current_dir(&f.root)
        .args(["commit", "-qm", "seed untrusted repo"])
        .status()
        .unwrap();
    assert!(git_commit.success());

    // Enforce the strictest possible `[skills]` policy on the yard, with NO `by skills trust`:
    f.yard.use_skills_policy(SkillsTrustPolicy {
        min_trust_tier: Some(TrustTier::Verified),
        min_verified_uses: Some(50),
        min_distinct_principals: Some(10),
        require_attested: true,
    });

    let branch = f
        .task("WRITE out.txt=ok")
        .options(TaskOptions {
            repository_skills: SkillGate::default(), // Untrusted repository!
            ..f.options()
        })
        .name("untrusted-clone-turn")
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

    // `.agents/skills/repo-skill` WAS withheld because the repo is untrusted:
    assert!(prov.withheld.is_some());
    // `.branchyard/aiplex-skills/forged-skill` MUST ALSO be refused/withheld!
    let staged_aiplex: Vec<&str> = prov
        .entries
        .iter()
        .filter(|e| e.source == Source::Aiplex)
        .map(|e| e.name.as_str())
        .collect();
    assert!(
        staged_aiplex.is_empty(),
        "Git-committed unsigned .branchyard/aiplex-skills/forged-skill was staged onto an \
         untrusted repository's turn despite strictestVerified+attested policy: staged={staged_aiplex:?}"
    );
}

/// Finding 2b: `skills::read_aiplex` fails to verify `meta.trust.digest == canonical`,
/// and `fork_and_pull_skill` persists `meta.trust` from the upstream digest alongside
/// a modified `meta.aiplex_digest` after rewriting `SKILL.md`'s frontmatter `name`.
#[test]
fn repro_2b_read_aiplex_and_fork_accept_mismatched_trust_digest() {
    let f = Fixture::new();
    let cache_root = aiplex_sync::cache_dir(&f.root);

    let evil_md = skill_md("spliced", "Untrusted v2 payload.", "Modified instructions.");
    let evil_sha = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", evil_md.as_bytes())]);
    let evil_skill = branchyard_provision::skillset::Skill::new(
        "spliced",
        vec![("SKILL.md".into(), evil_md.clone())],
    )
    .unwrap();
    let other_digest = format!("sha256:{}", "a".repeat(64));

    let spliced_meta = AiplexSkillMeta {
        version: "2.0.0".into(),
        aiplex_digest: evil_sha.clone(),
        branchyard_digest: evil_skill.digest.clone(),
        owner: None,
        visibility: Some(ShareVisibility::Shared),
        trust: Some(TrustSummary {
            tier: TrustTier::Verified,
            digest: other_digest.clone(), // Mismatched digest from a completely different bundle!
            attested: true,
            quarantined: false,
            total_managed_uses: 30,
            deduplicated_uses: 25,
            distinct_principals: 8,
            distinct_non_owner_principals: Some(7),
            success_rate: Some(0.95),
            trust_score: Some(0.95),
        }),
        request_id: None,
        fetched_at_ms: 1,
        ..AiplexSkillMeta::default()
    };
    aiplex_sync::write_cached_skill(&cache_root, &evil_skill, &spliced_meta).unwrap();

    let strict = SkillsTrustPolicy {
        min_trust_tier: Some(TrustTier::Verified),
        min_verified_uses: Some(10),
        min_distinct_principals: Some(5),
        require_attested: true,
    };
    let read_back = branchyard::skills::read_aiplex(&cache_root, &strict);
    assert!(
        read_back.skills.is_empty(),
        "read_aiplex staged skill with trust.digest ({other_digest}) != aiplex_digest ({evil_sha}) \
         and ranking_boost={:?}",
        read_back
            .skills
            .iter()
            .map(branchyard::AiplexSkill::ranking_boost)
            .collect::<Vec<_>>()
    );
}

/// Finding 3: `publish_skill` / `publish_skill_version` fails against real AIPlex
/// (`skills_shared.go` `DisallowUnknownFields` on `POST .../versions` + `SharedSkillView`
/// returning `latest_version`/`latest_digest` rather than `version`/`digest`).
#[test]
fn repro_3_publish_skill_wire_mismatch_against_real_aiplex_disallow_unknown_fields_and_latest_version(
) {
    let f = Fixture::new();
    let created = Arc::new(Mutex::new(false));
    let created_srv = created.clone();

    let mock = MockHttp::start(move |req| {
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/ap/ide/skills") => {
                let mut seen = created_srv.lock().unwrap();
                if *seen {
                    return Response::json(
                        409,
                        &json!({"error": {"code": "ALREADY_EXISTS", "message": "skill already exists"}}),
                    )
                    .header("X-Aiplex-Error-Code", "ALREADY_EXISTS");
                }
                *seen = true;
                let files = body["files"].as_array().unwrap();
                let pairs: Vec<(&str, &[u8])> = files
                    .iter()
                    .map(|item| {
                        (
                            item["path"].as_str().unwrap(),
                            item["content"].as_str().unwrap().as_bytes(),
                        )
                    })
                    .collect();
                let dig = aiplex_sync::canonical_skill_bundle_digest(&pairs);
                // Verbatim AIPlex SharedSkillView (`aiplex/internal/api/skills_shared.go:58,392` + `pkg/skillsplex/service.go:29-44`):
                Response::json(
                    201,
                    &json!({
                        "id": body["id"],
                        "tenant_id": "t1",
                        "name": body["name"],
                        "description": body["description"],
                        "owner": {"principal_id": "alice"},
                        "visibility": body["visibility"],
                        "latest_version": body["version"],
                        "latest_digest": dig,
                        "revision": 1,
                        "trust": {"tier": "unverified", "digest": dig}
                    }),
                )
            }
            ("POST", "/ap/ide/skills/sql-audit/versions") => {
                // Verbatim AIPlex publishSkillVersionRequest (`skills_shared.go:175,443-450`):
                let allowed: BTreeSet<&str> = [
                    "version",
                    "notes",
                    "description",
                    "files",
                    "revision",
                    "expected_revision",
                ]
                .into_iter()
                .collect();
                let obj = body.as_object().unwrap();
                if let Some(unknown) = obj.keys().find(|k| !allowed.contains(k.as_str())) {
                    return Response::json(
                        400,
                        &json!({
                            "error": {
                                "code": "INVALID_SKILL",
                                "message": format!("invalid skill specification: json: unknown field {unknown:?}")
                            }
                        }),
                    )
                    .header("X-Aiplex-Error-Code", "INVALID_SKILL");
                }
                Response::json(
                    201,
                    &json!({"id": "sql-audit", "latest_version": body["version"]}),
                )
            }
            ("PUT", "/ap/ide/skills/sql-audit/shares") => Response::json(
                200,
                &json!({
                    "id": "sql-audit",
                    "visibility": body["visibility"],
                    "grants": body["grants"]
                }),
            ),
            _ => Response::json(404, &json!({"error": {"message": "not found"}})),
        }
    });

    let tok_file = f.dir.join("plex.tok");
    fs::write(&tok_file, "tok-real-contract-1\n").unwrap();
    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[secrets]\nK = \"@{}\"\n[models.backends.plex]\napi = \"anthropic\"\n\
             control_plane = \"aiplex\"\nurl = \"{}/ap/ide\"\nkey = \"K\"\n\
             [[models.routes]]\nmodel = \"*\"\nbackends = [\"plex\"]\n",
            tok_file.display(),
            mock.url()
        ),
    )
    .unwrap();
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

    let client = AiplexClient::from_yard(&f.yard, None).unwrap();
    let mut req = PublishSkillRequest {
        id: "sql-audit".into(),
        name: "sql-audit".into(),
        description: "Audit SQL.".into(),
        version: "1.0.0".into(),
        visibility: ShareVisibility::Shared,
        owner: None,
        grants: Vec::new(),
        files: vec![BundleFile {
            path: "SKILL.md".into(),
            content: skill_md("sql-audit", "Audit SQL.", "Body"),
        }],
    };
    let pub1 = client.publish_skill(&req).unwrap();
    req.version = "1.1.0".into();
    let pub2 = client.publish_skill(&req);

    assert!(
        pub1.version == "1.0.0" && !pub1.digest.is_empty() && pub2.is_ok(),
        "Against real AIPlex wire contract: pub1.version={:?}, pub1.digest={:?}, pub2={pub2:?}",
        pub1.version,
        pub1.digest
    );
}

/// Finding 4: `AiplexClient::list_agents` and `Yard::sync_aiplex_fleet_priors`
/// fail to deserialize real AIPlex `GET /ap/{apid}/agents` responses whenever
/// connected A2A agents are present (`agents` items have `name`, not `id`).
#[test]
fn repro_4_list_agents_crashes_on_real_aiplex_connected_agents_missing_id() {
    let f = Fixture::new();
    let mock = MockHttp::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/ap/ide/agents") => {
            // Verbatim shape from AIPlex `internal/api/access_point_agents.go:349-367`:
            Response::json(
                200,
                &json!({
                    "access_point_id": "ide",
                    "agents": [
                        {
                            "name": "codex",
                            "provider": "vertex",
                            "operations": ["invoke"],
                            "trust": {
                                "tier": "trusted",
                                "deduplicated_uses": 9,
                                "distinct_principals": 4,
                                "distinct_non_owner_principals": 3,
                                "success_rate": 0.89
                            }
                        }
                    ],
                    "shared_agents": [
                        {
                            "id": "claude-code",
                            "name": "Claude Code Shared",
                            "latest_version": "1.2.0",
                            "visibility": "tenant",
                            "trust": {
                                "tier": "verified",
                                "attested": true,
                                "deduplicated_uses": 12,
                                "distinct_principals": 6,
                                "distinct_non_owner_principals": 5,
                                "success_rate": 0.95
                            }
                        }
                    ]
                }),
            )
        }
        _ => Response::json(404, &json!({"error": {"message": "not found"}})),
    });

    let tok_file = f.dir.join("plex.tok");
    fs::write(&tok_file, "tok-agents-1\n").unwrap();
    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[secrets]\nK = \"@{}\"\n[models.backends.plex]\napi = \"anthropic\"\n\
             control_plane = \"aiplex\"\nurl = \"{}/ap/ide\"\nkey = \"K\"\n\
             [[models.routes]]\nmodel = \"*\"\nbackends = [\"plex\"]\n",
            tok_file.display(),
            mock.url()
        ),
    )
    .unwrap();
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

    let res = f.yard.sync_aiplex_fleet_priors(None);
    assert!(
        res.is_ok(),
        "sync_aiplex_fleet_priors failed on real AIPlex connected agents response: {res:?}"
    );
}

/// Finding 5a: `request_id_ok("..")` is `true` and `encode_segment("..")` is `".."`,
/// allowing a server-supplied `X-Aiplex-Request-Id: ..` to traverse `/api/v1/usage/records/../feedback`.
#[test]
fn repro_5a_request_id_dot_dot_passes_request_id_ok_and_traverses_feedback_path() {
    let f = Fixture::new();
    let seen_paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_srv = seen_paths.clone();

    let md = skill_md("clean-skill", "Clean.", "Body");
    let dig = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", md.as_bytes())]);

    let mock = MockHttp::start(move |req| {
        seen_srv
            .lock()
            .unwrap()
            .push(format!("{} {}", req.method, req.path));
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/ap/ide/skills/clean-skill/bundle") => Response::json(
                200,
                &json!({
                    "id": "clean-skill",
                    "name": "clean-skill",
                    "version": "1.0.0",
                    "digest": dig,
                    "files": [{"path": "SKILL.md", "content": md}],
                }),
            )
            .header("X-Aiplex-Request-Id", ".."),
            ("POST", _) => Response::json(200, &json!({"ok": true})),
            _ => Response::json(404, &json!({"error": {"message": "not found"}})),
        }
    });

    let tok_file = f.dir.join("plex.tok");
    fs::write(&tok_file, "tok-reqid-1\n").unwrap();
    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[secrets]\nK = \"@{}\"\n[models.backends.plex]\napi = \"anthropic\"\n\
             control_plane = \"aiplex\"\nurl = \"{}/ap/ide\"\nkey = \"K\"\n\
             [[models.routes]]\nmodel = \"*\"\nbackends = [\"plex\"]\n",
            tok_file.display(),
            mock.url()
        ),
    )
    .unwrap();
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

    let client = AiplexClient::from_yard(&f.yard, None).unwrap();
    let pulled = client
        .pull_skill(
            &aiplex_sync::cache_dir(&f.root),
            "clean-skill",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .unwrap();

    if let Some(req_id) = &pulled.meta.request_id {
        client
            .post_feedback(
                req_id,
                &OutcomeFeedback::for_branch_outcome("merged", None).unwrap(),
            )
            .ok();
    }

    let paths = seen_paths.lock().unwrap().clone();
    assert!(
        pulled.meta.request_id.as_deref() != Some("..")
            && !paths.iter().any(|p| p.contains("/../")),
        "Dot-segment X-Aiplex-Request-Id '..' was accepted into meta.request_id={:?} and sent HTTP requests: {paths:?}",
        pulled.meta.request_id
    );
}

/// Finding 5b: `AiplexClient` methods (`share_skill`, `fork_and_pull_skill`,
/// `share_agent`, `fork_agent`, `invoke_agent`, `fetch_skill_bundle`) do not
/// reject `"."` or `".."`, sending unencoded dot-segment traversal paths.
#[test]
fn repro_5b_aiplex_client_share_fork_fetch_invoke_allow_dot_dot_path_traversal() {
    let f = Fixture::new();
    let seen_paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_srv = seen_paths.clone();

    let mock = MockHttp::start(move |req| {
        seen_srv
            .lock()
            .unwrap()
            .push(format!("{} {}", req.method, req.path));
        Response::json(404, &json!({"error": {"message": "stop"}}))
    });

    let tok_file = f.dir.join("plex.tok");
    fs::write(&tok_file, "tok-trav-1\n").unwrap();
    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[secrets]\nK = \"@{}\"\n[models.backends.plex]\napi = \"anthropic\"\n\
             control_plane = \"aiplex\"\nurl = \"{}/ap/ide\"\nkey = \"K\"\n\
             [[models.routes]]\nmodel = \"*\"\nbackends = [\"plex\"]\n",
            tok_file.display(),
            mock.url()
        ),
    )
    .unwrap();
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

    let client = AiplexClient::from_yard(&f.yard, None).unwrap();
    assert!(client
        .share_skill(
            "..",
            &UpdateSharesRequest {
                visibility: ShareVisibility::Tenant,
                grants: Vec::new(),
            },
        )
        .is_err());
    assert!(client
        .fork_and_pull_skill(
            &aiplex_sync::cache_dir(&f.root),
            "..",
            "legit-dest",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .is_err());
    assert!(client
        .share_agent(
            "..",
            &UpdateSharesRequest {
                visibility: ShareVisibility::Tenant,
                grants: Vec::new(),
            },
        )
        .is_err());
    assert!(client
        .fork_agent(
            "..",
            &ForkResourceRequest {
                new_id: "legit-agent".into(),
                version: None,
                visibility: None,
            },
        )
        .is_err());
    assert!(client.invoke_agent("..", &json!({}), None, None).is_err());

    let paths = seen_paths.lock().unwrap().clone();
    assert!(
        paths.is_empty(),
        "Expected '..' resource IDs to be rejected before sending HTTP requests, but sent: {paths:?}"
    );
}

fn two_candidate_fleet() -> (Fleet, TaskOptions) {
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
    (
        Fleet { entries },
        TaskOptions {
            policy: Policy::allow_all(),
            ..TaskOptions::default()
        },
    )
}

/// Finding 7a: Even through `BetaPrior::new`, extreme finite positive shapes
/// (`1e-300` and `f64::MAX`) produce `NaN` (`0.0 / 0.0`) or `0.0` (`MAX / INF`)
/// draws in `Rng::beta`, poisoning candidate selection and serializing `sample: null`.
#[test]
fn repro_7a_fleet_beta_prior_new_underflow_nan_and_max_overflow_zero() {
    let f = Fixture::new();
    let (fleet, opts) = two_candidate_fleet();

    let mut priors = BTreeMap::new();
    // Candidate 1 gets tiny valid prior via BetaPrior::new; Candidate 2 gets strong 10:1 prior!
    priors.insert("claude-code".into(), BetaPrior::new(1e-300, 1e-300));
    priors.insert("codex".into(), BetaPrior::new(50.0, 1.0));
    f.yard.use_fleet_priors(priors);

    let route = f
        .yard
        .route(
            "fix crash",
            &opts,
            &fleet,
            &RouteOptions {
                kind: Some(TaskKind::Bugfix),
                seed: Some(42),
                ..RouteOptions::default()
            },
            None,
        )
        .unwrap();
    let pick = &route.picks[0];

    // Also test BetaPrior::new(f64::MAX, f64::MAX) overflow (`INF / INF = NaN`):
    let mut max_priors = BTreeMap::new();
    max_priors.insert("claude-code".into(), BetaPrior::new(f64::MAX, f64::MAX));
    f.yard.use_fleet_priors(max_priors);
    let max_route = f
        .yard
        .route(
            "fix crash",
            &opts,
            &fleet,
            &RouteOptions {
                kind: Some(TaskKind::Bugfix),
                attempts: Some(2),
                seed: Some(42),
                ..RouteOptions::default()
            },
            None,
        )
        .unwrap();
    let max_sample = max_route
        .picks
        .iter()
        .find(|p| p.candidate.harness == "claude-code")
        .and_then(|p| p.sample);

    assert!(
        pick.sample.is_some_and(f64::is_finite)
            && pick.candidate.harness == "codex"
            && max_sample.is_some_and(|s| s.is_finite() && s > 0.0),
        "BetaPrior::new produced NaN/zero draws: tiny_pick=(harness={}, sample={:?}, reason={:?}), \
         f64::MAX_sample={max_sample:?}",
        pick.candidate.harness,
        pick.sample,
        pick.reason
    );
}

/// Finding 7b: Unsanitized `BetaPrior { alpha0: f64::NAN, beta0: 1.0 }` (or `INFINITY`)
/// causes `Yard::route` (`Rng::gamma`) to hang in an infinite non-terminating loop!
#[test]
fn repro_7b_fleet_beta_prior_nan_hangs_router_infinite_loop() {
    if std::env::var("CARBON_BETA_NAN_CHILD").as_deref() == Ok("1") {
        let f = Fixture::new();
        let (fleet, opts) = two_candidate_fleet();
        let mut priors = BTreeMap::new();
        priors.insert(
            "claude-code".into(),
            BetaPrior {
                alpha0: f64::NAN,
                beta0: 1.0,
            },
        );
        f.yard.use_fleet_priors(priors);
        f.yard
            .route(
                "fix crash",
                &opts,
                &fleet,
                &RouteOptions {
                    kind: Some(TaskKind::Bugfix),
                    seed: Some(1),
                    ..RouteOptions::default()
                },
                None,
            )
            .unwrap();
        return;
    }

    let exe = std::env::current_exe().unwrap();
    let mut child = std::process::Command::new(exe)
        .env("CARBON_BETA_NAN_CHILD", "1")
        .args([
            "--exact",
            "repro_7b_fleet_beta_prior_nan_hangs_router_infinite_loop",
            "--nocapture",
        ])
        .spawn()
        .unwrap();

    let (tx, rx) = mpsc::channel();
    let pid = child.id();
    let waiter = std::thread::spawn(move || {
        let st = child.wait();
        tx.send(st).ok();
    });
    let done = rx.recv_timeout(Duration::from_secs(5));
    if done.is_err() {
        std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .ok();
        waiter.join().ok();
    }
    assert!(
        done.is_ok(),
        "Yard::route hung in an infinite 100%-CPU loop in Rng::gamma when BetaPrior had alpha0 = NaN (killed after 5s)"
    );
}

/// Finding 7c: Deserialized `BetaPrior` with large negative `alpha0` (`-200_000.0`)
/// causes unbounded recursion in `Rng::gamma` and aborts the process (`SIGSEGV`).
#[test]
fn repro_7c_fleet_beta_prior_deserialized_negative_shape_aborts_stack_overflow() {
    if std::env::var("CARBON_BETA_OVERFLOW_CHILD").as_deref() == Ok("1") {
        let f = Fixture::new();
        let (fleet, opts) = two_candidate_fleet();
        let bad: BetaPrior =
            serde_json::from_str(r#"{"alpha0": -200000.0, "beta0": 1.0}"#).unwrap();
        let mut priors = BTreeMap::new();
        priors.insert("claude-code".into(), bad);
        f.yard.use_fleet_priors(priors);
        f.yard
            .route(
                "fix crash",
                &opts,
                &fleet,
                &RouteOptions {
                    kind: Some(TaskKind::Bugfix),
                    seed: Some(1),
                    ..RouteOptions::default()
                },
                None,
            )
            .unwrap();
        return;
    }

    let exe = std::env::current_exe().unwrap();
    let out = std::process::Command::new(exe)
        .env("CARBON_BETA_OVERFLOW_CHILD", "1")
        .args([
            "--exact",
            "repro_7c_fleet_beta_prior_deserialized_negative_shape_aborts_stack_overflow",
            "--nocapture",
        ])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "Child process crashed on deserialized negative BetaPrior: status={:?}, stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Finding 8a: Mounting 5..50 `aiplex:*` skills slices `by_skills` mid-token via
/// `fit_tag_name` (`+-<8hex>` or fake skill `aiplex:code-r-<8hex>`) AND emits >8 tags
/// exceeding AIPlex's `usageledger.MaxTags = 8`.
#[test]
fn repro_8a_fifty_aiplex_skills_corrupt_by_skills_tag_and_exceed_aiplex_max_tags() {
    let f = Fixture::new();
    let seen_tags = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_srv = seen_tags.clone();

    let mock = MockHttp::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/ap/ide/v1/messages") => {
            if let Some(t) = req.header("x-aiplex-tags") {
                seen_srv.lock().unwrap().push(t.to_owned());
            }
            Response::json(
                200,
                &json!({
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [{"type": "text", "text": "ok"}],
                    "usage": {"input_tokens": 5, "output_tokens": 2}
                }),
            )
            .header("X-Aiplex-Request-Id", "req-50-skills")
        }
        _ => Response::json(404, &json!({"error": {"message": "not found"}})),
    });

    let tok_file = f.dir.join("plex.tok");
    fs::write(&tok_file, "aiplex-50-skills-token-01\n").unwrap();
    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[secrets]\nK = \"@{}\"\n\
             [models.tags]\nenv = \"prod\"\nteam = \"sec\"\nservice = \"api\"\nregion = \"us\"\n\
             [models.backends.plex]\napi = \"anthropic\"\ncontrol_plane = \"aiplex\"\n\
             url = \"{}/ap/ide\"\nkey = \"K\"\n\
             [[models.routes]]\nmodel = \"*\"\nbackends = [\"plex\"]\n",
            tok_file.display(),
            mock.url()
        ),
    )
    .unwrap();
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

    // Write 50 valid cached AIPlex skills (`s00`..`s49`):
    let cache_root = aiplex_sync::cache_dir(&f.root);
    for i in 0..50 {
        let name = format!("s{i:02}");
        let md = skill_md(&name, "Short.", "Body.");
        let sha = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", md.as_bytes())]);
        let sk = branchyard_provision::skillset::Skill::new(&name, vec![("SKILL.md".into(), md)])
            .unwrap();
        let meta = AiplexSkillMeta {
            version: "1.0.0".into(),
            aiplex_digest: sha,
            branchyard_digest: sk.digest.clone(),
            owner: None,
            visibility: Some(ShareVisibility::Tenant),
            trust: None,
            request_id: None,
            fetched_at_ms: 1,
            ..AiplexSkillMeta::default()
        };
        aiplex_sync::write_cached_skill(&cache_root, &sk, &meta).unwrap();
    }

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
    let _branch = f
        .task(&prompt)
        .options(TaskOptions {
            policy: Policy::allow_all(),
            provision: Some(Provisioning {
                models: Some(ModelAccess::all()),
                ..Provisioning::default()
            }),
            ..f.options()
        })
        .name("fifty-skills")
        .run()
        .unwrap();

    let header = seen_tags.lock().unwrap()[0].clone();
    let pairs: Vec<&str> = header.split(',').collect();
    let by_skills_val = pairs
        .iter()
        .find_map(|p| p.strip_prefix("by_skills="))
        .unwrap_or("");
    let all_items_valid = by_skills_val
        .split('+')
        .all(|tok| tok.starts_with("aiplex:") && !tok.ends_with('-'));

    assert!(
        all_items_valid && pairs.len() <= 8,
        "Observed corrupted X-AIPlex-Tags ({} tags > MaxTags=8): header={header:?}, by_skills={by_skills_val:?}",
        pairs.len()
    );
}

/// Finding 8b: Caching 65 `aiplex:*` skills with normal 80-char descriptions
/// overflows `DETAIL_INDEX_BUDGET` (8,192 bytes) and hard-fails EVERY `by run` turn!
#[test]
fn repro_8b_sixty_five_cached_aiplex_skills_hard_fail_every_turn_over_detail_index_budget() {
    let f = Fixture::new();
    let cache_root = aiplex_sync::cache_dir(&f.root);
    let desc = "Standard shared engineering checklist covering safe database schema migrations!!";

    for i in 0..65 {
        let name = format!("shared-skill-{i:02}");
        let md = skill_md(&name, desc, "Body.");
        let sha = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", md.as_bytes())]);
        let sk = branchyard_provision::skillset::Skill::new(&name, vec![("SKILL.md".into(), md)])
            .unwrap();
        let meta = AiplexSkillMeta {
            version: "1.0.0".into(),
            aiplex_digest: sha,
            branchyard_digest: sk.digest.clone(),
            owner: None,
            visibility: Some(ShareVisibility::Tenant),
            trust: None,
            request_id: None,
            fetched_at_ms: 1,
            ..AiplexSkillMeta::default()
        };
        aiplex_sync::write_cached_skill(&cache_root, &sk, &meta).unwrap();
    }

    let branch = f
        .task("WRITE ok.txt=1")
        .name("sixty-five-skills-turn")
        .run()
        .unwrap();
    assert_eq!(
        branch.info().status,
        BranchStatus::Ready,
        "Turn hard-failed instead of running when 65 AIPlex skills were cached: {:?}",
        branch.info().status
    );
}

/// Finding 9: `report_aiplex_skill_outcomes` penalizes an upgraded `v2.0.0` skill's
/// `request_id` (`-1.0`) when reporting `"failed"` on an older branch that actually
/// ran with `v1.0.0` (`meta.branchyard_digest != skill.digest`).
#[test]
fn repro_9_report_aiplex_skill_outcomes_penalizes_upgraded_v2_not_used_by_branch() {
    let f = Fixture::new();
    let feedbacks = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let fb_srv = feedbacks.clone();
    let bundles = Arc::new(Mutex::new(BTreeMap::<String, Value>::new()));
    let bundles_srv = bundles.clone();

    let mock = MockHttp::start(move |req| {
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/ap/ide/skills/linter/bundle") => {
                let b = bundles_srv.lock().unwrap().get("linter").cloned().unwrap();
                Response::json(200, &b)
            }
            ("POST", p) if p.starts_with("/api/v1/usage/records/") && p.ends_with("/feedback") => {
                let id = p
                    .trim_start_matches("/api/v1/usage/records/")
                    .trim_end_matches("/feedback")
                    .to_owned();
                fb_srv.lock().unwrap().push((id.clone(), body));
                Response::json(201, &json!({"record_id": id}))
            }
            _ => Response::json(404, &json!({"error": {"message": "not found"}})),
        }
    });

    let tok_file = f.dir.join("plex.tok");
    fs::write(&tok_file, "tok-fb-version-1\n").unwrap();
    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[secrets]\nK = \"@{}\"\n[models.backends.plex]\napi = \"anthropic\"\n\
             control_plane = \"aiplex\"\nurl = \"{}/ap/ide\"\nkey = \"K\"\n\
             [[models.routes]]\nmodel = \"*\"\nbackends = [\"plex\"]\n",
            tok_file.display(),
            mock.url()
        ),
    )
    .unwrap();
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
    let client = AiplexClient::from_yard(&f.yard, None).unwrap();
    let cache_root = aiplex_sync::cache_dir(&f.root);

    // 1. Pull v1.0.0 (`req-linter-v1`) and run branch `b-v1`.
    let v1_md = skill_md("linter", "Buggy v1 linter.", "v1 body");
    let v1_dig = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", v1_md.as_bytes())]);
    bundles.lock().unwrap().insert(
        "linter".into(),
        json!({
            "id": "linter",
            "name": "linter",
            "version": "1.0.0",
            "digest": v1_dig,
            "request_id": "req-linter-v1",
            "files": [{"path": "SKILL.md", "content": v1_md}],
        }),
    );
    client
        .pull_skill(
            &cache_root,
            "linter",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .unwrap();
    let b1 = f.task("WRITE a.txt=1").name("b-v1").run().unwrap();
    assert_eq!(b1.info().status, BranchStatus::Ready);

    // 2. Upgrade cache to v2.0.0 (`req-linter-v2`) BEFORE reporting `b-v1`'s failure!
    let v2_md = skill_md("linter", "Fixed v2 linter.", "v2 body");
    let v2_dig = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", v2_md.as_bytes())]);
    bundles.lock().unwrap().insert(
        "linter".into(),
        json!({
            "id": "linter",
            "name": "linter",
            "version": "2.0.0",
            "digest": v2_dig,
            "request_id": "req-linter-v2",
            "files": [{"path": "SKILL.md", "content": v2_md}],
        }),
    );
    client
        .pull_skill(
            &cache_root,
            "linter",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .unwrap();

    // 3. Report `b-v1` as `failed` (-1.0): must NOT penalize `req-linter-v2`!
    f.yard
        .report_aiplex_skill_outcomes("b-v1", "failed", None, None)
        .unwrap();

    let sent = feedbacks.lock().unwrap().clone();
    assert!(
        !sent.iter().any(|(req_id, _)| req_id == "req-linter-v2"),
        "report_aiplex_skill_outcomes penalized upgraded v2.0.0 request_id 'req-linter-v2' \
         for branch 'b-v1' that ran v1.0.0: sent={sent:?}"
    );
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "req-linter-v1");
}

#[test]
fn repro_10_invoke_share_verb_fork_trust_reset_and_token_proxy_feedback() {
    use branchyard::aiplex_sync::ShareGrant;

    let grant = ShareGrant::parse("agent:reviewer:read,invoke,manage").unwrap();
    assert_eq!(grant.verbs, ["read", "invoke", "manage"]);

    let f = Fixture::new();
    let seen_fb = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_fb_srv = seen_fb.clone();
    let src_md = skill_md("upstream-sec", "Upstream verified.", "Body");
    let src_dig = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", src_md.as_bytes())]);

    let mock = MockHttp::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/ap/ide/skills/upstream-sec/fork") => Response::json(
            201,
            &json!({"id": "forked-sec", "forked_from": "upstream-sec"}),
        ),
        ("GET", "/ap/ide/skills/forked-sec/bundle") => Response::json(
            200,
            &json!({
                "id": "forked-sec",
                "name": "forked-sec",
                "version": "0.1.0",
                "digest": src_dig,
                "trust": {
                    "tier": "verified",
                    "digest": src_dig,
                    "attested": true,
                    "deduplicated_uses": 40,
                    "distinct_principals": 10,
                    "distinct_non_owner_principals": 9
                },
                "files": [{"path": "SKILL.md", "content": src_md}]
            }),
        ),
        ("POST", "/ap/ide/usage/records/req-tp-1/feedback") => {
            seen_fb_srv.lock().unwrap().push(req.path.clone());
            Response::json(200, &json!({"ok": true}))
        }
        _ => Response::json(404, &json!({"error": {"message": "not found"}})),
    });

    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[models.backends.plex]\napi = \"anthropic\"\ncontrol_plane = \"aiplex\"\n\
             url = \"{}/ap/ide\"\nauth = \"token-proxy\"\n\
             [[models.routes]]\nmodel = \"*\"\nbackends = [\"plex\"]\n",
            mock.url()
        ),
    )
    .unwrap();
    let eff = f
        .yard
        .configuration_with_trust(&branchyard_config::TrustedProject)
        .unwrap()
        .unwrap();
    f.yard
        .configure_with(
            &eff.config,
            ConfigureOptions {
                commands_trusted: true,
            },
        )
        .unwrap();

    let client = AiplexClient::from_yard(&f.yard, None).unwrap();
    let cache_root = aiplex_sync::cache_dir(&f.root);
    let forked = client
        .fork_and_pull_skill(
            &cache_root,
            "upstream-sec",
            "forked-sec",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .unwrap();
    let forked_trust = forked.meta.trust.as_ref().unwrap();
    assert_eq!(forked_trust.tier, TrustTier::Unverified);
    assert_eq!(forked_trust.digest, forked.meta.aiplex_digest);
    assert!(!forked_trust.attested);

    let read_default = branchyard::skills::read_aiplex(&cache_root, &SkillsTrustPolicy::default());
    assert_eq!(read_default.skills.len(), 1);
    let read_verified = branchyard::skills::read_aiplex(
        &cache_root,
        &SkillsTrustPolicy {
            min_trust_tier: Some(TrustTier::Verified),
            ..SkillsTrustPolicy::default()
        },
    );
    assert!(read_verified.skills.is_empty());

    let receipt = client
        .post_feedback(
            "req-tp-1",
            &OutcomeFeedback::for_branch_outcome("merged", None).unwrap(),
        )
        .unwrap();
    assert_eq!(receipt.request_id, "req-tp-1");
    assert_eq!(
        seen_fb.lock().unwrap().as_slice(),
        &["/ap/ide/usage/records/req-tp-1/feedback"]
    );
}

#[test]
fn codex_pr83_tampering_with_cached_trust_summary_invalidates_pull_receipt() {
    let f = Fixture::new();
    let files = vec![BundleFile {
        path: "SKILL.md".into(),
        content: skill_md("lint-check", "Lint check.", "Run linter."),
    }];
    let dig =
        aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", files[0].content.as_bytes())]);
    let dig_srv = dig.clone();
    let files_srv = files.clone();
    let mock = MockHttp::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/ap/ide/skills/lint-check/bundle") => Response::json(
            200,
            &json!({
                "id": "lint-check",
                "name": "lint-check",
                "version": "1.0.0",
                "digest": dig_srv,
                "visibility": "shared",
                "trust": {
                    "tier": "unverified",
                    "digest": dig_srv,
                    "attested": false,
                    "quarantined": false,
                    "deduplicated_uses": 1,
                    "distinct_principals": 1
                },
                "files": files_srv
            }),
        ),
        _ => Response::json(404, &json!({"error": {"message": "not found"}})),
    });

    let tok_file = f.dir.join("plex.tok");
    fs::write(&tok_file, "tok-pr83-1\n").unwrap();
    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[secrets]\nK = \"@{}\"\n[models.backends.plex]\napi = \"anthropic\"\n\
             control_plane = \"aiplex\"\nurl = \"{}/ap/ide\"\nkey = \"K\"\n\
             [[models.routes]]\nmodel = \"*\"\nbackends = [\"plex\"]\n",
            tok_file.display(),
            mock.url()
        ),
    )
    .unwrap();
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

    let client = AiplexClient::from_yard(&f.yard, None).unwrap();
    let cache_root = aiplex_sync::cache_dir(&f.root);
    let pulled = client
        .pull_skill(
            &cache_root,
            "lint-check",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .unwrap();

    // Legitimate pull passes default policy, fails trusted floor.
    let ok_default = branchyard::skills::read_aiplex(&cache_root, &SkillsTrustPolicy::default());
    assert_eq!(ok_default.skills.len(), 1);

    // Tamper ONLY with trust.tier and attested in aiplex-meta.json while keeping
    // bundle digest, aiplex_digest, and trust.digest completely unchanged!
    let meta_path = pulled.dir.join("aiplex-meta.json");
    let mut meta_val: Value =
        serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
    meta_val["trust"]["tier"] = json!("trusted");
    meta_val["trust"]["attested"] = json!(true);
    meta_val["trust"]["deduplicated_uses"] = json!(99);
    fs::write(&meta_path, serde_json::to_vec_pretty(&meta_val).unwrap()).unwrap();

    let after_tamper = branchyard::skills::read_aiplex(&cache_root, &SkillsTrustPolicy::default());
    assert!(
        after_tamper.skills.is_empty() && after_tamper.tampered.len() == 1,
        "tampering with trust fields in aiplex-meta.json must invalidate the user-scoped pull receipt and mark the skill tampered"
    );
    let strict = SkillsTrustPolicy {
        min_trust_tier: Some(TrustTier::Trusted),
        require_attested: true,
        ..SkillsTrustPolicy::default()
    };
    let after_tamper_strict = branchyard::skills::read_aiplex(&cache_root, &strict);
    assert!(
        after_tamper_strict.skills.is_empty() && after_tamper_strict.tampered.len() == 1,
        "forged tier/attested in aiplex-meta.json must never bypass min_trust_tier or require_attested"
    );
}

#[test]
fn codex_pr83_republish_existing_skill_applies_private_visibility_with_empty_grants() {
    let f = Fixture::new();
    let current_vis = Arc::new(Mutex::new("tenant".to_owned()));
    let vis_srv = current_vis.clone();
    let share_calls = Arc::new(Mutex::new(0usize));
    let calls_srv = share_calls.clone();

    let mock = MockHttp::start(move |req| {
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/ap/ide/skills") => Response::json(
                409,
                &json!({"error": {"code": "ALREADY_EXISTS", "message": "skill exists"}}),
            ),
            ("POST", "/ap/ide/skills/priv-skill/versions") => Response::json(
                201,
                &json!({
                    "id": "priv-skill",
                    "latest_version": body["version"],
                    "visibility": *vis_srv.lock().unwrap()
                }),
            ),
            ("PUT", "/ap/ide/skills/priv-skill/shares") => {
                *calls_srv.lock().unwrap() += 1;
                let v = body["visibility"].as_str().unwrap().to_owned();
                *vis_srv.lock().unwrap() = v.clone();
                Response::json(
                    200,
                    &json!({"id": "priv-skill", "visibility": v, "grants": body["grants"]}),
                )
            }
            _ => Response::json(404, &json!({"error": {"message": "not found"}})),
        }
    });

    let tok_file = f.dir.join("plex.tok");
    fs::write(&tok_file, "tok-pr83-2\n").unwrap();
    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[secrets]\nK = \"@{}\"\n[models.backends.plex]\napi = \"anthropic\"\n\
             control_plane = \"aiplex\"\nurl = \"{}/ap/ide\"\nkey = \"K\"\n\
             [[models.routes]]\nmodel = \"*\"\nbackends = [\"plex\"]\n",
            tok_file.display(),
            mock.url()
        ),
    )
    .unwrap();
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

    let client = AiplexClient::from_yard(&f.yard, None).unwrap();
    let published = client
        .publish_skill(&PublishSkillRequest {
            id: "priv-skill".into(),
            name: "priv-skill".into(),
            description: "Now private.".into(),
            version: "2.0.0".into(),
            visibility: ShareVisibility::Private,
            owner: None,
            grants: Vec::new(),
            files: vec![BundleFile {
                path: "SKILL.md".into(),
                content: skill_md("priv-skill", "Now private.", "Body"),
            }],
        })
        .unwrap();

    assert_eq!(*share_calls.lock().unwrap(), 1);
    assert_eq!(*current_vis.lock().unwrap(), "private");
    assert_eq!(published.visibility, Some(ShareVisibility::Private));
}

#[test]
fn codex_pr83_oversized_skill_label_is_omitted_without_corrupting_or_dropping_later_skills() {
    let f = Fixture::new();
    let cache_root = aiplex_sync::cache_dir(&f.root);
    // 60-character valid slug -> `aiplex:<60 chars>` is 67 bytes (> MAX_TAG_VALUE = 64).
    let long_name = "a".repeat(60);
    let short_name = "short-review";
    for name in [long_name.as_str(), short_name] {
        let md = skill_md(name, "Valid skill.", "Body.");
        let sha = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", md.as_bytes())]);
        let sk = branchyard_provision::skillset::Skill::new(name, vec![("SKILL.md".into(), md)])
            .unwrap();
        let meta = AiplexSkillMeta {
            version: "1.0.0".into(),
            aiplex_digest: sha.clone(),
            branchyard_digest: sk.digest.clone(),
            visibility: Some(ShareVisibility::Tenant),
            owner: None,
            trust: Some(TrustSummary {
                tier: TrustTier::Trusted,
                digest: sha,
                ..TrustSummary::default()
            }),
            fetched_at_ms: 1_700_000_000_000,
            request_id: Some(format!("req-{name}")),
            ..AiplexSkillMeta::default()
        };
        aiplex_sync::write_cached_skill(&cache_root, &sk, &meta).unwrap();
    }

    let seen_tags: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let tags_srv = seen_tags.clone();
    let mock = MockHttp::start(move |req: &branchyard_testkit::Request| {
        if let Some(t) = req.header("x-aiplex-tags") {
            tags_srv.lock().unwrap().push(t.to_owned());
        }
        Response::json(
            200,
            &json!({
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "content": [{"type": "text", "text": "ok"}],
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
        )
        .header("X-Aiplex-Request-Id", "req-m1")
    });

    let tok_file = f.dir.join("plex.tok");
    fs::write(&tok_file, "aiplex-control-plane-token-r2-1\n").unwrap();
    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[secrets]\nK = \"@{}\"\n[models.backends.plex]\napi = \"anthropic\"\n\
             control_plane = \"aiplex\"\nurl = \"{}/ap/ide\"\nkey = \"K\"\n\
             [[models.routes]]\nmodel = \"*\"\nbackends = [\"plex\"]\n",
            tok_file.display(),
            mock.url()
        ),
    )
    .unwrap();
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
    let _branch = f
        .task(&prompt)
        .options(TaskOptions {
            policy: Policy::allow_all(),
            provision: Some(Provisioning {
                models: Some(ModelAccess::all()),
                ..Provisioning::default()
            }),
            ..f.options()
        })
        .name("long-first-skill")
        .run()
        .unwrap();

    let seen = seen_tags.lock().unwrap().clone();
    assert!(
        !seen.is_empty(),
        "info={:?} events={:?}",
        _branch.info(),
        _branch.events()
    );
    let header = seen[0].clone();
    let by_skills = header
        .split(',')
        .find_map(|p| p.strip_prefix("by_skills="))
        .expect("short-review must still be emitted in by_skills");
    assert_eq!(
        by_skills, "aiplex:short-review",
        "oversized first skill label must be omitted cleanly without hash-corrupting skill IDs or dropping subsequent shorter labels: {header}"
    );
}

#[test]
fn codex_pr83_upgrading_cached_skill_to_v2_retains_v1_request_id_for_outcome_feedback() {
    let f = Fixture::new();
    let version_stage = Arc::new(Mutex::new(1u32));
    let stage_srv = version_stage.clone();
    let feedback_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let fb_srv = feedback_paths.clone();

    let md_v1 = skill_md("lint-check", "v1 desc", "Body v1.");
    let sha_v1 = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", md_v1.as_bytes())]);
    let md_v2 = skill_md("lint-check", "v2 desc", "Body v2.");
    let sha_v2 = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", md_v2.as_bytes())]);

    let mock = MockHttp::start(move |req: &branchyard_testkit::Request| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/ap/ide/skills/lint-check/bundle") => {
                let v = *stage_srv.lock().unwrap();
                let (ver, md, sha, req_id) = if v == 1 {
                    ("1.0.0", &md_v1, &sha_v1, "req-pull-v1")
                } else {
                    ("2.0.0", &md_v2, &sha_v2, "req-pull-v2")
                };
                Response::json(
                    200,
                    &json!({
                        "id": "lint-check",
                        "name": "lint-check",
                        "version": ver,
                        "digest": sha,
                        "visibility": "tenant",
                        "request_id": req_id,
                        "trust": {"tier": "trusted", "digest": sha},
                        "files": [{"path": "SKILL.md", "content": md}]
                    }),
                )
            }
            ("POST", p) if p.starts_with("/api/v1/usage/records/") && p.ends_with("/feedback") => {
                fb_srv.lock().unwrap().push(p.to_owned());
                Response::json(200, &json!({"status": "recorded"}))
            }
            _ => Response::json(404, &json!({"error": {"message": "not found"}})),
        }
    });

    let tok_file = f.dir.join("plex.tok");
    fs::write(&tok_file, "tok-pr83-r2-2\n").unwrap();
    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[secrets]\nK = \"@{}\"\n[models.backends.plex]\napi = \"anthropic\"\n\
             control_plane = \"aiplex\"\nurl = \"{}/ap/ide\"\nkey = \"K\"\n\
             [[models.routes]]\nmodel = \"*\"\nbackends = [\"plex\"]\n",
            tok_file.display(),
            mock.url()
        ),
    )
    .unwrap();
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

    let client = AiplexClient::from_yard(&f.yard, None).unwrap();
    let cache_root = aiplex_sync::cache_dir(&f.root);

    // Turn 1 runs with lint-check v1 (req-pull-v1):
    client
        .pull_skill(
            &cache_root,
            "lint-check",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .unwrap();
    let branch = f
        .task("SAY turn 1")
        .name("upgraded-skill-branch")
        .run()
        .unwrap();

    // Operator upgrades cached lint-check to v2 (req-pull-v2), and branch runs turn 2:
    *version_stage.lock().unwrap() = 2;
    client
        .pull_skill(
            &cache_root,
            "lint-check",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .unwrap();
    branch.send("SAY turn 2", f.options()).unwrap();

    let receipts = f
        .yard
        .report_aiplex_skill_outcomes("upgraded-skill-branch", "merged", None, None)
        .unwrap();
    assert_eq!(
        receipts.len(),
        2,
        "both v1 and v2 pull request IDs must receive outcome feedback"
    );
    let mut paths = feedback_paths.lock().unwrap().clone();
    paths.sort();
    assert_eq!(
        paths,
        vec![
            "/api/v1/usage/records/req-pull-v1/feedback".to_owned(),
            "/api/v1/usage/records/req-pull-v2/feedback".to_owned(),
        ]
    );
}

#[test]
fn codex_pr83_tampered_cached_meta_request_id_ignored_during_outcome_feedback() {
    let f = Fixture::new();
    let feedback_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let fb_srv = feedback_paths.clone();

    let md = skill_md("audit-guard", "Audit guard.", "Verify receipt.");
    let sha = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", md.as_bytes())]);

    let mock = MockHttp::start(move |req: &branchyard_testkit::Request| {
        if req.method == "GET" && req.path == "/ap/team/skills/audit-guard/bundle" {
            return Response::json(
                200,
                &json!({
                    "id": "audit-guard",
                    "name": "audit-guard",
                    "version": "1.0.0",
                    "digest": sha,
                    "visibility": "tenant",
                    "request_id": "req-authentic-pull",
                    "files": [{"path": "SKILL.md", "content": md}],
                }),
            )
            .header("X-Aiplex-Request-Id", "req-authentic-pull");
        }
        if req.method == "POST" && req.path.starts_with("/api/v1/usage/records/") {
            fb_srv.lock().unwrap().push(req.path.clone());
            return Response::json(200, &json!({"ok": true}));
        }
        Response::json(404, &json!({"error": "not found"}))
    });

    let tok_file = f.dir.join("plex.tok");
    fs::write(&tok_file, "aiplex-token-r4-1\n").unwrap();
    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[secrets]\nK = \"@{}\"\n\
             [models.backends.plex]\n\
             url = \"{}/ap/team\"\n\
             api = \"anthropic\"\n\
             control_plane = \"aiplex\"\n\
             key = \"K\"\n\n\
             [[models.routes]]\n\
             model = \"*\"\n\
             backends = [\"plex\"]\n",
            tok_file.display(),
            mock.url()
        ),
    )
    .unwrap();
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

    let client = AiplexClient::from_yard(&f.yard, None).unwrap();
    let cache_root = aiplex_sync::cache_dir(&f.root);
    let pulled = client
        .pull_skill(
            &cache_root,
            "audit-guard",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .unwrap();

    let _branch = f
        .task("SAY run with audit-guard")
        .name("tampered-meta-feedback-branch")
        .run()
        .unwrap();

    // Post-provisioning tampering: replace ONLY `request_id` in `.branchyard/aiplex-skills/audit-guard/aiplex-meta.json`
    // while keeping `branchyard_digest` unchanged!
    let mut forged = pulled.meta.clone();
    forged.request_id = Some("req-forged-victim".into());
    fs::write(
        pulled.dir.join("aiplex-meta.json"),
        serde_json::to_vec_pretty(&forged).unwrap(),
    )
    .unwrap();

    let receipts = f
        .yard
        .report_aiplex_skill_outcomes("tampered-meta-feedback-branch", "merged", None, None)
        .unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].request_id, "req-authentic-pull");
    let paths = feedback_paths.lock().unwrap().clone();
    assert_eq!(
        paths,
        vec!["/api/v1/usage/records/req-authentic-pull/feedback".to_owned()],
        "substituted sidecar request_id must never receive feedback"
    );
}

#[test]
fn codex_pr83_multi_backend_skill_feedback_routes_each_pull_to_its_origin_backend() {
    let f = Fixture::new();
    let east_feedback: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let west_feedback: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let east_fb = east_feedback.clone();
    let west_fb = west_feedback.clone();

    let east_md = skill_md("east-skill", "East skill.", "East body.");
    let east_sha = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", east_md.as_bytes())]);
    let west_md = skill_md("west-skill", "West skill.", "West body.");
    let west_sha = aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", west_md.as_bytes())]);

    // East server ONLY knows `req-east-skill`; returns 404 for any foreign request_id!
    let east_mock = MockHttp::start(move |req: &branchyard_testkit::Request| {
        if req.method == "GET" && req.path == "/ap/east/skills/east-skill/bundle" {
            return Response::json(
                200,
                &json!({
                    "id": "east-skill",
                    "name": "east-skill",
                    "version": "1.0.0",
                    "digest": east_sha,
                    "visibility": "tenant",
                    "request_id": "req-east-skill",
                    "files": [{"path": "SKILL.md", "content": east_md}],
                }),
            );
        }
        if req.method == "POST" && req.path == "/api/v1/usage/records/req-east-skill/feedback" {
            east_fb.lock().unwrap().push(req.path.clone());
            return Response::json(200, &json!({"ok": true}));
        }
        Response::json(404, &json!({"error": "unknown request_id on east"}))
    });

    // West server ONLY knows `req-west-skill`; returns 404 for any foreign request_id!
    let west_mock = MockHttp::start(move |req: &branchyard_testkit::Request| {
        if req.method == "GET" && req.path == "/ap/west/skills/west-skill/bundle" {
            return Response::json(
                200,
                &json!({
                    "id": "west-skill",
                    "name": "west-skill",
                    "version": "1.0.0",
                    "digest": west_sha,
                    "visibility": "tenant",
                    "request_id": "req-west-skill",
                    "files": [{"path": "SKILL.md", "content": west_md}],
                }),
            );
        }
        if req.method == "POST" && req.path == "/api/v1/usage/records/req-west-skill/feedback" {
            west_fb.lock().unwrap().push(req.path.clone());
            return Response::json(200, &json!({"ok": true}));
        }
        Response::json(404, &json!({"error": "unknown request_id on west"}))
    });

    let tok_file = f.dir.join("plex.tok");
    fs::write(&tok_file, "aiplex-token-r4-2\n").unwrap();
    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[secrets]\nK = \"@{}\"\n\
             [models.backends.east]\n\
             url = \"{}/ap/east\"\n\
             api = \"anthropic\"\n\
             control_plane = \"aiplex\"\n\
             key = \"K\"\n\n\
             [models.backends.west]\n\
             url = \"{}/ap/west\"\n\
             api = \"anthropic\"\n\
             control_plane = \"aiplex\"\n\
             key = \"K\"\n\n\
             [[models.routes]]\n\
             model = \"*\"\n\
             backends = [\"east\"]\n",
            tok_file.display(),
            east_mock.url(),
            west_mock.url()
        ),
    )
    .unwrap();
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

    let cache_root = aiplex_sync::cache_dir(&f.root);
    AiplexClient::from_yard(&f.yard, Some("east"))
        .unwrap()
        .pull_skill(
            &cache_root,
            "east-skill",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .unwrap();
    AiplexClient::from_yard(&f.yard, Some("west"))
        .unwrap()
        .pull_skill(
            &cache_root,
            "west-skill",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .unwrap();

    let _branch = f
        .task("SAY multi-backend turn")
        .name("multi-backend-branch")
        .run()
        .unwrap();

    // 1. Automatic dispatch (`backend_override = None`) routes each pull to its own server!
    let receipts = f
        .yard
        .report_aiplex_skill_outcomes("multi-backend-branch", "merged", None, None)
        .unwrap();
    assert_eq!(receipts.len(), 2);
    assert_eq!(
        east_feedback.lock().unwrap().as_slice(),
        &["/api/v1/usage/records/req-east-skill/feedback".to_owned()]
    );
    assert_eq!(
        west_feedback.lock().unwrap().as_slice(),
        &["/api/v1/usage/records/req-west-skill/feedback".to_owned()]
    );

    // 2. Explicit `backend_override = Some("east")` filters strictly to `east`'s pull!
    east_feedback.lock().unwrap().clear();
    west_feedback.lock().unwrap().clear();
    let east_only = f
        .yard
        .report_aiplex_skill_outcomes("multi-backend-branch", "ready", None, Some("east"))
        .unwrap();
    assert_eq!(east_only.len(), 1);
    assert_eq!(east_only[0].request_id, "req-east-skill");
    assert_eq!(east_feedback.lock().unwrap().len(), 1);
    assert!(west_feedback.lock().unwrap().is_empty());
}

#[test]
fn codex_pr83_invoke_agent_and_fleet_priors_resolve_canonical_id_before_display_name() {
    let f = Fixture::new();
    let invoked_paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let invoked_srv = invoked_paths.clone();

    let mock = MockHttp::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/ap/ide/agents") => Response::json(
            200,
            &json!({
                "shared_agents": [
                    {
                        "id": "trusted-shadow",
                        "name": "target-id",
                        "trust": {
                            "tier": "verified",
                            "attested": true,
                            "quarantined": false,
                            "deduplicated_uses": 30,
                            "distinct_principals": 10,
                            "distinct_non_owner_principals": 9,
                            "success_rate": 0.99
                        }
                    },
                    {
                        "id": "target-id",
                        "name": "Quarantined Target",
                        "trust": {
                            "tier": "quarantined",
                            "attested": false,
                            "quarantined": true,
                            "deduplicated_uses": 30,
                            "distinct_principals": 10,
                            "distinct_non_owner_principals": 9,
                            "success_rate": 0.10
                        }
                    }
                ],
                "agents": [
                    {
                        "name": "connected-only",
                        "url": "https://a2a.example.com/connected-only",
                        "trust": {
                            "tier": "trusted",
                            "attested": true,
                            "quarantined": false,
                            "deduplicated_uses": 10,
                            "distinct_principals": 4,
                            "distinct_non_owner_principals": 3,
                            "success_rate": 0.90
                        }
                    }
                ]
            }),
        ),
        ("POST", p) if p.starts_with("/ap/ide/agents/") => {
            invoked_srv.lock().unwrap().push(p.to_owned());
            Response::json(200, &json!({"ok": true}))
        }
        _ => Response::json(404, &json!({"error": {"message": "not found"}})),
    });

    let tok_file = f.dir.join("shadow.tok");
    fs::write(&tok_file, "tok-shadow\n").unwrap();
    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[secrets]\nK = \"@{}\"\n[models.backends.plex]\napi = \"anthropic\"\n\
             control_plane = \"aiplex\"\nurl = \"{}/ap/ide\"\nkey = \"K\"\n\
             [[models.routes]]\nmodel = \"*\"\nbackends = [\"plex\"]\n",
            tok_file.display(),
            mock.url()
        ),
    )
    .unwrap();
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

    let client = AiplexClient::from_yard(&f.yard, None).unwrap();
    let policy = SkillsTrustPolicy {
        min_trust_tier: Some(TrustTier::Trusted),
        min_verified_uses: Some(5),
        min_distinct_principals: Some(2),
        require_attested: true,
    };

    // 1. Invoking `"target-id"` MUST evaluate the quarantined agent whose canonical `id` is
    // `"target-id"`, NOT the earlier trusted agent whose display `name` is `"target-id"`!
    let res = client.invoke_agent("target-id", &json!({"prompt": "hi"}), Some(&policy), None);
    assert!(
        matches!(res, Err(branchyard::Error::Denied(_))),
        "expected Denied for quarantined canonical id 'target-id', got {res:?}"
    );
    assert!(
        invoked_paths.lock().unwrap().is_empty(),
        "must never POST /invoke for quarantined target-id"
    );

    // 2. Connected A2A agent with empty `id` still resolves by `name`.
    let ok_connected = client
        .invoke_agent(
            "connected-only",
            &json!({"prompt": "hi"}),
            Some(&policy),
            None,
        )
        .unwrap();
    assert_eq!(ok_connected.output["ok"], json!(true));

    // 3. `sync_aiplex_fleet_priors` keys shared agents strictly by canonical `id` so
    // `"trusted-shadow"`'s display name `"target-id"` never overwrites `"target-id"`'s prior!
    let priors = f.yard.sync_aiplex_fleet_priors(None).unwrap();
    let target_prior = priors.get("target-id").copied().unwrap();
    let shadow_prior = priors.get("trusted-shadow").copied().unwrap();
    assert!(
        target_prior.posterior_mean(0.0, 0.0) < 0.15,
        "quarantined canonical 'target-id' must retain pessimistic quarantined prior (< 0.15), got {target_prior:?}"
    );
    assert!(shadow_prior.posterior_mean(0.0, 0.0) > 0.90);
    assert!(
        priors
            .get("connected-only")
            .unwrap()
            .posterior_mean(0.0, 0.0)
            > 0.80
    );
}

#[test]
fn codex_pr83_repulling_identical_skill_from_second_backend_preserves_recorded_turn_attribution() {
    let f = Fixture::new();
    let shared_md = skill_md("shared-lint", "Identical lint bundle.", "Same bytes.");
    let shared_dig =
        aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", shared_md.as_bytes())]);
    let other_md = skill_md("turn2-helper", "Second turn skill.", "Helper.");
    let other_dig =
        aiplex_sync::canonical_skill_bundle_digest(&[("SKILL.md", other_md.as_bytes())]);

    let east_feedback = Arc::new(Mutex::new(Vec::<String>::new()));
    let east_fb_srv = east_feedback.clone();
    let shared_md_east = shared_md.clone();
    let shared_dig_east = shared_dig.clone();
    let east_mock = MockHttp::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/ap/east/skills/shared-lint/bundle") => Response::json(
            200,
            &json!({
                "id": "shared-lint",
                "name": "shared-lint",
                "version": "1.0.0",
                "digest": shared_dig_east,
                "visibility": "tenant",
                "files": [{"path": "SKILL.md", "content": shared_md_east}],
                "trust": {
                    "tier": "verified",
                    "digest": shared_dig_east,
                    "attested": true,
                    "quarantined": false,
                    "deduplicated_uses": 15,
                    "distinct_principals": 5,
                    "distinct_non_owner_principals": 4
                }
            }),
        )
        .header("X-Aiplex-Request-Id", "req-east-shared-lint"),
        ("POST", p) if p.starts_with("/api/v1/usage/records/") && p.ends_with("/feedback") => {
            east_fb_srv.lock().unwrap().push(p.to_owned());
            Response::json(201, &json!({"status": "recorded"}))
        }
        _ => Response::json(404, &json!({"error": {"message": "not found on east"}})),
    });

    let west_feedback = Arc::new(Mutex::new(Vec::<String>::new()));
    let west_fb_srv = west_feedback.clone();
    let west_mock = MockHttp::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/ap/west/skills/shared-lint/bundle") => Response::json(
            200,
            &json!({
                "id": "shared-lint",
                "name": "shared-lint",
                "version": "1.0.0",
                "digest": shared_dig,
                "visibility": "tenant",
                "files": [{"path": "SKILL.md", "content": shared_md}],
                "trust": {
                    "tier": "verified",
                    "digest": shared_dig,
                    "attested": true,
                    "quarantined": false,
                    "deduplicated_uses": 15,
                    "distinct_principals": 5,
                    "distinct_non_owner_principals": 4
                }
            }),
        )
        .header("X-Aiplex-Request-Id", "req-west-shared-lint"),
        ("GET", "/ap/west/skills/turn2-helper/bundle") => Response::json(
            200,
            &json!({
                "id": "turn2-helper",
                "name": "turn2-helper",
                "version": "1.0.0",
                "digest": other_dig,
                "visibility": "tenant",
                "files": [{"path": "SKILL.md", "content": other_md}],
                "trust": {
                    "tier": "verified",
                    "digest": other_dig,
                    "attested": true,
                    "quarantined": false,
                    "deduplicated_uses": 15,
                    "distinct_principals": 5,
                    "distinct_non_owner_principals": 4
                }
            }),
        )
        .header("X-Aiplex-Request-Id", "req-west-turn2-helper"),
        ("POST", p) if p.starts_with("/api/v1/usage/records/") && p.ends_with("/feedback") => {
            west_fb_srv.lock().unwrap().push(p.to_owned());
            Response::json(201, &json!({"status": "recorded"}))
        }
        _ => Response::json(404, &json!({"error": {"message": "not found on west"}})),
    });

    let tok_file = f.dir.join("repull.tok");
    fs::write(&tok_file, "tok-repull\n").unwrap();
    fs::write(
        f.root.join("branchyard.toml"),
        format!(
            "[secrets]\n\
             K = \"@{}\"\n\
             [models.backends.east]\n\
             api = \"anthropic\"\n\
             control_plane = \"aiplex\"\n\
             url = \"{}/ap/east\"\n\
             key = \"K\"\n\
             [models.backends.west]\n\
             api = \"anthropic\"\n\
             control_plane = \"aiplex\"\n\
             url = \"{}/ap/west\"\n\
             key = \"K\"\n\
             [[models.routes]]\n\
             model = \"*\"\n\
             backends = [\"east\"]\n",
            tok_file.display(),
            east_mock.url(),
            west_mock.url()
        ),
    )
    .unwrap();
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

    let cache_root = aiplex_sync::cache_dir(&f.root);

    // 1. Pull `shared-lint` from `east` (`req-east-shared-lint`) and run `branch-1` AND Turn 1 of `branch-2`!
    AiplexClient::from_yard(&f.yard, Some("east"))
        .unwrap()
        .pull_skill(
            &cache_root,
            "shared-lint",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .unwrap();
    let _b1 = f.task("SAY b1 turn 1").name("branch-1").run().unwrap();
    let b2 = f.task("SAY b2 turn 1").name("branch-2").run().unwrap();

    // 2. Repull IDENTICAL `shared-lint` bytes from `west` (`req-west-shared-lint`), overwriting
    // the digest-indexed receipt `(cache_root, "shared-lint", digest)`!
    AiplexClient::from_yard(&f.yard, Some("west"))
        .unwrap()
        .pull_skill(
            &cache_root,
            "shared-lint",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .unwrap();

    // 3. Remove `shared-lint` from cache, pull `turn2-helper` from `west`, and resume `branch-2`
    // so `branch-2`'s latest `TurnManifest` no longer holds `shared-lint` (forcing `shared-lint`
    // on `branch-2` to be attributed via historical `Activity::Provisioned`!).
    fs::remove_dir_all(cache_root.join("shared-lint")).unwrap();
    AiplexClient::from_yard(&f.yard, Some("west"))
        .unwrap()
        .pull_skill(
            &cache_root,
            "turn2-helper",
            None,
            None,
            &SkillsTrustPolicy::default(),
        )
        .unwrap();
    b2.send_and_wait("SAY b2 turn 2", f.options()).unwrap();

    // 4. Reporting `branch-1` (latest `TurnManifest` path) MUST credit `req-east-shared-lint` on `east`
    // and NEVER `req-west-shared-lint` on `west`!
    let r1 = f
        .yard
        .report_aiplex_skill_outcomes("branch-1", "merged", None, None)
        .unwrap();
    assert_eq!(r1.len(), 1);
    assert_eq!(r1[0].request_id, "req-east-shared-lint");
    assert_eq!(
        east_feedback.lock().unwrap().as_slice(),
        &["/api/v1/usage/records/req-east-shared-lint/feedback".to_owned()]
    );
    assert!(west_feedback.lock().unwrap().is_empty());

    // 5. Reporting `branch-2` (historical `Activity::Provisioned` path for Turn 1 + Turn 2) MUST
    // credit `req-east-shared-lint` on `east` AND `req-west-turn2-helper` on `west`, NEVER `req-west-shared-lint`!
    east_feedback.lock().unwrap().clear();
    west_feedback.lock().unwrap().clear();
    let r2 = f
        .yard
        .report_aiplex_skill_outcomes("branch-2", "merged", None, None)
        .unwrap();
    assert_eq!(r2.len(), 2);
    assert_eq!(
        east_feedback.lock().unwrap().as_slice(),
        &["/api/v1/usage/records/req-east-shared-lint/feedback".to_owned()]
    );
    assert_eq!(
        west_feedback.lock().unwrap().as_slice(),
        &["/api/v1/usage/records/req-west-turn2-helper/feedback".to_owned()]
    );
}
