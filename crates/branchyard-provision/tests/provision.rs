// Partly derived from Scion (https://github.com/GoogleCloudPlatform/scion)
// at d9b9e6a2e1e29e428e6f8e72c2d5ab0df0475338: cases of
// harnesses/claude/provision_test.py, harnesses/codex/provision_test.py and
// harnesses/telemetry_provision_test.py. Copyright 2026 Google LLC. Licensed
// under the Apache License, Version 2.0.
//
// Modified for Branchyard: translated to Rust against provisioning plans
// applied to temporary homes and compared with golden files.

//! Provisioning plans applied to temporary homes, compared with golden
//! files under `tests/golden/<case>/`: the home's files after provisioning
//! (by relative path) and `env.txt`, the harness variables, secrets shown
//! as `<secret>`. Set `BY_UPDATE_GOLDEN=1` to rewrite them, then review the
//! diff. Cases follow Scion's provisioner tests at the pinned revision;
//! each says which.

#![allow(clippy::unwrap_used)] // tests: a panic is the failure report
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use branchyard_provision::apply::{apply, installed, remove_credentials};
use branchyard_provision::permissions::{Fallback, PermissionRule};
use branchyard_provision::{
    for_harness, gcloud, provisioners, Context, Delivery, Effort, Instructions, McpServer,
    Permissions, Plan, Protocol, RemoteMcpServer, RemoteTransport, Secret, Telemetry, Via,
    NOT_PORTED,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A temporary directory, removed on drop.
struct Temp(PathBuf);

impl Temp {
    fn new() -> Temp {
        let dir = std::env::temp_dir().join(format!(
            "by-provision-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(dir.join("home")).unwrap();
        Temp(dir)
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    fn seed(&self, relative: &str, content: &str) {
        let path = self.home().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.home().join(relative)).unwrap()
    }

    fn mode(&self, relative: &str) -> u32 {
        fs::metadata(self.home().join(relative))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        branchyard_support::cleanup_dir(&self.0);
    }
}

fn context(harness: &str, protocol: Protocol) -> Context {
    let mut context = Context::new(harness, protocol, "/branchyard/home", "/workspace");
    context.private_home = true;
    context.sandbox = true;
    context
}

fn secrets(pairs: &[(&str, &str)]) -> Vec<Secret> {
    pairs.iter().map(|(n, v)| Secret::new(*n, *v)).collect()
}

fn telemetry(endpoint: &str) -> Option<Telemetry> {
    Some(Telemetry {
        enabled: true,
        endpoint: Some(endpoint.into()),
        protocol: None,
        bearer_token_env: None,
    })
}

fn env_text(plan: &Plan) -> String {
    let mut lines: Vec<String> = plan
        .env
        .iter()
        .map(|e| match e.secret {
            true => format!("{}=<secret>", e.name),
            false => format!("{}={}", e.name, e.value),
        })
        .collect();
    lines.sort();
    lines.push(format!(
        "# auth: {}",
        plan.auth.as_deref().unwrap_or("none")
    ));
    lines.push(format!("# unused: {}", plan.unused_secrets.join(",")));
    for delivery in &plan.secrets {
        lines.push(format!(
            "# secret {}: {} tool_env={}",
            delivery.secret,
            serde_json::to_string(&delivery.via).unwrap(),
            delivery.tool_env
        ));
    }
    lines.join("\n") + "\n"
}

/// Every regular file under `dir`, by relative path.
fn files(dir: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let relative = path.strip_prefix(dir).unwrap().display().to_string();
                out.insert(relative, fs::read_to_string(&path).unwrap());
            }
        }
    }
    out
}

/// Compare the home and the plan's variables with `tests/golden/<case>`.
fn golden(case: &str, temp: &Temp, plan: &Plan) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(case);
    let mut actual = files(&temp.home());
    actual.insert("env.txt".into(), env_text(plan));
    if std::env::var_os("BY_UPDATE_GOLDEN").is_some() {
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        for (relative, content) in &actual {
            let path = dir.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
    }
    let expected = files(&dir);
    assert_eq!(
        actual.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>(),
        "files of {case}"
    );
    for (relative, content) in &expected {
        assert_eq!(&actual[relative], content, "{case}/{relative}");
    }
}

/// Plan, apply, and check a second application changes nothing.
fn provision(temp: &Temp, context: &Context) -> Plan {
    let plan = branchyard_provision::plan(context).unwrap();
    apply(&plan, &temp.home()).unwrap();
    let again = apply(&plan, &temp.home()).unwrap();
    assert!(
        again.written.is_empty() && again.removed.is_empty(),
        "re-provisioning changed {again:?}"
    );
    plan
}

const ANTHROPIC_KEY: &str = "sk-ant-api03-SECRETSECRET-0123456789abcdefghij";

#[test]
fn claude_api_key_model_and_telemetry_keep_the_users_claude_json() {
    // Scion's claude/provision.py (api-key approval, project trust) and
    // telemetry_provision_test.py (test_claude_default_custom_and_disabled).
    let temp = Temp::new();
    temp.seed(
        ".claude.json",
        r#"{"numStartups": 2, "projects": {"/elsewhere": {"allowedTools": ["Bash"]}},
            "customApiKeyResponses": {"approved": ["an-older-fingerprint"]}}"#,
    );
    temp.seed(".claude/settings.json", "{\"theme\": \"dark\"}\n");
    let mut context = context("claude-code", Protocol::ClaudeStreamJson);
    context.secrets = secrets(&[
        ("ANTHROPIC_API_KEY", ANTHROPIC_KEY),
        ("OPENAI_API_KEY", "x"),
    ]);
    context.model = Some("L".into());
    context.telemetry = telemetry("http://127.0.0.1:14317");
    let plan = provision(&temp, &context);
    golden("claude-api-key", &temp, &plan);
    // The stream-json driver is given the model too, as `--model`.
    assert_eq!(plan.session.model.as_deref(), Some("claude-opus-5-5"));
    // The key is in a 0600 file that `apiKeyHelper` prints, not in the
    // environment the harness's tools inherit, and no longer approved by
    // fingerprint in `.claude.json`.
    let key_file = ".branchyard/credentials/anthropic-api-key";
    assert_eq!(temp.read(key_file), ANTHROPIC_KEY);
    assert_eq!(temp.mode(key_file), 0o600);
    assert_eq!(temp.mode(".branchyard/credentials"), 0o700);
    let settings: serde_json::Value =
        serde_json::from_str(&temp.read(".claude/settings.json")).unwrap();
    assert_eq!(settings["theme"], "dark");
    assert_eq!(
        settings["apiKeyHelper"],
        "cat '/branchyard/home/.branchyard/credentials/anthropic-api-key'"
    );
    assert!(!temp.read(".claude.json").contains(&ANTHROPIC_KEY[20..]));
    assert!(plan.env.iter().all(|e| !e.value.contains(ANTHROPIC_KEY)));
    assert!(plan.tool_env_secrets().is_empty());
    assert_eq!(
        plan.secrets[0].via,
        Via::Helper {
            path: key_file.into(),
            setting: "apiKeyHelper in .claude/settings.json".into()
        }
    );

    // Authenticating another way later removes the key and its helper,
    // and nothing of the user's.
    context.installed = installed(&temp.home());
    context.secrets = secrets(&[("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat-token")]);
    let plan = provision(&temp, &context);
    assert!(!temp.home().join(key_file).exists());
    let settings: serde_json::Value =
        serde_json::from_str(&temp.read(".claude/settings.json")).unwrap();
    assert_eq!(settings, serde_json::json!({"theme": "dark"}));
    assert_eq!(plan.tool_env_secrets(), ["CLAUDE_CODE_OAUTH_TOKEN"]);
    assert!(installed(&temp.home()).credentials.is_empty());
    // Without the subprocess isolation Claude Code needs, the turn says the
    // token reaches tool commands.
    assert!(
        plan.warnings
            .iter()
            .any(|w| w.contains("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB")),
        "{:?}",
        plan.warnings
    );
    assert!(plan
        .env
        .iter()
        .all(|v| v.name != branchyard_provision::CLAUDE_ENV_SCRUB));

    // With it, Claude Code scrubs its tools' environment: the token no
    // longer reaches them, and nothing is warned.
    context.subprocess_isolation = true;
    let plan = provision(&temp, &context);
    assert!(
        plan.tool_env_secrets().is_empty(),
        "{:?}",
        plan.tool_env_secrets()
    );
    assert!(plan
        .env
        .iter()
        .any(|v| v.name == branchyard_provision::CLAUDE_ENV_SCRUB && v.value == "1"));
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
}

