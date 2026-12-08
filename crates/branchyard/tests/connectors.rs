//! Connectors through the engine with a fake packager and the fake ACP
//! agent: a granted branch's harness finds its packages, index, gateway
//! URL and a 0600 token signed for its turn; a branch without a grant gets
//! none; a connector the gateway does not serve fails the turn by name; a
//! delegated child's grant is only ever narrower than its parent's; and
//! the gateway's audit log becomes `connector_call` events; two or more
//! granted connectors also get Anvil's composite, and a composite that
//! cannot be written is a warning, not the turn's failure. Hermetic: no
//! gateway runs and nothing is called.

#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::unwrap_used
)] // tests: a panic is the failure report
use crate::common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use branchyard::connectors::{self, Bundle, Gateway, GrantEntry, Packager};
use branchyard::{
    Activity, BranchStatus, Budget, Envelope, Error, Policy, Provisioning, Spawn, TaskOptions,
};
use common::{fake_agent, stored_record, text, Fixture};

const URL: &str = "http://127.0.0.1:9/mcp";

/// Serves the bundles it names; packages each as a SKILL.md naming it, and
/// indexes a grant by listing its entries.
#[derive(Debug, Default)]
struct FakePackager {
    bundles: Vec<&'static str>,
    packaged: AtomicUsize,
    composed: AtomicUsize,
    /// Fail `compose`, as an Anvil without `connectors compose` does.
    cannot_compose: bool,
    /// Bumped to have the gateway serve another bundle under each id: the
    /// hash gains a suffix, as a republished bundle's would change.
    generation: AtomicUsize,
}

impl Packager for FakePackager {
    fn served(&self) -> Result<Vec<Bundle>, String> {
        Ok(self
            .bundles
            .iter()
            .map(|id| Bundle {
                id: (*id).to_owned(),
                path: PathBuf::from(format!("/bundles/{id}")),
                hash: match self.generation.load(Ordering::SeqCst) {
                    0 => format!("hash-{}", id.replace('/', "-")),
                    n => format!("hash-{}-{n}", id.replace('/', "-")),
                },
            })
            .collect())
    }

    fn package(&self, bundle: &Bundle, out: &Path) -> Result<(), String> {
        self.packaged.fetch_add(1, Ordering::SeqCst);
        fs::create_dir_all(out.join("bin")).unwrap();
        fs::write(out.join("SKILL.md"), format!("# {}\n", bundle.id)).unwrap();
        fs::write(out.join("bin").join(&bundle.id), "#!/bin/sh\n").unwrap();
        Ok(())
    }

    fn index(&self, grants: &Path, bundles: &[Bundle], out: &Path) -> Result<(), String> {
        let grants: Vec<GrantEntry> =
            serde_json::from_str(&fs::read_to_string(grants).unwrap()).unwrap();
        let mut text = String::from("# Connectors\n");
        for bundle in bundles {
            text.push_str(&format!("- {}: {}/SKILL.md\n", bundle.id, bundle.id));
        }
        text.push_str(&format!("grants: {}\n", connectors_text(&grants)));
        fs::write(out, text).map_err(|e| e.to_string())
    }

    fn compose(&self, bundles: &[Bundle], packages: &Path, out: &Path) -> Result<(), String> {
        self.composed.fetch_add(1, Ordering::SeqCst);
        if self.cannot_compose {
            fs::create_dir_all(out).unwrap();
            fs::write(out.join("partial"), "").unwrap();
            return Err("error: unknown command 'compose'".into());
        }
        // The packages are placed before the composite is asked for.
        for bundle in bundles {
            assert!(
                packages.join(&bundle.id).join("SKILL.md").is_file(),
                "{bundle:?}"
            );
        }
        fs::create_dir_all(out).unwrap();
        let ids: Vec<&str> = bundles.iter().map(|b| b.id.as_str()).collect();
        fs::write(
            out.join("SKILL.md"),
            format!("compose: {}\n", ids.join(" ")),
        )
        .map_err(|e| e.to_string())
    }
}