#[test]
fn a_helper_path_with_a_quote_is_quoted_for_the_shell() {
    let mut context = Context::new(
        "claude-code",
        Protocol::ClaudeStreamJson,
        "/homes/it's",
        "/w",
    );
    context.private_home = true;
    context.secrets = secrets(&[("ANTHROPIC_API_KEY", ANTHROPIC_KEY)]);
    let plan = branchyard_provision::plan(&context).unwrap();
    let settings = plan
        .files
        .iter()
        .find(|f| f.path == ".claude/settings.json")
        .unwrap();
    let text = format!("{:?}", settings.edits);
    assert!(
        text.contains(r#"cat '/homes/it'\\''s/.branchyard/credentials/anthropic-api-key'"#),
        "{text}"
    );
}

#[test]
fn claude_stream_json_mcp_servers_go_in_a_private_file_not_the_command_line() {
    let temp = Temp::new();
    let mut context = context("claude-code", Protocol::ClaudeStreamJson);
    let mut docs = server("docs");
    docs.env = vec![("DOCS_TOKEN".into(), "mcp-env-secret".into())];
    context.mcp_servers = vec![docs.clone()];
    let plan = provision(&temp, &context);
    let file = plan.session.mcp_config.as_ref().unwrap();
    assert_eq!(
        file.path.as_deref(),
        Some("/branchyard/home/.branchyard/claude-mcp.json")
    );
    assert!(!format!("{file:?}").contains("mcp-env-secret"));
    assert_eq!(
        temp.read(".branchyard/claude-mcp.json"),
        branchyard_harness::claude_code::mcp_config(&[docs], &[])
    );
    assert_eq!(temp.mode(".branchyard/claude-mcp.json"), 0o600);
    // The driver still checks the servers.
    assert_eq!(plan.session.mcp_servers.len(), 1);

    // A later turn without servers removes the file.
    context.installed = installed(&temp.home());
    context.mcp_servers.clear();
    let plan = provision(&temp, &context);
    assert!(plan.session.mcp_config.is_none());
    assert!(!temp.home().join(".branchyard/claude-mcp.json").exists());

    // Over ACP they go in `session/new`, on stdin.
    let mut acp = self::context("claude-code", Protocol::Acp);
    acp.mcp_servers = vec![server("docs")];
    let plan = branchyard_provision::plan(&acp).unwrap();
    assert!(plan.session.mcp_config.is_none() && plan.files.is_empty());
}

#[test]
fn every_secret_says_how_it_reaches_the_harness() {
    // Every method of every translated harness, with the secrets it reads.
    let cases: &[(&str, Protocol, &[&str])] = &[
        (
            "claude-code",
            Protocol::ClaudeStreamJson,
            &["ANTHROPIC_API_KEY"],
        ),
        ("claude-code", Protocol::Acp, &["CLAUDE_CODE_OAUTH_TOKEN"]),
        ("claude-code", Protocol::ClaudeStreamJson, &["CLAUDE_AUTH"]),
        (
            "claude-code",
            Protocol::ClaudeStreamJson,
            &["GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_LOCATION"],
        ),
        (
            "claude-code",
            Protocol::Acp,
            &[
                "ANTHROPIC_VERTEX_PROJECT_ID",
                "CLOUD_ML_REGION",
                "GCLOUD_ADC",
            ],
        ),
        ("codex", Protocol::CodexAppServer, &["CODEX_API_KEY"]),
        ("codex", Protocol::Acp, &["CODEX_AUTH"]),
        ("gemini-cli", Protocol::Acp, &["GEMINI_API_KEY"]),
        ("gemini-cli", Protocol::Acp, &["GEMINI_OAUTH_CREDS"]),
        (
            "gemini-cli",
            Protocol::Acp,
            &["GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_REGION"],
        ),
        ("opencode", Protocol::Acp, &["OPENAI_API_KEY"]),
        ("opencode", Protocol::Acp, &["GOOGLE_GENERATIVE_AI_API_KEY"]),
        ("opencode", Protocol::Acp, &["OPENCODE_AUTH"]),
        ("github-copilot", Protocol::Acp, &["GITHUB_TOKEN"]),
        ("github-copilot", Protocol::Acp, &["COPILOT_CONFIG"]),
        ("hermes", Protocol::Acp, &["GOOGLE_API_KEY"]),
        (
            "hermes",
            Protocol::Acp,
            &["GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_LOCATION"],
        ),
        (
            "antigravity",
            Protocol::AntigravityStreamJson,
            &["GOOGLE_API_KEY"],
        ),
        ("oh-my-pi", Protocol::Acp, &["GEMINI_API_KEY"]),
        ("goose", Protocol::Acp, &["OPENAI_API_KEY", "GCLOUD_ADC"]),
    ];
    for (harness, protocol, names) in cases {
        let mut context = context(harness, *protocol);
        context.secrets = names
            .iter()
            .map(|n| Secret::new(*n, format!("{{\"value-of\": \"{n}\"}}")))
            .collect();
        let plan = branchyard_provision::plan(&context).unwrap();
        let case = format!("{harness} {names:?}");
        assert!(plan.auth.is_some(), "{case}");
        assert!(!plan.secrets.is_empty(), "{case}");
        for delivery in &plan.secrets {
            assert!(names.contains(&delivery.secret.as_str()), "{case}");
            match &delivery.via {
                Via::Env { var } => {
                    assert!(delivery.tool_env, "{case}: {var} in the environment");
                    assert!(
                        plan.env.iter().any(|e| &e.name == var && e.secret),
                        "{case}: {var}"
                    );
                }
                Via::File { path } | Via::Helper { path, .. } => assert!(
                    plan.files.iter().any(|f| &f.path == path && f.secret),
                    "{case}: {path}"
                ),
                Via::McpServer { .. } | Via::McpHeader { .. } => {
                    panic!("{case}: no MCP server was given")
                }
            }
        }
        // Every secret variable is accounted for.
        for var in plan.env.iter().filter(|e| e.secret) {
            assert!(
                plan.secrets.iter().any(|d| d.via
                    == Via::Env {
                        var: var.name.clone()
                    }),
                "{case}: {} has no delivery",
                var.name
            );
        }
        // Every secret value is in a secret variable or file, nowhere else.
        for secret in &context.secrets {
            let value = &secret.value;
            let open = format!(
                "{:?} {:?}",
                plan.env
                    .iter()
                    .filter(|e| !e.secret)
                    .map(|e| &e.value)
                    .collect::<Vec<_>>(),
                plan.files
                    .iter()
                    .filter(|f| !f.secret)
                    .map(|f| &f.edits)
                    .collect::<Vec<_>>()
            );
            assert!(!open.contains(value.as_str()), "{case}");
        }
    }
}

#[test]
fn a_secret_given_to_an_mcp_server_is_used_and_delivered_with_it() {
    let mut context = context("codex", Protocol::CodexAppServer);
    let mut docs = server("docs");
    docs.env.push(("DOCS_TOKEN".into(), "docs-secret".into()));
    context.mcp_servers = vec![docs];
    context.secrets = secrets(&[("DOCS", "docs-secret")]);
    context.mcp_secrets = vec![branchyard_provision::McpSecret {
        secret: "DOCS".into(),
        via: Via::McpServer {
            server: "docs".into(),
            var: "DOCS_TOKEN".into(),
        },
    }];
    let plan = branchyard_provision::plan(&context).unwrap();
    assert!(plan.unused_secrets.is_empty());
    assert_eq!(
        plan.secrets,
        [branchyard_provision::Delivery {
            secret: "DOCS".into(),
            via: Via::McpServer {
                server: "docs".into(),
                var: "DOCS_TOKEN".into()
            },
            tool_env: false,
        }]
    );
    // The secret reaches the server alone: no variable, no secret file.
    assert!(plan.env.iter().all(|v| v.name != "DOCS_TOKEN"));
    assert!(plan.files.iter().all(|f| !f.secret));
}

fn remote(name: &str) -> RemoteMcpServer {
    RemoteMcpServer {
        name: name.into(),
        transport: RemoteTransport::Http,
        url: "https://mcp.example.com/mcp".into(),
        headers: vec![("Authorization".into(), "Bearer remote-header-secret".into())],
    }
}

#[test]
fn a_remote_mcp_server_goes_in_claude_codes_private_file_with_its_headers() {
    let temp = Temp::new();
    let mut context = context("claude-code", Protocol::ClaudeStreamJson);
    context.remote_mcp_servers = vec![remote("search")];
    context.secrets = secrets(&[("SEARCH_TOKEN", "Bearer remote-header-secret")]);
    context.mcp_secrets = vec![branchyard_provision::McpSecret {
        secret: "SEARCH_TOKEN".into(),
        via: Via::McpHeader {
            server: "search".into(),
            header: "Authorization".into(),
        },
    }];
    let plan = provision(&temp, &context);
    let config: serde_json::Value =
        serde_json::from_str(&temp.read(".branchyard/claude-mcp.json")).unwrap();
    assert_eq!(
        config,
        serde_json::json!({"mcpServers": {"search": {
            "type": "http",
            "url": "https://mcp.example.com/mcp",
            "headers": {"Authorization": "Bearer remote-header-secret"},
        }}})
    );
    assert_eq!(temp.mode(".branchyard/claude-mcp.json"), 0o600);
    assert!(plan.unused_secrets.is_empty());
    assert_eq!(plan.secrets[0].secret, "SEARCH_TOKEN");
    assert!(!plan.secrets[0].tool_env);
    assert!(!format!("{:?}", plan.session).contains("remote-header-secret"));

    // Over ACP, the agent decides; Antigravity takes it in its
    // configuration (see below); elsewhere, refused before anything.
    let mut acp = self::context("claude-code", Protocol::Acp);
    acp.remote_mcp_servers = vec![remote("search")];
    let plan = branchyard_provision::plan(&acp).unwrap();
    assert_eq!(plan.session.remote_mcp_servers, acp.remote_mcp_servers);
    let mut antigravity = self::context("antigravity", Protocol::AntigravityStreamJson);
    antigravity.remote_mcp_servers = vec![remote("search")];
    let plan = branchyard_provision::plan(&antigravity).unwrap();
    assert!(plan.session.remote_mcp_servers.is_empty());
    assert_eq!(plan.installed_mcp_servers.unwrap(), ["search"]);
    let mut codex = self::context("codex", Protocol::CodexAppServer);
    codex.remote_mcp_servers = vec![remote("search")];
    let refused = branchyard_provision::plan(&codex).unwrap_err().0;
    assert!(
        refused.contains("search") && !refused.contains("remote-header-secret"),
        "{refused}"
    );
}

#[test]
fn removing_credentials_leaves_everything_else() {
    // Claude: a key file and its helper setting; Hermes: a variable of a
    // dotenv file; Antigravity: server entries of a JSON file.
    let temp = Temp::new();
    temp.seed(".claude/settings.json", "{\"theme\": \"dark\"}\n");
    temp.seed(".hermes/.env", "# mine\nHERMES_THEME=dark\n");
    temp.seed(
        ".gemini/config/mcp_config.json",
        r#"{"mcpServers": {"users-own": {"command": "/opt/mine"}}}"#,
    );
    let mut claude = context("claude-code", Protocol::ClaudeStreamJson);
    claude.secrets = secrets(&[("ANTHROPIC_API_KEY", ANTHROPIC_KEY)]);
    claude.mcp_servers = vec![server("docs")];
    provision(&temp, &claude);
    let mut hermes = context("hermes", Protocol::Acp);
    hermes.installed = installed(&temp.home());
    hermes.secrets = secrets(&[("OPENAI_API_KEY", "sk-hermes-secret")]);
    provision(&temp, &hermes);
    let mut antigravity = context("antigravity", Protocol::AntigravityStreamJson);
    antigravity.installed = installed(&temp.home());
    antigravity.mcp_servers = vec![server("docs")];
    provision(&temp, &antigravity);
    let recorded: Vec<String> = installed(&temp.home())
        .credentials
        .iter()
        .map(|c| c.path().to_owned())
        .collect();
    assert_eq!(
        recorded,
        [
            ".branchyard/credentials/anthropic-api-key",
            ".claude/settings.json",
            ".branchyard/claude-mcp.json",
            ".hermes/.env",
            ".gemini/config/mcp_config.json",
        ]
    );

    let removed = remove_credentials(&temp.home()).unwrap();
    assert!(removed
        .removed
        .contains(&".branchyard/credentials/anthropic-api-key".to_owned()));
    assert!(!temp
        .home()
        .join(".branchyard/credentials/anthropic-api-key")
        .exists());
    assert!(!temp.home().join(".branchyard/claude-mcp.json").exists());
    assert_eq!(
        temp.read(".claude/settings.json"),
        "{\n  \"theme\": \"dark\"\n}\n"
    );
    assert_eq!(temp.read(".hermes/.env"), "# mine\nHERMES_THEME=dark\n");
    let mcp: serde_json::Value =
        serde_json::from_str(&temp.read(".gemini/config/mcp_config.json")).unwrap();
    assert_eq!(
        mcp,
        serde_json::json!({"mcpServers": {"users-own": {"command": "/opt/mine"}}})
    );
    // Forgotten, so a second removal changes nothing; the MCP entries
    // Branchyard manages are still known.
    let left = installed(&temp.home());
    assert!(left.credentials.is_empty());
    assert_eq!(left.mcp_servers, ["docs"]);
    let again = remove_credentials(&temp.home()).unwrap();
    assert!(again.written.is_empty() && again.removed.is_empty());
    let found = files(&temp.home());
    for (path, content) in &found {
        assert!(
            !content.contains(ANTHROPIC_KEY) && !content.contains("sk-hermes-secret"),
            "{path}"
        );
    }
}

#[test]
fn claude_telemetry_off_disables_every_exporter() {
    // telemetry_provision_test.py, the disabled case.
    let mut context = context("claude-code", Protocol::Acp);
    context.telemetry = Some(Telemetry {
        enabled: false,
        endpoint: None,
        protocol: None,
        bearer_token_env: None,
    });
    let plan = branchyard_provision::plan(&context).unwrap();
    let env: BTreeMap<_, _> = plan
        .env
        .iter()
        .map(|e| (e.name.as_str(), e.value.as_str()))
        .collect();
    assert_eq!(env["CLAUDE_CODE_ENABLE_TELEMETRY"], "0");
    assert_eq!(env["OTEL_METRICS_EXPORTER"], "none");
    assert_eq!(env["OTEL_LOGS_EXPORTER"], "none");
    assert_eq!(env["OTEL_TRACES_EXPORTER"], "none");
    assert!(plan.files.is_empty());
}

#[test]
fn claude_credentials_and_oauth_and_vertex() {
    let temp = Temp::new();
    let mut context = context("claude-code", Protocol::ClaudeStreamJson);
    context.secrets = secrets(&[("CLAUDE_AUTH", r#"{"claudeAiOauth": {"accessToken": "t"}}"#)]);
    let plan = provision(&temp, &context);
    golden("claude-auth-file", &temp, &plan);
    assert_eq!(temp.mode(".claude/.credentials.json"), 0o600);
    assert_eq!(temp.mode(".claude"), 0o700);

    context.secrets = secrets(&[
        ("CLAUDE_CODE_OAUTH_TOKEN", "oat"),
        ("GOOGLE_CLOUD_PROJECT", "p"),
        ("GOOGLE_CLOUD_REGION", "r"),
    ]);
    assert_eq!(plan_auth(&context), "oauth-token");
    context.auth = Some("vertex-ai".into());
    let vertex = branchyard_provision::plan(&context).unwrap();
    let names: Vec<_> = vertex.env.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"CLAUDE_CODE_USE_VERTEX") && names.contains(&"CLOUD_ML_REGION"));
    context.secrets = secrets(&[("CLAUDE_AUTH", "not json")]);
    context.auth = None;
    let refused = branchyard_provision::plan(&context).unwrap_err().0;
    assert!(refused.contains("not valid JSON") && !refused.contains("not json"));
}

fn plan_auth(context: &Context) -> String {
    branchyard_provision::plan(context).unwrap().auth.unwrap()
}

/// The plan's variables by name, as `(value, secret)`.
fn env_of(plan: &Plan) -> BTreeMap<&str, (&str, bool)> {
    plan.env
        .iter()
        .map(|e| (e.name.as_str(), (e.value.as_str(), e.secret)))
        .collect()
}

/// Claude Code's own names for the Vertex AI project and region are taken,
/// before the Google Cloud ones; every other method turns off a Vertex AI
/// switch the harness would otherwise inherit, and no method leaves it be.
#[test]
fn claude_vertex_takes_its_own_names_first_and_other_methods_switch_vertex_off() {
    let mut context = context("claude-code", Protocol::ClaudeStreamJson);
    context.secrets = secrets(&[
        ("GOOGLE_CLOUD_PROJECT", "gemini-project"),
        ("GOOGLE_CLOUD_LOCATION", "global"),
        ("ANTHROPIC_VERTEX_PROJECT_ID", "claude-project"),
        ("CLOUD_ML_REGION", "us-east5"),
    ]);
    let plan = branchyard_provision::plan(&context).unwrap();
    assert_eq!(plan.auth.as_deref(), Some("vertex-ai"));
    let env = env_of(&plan);
    assert_eq!(env["CLAUDE_CODE_USE_VERTEX"], ("1", false));
    assert_eq!(env["ANTHROPIC_VERTEX_PROJECT_ID"], ("claude-project", true));
    assert_eq!(env["CLOUD_ML_REGION"], ("us-east5", true));
    let delivered: Vec<(&str, &Via)> = plan
        .secrets
        .iter()
        .map(|d| (d.secret.as_str(), &d.via))
        .collect();
    assert_eq!(
        delivered,
        [
            (
                "ANTHROPIC_VERTEX_PROJECT_ID",
                &Via::Env {
                    var: "ANTHROPIC_VERTEX_PROJECT_ID".into()
                }
            ),
            (
                "CLOUD_ML_REGION",
                &Via::Env {
                    var: "CLOUD_ML_REGION".into()
                }
            ),
        ]
    );
    assert!(plan.unused_secrets.is_empty() && plan.warnings.is_empty());

    for (secret, value, method) in [
        ("ANTHROPIC_API_KEY", ANTHROPIC_KEY, "api-key"),
        ("ANTHROPIC_AUTH_TOKEN", "gateway-token", "auth-token"),
        ("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat-token", "oauth-token"),
        ("CLAUDE_AUTH", r#"{"claudeAiOauth": {}}"#, "auth-file"),
    ] {
        context.secrets = secrets(&[(secret, value)]);
        let plan = branchyard_provision::plan(&context).unwrap();
        assert_eq!(plan.auth.as_deref(), Some(method));
        assert_eq!(
            env_of(&plan)["CLAUDE_CODE_USE_VERTEX"],
            ("0", false),
            "{method}"
        );
    }
    context.secrets.clear();
    let plan = branchyard_provision::plan(&context).unwrap();
    assert!(!env_of(&plan).contains_key("CLAUDE_CODE_USE_VERTEX"));
}

/// A project with no region, such as a `GOOGLE_CLOUD_PROJECT` given for
/// Gemini CLI, does not stop a Claude Code turn: it chooses no method, and
/// is reported unused with what Vertex AI lacked. Only an explicit
/// `--auth vertex-ai` is refused, naming the missing secret and how to give
/// it.
#[test]
fn a_claude_project_without_a_region_is_unused_unless_vertex_ai_is_asked_for() {
    let given = secrets(&[("GOOGLE_CLOUD_PROJECT", "p"), ("GH_TOKEN", "t")]);
    let mut context = context("claude-code", Protocol::ClaudeStreamJson);
    context.secrets = given.clone();
    let plan = branchyard_provision::plan(&context).unwrap();
    assert_eq!(plan.auth, None);
    let env = env_of(&plan);
    for var in [
        "CLAUDE_CODE_USE_VERTEX",
        "ANTHROPIC_VERTEX_PROJECT_ID",
        "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
    ] {
        assert!(!env.contains_key(var), "{var}");
    }
    assert!(plan.secrets.is_empty());
    assert_eq!(plan.unused_secrets, ["GH_TOKEN", "GOOGLE_CLOUD_PROJECT"]);
    assert_eq!(
        plan.warnings,
        [
            "claude-code did not use GOOGLE_CLOUD_PROJECT: vertex-ai also needs CLOUD_ML_REGION, \
          GOOGLE_CLOUD_LOCATION or GOOGLE_CLOUD_REGION"
        ]
    );

    // Gemini CLI, given the same, uses it.
    let mut gemini = self::context("gemini-cli", Protocol::Acp);
    gemini.secrets = given;
    let plan = branchyard_provision::plan(&gemini).unwrap();
    assert_eq!(plan.auth.as_deref(), Some("vertex-ai"));
    assert_eq!(plan.unused_secrets, ["GH_TOKEN"]);
    assert!(plan.warnings.is_empty());

    context.auth = Some("vertex-ai".into());
    let refused = branchyard_provision::plan(&context).unwrap_err().0;
    assert!(
        refused.starts_with(
            "claude-code: auth type \"vertex-ai\" also needs CLOUD_ML_REGION, \
             GOOGLE_CLOUD_LOCATION or GOOGLE_CLOUD_REGION; give a project"
        ),
        "{refused}"
    );
    assert!(refused.contains("--secret CLOUD_ML_REGION"), "{refused}");

    // A region alone is the same, the other way round.
    context.auth = None;
    context.secrets = secrets(&[("CLOUD_ML_REGION", "us-east5")]);
    let plan = branchyard_provision::plan(&context).unwrap();
    assert_eq!(
        (
            plan.auth,
            plan.unused_secrets.as_slice(),
            plan.warnings.as_slice()
        ),
        (
            None,
            &["CLOUD_ML_REGION".to_owned()][..],
            &[
                "claude-code did not use CLOUD_ML_REGION: vertex-ai also needs \
               ANTHROPIC_VERTEX_PROJECT_ID or GOOGLE_CLOUD_PROJECT"
                    .to_owned()
            ][..]
        )
    );
}

/// Gemini CLI reads Vertex AI's region from `GOOGLE_CLOUD_LOCATION`, so a
/// region given as `GOOGLE_CLOUD_REGION` reaches it under that name; given
/// both, `GOOGLE_CLOUD_LOCATION` is the one.
#[test]
fn gemini_takes_the_vertex_region_as_google_cloud_location() {
    let mut context = context("gemini-cli", Protocol::Acp);
    context.secrets = secrets(&[
        ("GOOGLE_CLOUD_PROJECT", "p"),
        ("GOOGLE_CLOUD_REGION", "europe-west4"),
    ]);
    let plan = branchyard_provision::plan(&context).unwrap();
    let env = env_of(&plan);
    assert_eq!(env["GOOGLE_CLOUD_LOCATION"], ("europe-west4", true));
    assert!(!env.contains_key("GOOGLE_CLOUD_REGION"));
    assert!(plan.secrets.contains(&Delivery {
        secret: "GOOGLE_CLOUD_REGION".into(),
        via: Via::Env {
            var: "GOOGLE_CLOUD_LOCATION".into()
        },
        tool_env: true,
    }));
    assert!(plan.unused_secrets.is_empty());

    context
        .secrets
        .push(Secret::new("GOOGLE_CLOUD_LOCATION", "global"));
    let plan = branchyard_provision::plan(&context).unwrap();
    assert_eq!(env_of(&plan)["GOOGLE_CLOUD_LOCATION"], ("global", true));
    assert!(plan.unused_secrets.is_empty());
}

const ADC: &str = r#"{"type": "authorized_user", "refresh_token": "1//ADC-SECRET-TOKEN"}"#;

/// `GCLOUD_ADC`, gcloud's credentials file, goes into every harness's
/// private home, 0600, and `GOOGLE_APPLICATION_CREDENTIALS` names it as the
/// harness sees it, beside whatever else the harness logs in with. A later
/// turn without it removes the file, and so does removing the branch's
/// credentials.
#[test]
fn gcloud_adc_goes_into_every_private_home_named_for_the_harness() {
    let cases = [
        (
            "claude-code",
            Protocol::ClaudeStreamJson,
            secrets(&[("GOOGLE_CLOUD_PROJECT", "p"), ("CLOUD_ML_REGION", "r")]),
        ),
        (
            "gemini-cli",
            Protocol::Acp,
            secrets(&[("GOOGLE_CLOUD_PROJECT", "p")]),
        ),
        ("opencode", Protocol::Acp, Vec::new()),
        ("goose", Protocol::Acp, Vec::new()),
    ];
    let named = "/branchyard/home/.config/gcloud/application_default_credentials.json";
    for (harness, protocol, others) in cases {
        let temp = Temp::new();
        let mut context = context(harness, protocol);
        context.secrets = others.clone();
        context.secrets.push(Secret::new(gcloud::SECRET, ADC));
        let plan = provision(&temp, &context);
        assert_eq!(temp.read(gcloud::PATH), ADC, "{harness}");
        assert_eq!(temp.mode(gcloud::PATH), 0o600, "{harness}");
        assert_eq!(temp.mode(".config/gcloud"), 0o700, "{harness}");
        assert_eq!(
            env_of(&plan)["GOOGLE_APPLICATION_CREDENTIALS"],
            (named, false),
            "{harness}"
        );
        assert!(plan.secrets.contains(&Delivery {
            secret: "GCLOUD_ADC".into(),
            via: Via::File {
                path: gcloud::PATH.into()
            },
            tool_env: false,
        }));
        assert!(
            plan.unused_secrets.is_empty(),
            "{harness}: {:?}",
            plan.unused_secrets
        );
        assert!(!format!("{plan:?}").contains("ADC-SECRET"), "{harness}");
        if !others.is_empty() {
            assert!(plan.auth.is_some(), "{harness}");
        }

        context.installed = installed(&temp.home());
        assert!(context
            .installed
            .credentials
            .iter()
            .any(|c| c.path() == gcloud::PATH));
        context.secrets = others;
        let plan = provision(&temp, &context);
        assert!(!temp.home().join(gcloud::PATH).exists(), "{harness}");
        assert!(!env_of(&plan).contains_key("GOOGLE_APPLICATION_CREDENTIALS"));
        assert!(installed(&temp.home())
            .credentials
            .iter()
            .all(|c| c.path() != gcloud::PATH));
    }

    let temp = Temp::new();
    let mut context = context("gemini-cli", Protocol::Acp);
    context.secrets = secrets(&[(gcloud::SECRET, ADC)]);
    provision(&temp, &context);
    let removed = remove_credentials(&temp.home()).unwrap();
    assert!(removed.removed.contains(&gcloud::PATH.to_owned()));
    assert!(!temp.home().join(gcloud::PATH).exists());

    // Not in a home that is yours.
    let mut yours = Context::new("gemini-cli", Protocol::Acp, "/home/you", "/w");
    yours.secrets = secrets(&[(gcloud::SECRET, ADC)]);
    assert!(branchyard_provision::plan(&yours).is_err());
}

const USER_CODEX_CONFIG: &str = r#"# My Codex settings.
model = "gpt-5.5"
reasoning_effort = "low"

[features]
hooks = true

[projects."/workspace"]
trust_level = "trusted"

[otel]
enabled = false
metrics_exporter = "statsig"

[otel.exporter."otlp-grpc"]
endpoint = "https://external.invalid:443"
"#;

#[test]
fn codex_api_key_effort_and_telemetry_reconcile_config_toml() {
    // Scion's codex/provision.py and provision_test.py: auth.json, the
    // reasoning effort keys, and [otel] reconciliation.
    let temp = Temp::new();
    temp.seed(".codex/config.toml", USER_CODEX_CONFIG);
    let mut context = context("codex", Protocol::CodexAppServer);
    context.secrets = secrets(&[
        ("OPENAI_API_KEY", "sk-openai-secret"),
        ("ANTHROPIC_API_KEY", "x"),
    ]);
    context.effort = Some(Effort::High);
    context.model = Some("gpt-5.5-codex".into());
    context.telemetry = telemetry("http://127.0.0.1:14317");
    let plan = provision(&temp, &context);
    golden("codex-api-key", &temp, &plan);
    assert_eq!(temp.mode(".codex/auth.json"), 0o600);
    assert_eq!(temp.mode(".codex/config.toml"), 0o644);
    assert_eq!(plan.session.model.as_deref(), Some("gpt-5.5-codex"));
    let config = temp.read(".codex/config.toml");
    assert!(!config.contains("statsig") && !config.contains("external.invalid"));
}

#[test]
fn codex_on_the_model_gateway_gets_a_provider_in_config_toml() {
    // The gateway as a `model_providers` entry Codex is told to use, keyed
    // by the variable the engine sets to the turn's token; the model on the
    // session for the App Server profile.
    let temp = Temp::new();
    temp.seed(
        ".codex/config.toml",
        "model = \"gpt-5.6-sol\"\n\n[projects.\"/workspace\"]\ntrust_level = \"trusted\"\n",
    );
    let mut context = context("codex", Protocol::CodexAppServer);
    context.model = Some("glm-5.3".into());
    context.effort = Some(Effort::Medium);
    context.model_gateway = Some(branchyard_provision::models::ModelGateway {
        url: "http://192.168.127.1:41100".into(),
        anthropic: false,
        openai: true,
        genai: false,
        business_ai_code: false,
    });
    let plan = provision(&temp, &context);
    golden("codex-gateway", &temp, &plan);
    assert_eq!(plan.session.model.as_deref(), Some("glm-5.3"));
    let config = temp.read(".codex/config.toml");
    assert!(
        config.contains("model_provider = \"branchyard\""),
        "{config}"
    );
    assert!(config.contains("[model_providers.branchyard]"), "{config}");
    assert!(
        config.contains("base_url = \"http://192.168.127.1:41100/openai/v1\""),
        "{config}"
    );
    assert!(
        config.contains("[projects.\"/workspace\"]"),
        "the seed's table stays: {config}"
    );
}

#[test]
fn codex_acp_takes_its_model_from_config_toml_and_auth_file_is_checked() {
    let temp = Temp::new();
    let mut context = context("codex", Protocol::Acp);
    context.secrets = secrets(&[("CODEX_AUTH", r#"{"tokens": {"id_token": "x"}}"#)]);
    context.model = Some("m".into());
    context.telemetry = Some(Telemetry {
        enabled: false,
        endpoint: None,
        protocol: None,
        bearer_token_env: None,
    });
    let plan = provision(&temp, &context);
    golden("codex-acp-auth-file", &temp, &plan);
    assert!(plan.session.model.is_none());
    context.secrets = secrets(&[("CODEX_AUTH", "")]);
    assert!(branchyard_provision::plan(&context)
        .unwrap_err()
        .0
        .contains("empty"));
}

#[test]
fn gemini_settings_are_merged() {
    // Scion's gemini-cli/provision.py and telemetry_provision_test.py
    // (test_gemini_default_custom_and_disabled).
    let temp = Temp::new();
    temp.seed(
        ".gemini/settings.json",
        r#"{"general": {"disableAutoUpdate": true}, "model": {"skipNextSpeakerCheck": true},
            "security": {"folderTrust": {"enabled": false}}}"#,
    );
    let mut context = context("gemini-cli", Protocol::Acp);
    context.secrets = secrets(&[("GOOGLE_API_KEY", "g-secret")]);
    context.model = Some("gemini-3.6-flash".into());
    context.telemetry = telemetry("http://127.0.0.1:14317");
    let plan = provision(&temp, &context);
    golden("gemini-api-key", &temp, &plan);
}

#[test]
fn copilot_token_trusts_the_workspace_in_a_commented_config() {
    // Scion's copilot/provision.py (_ensure_settings, telemetry env).
    let temp = Temp::new();
    temp.seed(
        ".copilot/config.json",
        "// Written by the user.\n{\"trustedFolders\": [\"/home/me\"], \"theme\": \"dim\"}\n",
    );
    temp.seed(".copilot/settings.json", "{\"autoUpdate\": true}\n");
    let mut context = context("github-copilot", Protocol::Acp);
    context.secrets = secrets(&[("GH_TOKEN", "ghp-secret")]);
    context.telemetry = telemetry("http://127.0.0.1:14317");
    let plan = provision(&temp, &context);
    golden("copilot-token", &temp, &plan);
}

#[test]
fn hermes_env_file_keeps_other_lines() {
    let temp = Temp::new();
    temp.seed(
        ".hermes/.env",
        "# mine\nHERMES_THEME=dark\nOPENAI_API_KEY=stale\n",
    );
    let mut context = context("hermes", Protocol::Acp);
    context.secrets = secrets(&[("OPENAI_API_KEY", "sk-hermes-secret")]);
    context.model = Some("openai/gpt-5.5".into());
    let plan = provision(&temp, &context);
    golden("hermes-api-key", &temp, &plan);
    assert_eq!(temp.mode(".hermes/.env"), 0o600);
}

#[test]
fn opencode_auth_file() {
    let temp = Temp::new();
    let mut context = context("opencode", Protocol::Acp);
    context.secrets = secrets(&[("OPENCODE_AUTH", r#"{"anthropic": {"type": "api"}}"#)]);
    let plan = provision(&temp, &context);
    golden("opencode-auth-file", &temp, &plan);
    context.effort = Some(Effort::Low);
    assert!(branchyard_provision::plan(&context).is_err());
}

#[test]
fn opencode_asks_branchyard_about_its_tools_and_takes_a_model_in_a_private_home() {
    // OpenCode 1.19.4 allows every tool by default (`opencode debug agent
    // build`: `"*": allow`) and so never asks its client: the qualification
    // of 25 October 2026 got 6 of 9 until `permission` said `ask`, then
    // 9 of 9. `model` in the same opencode.json chose the model of
    // `opencode acp`.
    let temp = Temp::new();
    let mut context = context("opencode", Protocol::Acp);
    context.model = Some("google/gemini-flash-lite-latest".into());
    let plan = provision(&temp, &context);
    golden("opencode-model-and-asks", &temp, &plan);
    assert_eq!(
        plan.session.model, None,
        "the model is in opencode.json, not the session"
    );
    let config: serde_json::Value =
        serde_json::from_str(&temp.read(".config/opencode/opencode.json")).unwrap();
    assert_eq!(config["model"], "google/gemini-flash-lite-latest");
    for tool in ["bash", "edit", "webfetch"] {
        assert_eq!(config["permission"][tool], "ask", "{tool}");
    }

    // A later send without a model takes the model back, keeps the asks
    // and everything else in the file.
    temp.seed(
        ".config/opencode/opencode.json",
        &serde_json::to_string_pretty(&serde_json::json!({
            "model": "google/gemini-flash-lite-latest",
            "permission": {"bash": "ask", "edit": "ask", "webfetch": "ask", "read": "allow"},
            "theme": "dark"
        }))
        .unwrap(),
    );
    context.installed = installed(&temp.home());
    context.model = None;
    provision(&temp, &context);
    let config: serde_json::Value =
        serde_json::from_str(&temp.read(".config/opencode/opencode.json")).unwrap();
    assert_eq!(
        config,
        serde_json::json!({
            "permission": {"bash": "ask", "edit": "ask", "webfetch": "ask", "read": "allow"},
            "theme": "dark"
        })
    );

    // A home that is yours keeps its own settings: nothing is written, and
    // a model is refused with the reason.
    let yours = Temp::new();
    let mut local = self::context("opencode", Protocol::Acp);
    local.private_home = false;
    let plan = provision(&yours, &local);
    assert!(plan.files.is_empty());
    local.model = Some("google/gemini-flash-lite-latest".into());
    let refused = branchyard_provision::plan(&local).unwrap_err();
    assert!(
        refused.0.contains("opencode.json") && refused.0.contains("--isolated"),
        "{}",
        refused.0
    );
}

fn server(name: &str) -> McpServer {
    McpServer {
        name: name.into(),
        command: format!("/usr/bin/{name}-mcp"),
        args: vec!["--stdio".into()],
        env: vec![("LEVEL".into(), "1".into())],
    }
}

/// Branchyard's delegation endpoint as a sandboxed harness is given it: an
/// HTTP server with its turn's bearer token.
fn delegation_endpoint() -> RemoteMcpServer {
    RemoteMcpServer {
        name: "branchyard".into(),
        transport: RemoteTransport::Http,
        url: "http://192.168.127.1:41000/mcp".into(),
        headers: vec![("Authorization".into(), "Bearer turn-token".into())],
    }
}

#[test]
fn deepseek_harness_on_the_gateway_gets_a_provider_in_its_patch_file() {
    // The turn's gateway as a provider of dsh's llm-pi-ai plugin, and the
    // model as the agent's and ACP's default; keys as the generic path.
    let temp = Temp::new();
    let mut context = context("deepseek-harness", Protocol::Acp);
    context.secrets = secrets(&[("GEMINI_API_KEY", "g-secret")]);
    context.model = Some("gemini-2.5-flash-lite".into());
    context.model_gateway = Some(branchyard_provision::models::ModelGateway {
        url: "http://192.168.127.1:41100".into(),
        anthropic: true,
        openai: true,
        genai: false,
        business_ai_code: false,
    });
    context.mcp_servers = vec![server("docs")];
    let plan = provision(&temp, &context);
    golden("deepseek-harness-gateway", &temp, &plan);
    assert_eq!(plan.session.model, None);
    assert_eq!(plan.session.mcp_servers.len(), 1);
    assert_eq!(plan.auth.as_deref(), Some("api-key"));
}

#[test]
fn antigravity_gets_mcp_servers_instructions_and_rules_in_its_configuration() {
    // Scion's antigravity/provision.py: AGY_MCP_MAPPING and the
    // instructions file, merged instead of replaced; the branch's policy as
    // the CLI's permission rules, next to a rule of the user's.
    let temp = Temp::new();
    temp.seed(
        ".gemini/config/mcp_config.json",
        r#"{"mcpServers": {"users-own": {"command": "/opt/mine"}}}"#,
    );
    temp.seed(".gemini/GEMINI.md", "# My notes\n\nKeep these.\n");
    temp.seed(
        ".gemini/antigravity-cli/settings.json",
        r#"{"permissions": {"allow": ["command(regex:make .*)"]}}"#,
    );
    let mut context = context("antigravity", Protocol::AntigravityStreamJson);
    context.secrets = secrets(&[("GEMINI_API_KEY", "g-secret")]);
    context.mcp_servers = vec![server("docs"), server("search")];
    context.remote_mcp_servers = vec![delegation_endpoint()];
    context.instructions = Some(Instructions {
        text: "Use the docs server.".into(),
        plugin_dir: None,
        plugin_append: None,
    });
    context.model = Some("Gemini 3.8 Flash (Medium)".into());
    // `full`, on a harness that has `by`.
    context.permissions = Some(Permissions {
        by: Some("/usr/local/bin/by".into()),
        ..Permissions::new(Fallback::Allow)
    });
    let plan = provision(&temp, &context);
    golden("antigravity-mcp", &temp, &plan);
    assert!(plan.session.mcp_servers.is_empty() && plan.session.instructions.is_none());
    assert!(plan.session.remote_mcp_servers.is_empty());
    assert_eq!(
        plan.session.model.as_deref(),
        Some("Gemini 3.8 Flash (Medium)")
    );
    assert_eq!(temp.mode(".gemini/config/mcp_config.json"), 0o600);
    let written = plan.permissions.unwrap();
    assert_eq!(written.path, ".gemini/antigravity-cli/settings.json");
    assert!(written.allow.contains(&"mcp(branchyard/*)".to_owned()));

    // A later turn without `search`, the endpoint or instructions, and
    // allowed only Branchyard's delegation commands, removes only what
    // Branchyard installed, its earlier rules included.
    context.installed = installed(&temp.home());
    assert_eq!(
        context.installed.mcp_servers,
        ["docs", "search", "branchyard"]
    );
    context.mcp_servers = vec![server("docs")];
    context.remote_mcp_servers.clear();
    context.instructions = None;
    context.permissions = Some(Permissions {
        rules: vec![PermissionRule {
            tool: "*".into(),
            allow: true,
            delegation_by: Some("/usr/local/bin/by".into()),
        }],
        by: Some("/usr/local/bin/by".into()),
        ..Permissions::new(Fallback::Deny)
    });
    let plan = provision(&temp, &context);
    golden("antigravity-mcp-later", &temp, &plan);
}

#[test]
fn antigravity_rules_follow_the_policy_and_never_touch_a_home_that_is_yours() {
    // Every turn writes the policy's rules again: a send under a stricter
    // policy takes back what an earlier one allowed, and a turn with no
    // policy to translate takes back everything Branchyard wrote.
    let temp = Temp::new();
    let mut context = context("antigravity", Protocol::AntigravityStreamJson);
    context.mcp_servers = vec![server("branchyard")];
    context.permissions = Some(Permissions {
        by: Some("/usr/local/bin/by".into()),
        ..Permissions::new(Fallback::Allow)
    });
    provision(&temp, &context);
    let settings = |temp: &Temp| -> serde_json::Value {
        serde_json::from_str(&temp.read(".gemini/antigravity-cli/settings.json")).unwrap()
    };
    // `full` allows the shell, so every command, which covers `by`, and
    // the file writes agy 1.4.7 headless soft-denies unless a rule allows.
    assert_eq!(
        settings(&temp)["permissions"]["allow"],
        serde_json::json!(["command(*)", "write_file(*)", "mcp(branchyard/*)"])
    );

    // `read-only`: nothing allowed, writes denied.
    context.installed = installed(&temp.home());
    context.permissions = Some(Permissions {
        rules: ["Bash", "run_command", "write_file", "Edit"]
            .iter()
            .map(|tool| PermissionRule {
                tool: (*tool).into(),
                allow: false,
                delegation_by: None,
            })
            .collect(),
        ..Permissions::new(Fallback::Deny)
    });
    let plan = provision(&temp, &context);
    assert_eq!(
        settings(&temp)["permissions"]["allow"],
        serde_json::json!([])
    );
    assert_eq!(
        settings(&temp)["permissions"]["deny"],
        serde_json::json!(["write_file(*)"])
    );
    assert_eq!(plan.permissions.unwrap().deny, ["write_file(*)"]);

    // Nothing to translate: Branchyard's rules go, and the record of them.
    context.installed = installed(&temp.home());
    context.permissions = None;
    let plan = provision(&temp, &context);
    assert_eq!(
        settings(&temp)["permissions"]["deny"],
        serde_json::json!([])
    );
    assert!(plan.permissions.unwrap().is_empty());
    assert_eq!(installed(&temp.home()).permissions, None);

    // A home that is yours keeps your rules: none are planned, and nothing
    // is refused for it.
    let mut context = self::context("antigravity", Protocol::AntigravityStreamJson);
    context.private_home = false;
    context.sandbox = false;
    context.permissions = Some(Permissions::new(Fallback::Allow));
    let plan = branchyard_provision::plan(&context).unwrap();
    assert!(plan.files.is_empty() && plan.permissions.is_none());

    // No plan for any harness passes the CLI's bypass flag.
    assert!(!format!("{plan:?}").contains("dangerously"));
}

#[test]
fn antigravity_takes_an_http_mcp_server_but_not_an_sse_one() {
    let mut context = context("antigravity", Protocol::AntigravityStreamJson);
    context.remote_mcp_servers = vec![RemoteMcpServer {
        transport: RemoteTransport::Sse,
        ..delegation_endpoint()
    }];
    let refused = branchyard_provision::plan(&context).unwrap_err().0;
    assert!(refused.contains("SSE"), "{refused}");
    // An HTTP one needs a private home, as every MCP server does there.
    context.remote_mcp_servers = vec![delegation_endpoint()];
    context.private_home = false;
    context.sandbox = false;
    let refused = branchyard_provision::plan(&context).unwrap_err().0;
    assert!(refused.contains("--isolated"), "{refused}");
    assert!(!refused.contains("turn-token"), "{refused}");
}

#[test]
fn oh_my_pi_gets_its_key_model_thinking_level_and_tool_policies() {
    // omp 18.10.3: provider keys from the environment; the model, thinking
    // level and the per-tool policies a `read-only` policy needs in its
    // config.yml, as a JSON object omp reads; MCP servers and instructions
    // on the ACP session.
    let temp = Temp::new();
    let mut context = context("oh-my-pi", Protocol::Acp);
    context.secrets = secrets(&[("GEMINI_API_KEY", "g-secret"), ("GH_TOKEN", "gh-secret")]);
    context.mcp_servers = vec![server("docs")];
    context.instructions = Some(Instructions {
        text: "Use the docs server.".into(),
        plugin_dir: None,
        plugin_append: None,
    });
    context.model = Some("google/gemini-3.5-flash".into());
    context.effort = Some(Effort::Medium);
    context.permissions = Some(Permissions {
        rules: ["acp:edit", "acp:execute", "acp:fetch"]
            .iter()
            .map(|tool| PermissionRule {
                tool: (*tool).into(),
                allow: false,
                delegation_by: None,
            })
            .collect(),
        ..Permissions::new(Fallback::Deny)
    });
    let plan = provision(&temp, &context);
    golden("oh-my-pi-read-only", &temp, &plan);
    assert_eq!(
        plan.session.model, None,
        "the model is in config.yml, not the session"
    );
    assert_eq!(plan.session.mcp_servers.len(), 1);
    assert_eq!(plan.unused_secrets, ["GH_TOKEN"]);
    assert_eq!(
        plan.permissions.as_ref().unwrap().deny,
        ["write", "edit", "web_search", "browser"]
    );
    let config: serde_json::Value =
        serde_json::from_str(&temp.read(".omp/agent/config.yml")).unwrap();
    assert_eq!(config["modelRoles"]["default"], "google/gemini-3.5-flash");
    assert_eq!(config["defaultThinkingLevel"], "medium");
    assert_eq!(config["tools"]["approval"]["write"], "deny");

    // A later send under `full`, without a model or effort: everything
    // Branchyard wrote is taken back, and a policy of the user's stays.
    temp.seed(
        ".omp/agent/config.yml",
        &serde_json::to_string_pretty(&serde_json::json!({
            "modelRoles": {"default": "google/gemini-3.5-flash"},
            "defaultThinkingLevel": "medium",
            "tools": {"approval": {"write": "deny", "edit": "deny", "browser": "prompt"}},
            "theme": "dark"
        }))
        .unwrap(),
    );
    context.installed = installed(&temp.home());
    context.model = None;
    context.effort = None;
    context.permissions = Some(Permissions::new(Fallback::Allow));
    let plan = provision(&temp, &context);
    let config: serde_json::Value =
        serde_json::from_str(&temp.read(".omp/agent/config.yml")).unwrap();
    assert_eq!(
        config,
        serde_json::json!({
            "modelRoles": {},
            "tools": {"approval": {"browser": "prompt"}},
            "theme": "dark"
        })
    );
    assert!(plan.permissions.as_ref().unwrap().deny.is_empty());

    // A home that is yours: the key in the environment, nothing written,
    // and a model refused with the reason.
    let yours = Temp::new();
    let mut local = self::context("oh-my-pi", Protocol::Acp);
    local.private_home = false;
    local.permissions = Some(Permissions::new(Fallback::Deny));
    let plan = provision(&yours, &local);
    assert!(plan.files.is_empty() && plan.permissions.is_none());
    local.model = Some("gemini-3.5-flash".into());
    let refused = branchyard_provision::plan(&local).unwrap_err();
    assert!(
        refused.0.contains("modelRoles.default") && refused.0.contains("--isolated"),
        "{}",
        refused.0
    );
}

#[test]
fn a_home_that_is_yours_gets_no_files_and_no_secrets() {
    let mut context = context("codex", Protocol::CodexAppServer);
    context.private_home = false;
    context.sandbox = false;
    context.secrets = secrets(&[("OPENAI_API_KEY", "sk-x")]);
    let refused = branchyard_provision::plan(&context).unwrap_err().0;
    assert!(refused.contains("--isolated") && !refused.contains("sk-x"));
    context.secrets.clear();
    context.effort = Some(Effort::Low);
    assert!(branchyard_provision::plan(&context)
        .unwrap_err()
        .0
        .contains("--isolated"));
    let mut context = self::context("antigravity", Protocol::AntigravityStreamJson);
    context.private_home = false;
    context.mcp_servers = vec![server("docs")];
    assert!(branchyard_provision::plan(&context).is_err());
    // A session channel needs no home at all.
    let mut context = self::context("claude-code", Protocol::ClaudeStreamJson);
    context.private_home = false;
    context.mcp_servers = vec![server("docs")];
    context.model = Some("sonnet".into());
    let planned = branchyard_provision::plan(&context).unwrap();
    assert!(planned.files.is_empty());
    assert_eq!(planned.session.mcp_servers, context.mcp_servers);
    // Its MCP file is left to the caller to place for the turn.
    let file = planned.session.mcp_config.unwrap();
    assert_eq!(file.path, None);
    assert!(file.content.contains("/usr/bin/docs-mcp"));
}

#[test]
fn links_in_the_home_are_never_followed() {
    let temp = Temp::new();
    let outside = temp.0.join("worktree");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("auth.json"), "tracked file\n").unwrap();
    let mut context = context("codex", Protocol::CodexAppServer);
    context.secrets = secrets(&[("OPENAI_API_KEY", "sk-link-secret")]);
    let plan = branchyard_provision::plan(&context).unwrap();

    // A linked directory on the way is refused.
    symlink(&outside, temp.home().join(".codex")).unwrap();
    let error = apply(&plan, &temp.home()).unwrap_err().to_string();
    assert!(
        error.contains("symbolic link") && !error.contains("sk-link-secret"),
        "{error}"
    );
    fs::remove_file(temp.home().join(".codex")).unwrap();

    // A linked file is replaced, not written through.
    fs::create_dir_all(temp.home().join(".codex")).unwrap();
    symlink(
        outside.join("auth.json"),
        temp.home().join(".codex/auth.json"),
    )
    .unwrap();
    apply(&plan, &temp.home()).unwrap();
    assert_eq!(
        fs::read_to_string(outside.join("auth.json")).unwrap(),
        "tracked file\n"
    );
    assert!(!fs::symlink_metadata(temp.home().join(".codex/auth.json"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(temp.read(".codex/auth.json").contains("sk-link-secret"));
}

#[test]
fn an_unparseable_user_file_is_refused_and_kept() {
    let temp = Temp::new();
    temp.seed(".gemini/settings.json", "{ this is not json");
    let mut context = context("gemini-cli", Protocol::Acp);
    context.model = Some("m".into());
    let error = apply(&branchyard_provision::plan(&context).unwrap(), &temp.home()).unwrap_err();
    assert!(error.to_string().contains("not valid JSON"));
    assert_eq!(temp.read(".gemini/settings.json"), "{ this is not json");
}

/// Everything a plan writes or sets, as text.
fn everything(plan: &Plan) -> String {
    format!(
        "{:?} {:?} {:?}",
        plan.files
            .iter()
            .map(|f| format!("{} {:?}", f.path, f.edits))
            .collect::<Vec<_>>(),
        plan.env
            .iter()
            .map(|e| format!("{}={}", e.name, e.value))
            .collect::<Vec<_>>(),
        plan.session
    )
}

#[test]
fn no_plan_turns_approvals_or_the_sandbox_off() {
    // Scion launches Claude Code with --dangerously-skip-permissions and
    // Codex with --dangerously-bypass-approvals-and-sandbox, and seeds
    // approval_policy = "never", "yolo": true and HERMES_YOLO_MODE.
    // Branchyard routes every approval; no provisioned setting may undo it.
    let forbidden = [
        "bypasspermissions",
        "defaultmode",
        "approval_policy",
        "sandbox_mode",
        "danger",
        "yolo",
        "skip-permissions",
        "accept_hooks",
    ];
    let every_secret = secrets(&[
        ("ANTHROPIC_API_KEY", "a"),
        ("OPENAI_API_KEY", "b"),
        ("GEMINI_API_KEY", "c"),
        ("GH_TOKEN", "d"),
    ]);
    for provisioner in provisioners() {
        for protocol in [
            Protocol::ClaudeStreamJson,
            Protocol::CodexAppServer,
            Protocol::Acp,
            Protocol::AntigravityStreamJson,
        ] {
            let mut context = context(provisioner.harness(), protocol);
            context.secrets = every_secret.clone();
            context.mcp_servers = vec![server("docs")];
            context.instructions = Some(Instructions {
                text: "rules".into(),
                plugin_dir: None,
                plugin_append: None,
            });
            for (model, effort, telemetry) in [
                (None, None, None),
                (Some("m".to_owned()), None, None),
                (None, Some(Effort::High), None),
                (None, None, self::telemetry("http://127.0.0.1:4317")),
            ] {
                context.model = model;
                context.effort = effort;
                context.telemetry = telemetry;
                if let Ok(plan) = branchyard_provision::plan(&context) {
                    let text = everything(&plan).to_lowercase();
                    for word in forbidden {
                        assert!(
                            !text.contains(word),
                            "{} plans {word}: {text}",
                            provisioner.harness()
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn every_scion_provisioner_is_translated_or_explained() {
    use branchyard_controls::harness;
    let vendored: Vec<String> =
        fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/scion/harnesses"))
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.path().join("provision.py").is_file())
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
    assert_eq!(vendored.len(), 9);
    for directory in &vendored {
        let ported = provisioners().iter().find(|p| p.scion() == Some(directory));
        let explained = NOT_PORTED.iter().any(|(d, _)| d == directory);
        assert!(ported.is_some() != explained, "{directory}");
        let registered = harness::from_scion(directory).expect("mapped in the registry");
        match ported {
            Some(p) => {
                assert_eq!(p.harness(), registered.id);
                assert!(
                    branchyard_harness::profiles::default_for(p.harness()).is_some(),
                    "{} has no profile",
                    p.harness()
                );
            }
            None => assert!(branchyard_harness::profiles::default_for(registered.id).is_none()),
        }
    }
    assert_eq!(for_harness("pi").harness(), "*");
}

#[test]
fn plans_never_show_secret_values_in_debug_output() {
    let mut context = context("codex", Protocol::CodexAppServer);
    context.secrets = secrets(&[("CODEX_API_KEY", "sk-debug-secret")]);
    let plan = branchyard_provision::plan(&context).unwrap();
    assert!(!format!("{plan:?} {context:?}").contains("sk-debug-secret"));
}

#[test]
fn antigravity_takes_the_key_as_gemini_api_key_and_sets_its_model_provider() {
    // Checked against agy 1.3.3: a GOOGLE_API_KEY has no effect, and a
    // GEMINI_API_KEY none without `modelProvider: "gemini"` in its settings,
    // which otherwise asks for a Google sign-in. Branchyard sets both in the
    // private home every secret needs, and leaves the rest of the settings
    // alone.
    let temp = Temp::new();
    temp.seed(
        ".gemini/antigravity-cli/settings.json",
        "{\"permissions\": {\"allow\": [\"Read\"]}}\n",
    );
    let mut context = context("antigravity", Protocol::AntigravityStreamJson);
    context.secrets = secrets(&[("GOOGLE_API_KEY", "g-secret")]);
    let plan = provision(&temp, &context);
    let names: Vec<&str> = plan.env.iter().map(|v| v.name.as_str()).collect();
    assert_eq!(names, ["GEMINI_API_KEY"]);
    let settings: serde_json::Value =
        serde_json::from_str(&temp.read(".gemini/antigravity-cli/settings.json")).unwrap();
    assert_eq!(settings["modelProvider"], "gemini");
    assert_eq!(settings["permissions"]["allow"][0], "Read");
}

// Provider logins (`branchyard_provision::logins`): the harness reaches its
// model through another provider with that provider's key, as round 8 ran
// each of these harnesses on Z.ai (25 October 2026).

const ZAI_KEY: &str = "zai-test-0123456789abcdef";

/// A context logged in to `provider` with its key, and `more` secrets.
fn logged_in(harness: &str, protocol: Protocol, provider: &str, more: &[(&str, &str)]) -> Context {
    let mut context = context(harness, protocol);
    context.login = Some(provider.into());
    context.secrets = secrets(&[("ZAI_API_KEY", ZAI_KEY)]);
    context.secrets.extend(secrets(more));
    context
}

/// Nothing a plan holds shows the key except the files and variables
/// marked secret, and every file holding it is 0600.
fn key_only_where_secret(plan: &Plan, temp: &Temp) {
    for var in &plan.env {
        assert!(var.secret || !var.value.contains(ZAI_KEY), "{}", var.name);
    }
    assert!(!format!("{plan:?}").contains(ZAI_KEY));
    for (path, content) in files(&temp.home()) {
        if content.contains(ZAI_KEY) {
            assert_eq!(temp.mode(&path), 0o600, "{path}");
        }
    }
}

#[test]
fn claude_code_on_zai_gets_the_token_through_its_helper_and_the_endpoint() {
    // An Anthropic key stored for Claude Code earlier is set aside: the
    // login decides, and the record says the key went unused.
    let temp = Temp::new();
    temp.seed(".claude/settings.json", "{\"theme\": \"dark\"}\n");
    let context = logged_in(
        "claude-code",
        Protocol::ClaudeStreamJson,
        "zai",
        &[("ANTHROPIC_API_KEY", ANTHROPIC_KEY), ("GH_TOKEN", "t")],
    );
    let plan = provision(&temp, &context);
    golden("claude-code-zai", &temp, &plan);
    assert_eq!(plan.auth.as_deref(), Some("zai"));
    // The login's model, on the command line too, since nothing named one.
    assert_eq!(plan.session.model.as_deref(), Some("glm-4.6"));
    let key_file = ".branchyard/credentials/anthropic-api-key";
    assert_eq!(temp.read(key_file), ZAI_KEY);
    assert_eq!(
        plan.secrets,
        [branchyard_provision::Delivery {
            secret: "ZAI_API_KEY".into(),
            via: Via::Helper {
                path: key_file.into(),
                setting: "apiKeyHelper in .claude/settings.json".into()
            },
            tool_env: false,
        }]
    );
    assert_eq!(plan.unused_secrets, ["GH_TOKEN", "ANTHROPIC_API_KEY"]);
    key_only_where_secret(&plan, &temp);
    // A model the run names wins over the login's.
    let mut named = context.clone();
    named.installed = installed(&temp.home());
    named.model = Some("glm-5.3".into());
    let plan = provision(&temp, &named);
    assert_eq!(plan.session.model.as_deref(), Some("glm-5.3"));
}

#[test]
fn claude_code_takes_a_gateway_token_and_base_url_given_as_secrets() {
    // `--secret ANTHROPIC_AUTH_TOKEN --secret ANTHROPIC_BASE_URL`: a login,
    // not unused secrets (round 8 found them reported unused and the turn
    // failing `Not logged in`).
    let temp = Temp::new();
    let mut context = context("claude-code", Protocol::ClaudeStreamJson);
    context.secrets = secrets(&[
        ("ANTHROPIC_AUTH_TOKEN", ZAI_KEY),
        ("ANTHROPIC_BASE_URL", "https://gateway.example/anthropic"),
    ]);
    let plan = provision(&temp, &context);
    assert_eq!(plan.auth.as_deref(), Some("auth-token"));
    assert!(plan.unused_secrets.is_empty(), "{:?}", plan.unused_secrets);
    assert_eq!(
        temp.read(".branchyard/credentials/anthropic-api-key"),
        ZAI_KEY
    );
    let base = plan
        .env
        .iter()
        .find(|v| v.name == "ANTHROPIC_BASE_URL")
        .unwrap();
    assert_eq!(base.value, "https://gateway.example/anthropic");
    // Not the variable itself: the helper.
    assert!(plan.env.iter().all(|v| v.name != "ANTHROPIC_AUTH_TOKEN"));
    // With the helper, Claude Code must not be told the host manages it.
    assert!(plan
        .env
        .iter()
        .all(|v| v.name != "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST"));
    key_only_where_secret(&plan, &temp);
}

#[test]
fn qwen_code_on_zai_gets_the_three_variables_it_logs_in_from() {
    let temp = Temp::new();
    let context = logged_in("qwen-code", Protocol::Acp, "zai", &[]);
    let plan = provision(&temp, &context);
    golden("qwen-code-zai", &temp, &plan);
    let env: Vec<(&str, &str)> = plan
        .env
        .iter()
        .map(|v| (v.name.as_str(), v.value.as_str()))
        .collect();
    assert_eq!(
        env,
        [
            ("OPENAI_API_KEY", ZAI_KEY),
            ("OPENAI_MODEL", "glm-4.5-air"),
            (
                "QWEN_CODE_SYSTEM_DEFAULTS_PATH",
                "/branchyard/home/.qwen/branchyard/system-defaults.json"
            ),
            ("OPENAI_BASE_URL", "https://api.z.ai/api/coding/paas/v4"),
        ]
    );
    // ACP has no model parameter: the variable carries it.
    assert!(plan.session.model.is_none());
    key_only_where_secret(&plan, &temp);
}

#[test]
fn codex_on_zai_gets_a_provider_of_its_own_and_the_key_in_its_variable() {
    let temp = Temp::new();
    temp.seed(
        ".codex/config.toml",
        "model = \"gpt-5.6-sol\"\nmodel_provider = \"openai\"\n\n\
         [projects.\"/workspace\"]\ntrust_level = \"trusted\"\n",
    );
    // An OpenAI key given too is set aside: no auth.json is written.
    let context = logged_in(
        "codex",
        Protocol::CodexAppServer,
        "zai",
        &[("OPENAI_API_KEY", "sk-openai-test")],
    );
    let plan = provision(&temp, &context);
    golden("codex-zai", &temp, &plan);
    assert!(!temp.home().join(".codex/auth.json").exists());
    assert_eq!(plan.session.model.as_deref(), Some("glm-4.6"));
    let config = temp.read(".codex/config.toml");
    assert_eq!(config.matches("model_provider = ").count(), 1, "{config}");
    assert!(config.contains("model_provider = \"zai\""), "{config}");
    assert!(
        config.contains(
            "base_url = \"https://api.z.ai/api/v1\"\nenv_key = \"ZAI_API_KEY\"\n\
             wire_api = \"responses\""
        ),
        "{config}"
    );
    assert!(config.contains("[projects.\"/workspace\"]"), "{config}");
    assert_eq!(plan.unused_secrets, ["OPENAI_API_KEY"]);
    key_only_where_secret(&plan, &temp);
    // The model gateway wins over a login: it holds the keys.
    let mut gateway = context.clone();
    gateway.installed = installed(&temp.home());
    gateway.model_gateway = Some(branchyard_provision::models::ModelGateway {
        url: "http://127.0.0.1:41100".into(),
        anthropic: false,
        openai: true,
        genai: false,
        business_ai_code: false,
    });
    let plan = branchyard_provision::plan(&gateway).unwrap();
    assert_ne!(plan.auth.as_deref(), Some("zai"));
}

#[test]
fn pi_on_zai_gets_its_key_and_model_and_other_keys_are_set_aside() {
    let temp = Temp::new();
    let context = logged_in("pi", Protocol::PiRpc, "zai", &[("GEMINI_API_KEY", "g")]);
    let plan = provision(&temp, &context);
    golden("pi-zai", &temp, &plan);
    assert_eq!(plan.session.model.as_deref(), Some("zai/glm-5.3-flash"));
    assert_eq!(plan.unused_secrets, ["GEMINI_API_KEY"]);
    key_only_where_secret(&plan, &temp);
}

#[test]
fn a_login_without_its_key_is_refused_with_how_to_store_it() {
    let mut context = context("claude-code", Protocol::ClaudeStreamJson);
    context.login = Some("zai".into());
    context.secrets = secrets(&[("ANTHROPIC_API_KEY", ANTHROPIC_KEY)]);
    let refused = branchyard_provision::plan(&context).unwrap_err().0;
    assert_eq!(
        refused,
        "claude-code's zai login needs the secret ZAI_API_KEY; store it with `by harnesses \
         login claude-code --provider zai`"
    );
    // Without the login, the same secrets log in as they always did.
    context.login = None;
    assert_eq!(
        branchyard_provision::plan(&context)
            .unwrap()
            .auth
            .as_deref(),
        Some("api-key")
    );
}

#[test]
fn every_login_provisions_for_its_harness_in_a_private_home() {
    for login in branchyard_provision::logins::LOGINS {
        let profile = branchyard_harness::profiles::default_for(login.harness)
            .unwrap_or_else(|| panic!("{} has no profile", login.harness));
        let mut context = context(login.harness, profile.protocol);
        context.login = Some(login.provider.into());
        context.secrets = secrets(&[(login.key, "k")]);
        let plan = branchyard_provision::plan(&context)
            .unwrap_or_else(|e| panic!("{} {}: {e}", login.harness, login.provider));
        let what = format!("{} {}", login.harness, login.provider);
        assert_eq!(plan.auth.as_deref(), Some(login.provider), "{what}");
        assert!(
            plan.secrets.iter().any(|d| d.secret == login.key),
            "{what}: {:?}",
            plan.secrets
        );
        assert!(plan.unused_secrets.is_empty(), "{what}");
        for (name, value) in login.env {
            match value {
                branchyard_provision::logins::Value::Key => assert!(
                    plan.env.iter().any(|v| v.name == *name && v.secret)
                        || plan.files.iter().any(|f| f.secret),
                    "{what}: {name}"
                ),
                branchyard_provision::logins::Value::Text(text) => assert!(
                    plan.env
                        .iter()
                        .any(|v| v.name == *name && v.value == *text && !v.secret),
                    "{what}: {name}"
                ),
            }
        }
    }
}

#[test]
fn gemini_cli_and_antigravity_on_genai_gateway_write_gateway_settings_and_otlp_http() {
    let temp = Temp::new();
    let mut gem = context("gemini-cli", Protocol::Acp);
    gem.model_gateway = Some(branchyard_provision::models::ModelGateway {
        url: "http://127.0.0.1:42100".into(),
        anthropic: false,
        openai: false,
        genai: true,
        business_ai_code: false,
    });
    gem.telemetry = Some(Telemetry {
        enabled: true,
        endpoint: Some("http://127.0.0.1:42100/otlp".into()),
        protocol: Some("http/protobuf".into()),
        bearer_token_env: None,
    });
    let gem_plan = provision(&temp, &gem);
    assert!(!gem_plan.session.skip_acp_auth);
    let gem_settings: serde_json::Value =
        serde_json::from_str(&temp.read(".gemini/settings.json")).unwrap();
    assert_eq!(
        gem_settings["security"]["auth"]["selectedType"],
        "gemini-api-key"
    );
    assert_eq!(gem_settings["telemetry"]["otlpProtocol"], "http");
    assert_eq!(gem_settings["telemetry"]["logPrompts"], false);

    let agy_temp = Temp::new();
    agy_temp.seed(
        ".gemini/antigravity-cli/settings.json",
        r#"{"modelProvider": "gemini", "permissions": {"allow": ["command(*)"]}}"#,
    );
    let mut agy = context("antigravity", Protocol::Acp);
    agy.model_gateway = Some(branchyard_provision::models::ModelGateway {
        url: "http://127.0.0.1:42100/".into(),
        anthropic: false,
        openai: false,
        genai: true,
        business_ai_code: false,
    });
    agy.telemetry = Some(Telemetry {
        enabled: true,
        endpoint: Some("http://127.0.0.1:42100/otlp".into()),
        protocol: Some("http/protobuf".into()),
        bearer_token_env: None,
    });
    let agy_plan = provision(&agy_temp, &agy);
    assert!(agy_plan.session.skip_acp_auth);
    for rel in [
        ".gemini/antigravity-cli/settings.json",
        ".gemini/antigravity-acp/settings.json",
    ] {
        let parsed: serde_json::Value = serde_json::from_str(&agy_temp.read(rel)).unwrap();
        assert!(parsed.get("modelProvider").is_none(), "{rel}: {parsed}");
        assert_eq!(parsed["auth"]["type"], "gateway", "{rel}");
        assert_eq!(parsed["gateway"]["enabled"], true, "{rel}");
        assert_eq!(
            parsed["gateway"]["url"], "http://127.0.0.1:42100/genai",
            "{rel}"
        );
        assert_eq!(parsed["gateway"]["wireProtocol"], "genai", "{rel}");
    }
    let env: BTreeMap<_, _> = agy_plan
        .env
        .iter()
        .map(|e| (e.name.as_str(), e.value.as_str()))
        .collect();
    assert_eq!(env["OTEL_EXPORTER_OTLP_PROTOCOL"], "http/protobuf");
    assert_eq!(
        env["OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"],
        "http://127.0.0.1:42100/otlp/v1/logs"
    );
    assert_eq!(env["OTEL_LOG_USER_PROMPTS"], "0");
}