fn connectors_text(grants: &[GrantEntry]) -> String {
    grants
        .iter()
        .map(|g| g.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

fn gateway(f: &Fixture, bundles: &[&'static str]) -> Arc<FakePackager> {
    let packager = Arc::new(FakePackager {
        bundles: bundles.to_vec(),
        ..FakePackager::default()
    });
    f.yard
        .use_connectors(Gateway::local(&f.yard, URL, packager.clone()).expect("a local gateway"));
    packager
}

fn granted(f: &Fixture, grants: &[&str]) -> TaskOptions {
    TaskOptions {
        isolated: true,
        provision: Some(Provisioning {
            connectors: grants
                .iter()
                .map(|g| GrantEntry::parse(g).unwrap())
                .collect(),
            ..Provisioning::default()
        }),
        policy: Policy::allow_all(),
        ..f.options()
    }
}

fn jwks(f: &Fixture) -> serde_json::Value {
    let path = f.root.join(".branchyard/gateway/jwks.json");
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// The first line after `marker` in `said`.
fn after<'a>(said: &'a str, marker: &str) -> &'a str {
    said.split(marker)
        .nth(1)
        .unwrap_or_else(|| panic!("no {marker} in {said}"))
        .lines()
        .next()
        .unwrap()
        .trim()
}

#[test]
fn a_granted_turn_gets_packages_an_index_and_a_signed_token() {
    let f = Fixture::new();
    let packager = gateway(&f, &["github", "linear"]);
    let branch = f
        .task(
            "SH echo url=$ANVIL_GATEWAY_URL\n\
             SH stat -c 'mode=%a' \"$ANVIL_GATEWAY_TOKEN_FILE\"\n\
             SH echo token=$(cat \"$ANVIL_GATEWAY_TOKEN_FILE\")\n\
             SH ls \"$HOME/.branchyard/connectors\" | tr '\\n' ' ' | sed 's/^/placed=/'; echo\n\
             SH cat \"$HOME/.branchyard/connectors/INDEX.md\"\n\
             SH cat \"$HOME/.branchyard/connectors/github/SKILL.md\"",
        )
        .options(TaskOptions {
            budget: Budget {
                max_duration: Some(Duration::from_secs(120)),
                ..Budget::default()
            },
            ..granted(&f, &["github:read:issues.*"])
        })
        .name("granted")
        .run()
        .unwrap();
    let events = branch.events().unwrap();
    assert_eq!(branch.info().status, BranchStatus::NoChanges, "{events:?}");
    let said = text(&events);
    // The harness reaches the gateway through its turn's effect-ledger
    // proxy on loopback (docs/effects.md); the token's audience stays the
    // gateway's own URL.
    let given = after(&said, "url=");
    assert!(
        given.starts_with("http://127.0.0.1:") && given.ends_with("/mcp") && given != URL,
        "{given}"
    );
    assert_eq!(after(&said, "mode="), "600");
    // Only the granted connector is placed, with the index.
    assert_eq!(after(&said, "placed="), "INDEX.md github");
    assert!(said.contains("- github: github/SKILL.md"), "{said}");
    assert!(said.contains("grants: github:read:issues.*"), "{said}");
    assert!(said.contains("# github"), "{said}");

    // The token verifies against the yard's public keys, with the
    // contract's claims.
    let token = after(&said, "token=");
    let claims = connectors::keys::verify(&jwks(&f), token).expect("a valid token");
    let issuer = claims["iss"].as_str().unwrap();
    assert!(issuer.starts_with("branchyard:local:"), "{claims}");
    assert_eq!(claims["aud"], URL);
    assert!(claims["sub"].as_str().unwrap().starts_with("local:"));
    assert_eq!(claims["by_tenant"], "local");
    assert_eq!(claims["by_branch"], "granted");
    assert_eq!(claims["by_turn"], "1");
    assert_eq!(
        claims["by_grants"],
        serde_json::json!([{"connector": "github", "operations": ["issues.*"],
                            "mode": "read"}])
    );
    // A turn's token is never a connect token: the gateway refuses it at
    // its connect routes.
    assert!(claims.get("by_purpose").is_none(), "{claims}");
    let (iat, exp) = (
        claims["iat"].as_u64().unwrap(),
        claims["exp"].as_u64().unwrap(),
    );
    // At most the turn's deadline (two minutes), never over an hour.
    assert!(exp > iat && exp <= iat + 121, "{claims}");
    assert!(!claims["jti"].as_str().unwrap().is_empty());

    // Recorded by name; the token file is gone once the turn ended.
    let provisioned = events
        .iter()
        .find_map(|e| match &e.activity {
            Activity::Provisioned {
                connectors,
                env,
                files,
                ..
            } => Some((connectors.clone(), env.clone(), files.clone())),
            _ => None,
        })
        .expect("a provisioned event");
    assert_eq!(provisioned.0, ["github"]);
    assert!(provisioned.1.contains(&"ANVIL_GATEWAY_URL".to_owned()));
    assert!(provisioned
        .1
        .contains(&"ANVIL_GATEWAY_TOKEN_FILE".to_owned()));
    assert!(provisioned
        .2
        .contains(&".branchyard/gateway-token".to_owned()));
    let home = PathBuf::from(stored_record(&f.root, "granted")["home"].as_str().unwrap());
    assert!(!home.join(".branchyard/gateway-token").exists());
    assert!(home.join(".branchyard/connectors/INDEX.md").is_file());
    // The tool tree lists the connector and carries the rules the
    // connectors' line used to; its `connectors` link reaches the package.
    let tools = home.join(".branchyard/tools");
    let index = fs::read_to_string(tools.join("INDEX.md")).unwrap();
    assert!(index.contains("- github"), "{index}");
    assert!(index.contains("X-Branchyard-Decision-Key"), "{index}");
    assert!(tools.join("connectors/github/SKILL.md").is_file());
    // The yard's key is private.
    let key = f.root.join(".branchyard/gateway/key");
    assert_eq!(
        fs::metadata(&key).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // A second turn reuses the cached package and signs a new token.
    let again = branch
        .send(
            "SH echo token=$(cat \"$ANVIL_GATEWAY_TOKEN_FILE\")",
            TaskOptions {
                policy: Policy::allow_all(),
                ..TaskOptions::default()
            },
        )
        .unwrap();
    let said = text(&again.events().unwrap());
    let tokens: Vec<&str> = said
        .split("token=")
        .skip(1)
        .map(|t| t.lines().next().unwrap().trim())
        .collect();
    assert_eq!(tokens.len(), 2, "{said}");
    assert_ne!(tokens[0], tokens[1], "a new token per turn");
    let last = tokens[1];
    let claims = connectors::keys::verify(&jwks(&f), last).unwrap();
    assert_eq!(claims["by_turn"], "2");
    assert_eq!(
        packager.packaged.load(Ordering::SeqCst),
        1,
        "cached by bundle hash"
    );
}

/// A store with the bundle's package is linked into the home, not
/// packaged or copied; a store without it, or a provider that cannot see
/// the store, leaves the copy path as before.
#[test]
fn a_connector_the_store_has_is_linked_and_the_copy_path_stays_the_fallback() {
    use branchyard::toolstore::ToolStore;
    let f = Fixture::new();
    let packager = gateway(&f, &["github", "linear"]);
    let store = f.dir.join("tool-store");
    let entry = |id: &str, from: &str| {
        let dir = store.join(format!("connectors/{id}@hash-{id}"));
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::write(dir.join("SKILL.md"), format!("# {id} from {from}\n")).unwrap();
        dir
    };
    let github = entry("github", "the store");
    f.yard.use_tool_store(ToolStore::new(&store));
    let run = |name: &str| {
        f.task(
            "SH cat \"$HOME/.branchyard/connectors/github/SKILL.md\"\n\
             SH cat \"$HOME/.branchyard/connectors/linear/SKILL.md\"",
        )
        .options(TaskOptions {
            name: Some(name.into()),
            ..granted(&f, &["github:read", "linear:read"])
        })
        .run()
        .unwrap()
    };
    let branch = run("linked");
    let said = text(&branch.events().unwrap());
    assert!(said.contains("# github from the store"), "{said}");
    // Linear is not in the store: packaged and copied.
    assert!(said.contains("# linear\n"), "{said}");
    assert_eq!(packager.packaged.load(Ordering::SeqCst), 1);
    let home = PathBuf::from(stored_record(&f.root, "linked")["home"].as_str().unwrap());
    let connectors = home.join(".branchyard/connectors");
    assert_eq!(fs::read_link(connectors.join("github")).unwrap(), github);
    assert!(fs::symlink_metadata(connectors.join("linear"))
        .unwrap()
        .is_dir());
    // The tool tree finds the linked package through its own link.
    let tools = home.join(".branchyard/tools");
    assert!(fs::read_to_string(tools.join("INDEX.md"))
        .unwrap()
        .contains("- github"));
    assert!(tools.join("connectors/github/SKILL.md").is_file());
    // A bundle that changed is another entry: the old one is not used.
    fs::rename(&github, store.join("connectors/github@hash-old")).unwrap();
    let again = run("changed");
    let said = text(&again.events().unwrap());
    assert!(said.contains("# github\n"), "{said}");
    let home = PathBuf::from(stored_record(&f.root, "changed")["home"].as_str().unwrap());
    assert!(
        fs::symlink_metadata(home.join(".branchyard/connectors/github"))
            .unwrap()
            .is_dir()
    );
}

#[test]
fn a_connect_token_names_the_person_for_the_connect_routes_only() {
    let f = Fixture::new();
    let gw = Gateway::local(&f.yard, URL, Arc::new(FakePackager::default())).unwrap();
    // Asked for an hour, it still lives at most ten minutes.
    let token = gw
        .connect_token(None, Duration::from_secs(3600))
        .expect("a connect token");
    let claims = connectors::keys::verify(&jwks(&f), &token).expect("a valid token");
    assert_eq!(claims["by_purpose"], "connect");
    assert_eq!(claims["by_purpose"], connectors::keys::CONNECT_PURPOSE);
    assert_eq!(claims["by_grants"], serde_json::json!([]));
    assert_eq!(claims["by_branch"], "");
    assert_eq!(claims["by_turn"], "");
    assert_eq!(claims["aud"], URL);
    assert!(claims["sub"].as_str().unwrap().starts_with("local:"));
    let (iat, exp) = (
        claims["iat"].as_u64().unwrap(),
        claims["exp"].as_u64().unwrap(),
    );
    assert!(
        exp > iat && exp - iat <= connectors::CONNECT_TTL.as_secs(),
        "{claims}"
    );
    let named = gw
        .connect_token(Some("local:ada"), Duration::from_secs(60))
        .unwrap();
    let named = connectors::keys::verify(&jwks(&f), &named).unwrap();
    assert_eq!(named["sub"], "local:ada");
    // A person's granted token (a call Branchyard makes as them) is a tool
    // caller, not a connect token.
    let granted = gw
        .person_token_granted(vec![GrantEntry::read("github")], Duration::from_secs(60))
        .unwrap();
    let granted = connectors::keys::verify(&jwks(&f), &granted).unwrap();
    assert!(granted.get("by_purpose").is_none(), "{granted}");
}

#[test]
fn the_token_never_reaches_the_log_or_the_record_and_the_index_is_in_the_instructions() {
    let f = Fixture::new();
    gateway(&f, &["github"]);
    let branch = f
        .task("SHOW_INSTRUCTIONS")
        .options(granted(&f, &["github"]))
        .name("quiet")
        .run()
        .unwrap();
    let events = branch.events().unwrap();
    let said = text(&events);
    // The connectors' line is gone from the instructions; the tools line
    // rides with the prompt (the engine tests read it there).
    assert!(!said.contains("Connectors (github)"), "{said}");
    let log = serde_json::to_string(&events).unwrap();
    let record = stored_record(&f.root, "quiet").to_string();
    // A token is three base64url parts; neither the log nor the record
    // holds anything signed with the key.
    for text in [&log, &record] {
        assert!(!text.contains("eyJhbGciOiJFZERTQSI"), "{text}");
    }
}

/// The rules a settings file holds under `permissions.<list>`.
fn rules_in(settings: &serde_json::Value, list: &str) -> Vec<String> {
    settings["permissions"][list]
        .as_array()
        .into_iter()
        .flatten()
        .map(|rule| rule.as_str().unwrap().to_owned())
        .collect()
}

/// A delegated, granted turn on Antigravity's headless stream profile,
/// whose driver has no session channel (its default, `agy acp`, takes the
/// servers and instructions on the session and asks before each tool, so
/// the profile is named): the delegation server goes into its `mcp_config.json`, the
/// skill and the connectors' line into its `GEMINI.md`, the gateway's
/// variables onto its process, and the branch's policy (`full`) becomes the
/// CLI's permission rules, recorded with the turn. The command is a shell
/// that keeps its environment and exits, so the turn fails after its
/// provisioning, which is what is checked.
#[test]
fn antigravity_gets_its_grant_the_delegation_tools_and_its_policy_as_rules() {
    let f = Fixture::new();
    gateway(&f, &["github"]);
    let script = "env > \"$HOME/agy-env.txt\"; exit 0";
    let branch = f
        .task("go")
        .options(TaskOptions {
            harness: Some("antigravity-stream-json".into()),
            command: Some(vec!["/bin/sh".into(), "-c".into(), script.into()]),
            unapproved_tools: true,
            delegation: Some(Envelope::default()),
            delegation_server: Some(vec![fake_agent().display().to_string()]),
            delegation_cli: Some(fake_agent().to_path_buf()),
            ..granted(&f, &["github"])
        })
        .name("agy")
        .run()
        .unwrap();
    assert!(
        matches!(branch.info().status, BranchStatus::Failed { .. }),
        "{:?}",
        branch.info().status
    );
    let home = PathBuf::from(stored_record(&f.root, "agy")["home"].as_str().unwrap());
    let read = |path: &str| fs::read_to_string(home.join(path)).unwrap();

    // The delegation server, its turn's token among its variables, in a
    // file only this user reads.
    let config: serde_json::Value =
        serde_json::from_str(&read(".gemini/config/mcp_config.json")).unwrap();
    let server = &config["mcpServers"]["branchyard"];
    assert_eq!(
        server["command"],
        fake_agent().display().to_string(),
        "{config}"
    );
    assert!(
        server["env"]["BRANCHYARD_DELEGATION"].is_string(),
        "{config}"
    );
    let mode = fs::metadata(home.join(".gemini/config/mcp_config.json"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    // The grant: the package, and the gateway's variables on the process.
    assert!(home
        .join(".branchyard/connectors/github/SKILL.md")
        .is_file());
    let env = read("agy-env.txt");
    for var in [
        "ANVIL_GATEWAY_URL=http://",
        "ANVIL_GATEWAY_TOKEN_FILE=",
        "BRANCHYARD_DELEGATION=",
    ] {
        assert!(env.contains(var), "{var} missing from {env}");
    }

    // The skill, in the CLI's instructions; the connectors have no line of
    // their own now, the tool tree lists them.
    let instructions = read(".gemini/GEMINI.md");
    assert!(
        !instructions.contains("Connectors (github)"),
        "{instructions}"
    );
    assert!(instructions.contains("by spawn"), "{instructions}");

    // `full` as the CLI's rules: every command, which covers `by`, and the
    // delegation tools.
    let settings: serde_json::Value =
        serde_json::from_str(&read(".gemini/antigravity-cli/settings.json")).unwrap();
    let allow = rules_in(&settings, "allow");
    for rule in ["command(*)", "mcp(branchyard/*)"] {
        assert!(
            allow.contains(&rule.to_owned()),
            "{rule} missing from {allow:?}"
        );
    }
    assert!(
        !allow.iter().any(|r| r.starts_with("command(regex:")),
        "the shell is allowed outright, so no command is named: {allow:?}"
    );
    assert!(rules_in(&settings, "deny").is_empty());

    // Recorded with the turn: the rules and the grant, never the token.
    let events = branch.events().unwrap();
    let (written, granted) = events
        .iter()
        .find_map(|e| match &e.activity {
            Activity::Provisioned {
                permissions,
                connectors,
                ..
            } => Some((permissions.clone(), connectors.clone())),
            _ => None,
        })
        .expect("a provisioned event");
    let written = written.expect("the rules written");
    assert_eq!(written.path, ".gemini/antigravity-cli/settings.json");
    assert_eq!(written.allow, allow);
    assert_eq!(granted, ["github"]);
}

/// A harness with no provisioner of its own, DeepSeek Harness over ACP
/// (the fake agent in its place), gets its grant and the delegation server
/// as every ACP agent does: the gateway's variables on its process, and
/// Branchyard's server in `session/new`'s `mcpServers`.
#[test]
fn an_acp_harness_without_a_provisioner_gets_its_grant_and_the_delegation_tools() {
    let f = Fixture::new();
    gateway(&f, &["github"]);
    let saved = f.dir.join("deepseek-server.json");
    // A server that exits at once: the agent saves what it was given, then
    // fails to reach it.
    let delegation_server = Some(vec!["/bin/sh".into(), "-c".into(), "exit 0".into()]);
    let options = TaskOptions {
        harness: Some("deepseek-harness-acp".into()),
        delegation: Some(Envelope::default()),
        delegation_server: delegation_server.clone(),
        ..granted(&f, &["github"])
    };
    let branch = f
        .task(&format!("MCP_SAVE {}\nMCP tools", saved.display()))
        .options(options)
        .name("dsh")
        .run()
        .unwrap();
    assert_eq!(branch.info().profile, "deepseek-harness-acp");
    let server: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&saved).unwrap()).unwrap();
    assert_eq!(server["name"], "branchyard", "{server}");
    assert_eq!(server["command"], "/bin/sh");
    let token = server["env"]
        .as_array()
        .unwrap()
        .iter()
        .any(|var| var["name"] == "BRANCHYARD_DELEGATION");
    assert!(token, "{server}");
    let branch = branch
        .send(
            "SH echo url=$ANVIL_GATEWAY_URL; test -s \"$ANVIL_GATEWAY_TOKEN_FILE\" && echo token-file",
            TaskOptions {
                policy: Policy::allow_all(),
                delegation_server,
                ..TaskOptions::default()
            },
        )
        .unwrap();
    let said = text(&branch.events().unwrap());
    assert!(
        after(&said, "url=").starts_with("http://127.0.0.1:"),
        "{said}"
    );
    assert!(said.contains("token-file"), "{said}");
}

#[test]
fn two_granted_connectors_also_get_the_composite() {
    let f = Fixture::new();
    let packager = gateway(&f, &["github", "linear", "slack"]);
    let branch = f
        .task(
            "SH ls \"$HOME/.branchyard/connectors\" | tr '\\n' ' ' | sed 's/^/placed=/'; echo\n\
             SH cat \"$HOME/.branchyard/connectors/_compose/SKILL.md\"",
        )
        .options(granted(&f, &["github:read", "linear:write"]))
        .name("composed")
        .run()
        .unwrap();
    let events = branch.events().unwrap();
    assert_eq!(branch.info().status, BranchStatus::NoChanges, "{events:?}");
    let said = text(&events);
    assert_eq!(after(&said, "placed="), "INDEX.md _compose github linear");
    // Composed over exactly the granted connectors.
    assert!(said.contains("compose: github linear"), "{said}");
    assert_eq!(packager.composed.load(Ordering::SeqCst), 1);

    let instructed = f
        .task("SHOW_INSTRUCTIONS")
        .options(granted(&f, &["github", "slack"]))
        .name("instructed")
        .run()
        .unwrap();
    let said = text(&instructed.events().unwrap());
    assert!(!said.contains("Connectors (github"), "{said}");
    let home = PathBuf::from(
        stored_record(&f.root, "instructed")["home"]
            .as_str()
            .unwrap(),
    );
    let index = fs::read_to_string(home.join(".branchyard/tools/INDEX.md")).unwrap();
    assert!(index.contains("- _compose:"), "{index}");
    assert!(
        index.contains("- github") && index.contains("- slack"),
        "{index}"
    );
    assert_eq!(packager.composed.load(Ordering::SeqCst), 2);

    // One connector: nothing to compose, and the instructions do not offer it.
    let single = f
        .task("SHOW_INSTRUCTIONS")
        .options(granted(&f, &["github"]))
        .name("single")
        .run()
        .unwrap();
    let said = text(&single.events().unwrap());
    assert!(!said.contains("_compose"), "{said}");
    assert_eq!(packager.composed.load(Ordering::SeqCst), 2);
}

#[test]
fn a_composite_anvil_cannot_write_is_a_warning_not_a_failure() {
    let f = Fixture::new();
    let packager = Arc::new(FakePackager {
        bundles: vec!["github", "linear"],
        cannot_compose: true,
        ..FakePackager::default()
    });
    f.yard
        .use_connectors(Gateway::local(&f.yard, URL, packager.clone()).expect("a local gateway"));
    let branch = f
        .task("SH ls \"$HOME/.branchyard/connectors\" | tr '\\n' ' ' | sed 's/^/placed=/'; echo")
        .options(granted(&f, &["github", "linear"]))
        .name("uncomposed")
        .run()
        .unwrap();
    let events = branch.events().unwrap();
    assert_eq!(branch.info().status, BranchStatus::NoChanges, "{events:?}");
    let said = text(&events);
    // The connectors are placed one by one, with nothing left of the attempt.
    assert_eq!(after(&said, "placed="), "INDEX.md github linear");
    assert!(!said.contains("_compose"), "{said}");
    let warning = events
        .iter()
        .find_map(|e| match &e.activity {
            Activity::Warning(text) if text.contains("composite") => Some(text.clone()),
            _ => None,
        })
        .expect("a warning about the composite");
    assert!(warning.contains("unknown command 'compose'"), "{warning}");
    assert_eq!(packager.composed.load(Ordering::SeqCst), 1);
}

#[test]
fn a_branch_without_a_grant_gets_no_token_or_variables() {
    let f = Fixture::new();
    gateway(&f, &["github"]);
    let branch = f
        .task("SH echo url=[$ANVIL_GATEWAY_URL] file=[$ANVIL_GATEWAY_TOKEN_FILE]")
        .options(TaskOptions {
            isolated: true,
            ..f.options()
        })
        .name("plain")
        .run()
        .unwrap();
    let said = text(&branch.events().unwrap());
    assert!(said.contains("url=[] file=[]"), "{said}");
    let home = PathBuf::from(stored_record(&f.root, "plain")["home"].as_str().unwrap());
    assert!(!home.join(".branchyard/connectors").exists());
}

#[test]
fn a_connector_the_gateway_does_not_serve_fails_the_turn_by_name() {
    let f = Fixture::new();
    gateway(&f, &["github"]);
    let branch = f
        .task("say hi")
        .options(granted(&f, &["github", "slack:write"]))
        .name("unserved")
        .run()
        .unwrap();
    match &branch.info().status {
        BranchStatus::Failed { reason } => {
            assert!(reason.contains("connector slack is not served"), "{reason}");
            assert!(reason.contains("it serves: github"), "{reason}");
        }
        other => panic!("expected a failure, got {other:?}"),
    }
}

#[test]
fn a_grant_needs_a_gateway_and_a_private_home() {
    let f = Fixture::new();
    // No gateway configured: the turn fails, naming what to set.
    let branch = f
        .task("say hi")
        .options(granted(&f, &["github"]))
        .name("nogateway")
        .run()
        .unwrap();
    match &branch.info().status {
        BranchStatus::Failed { reason } => {
            assert!(reason.contains("[connectors] gateway"), "{reason}")
        }
        other => panic!("expected a failure, got {other:?}"),
    }
    // Not isolated: refused before anything is created.
    gateway(&f, &["github"]);
    let refused = f
        .task("say hi")
        .options(TaskOptions {
            isolated: false,
            ..granted(&f, &["github"])
        })
        .name("shared")
        .run();
    match refused {
        Err(Error::Unsupported(why)) => assert!(why.contains("private"), "{why}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(f.yard.branch("shared").is_err());
}

fn denied(result: Result<impl std::fmt::Debug, Error>, needle: &str) {
    match result {
        Err(Error::Denied(why)) if why.contains(needle) => {}
        other => panic!("expected a denial mentioning {needle:?}, got {other:?}"),
    }
}

fn child_grant(f: &Fixture, name: &str) -> Vec<String> {
    let record = stored_record(&f.root, name);
    record["provision"]["connectors"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .map(|e| {
                    serde_json::from_value::<GrantEntry>(e.clone())
                        .unwrap()
                        .to_string()
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_delegated_childs_grant_is_only_ever_narrower() {
    let f = Fixture::new();
    gateway(&f, &["github", "linear", "slack"]);
    let options = TaskOptions {
        delegation: Some(Envelope::depth(2)),
        delegation_server: Some(vec![fake_agent().display().to_string()]),
        ..granted(&f, &["github:write:issues.*", "linear:read"])
    };
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options.clone()).unwrap();
    let spawn = |name: &str, grants: Option<&[&str]>| Spawn {
        prompt: "say hi".into(),
        name: Some(name.into()),
        connectors: grants.map(|g| g.iter().map(|e| GrantEntry::parse(e).unwrap()).collect()),
        ..Spawn::default()
    };
    // Nothing asked: the parent's grant.
    delegate.spawn(spawn("inherits", None)).unwrap();
    // Wider asks are cut to the parent's.
    delegate
        .spawn(spawn(
            "narrowed",
            Some(&["github:write+confirm", "linear:write"]),
        ))
        .unwrap();
    // Narrower asks are kept.
    delegate
        .spawn(spawn("narrower", Some(&["github:read:issues.list"])))
        .unwrap();
    // Nothing in common with the parent's: refused by name.
    denied(
        delegate.spawn(spawn("wider", Some(&["slack:read"]))),
        "slack:read",
    );
    denied(
        delegate.spawn(spawn("other-ops", Some(&["github:read:pulls.*"]))),
        "pulls.*",
    );
    root.wait_subtree().unwrap();
    assert_eq!(
        child_grant(&f, "inherits"),
        ["github:write:issues.*", "linear:read"]
    );
    assert_eq!(
        child_grant(&f, "narrowed"),
        ["github:write:issues.*", "linear:read"]
    );
    assert_eq!(child_grant(&f, "narrower"), ["github:read:issues.list"]);
    assert!(f.yard.branch("wider").is_err());

    // A grandchild is bounded by its own parent, not the root.
    let child = f
        .yard
        .branch("narrower")
        .unwrap()
        .delegate(options.clone())
        .unwrap();
    denied(
        child.spawn(spawn("gc-wide", Some(&["linear:read"]))),
        "linear:read",
    );
    child
        .spawn(spawn("gc", Some(&["github:write:issues.*"])))
        .unwrap();
    f.yard.branch("narrower").unwrap().wait_subtree().unwrap();
    assert_eq!(child_grant(&f, "gc"), ["github:read:issues.list"]);

    // A send cannot widen a delegated child's grant either.
    let widened = f.yard.branch("narrower").unwrap().send(
        "say hi",
        TaskOptions {
            provision: Some(Provisioning {
                connectors: vec![GrantEntry::parse("slack:read").unwrap()],
                ..Provisioning::default()
            }),
            policy: Policy::allow_all(),
            ..TaskOptions::default()
        },
    );
    denied(widened, "slack:read");
    assert_eq!(child_grant(&f, "narrower"), ["github:read:issues.list"]);
    // A send whose provisioning names no connectors keeps the grant: it
    // changes the effort, not what the child may reach.
    f.yard
        .branch("narrower")
        .unwrap()
        .send(
            "say hi",
            TaskOptions {
                provision: Some(Provisioning {
                    effort: Some(branchyard::Effort::Low),
                    ..Provisioning::default()
                }),
                policy: Policy::allow_all(),
                ..TaskOptions::default()
            },
        )
        .unwrap();
    assert_eq!(child_grant(&f, "narrower"), ["github:read:issues.list"]);
    // The inspection says what a branch may reach, as its parent sees it.
    let shown = delegate.inspect("narrower").unwrap();
    assert_eq!(
        shown.grants,
        [GrantEntry::parse("github:read:issues.list").unwrap()]
    );
    assert!(delegate.inspect("inherits").unwrap().grants.len() == 2);
}

#[test]
fn audit_lines_become_connector_call_events_once() {
    let f = Fixture::new();
    gateway(&f, &["github"]);
    let branch = f
        .task("say hi")
        .options(granted(&f, &["github"]))
        .name("audited")
        .run()
        .unwrap();
    let audit = f.root.join(".branchyard/gateway/audit.jsonl");
    let line = |branch: &str, op: &str, decision: &str| {
        format!(
            "{{\"time\":\"2026-09-30T12:00:00Z\",\"sub\":\"local:me\",\"by_tenant\":\"local\",\
             \"by_branch\":\"{branch}\",\"by_turn\":\"1\",\"connector\":\"github\",\
             \"operation\":\"{op}\",\"decision\":\"{decision}\",\"upstream_status\":200,\
             \"latency_ms\":12}}\n"
        )
    };
    fs::write(
        &audit,
        format!(
            "{}{}{}not json\n{}",
            line("audited", "issues.list", "allowed"),
            line("someone-else", "issues.list", "allowed"),
            line("audited", "issues.create", "denied"),
            // A line still being written is left for later.
            "{\"by_branch\":\"audited\""
        ),
    )
    .unwrap();
    let calls = |f: &Fixture| -> Vec<connectors::ConnectorCall> {
        f.yard
            .branch("audited")
            .unwrap()
            .events()
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.activity {
                Activity::ConnectorCall(call) => Some(*call),
                _ => None,
            })
            .collect()
    };
    assert_eq!(f.yard.ingest_connector_audit().unwrap(), 2);
    assert_eq!(f.yard.ingest_connector_audit().unwrap(), 0, "read once");
    let recorded = calls(&f);
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].operation, "issues.list");
    assert_eq!(recorded[1].decision, "denied");
    assert_eq!(recorded[0].upstream_status, Some(200));
    let events = branch.events().unwrap();
    let at = events
        .iter()
        .find(|e| matches!(e.activity, Activity::ConnectorCall(_)))
        .unwrap()
        .at_ms;
    assert_eq!(at, 1_790_769_600_000, "the line's own time");
    // The unfinished line completes.
    let mut text = fs::read_to_string(&audit).unwrap();
    text.push_str(
        ",\"connector\":\"github\",\"operation\":\"pulls.list\",\"decision\":\"allowed\"}\n",
    );
    fs::write(&audit, text).unwrap();
    assert_eq!(f.yard.ingest_connector_audit().unwrap(), 1);
    // A new log (rotated) is read from its start.
    fs::remove_file(&audit).unwrap();
    fs::write(&audit, line("audited", "issues.get", "allowed")).unwrap();
    assert_eq!(f.yard.ingest_connector_audit().unwrap(), 1);
    assert_eq!(calls(&f).len(), 4);
}

#[test]
fn a_sandboxed_turn_is_given_the_gateway_as_the_sandbox_reaches_it() {
    use branchyard::{Provider, SandboxOptions};
    let f = Fixture::new();
    let fake = std::sync::Arc::new(branchyard_sandbox::fake::FakeProvider::plain(
        Box::new(branchyard_runtime::LocalProvider::new()),
        f.dir.join("fake-provider"),
    ));
    f.yard.use_sandbox_provider(fake);
    let packager = Arc::new(FakePackager {
        bundles: vec!["github"],
        ..FakePackager::default()
    });
    let sandboxed = |name: &str| TaskOptions {
        provider: Some(Provider::Microsandbox(SandboxOptions {
            image: "registry.example/harness:1".into(),
            ..SandboxOptions::default()
        })),
        isolated: false,
        name: Some(name.into()),
        ..granted(&f, &["github"])
    };
    // No address a sandbox reaches the gateway at: the turn fails, naming
    // the setting.
    f.yard
        .use_connectors(Gateway::local(&f.yard, URL, packager.clone()).unwrap());
    let branch = f
        .task("SH echo url=$ANVIL_GATEWAY_URL")
        .options(sandboxed("nowhere"))
        .run()
        .unwrap();
    match &branch.info().status {
        BranchStatus::Failed { reason } => assert!(reason.contains("sandbox_gateway"), "{reason}"),
        other => panic!("expected a failure, got {other:?}"),
    }
    // With one, the harness gets it and the token file as it sees its home.
    let mut gateway = Gateway::local(&f.yard, URL, packager).unwrap();
    gateway.sandbox_url = Some("http://192.168.127.1:8931/mcp".into());
    f.yard.use_connectors(gateway);
    let branch = f
        .task("SH echo url=$ANVIL_GATEWAY_URL file=$ANVIL_GATEWAY_TOKEN_FILE")
        .options(sandboxed("boxed"))
        .run()
        .unwrap();
    let events = branch.events().unwrap();
    let said = text(&events);
    let given = after(&said, "url=");
    assert!(
        given.starts_with("http://192.168.127.1:8931/mcp file="),
        "{given}"
    );
    // The guest's `/branchyard/home`, which the fake provider runs at its
    // host directory.
    assert!(given.ends_with("/.branchyard/gateway-token"), "{given}");
    // The token's audience is still the gateway's canonical URL.
    let home = PathBuf::from(stored_record(&f.root, "boxed")["home"].as_str().unwrap());
    assert!(home
        .join(".branchyard/connectors/github/SKILL.md")
        .is_file());
}

#[test]
fn a_seats_grant_is_narrowed_to_its_parents_too() {
    use branchyard::{ChildBudget, Seat, Seats};
    let f = Fixture::new();
    gateway(&f, &["github", "linear"]);
    let seat = |grants: &[&str]| Seat {
        harness: "gemini-cli".into(),
        budget: ChildBudget::default(),
        check: None,
        deny: Vec::new(),
        isolated: false,
        provision: Some(Provisioning {
            connectors: grants
                .iter()
                .map(|g| GrantEntry::parse(g).unwrap())
                .collect(),
            ..Provisioning::default()
        }),
        delegates_to: Vec::new(),
        escalates_to: Vec::new(),
        instances: 2,
        bindings: Vec::new(),
        owns: Vec::new(),
        result: None,
    };
    let seats = Seats {
        rig: "team".into(),
        seat: "lead".into(),
        delegates_to: vec!["writer".into(), "none".into(), "outsider".into()],
        escalates_to: Vec::new(),
        table: [
            ("writer".to_owned(), seat(&["github:write+confirm"])),
            ("none".to_owned(), seat(&[])),
            ("outsider".to_owned(), seat(&["linear:read"])),
        ]
        .into_iter()
        .collect(),
    };
    let options = TaskOptions {
        delegation: Some(seats.envelope()),
        delegation_server: Some(vec![fake_agent().display().to_string()]),
        seats: Some(seats),
        ..granted(&f, &["github:read"])
    };
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("lead")
        .run()
        .unwrap();
    let lead = root.delegate(options).unwrap();
    let by_seat = |seat: &str, name: &str| Spawn {
        seat: Some(seat.into()),
        name: Some(name.into()),
        ..Spawn::new("say hi")
    };
    lead.spawn(by_seat("writer", "w")).unwrap();
    // A seat without connectors gets none, not its parent's.
    lead.spawn(by_seat("none", "n")).unwrap();
    denied(lead.spawn(by_seat("outsider", "o")), "linear:read");
    // A spawn's own ask still narrows within the seat's parent.
    lead.spawn(Spawn {
        connectors: Some(vec![GrantEntry::parse("github:read:issues.*").unwrap()]),
        ..by_seat("writer", "w2")
    })
    .unwrap();
    root.wait_subtree().unwrap();
    assert_eq!(child_grant(&f, "w"), ["github:read"]);
    assert!(child_grant(&f, "n").is_empty());
    assert_eq!(child_grant(&f, "w2"), ["github:read:issues.*"]);
}

/// The session's manifest as a turn left it, from the branch's record.
fn manifest_of(branch: &branchyard::Branch) -> branchyard::manifest::TurnManifest {
    branch.manifest().unwrap().expect("a manifest is stored")
}

#[test]
fn a_session_runs_every_turn_on_one_manifest_until_its_tools_change() {
    use branchyard::manifest::{ManifestSkills, MANIFEST_FILE};
    let f = Fixture::new();
    gateway(&f, &["github", "linear"]);
    let branch = f
        .task(
            "SH echo manifest=$BRANCHYARD_MANIFEST\n\
             SH echo token=$(cat \"$ANVIL_GATEWAY_TOKEN_FILE\")\n\
             SH cat \"$BRANCHYARD_MANIFEST\"",
        )
        .options(TaskOptions {
            policy_version: Some(7),
            budget: Budget {
                max_duration: Some(Duration::from_secs(120)),
                ..Budget::default()
            },
            ..granted(&f, &["github:read:issues.*"])
        })
        .name("manifested")
        .run()
        .unwrap();
    let events = branch.events().unwrap();
    let said = text(&events);
    let first = manifest_of(&branch);
    let digest = first.digest();

    // Resolved from the admission: who, what, the bundles, the version.
    assert_eq!(first.version, 1);
    assert_eq!(first.actor.tenant, "local");
    assert_eq!(
        first.grants,
        [GrantEntry::parse("github:read:issues.*").unwrap()]
    );
    assert_eq!(first.skills, ManifestSkills::All);
    assert_eq!(first.connectors.len(), 1);
    assert_eq!(first.connectors[0].id, "github");
    assert_eq!(first.connectors[0].digest, "hash-github");
    assert_eq!(first.policy_version, 7);

    // The harness is told where the file is, the file holds the manifest,
    // and the token names it.
    let path = after(&said, "manifest=");
    assert!(path.ends_with(MANIFEST_FILE), "{path}");
    assert!(said.contains("\"policy_version\": 7"), "{said}");
    let claims = connectors::keys::verify(&jwks(&f), after(&said, "token=")).unwrap();
    assert_eq!(claims["by_manifest"], digest.as_str());
    let (recorded, env) = events
        .iter()
        .find_map(|e| match &e.activity {
            Activity::Provisioned { manifest, env, .. } => Some((manifest.clone(), env.clone())),
            _ => None,
        })
        .expect("a provisioned event");
    assert_eq!(recorded.as_deref(), Some(digest.as_str()));
    assert!(env.contains(&"BRANCHYARD_MANIFEST".to_owned()));

    // A later turn with the same tools uses the same manifest.
    let again = branch
        .send(
            "SH echo token=$(cat \"$ANVIL_GATEWAY_TOKEN_FILE\")",
            TaskOptions {
                policy: Policy::allow_all(),
                ..TaskOptions::default()
            },
        )
        .unwrap();
    assert_eq!(manifest_of(&again).digest(), digest);
    let said = text(&again.events().unwrap());
    let last = said
        .rsplit("token=")
        .next()
        .unwrap()
        .lines()
        .next()
        .unwrap();
    let claims = connectors::keys::verify(&jwks(&f), last.trim()).unwrap();
    assert_eq!(claims["by_manifest"], digest.as_str());

    // A newer policy version from the server updates it and nothing else.
    let checked = branch
        .send(
            "SH true",
            TaskOptions {
                policy: Policy::allow_all(),
                policy_version: Some(8),
                ..TaskOptions::default()
            },
        )
        .unwrap();
    let second = manifest_of(&checked);
    assert_eq!(second.policy_version, 8);
    assert_eq!(second.created_at_ms, first.created_at_ms);
    assert!(second.same_tools(&first));
    assert_ne!(second.digest(), digest);

    // Changing the tools resolves it again.
    let changed = branch
        .send(
            "SH true",
            TaskOptions {
                policy: Policy::allow_all(),
                ..granted(&f, &["linear:read"])
            },
        )
        .unwrap();
    let third = manifest_of(&changed);
    assert_eq!(third.grants, [GrantEntry::parse("linear:read").unwrap()]);
    assert_eq!(third.connectors[0].id, "linear");
    assert_eq!(third.policy_version, 8, "no server word keeps the version");
    assert!(!third.same_tools(&second));
    assert!(third.created_at_ms >= second.created_at_ms);
}

/// The turn ended without failing: ready, or with nothing changed.
fn assert_ran(branch: &branchyard::Branch) {
    assert!(
        matches!(
            branch.info().status,
            BranchStatus::Ready | BranchStatus::NoChanges
        ),
        "{:?}",
        branch.info().status
    );
}

fn failure(branch: &branchyard::Branch) -> String {
    match &branch.info().status {
        BranchStatus::Failed { reason } => reason.clone(),
        other => panic!("expected a failure, got {other:?}"),
    }
}

/// The warnings a branch's log holds.
fn warnings(branch: &branchyard::Branch) -> Vec<String> {
    branch
        .events()
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.activity {
            Activity::Warning(text) => Some(text),
            _ => None,
        })
        .collect()
}

fn resend(branch: &branchyard::Branch, prompt: &str, options: TaskOptions) -> branchyard::Branch {
    branch
        .send(
            prompt,
            TaskOptions {
                policy: Policy::allow_all(),
                ..options
            },
        )
        .unwrap()
}

#[test]
fn a_host_that_serves_another_bundle_than_the_admitted_one_fails_the_turn_before_the_harness() {
    let f = Fixture::new();
    let packager = gateway(&f, &["github"]);
    let branch = f
        .task("SH echo marker=one")
        .options(granted(&f, &["github:read"]))
        .name("admitted")
        .run()
        .unwrap();
    assert_ran(&branch);
    assert_eq!(manifest_of(&branch).connectors[0].digest, "hash-github");

    // The gateway's packager now serves a republished bundle.
    packager.generation.store(1, Ordering::SeqCst);
    let refused = resend(&branch, "SH echo marker=two", TaskOptions::default());
    let reason = failure(&refused);
    assert!(reason.starts_with("bundle_mismatch"), "{reason}");
    assert!(reason.contains("connector github"), "{reason}");
    assert!(reason.contains("hash-github-1"), "found: {reason}");
    assert!(
        reason.contains("admitted with hash-github "),
        "expected: {reason}"
    );
    // Before the harness: nothing of the turn ran, and it is an event.
    assert!(!text(&refused.events().unwrap()).contains("marker=two"));
    assert!(warnings(&refused)
        .iter()
        .any(|w| w.starts_with("bundle_mismatch")));
    // The manifest on record is still the one admitted.
    assert_eq!(manifest_of(&refused).connectors[0].digest, "hash-github");

    // Admitting what the host serves is a change of tools: it resolves the
    // manifest again, and the turn runs.
    let admitted = resend(
        &refused,
        "SH echo marker=three",
        granted(&f, &["github:write"]),
    );
    assert_ran(&admitted);
    assert!(text(&admitted.events().unwrap()).contains("marker=three"));
    assert_eq!(manifest_of(&admitted).connectors[0].digest, "hash-github-1");
}

#[test]
fn a_store_package_whose_files_changed_is_not_linked_into_the_turn() {
    use branchyard::toolstore::{self, Entry, Index, Kind, ToolStore};
    let f = Fixture::new();
    gateway(&f, &["github"]);
    let store = f.dir.join("tool-store");
    let entry = store.join("connectors/github@hash-github");
    fs::create_dir_all(entry.join("bin")).unwrap();
    fs::write(entry.join("SKILL.md"), "# github from the store\n").unwrap();
    let index = Index {
        version: 1,
        entries: vec![Entry {
            id: "github".into(),
            kind: Kind::Connector,
            digest: connectors::packager::hash_dir(&entry).unwrap(),
            size: toolstore::size_of(&entry).unwrap(),
            path: "connectors/github@hash-github".into(),
        }],
    };
    toolstore::write_index(&store, &index).unwrap();
    f.yard.use_tool_store(ToolStore::new(&store));

    let branch = f
        .task("SH cat \"$HOME/.branchyard/connectors/github/SKILL.md\"")
        .options(granted(&f, &["github:read"]))
        .name("linked-store")
        .run()
        .unwrap();
    assert!(text(&branch.events().unwrap()).contains("# github from the store"));
    let admitted = manifest_of(&branch).connectors[0].content.clone();
    assert_eq!(admitted.as_deref(), Some(index.entries[0].digest.as_str()));

    // Another host's store holds other files under the same name.
    fs::write(entry.join("SKILL.md"), "# a different github\n").unwrap();
    let refused = resend(&branch, "SH echo marker=two", TaskOptions::default());
    let reason = failure(&refused);
    assert!(reason.starts_with("bundle_mismatch"), "{reason}");
    assert!(reason.contains("connector github"), "{reason}");
    assert!(
        reason.contains(&index.entries[0].digest),
        "expected: {reason}"
    );
    assert!(!text(&refused.events().unwrap()).contains("marker=two"));
}

#[test]
fn a_skill_this_host_holds_in_other_files_fails_the_turn_naming_both_digests() {
    use branchyard::toolstore::{self, ToolStore};
    let f = Fixture::new();
    let store = f.dir.join("tool-store");
    toolstore::publish(&store, None).unwrap();
    f.yard.use_tool_store(ToolStore::new(&store));
    let branch = f
        .task("SH echo marker=one")
        .options(granted(&f, &[]))
        .name("skilled")
        .run()
        .unwrap();
    assert_ran(&branch);
    let admitted = manifest_of(&branch);
    assert!(!admitted.mounted.is_empty());
    // The same turn again: nothing differs, and the store is not rehashed
    // to find out (the unit tests count that); it runs.
    let again = resend(&branch, "SH echo marker=two", TaskOptions::default());
    assert_ran(&again);

    // A store entry edited in place.
    let docx = admitted
        .mounted
        .iter()
        .find(|s| s.id == "docx")
        .unwrap()
        .clone();
    let dir = store.join(format!("skills/docx@{}", docx.digest));
    fs::write(dir.join("SKILL.md"), "# not the admitted docx\n").unwrap();
    let refused = resend(&again, "SH echo marker=three", TaskOptions::default());
    let reason = failure(&refused);
    assert!(reason.starts_with("bundle_mismatch"), "{reason}");
    assert!(reason.contains("skill docx"), "{reason}");
    assert!(reason.contains(&docx.digest), "{reason}");
    assert!(!text(&refused.events().unwrap()).contains("marker=three"));

    // A build that embeds another docx than the manifest admitted: the
    // record says a digest this build does not hold.
    common::edit_record(&f.root, "skilled", |record| {
        let digests = record["manifest"]["mounted"].as_array_mut().unwrap();
        for skill in digests.iter_mut().filter(|s| s["id"] == "docx") {
            skill["digest"] = "feedface".into();
        }
    });
    let other = resend(&refused, "SH echo marker=four", TaskOptions::default());
    let reason = failure(&other);
    assert!(reason.starts_with("bundle_mismatch"), "{reason}");
    assert!(
        reason.contains("skill docx") && reason.contains("feedface"),
        "{reason}"
    );
    assert!(reason.contains(&docx.digest), "found: {reason}");
}

/// Looks at one file at the moment a sandbox is paused.
struct PauseWatch {
    inner: Arc<branchyard_sandbox::fake::FakeProvider>,
    watched: std::sync::Mutex<Option<PathBuf>>,
    /// Whether the watched file existed at each pause.
    seen: std::sync::Mutex<Vec<bool>>,
}

impl branchyard_sandbox::SandboxProvider for PauseWatch {
    fn capabilities(&self) -> branchyard_sandbox::Capabilities {
        self.inner.capabilities()
    }
    fn ensure(
        &self,
        spec: &branchyard_sandbox::SandboxSpec,
    ) -> Result<branchyard_sandbox::SandboxInfo, branchyard_sandbox::ProviderError> {
        self.inner.ensure(spec)
    }
    fn inspect(
        &self,
        name: &str,
    ) -> Result<Option<branchyard_sandbox::SandboxInfo>, branchyard_sandbox::ProviderError> {
        self.inner.inspect(name)
    }
    fn exec(
        &self,
        name: &str,
        spec: &branchyard_sandbox::ExecSpec,
    ) -> Result<Box<dyn branchyard_sandbox::Process>, branchyard_sandbox::ProviderError> {
        self.inner.exec(name, spec)
    }
    fn stop(&self, name: &str) -> Result<(), branchyard_sandbox::ProviderError> {
        self.inner.stop(name)
    }
    fn destroy(&self, name: &str) -> Result<(), branchyard_sandbox::ProviderError> {
        self.inner.destroy(name)
    }
    fn pause(&self, name: &str) -> Result<(), branchyard_sandbox::ProviderError> {
        let watched = self.watched.lock().unwrap().clone();
        if let Some(path) = watched {
            self.seen.lock().unwrap().push(path.exists());
        }
        self.inner.pause(name)
    }
    fn resume(
        &self,
        name: &str,
    ) -> Result<branchyard_sandbox::SandboxInfo, branchyard_sandbox::ProviderError> {
        self.inner.resume(name)
    }
}

#[test]
fn a_resumed_sandbox_gets_a_fresh_manifest_a_new_token_and_loses_what_was_deselected() {
    use branchyard::{Provider, SandboxEvent, SandboxKeep, SandboxOptions, SandboxOrigin};
    let f = Fixture::new();
    let fake = Arc::new(branchyard_sandbox::fake::FakeProvider::live(
        Box::new(branchyard_runtime::LocalProvider::new()),
        f.dir.join("fake-provider"),
    ));
    let watch = Arc::new(PauseWatch {
        inner: fake.clone(),
        watched: std::sync::Mutex::new(None),
        seen: std::sync::Mutex::new(Vec::new()),
    });
    f.yard.use_sandbox_provider(watch.clone());
    let packager = Arc::new(FakePackager {
        bundles: vec!["github", "linear"],
        ..FakePackager::default()
    });
    let mut gateway = Gateway::local(&f.yard, URL, packager).unwrap();
    gateway.sandbox_url = Some("http://192.168.127.1:8931/mcp".into());
    f.yard.use_connectors(gateway);
    let kept = TaskOptions {
        provider: Some(Provider::Microsandbox(SandboxOptions {
            image: "registry.example/harness:1".into(),
            keep: SandboxKeep::Pause,
            ..SandboxOptions::default()
        })),
        isolated: false,
        ..granted(&f, &["github:read", "linear:read"])
    };
    let token = "SH echo token=$(cat \"$ANVIL_GATEWAY_TOKEN_FILE\")";
    let origins = |branch: &branchyard::Branch| -> Vec<SandboxOrigin> {
        branch
            .events()
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.activity {
                Activity::Sandbox(event) => match *event {
                    SandboxEvent::Started { origin, .. } => Some(origin),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    };
    let last_token = |branch: &branchyard::Branch| -> String {
        let said = text(&branch.events().unwrap());
        said.rsplit("token=")
            .next()
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .trim()
            .to_owned()
    };

    // First turn: a fresh sandbox, kept paused when the turn ends.
    let branch = f
        .task(token)
        .options(TaskOptions {
            name: Some("sleeper".into()),
            ..kept
        })
        .run()
        .unwrap();
    assert_ran(&branch);
    let home = PathBuf::from(stored_record(&f.root, "sleeper")["home"].as_str().unwrap());
    let token_file = home.join(".branchyard/gateway-token");
    let first = manifest_of(&branch);
    let first_token = last_token(&branch);
    assert_eq!(first.connectors.len(), 2);
    assert!(fake
        .sandboxes()
        .iter()
        .any(|(_, state)| *state == branchyard_sandbox::SandboxState::Paused));
    assert!(!token_file.exists(), "no token beside a paused sandbox");

    // The next turns watch the file at the moment of the pause. The same
    // tools wake the kept sandbox: the manifest is resolved again anyway.
    *watch.watched.lock().unwrap() = Some(token_file.clone());
    let woken = resend(&branch, token, TaskOptions::default());
    assert_ran(&woken);
    assert_eq!(origins(&woken).last(), Some(&SandboxOrigin::Resumed));
    let second = manifest_of(&woken);
    assert!(second.created_at_ms > first.created_at_ms, "resolved again");
    assert!(second.same_tools(&first));
    let second_token = last_token(&woken);
    assert_ne!(second_token, first_token, "a new token on resume");
    let claims = connectors::keys::verify(&jwks(&f), &second_token).unwrap();
    assert_eq!(claims["by_manifest"], second.digest().as_str());
    // The server's word at the claim reaches the resumed manifest.
    let versioned = resend(
        &woken,
        "SH true",
        TaskOptions {
            policy_version: Some(9),
            ..TaskOptions::default()
        },
    );
    assert_eq!(manifest_of(&versioned).policy_version, 9);

    // While it slept the person deselected linear: it is gone from the
    // resumed turn's home, and so is its package.
    assert!(home.join(".branchyard/connectors/linear").is_dir());
    let narrowed = resend(&versioned, token, granted(&f, &["github:read"]));
    assert_ran(&narrowed);
    assert_eq!(origins(&narrowed).last(), Some(&SandboxOrigin::Resumed));
    let third = manifest_of(&narrowed);
    assert_eq!(third.connectors.len(), 1);
    assert_eq!(third.connectors[0].id, "github");
    assert!(!home.join(".branchyard/connectors/linear").exists());
    assert!(home
        .join(".branchyard/connectors/github/SKILL.md")
        .is_file());
    assert_ne!(last_token(&narrowed), second_token);

    // The renewer stopped and the token went before every pause.
    let seen = watch.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "three pauses were watched: {seen:?}");
    assert!(seen.iter().all(|present| !present), "{seen:?}");
}

/// The digest of the turn manifest of `name`, once its turn is running.
fn running_manifest(root: &Path, name: &str) -> Option<String> {
    let db = rusqlite::Connection::open(root.join(".branchyard/state.db")).ok()?;
    let text: String = db
        .query_row("SELECT record FROM branches WHERE name = ?1", [name], |r| {
            r.get(0)
        })
        .ok()?;
    let record: serde_json::Value = serde_json::from_str(&text).ok()?;
    (record["info"]["status"]["state"] == "running").then_some(())?;
    let manifest: branchyard::manifest::TurnManifest =
        serde_json::from_value(record.get("manifest")?.clone()).ok()?;
    Some(manifest.digest())
}

fn mkfifo(path: &Path) {
    assert!(std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .unwrap()
        .success());
}

#[test]
fn a_turn_whose_credentials_the_host_holds_is_issued_no_token_whatever_a_sandbox_proves() {
    use branchyard::connectors::{Identity, Proof, RefusalKind, TokenRequest};
    let f = Fixture::new();
    gateway(&f, &["github"]);
    let gate = f.dir.join("gate");
    mkfifo(&gate);
    let probe = {
        let (yard, root, gate) = (f.yard.clone(), f.root.clone(), gate.clone());
        std::thread::spawn(move || {
            let digest = branchyard_testkit::wait::until("the running turn's manifest", || {
                running_manifest(&root, "gated")
            });
            let account = "sandbox@proj.iam.gserviceaccount.com";
            let mut kinds = Vec::new();
            for secret in ["", "x", "a-secret-nobody-recorded"] {
                // An allow-listed identity, the turn's real coordinates and
                // a secret: this turn recorded none, so nothing is issued.
                let proof = Proof {
                    secret,
                    identity: Some(Identity {
                        service_account: account,
                        tenant: None,
                    }),
                };
                kinds.push(
                    yard.issue_turn_token(
                        "gated",
                        &TokenRequest {
                            manifest: digest.clone(),
                            branch: "gated".into(),
                            turn: 1,
                        },
                        proof,
                    )
                    .expect_err("a refusal")
                    .kind,
                );
            }
            // The turn may finish now.
            fs::write(&gate, "go").unwrap();
            kinds
        })
    };
    let branch = f
        .task(&format!("SH cat {}", gate.display()))
        .options(granted(&f, &["github:read:issues.*"]))
        .name("gated")
        .run()
        .unwrap();
    let kinds = probe.join().unwrap();
    assert_eq!(branch.info().status, BranchStatus::NoChanges);
    assert_eq!(kinds, [RefusalKind::BadSecret; 3]);
    // And a branch that does not exist is not a turn.
    let none = f
        .yard
        .issue_turn_token(
            "nobody",
            &TokenRequest {
                manifest: "blake3:00".into(),
                branch: "nobody".into(),
                turn: 1,
            },
            Proof {
                secret: "x",
                identity: None,
            },
        )
        .expect_err("no such branch");
    assert_eq!(none.kind, RefusalKind::UnknownTurn);
}

#[test]
fn a_microsandbox_guest_runs_its_own_credential_proxy_and_the_harness_holds_no_token() {
    use branchyard::connectors::{CredentialProxy, Identity, Proof, RefusalKind, TokenRequest};
    use branchyard::{Provider, SandboxOptions};
    let f = Fixture::new();
    let fake = Arc::new(branchyard_sandbox::fake::FakeProvider::plain(
        Box::new(branchyard_runtime::LocalProvider::new()),
        f.dir.join("fake-provider"),
    ));
    f.yard.use_sandbox_provider(fake);
    // `by` in the guest: notes how it was started, says it is ready, and
    // stays until the engine kills it.
    let out = f.dir.join("guest-by");
    fs::create_dir_all(&out).unwrap();
    let by = out.join("by");
    fs::write(
        &by,
        r#"#!/bin/sh
out="$(dirname "$0")"
echo "$$" > "$out/pid"
echo "$@" > "$out/argv"
echo "$BRANCHYARD_CREDENTIAL_SECRET" > "$out/secret"
echo "listening 127.0.0.1:18900"
exec cat
"#,
    )
    .unwrap();
    fs::set_permissions(&by, fs::Permissions::from_mode(0o755)).unwrap();
    let packager = Arc::new(FakePackager {
        bundles: vec!["github"],
        ..FakePackager::default()
    });
    let mut gateway = Gateway::local(&f.yard, URL, packager).unwrap();
    gateway.sandbox_url = Some("http://192.168.127.1:8931/mcp".into());
    gateway.credential_proxy = CredentialProxy {
        server: Some("https://by.example".into()),
        audience: "https://by.example".into(),
        guest_command: by.display().to_string(),
        ..CredentialProxy::default()
    };
    f.yard.use_connectors(gateway);
    let gate = f.dir.join("gate");
    mkfifo(&gate);
    let probe = {
        let (yard, root, gate, out) = (f.yard.clone(), f.root.clone(), gate.clone(), out.clone());
        std::thread::spawn(move || {
            let digest = branchyard_testkit::wait::until("the running turn's manifest", || {
                running_manifest(&root, "boxed")
            });
            let secret = branchyard_testkit::wait::until("the guest's proxy to be started", || {
                fs::read_to_string(out.join("secret"))
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            });
            // The branch's record keeps the secret's hash, never the secret.
            let record = common::stored_record(&root, "boxed");
            assert!(
                !record.to_string().contains(&secret),
                "the record holds the secret"
            );
            assert_eq!(record["credential"]["turn"], 1, "{record}");
            assert_eq!(record["credential"]["manifest"], digest.as_str());
            let ask = |manifest: &str, turn: u32, proof: Proof<'_>| {
                yard.issue_turn_token(
                    "boxed",
                    &TokenRequest {
                        manifest: manifest.into(),
                        branch: "other/claims-are-not-read-from-here".into(),
                        turn,
                    },
                    proof,
                )
            };
            let account = "sandbox@proj.iam.gserviceaccount.com";
            let identity = |tenant| {
                Some(Identity {
                    service_account: account,
                    tenant,
                })
            };
            let kind = |result: Result<_, branchyard::connectors::Refusal>| {
                result.expect_err("a refusal").kind
            };
            let with_secret = Proof {
                secret: &secret,
                identity: None,
            };
            // The secret alone is enough where no identities are listed.
            let wrong = Proof {
                secret: "not-the-secret",
                identity: None,
            };
            assert_eq!(kind(ask(&digest, 1, wrong)), RefusalKind::BadSecret);
            // Another turn's secret does not open this turn, with the
            // allow-listed identity beside it or not: the identity, the
            // manifest digest and the turn number are not secret.
            let other = "another-turns-secret-0123456789abcdef0123456789abcdef";
            for identity in [None, identity(None)] {
                let proof = Proof {
                    secret: other,
                    identity,
                };
                assert_eq!(kind(ask(&digest, 1, proof)), RefusalKind::BadSecret);
            }
            // The right secret still fits only this manifest and this turn.
            assert_eq!(
                kind(ask("blake3:00", 1, with_secret)),
                RefusalKind::BadSecret
            );
            assert_eq!(kind(ask(&digest, 2, with_secret)), RefusalKind::BadSecret);
            // Secret and identity: the tenant of the account is checked.
            let other_tenant = Proof {
                secret: &secret,
                identity: identity(Some("globex")),
            };
            assert_eq!(
                kind(ask(&digest, 1, other_tenant)),
                RefusalKind::TenantMismatch
            );
            let both = Proof {
                secret: &secret,
                identity: identity(None),
            };
            let issued = ask(&digest, 1, both).expect("the guest's own secret and identity");
            let alone =
                ask(&digest, 1, with_secret).expect("the secret where no identity is listed");
            assert_eq!(alone.expires_in, 300);
            fs::write(&gate, "go").unwrap();
            (secret, issued)
        })
    };
    let branch = f
        .task(&format!(
            "SH echo url=$ANVIL_GATEWAY_URL file=${{ANVIL_GATEWAY_TOKEN_FILE:-none}}\n\
             SH ls -A \"$HOME/.branchyard\" | tr '\\n' ' ' | sed 's/^/home=/'; echo\n\
             SH env | grep -ci credential_secret | sed 's/^/secrets=/'\n\
             SH cat {}",
            gate.display()
        ))
        .options(TaskOptions {
            provider: Some(Provider::Microsandbox(SandboxOptions {
                image: "registry.example/harness:1".into(),
                ..SandboxOptions::default()
            })),
            isolated: false,
            ..granted(&f, &["github:read"])
        })
        .name("boxed")
        .run()
        .unwrap();
    let (secret, issued) = probe.join().unwrap();
    let events = branch.events().unwrap();
    let said = text(&events);
    // The harness is pointed at the proxy on its own loopback, with no token
    // file named, none in its home, and no secret in its environment.
    assert_eq!(after(&said, "url="), "http://127.0.0.1:18900/mcp file=none");
    let home = after(&said, "home=");
    assert!(home.contains("connectors"), "{home}");
    assert!(!home.contains("gateway-token"), "{home}");
    assert_eq!(after(&said, "secrets="), "0", "{said}");
    // The guest's proxy was started with the turn's coordinates, the secret
    // in its environment only, and the gateway as the guest reaches it.
    let argv = fs::read_to_string(out.join("argv")).unwrap();
    assert!(!argv.contains(&secret), "{argv}");
    for part in [
        "credential-proxy",
        "--server https://by.example",
        "--upstream http://192.168.127.1:8931/mcp",
        "--branch boxed",
        "--turn 1",
        "--identity secret",
    ] {
        assert!(argv.contains(part), "{part} not in {argv}");
    }
    // The server-side token is for this turn, from its recorded grant.
    let claims = connectors::keys::verify(&jwks(&f), &issued.token).expect("a valid token");
    assert_eq!(claims["by_branch"], "boxed");
    assert_eq!(claims["by_grants"][0]["connector"], "github", "{claims}");
    assert_eq!(issued.expires_in, 300);
    // The host's ledger proxy steps aside, and says so.
    assert!(
        events.iter().any(|e| matches!(&e.activity,
            Activity::Warning(w) if w.contains("held by a proxy in its sandbox"))),
        "{events:?}"
    );
    // The turn ended: the secret is gone from the record and is refused,
    // and the guest's process is gone with the turn.
    assert!(common::stored_record(&f.root, "boxed")["credential"].is_null());
    let late = f
        .yard
        .issue_turn_token(
            "boxed",
            &TokenRequest {
                manifest: branch.manifest().unwrap().unwrap().digest(),
                branch: "boxed".into(),
                turn: 1,
            },
            Proof {
                secret: &secret,
                identity: None,
            },
        )
        .expect_err("a finished turn");
    assert_eq!(late.kind, RefusalKind::BadSecret);
    let pid: i32 = fs::read_to_string(out.join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    branchyard_testkit::wait::until("the guest's proxy to be stopped", || {
        // A zombie is dead: only a running process counts.
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|stat| {
                stat.rsplit(')')
                    .next()
                    .is_some_and(|rest| rest.trim_start().starts_with('Z'))
            })
            .unwrap_or(true)
    });
}
