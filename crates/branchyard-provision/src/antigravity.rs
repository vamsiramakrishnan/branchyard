// Derived from Scion (https://github.com/GoogleCloudPlatform/scion) at
// d9b9e6a2e1e29e428e6f8e72c2d5ab0df0475338:
// harnesses/antigravity/provision.py (its api-key method, AGY_MCP_MAPPING
// with apply_mcp_servers_simple and _translate_simple of
// harnesses/scion_harness.py, and _copy_instructions) and the
// instructions_file of harnesses/antigravity/config.yaml. Copyright 2026
// Google LLC. Licensed under the Apache License, Version 2.0.
//
// Modified for Branchyard: translated from Python to a sans-IO planner.
// MCP servers are merged by name into `mcp_config.json`, and the ones
// Branchyard installed earlier but no longer asks for are removed, leaving
// the others; an HTTP server is written as `serverUrl` and `headers`;
// instructions go between markers in GEMINI.md instead of replacing the
// file; the branch's permission policy becomes `permissions` rules in the
// CLI's settings, which Scion leaves to `--dangerously-skip-permissions`.
// Not ported: the Vertex AI (ADC) and AGY_TOKEN methods, which need a
// version probe (`agy --version`) and a generated launch wrapper; the
// thinking tier, which Scion passes through that wrapper; the onboarding
// files and hooks, which serve Scion's interactive terminal launch rather
// than the headless stream Branchyard drives.

//! Antigravity CLI, two profiles. `antigravity-acp` (`agy acp`, the
//! default) has a session channel: MCP servers and instructions go on
//! `session/new` and the first prompt, and the CLI asks Branchyard before
//! each tool through `session/request_permission`, so no permission rule
//! is written for it; the key and `modelProvider` still are, in a private
//! home. `antigravity-stream-json`'s driver has no channel for MCP servers
//! or instructions, so they go into its configuration, in a private home.
//!
//! The headless stream carries no permission requests either: a tool that
//! needs approval is soft-denied unless a rule under `permissions.allow` in
//! `~/.gemini/antigravity-cli/settings.json` allows it
//! (<https://antigravity.google/docs/cli/headless/>). The branch's policy
//! ([`Context::permissions`]) becomes those rules here; see [`rules`].

use serde_json::{json, Map, Value};

use crate::auth::{Method, Spec};
use crate::edit::{path, Edit, JsonEdit};
use crate::permissions::{Permissions, PermissionsWritten};
use crate::{
    needs_private_home, pass_session, unsupported, unused, Context, EnvVar, McpServer, Plan,
    Protocol, Provisioner, Refused, RemoteMcpServer, RemoteTransport,
};

const MCP_CONFIG: &str = ".gemini/config/mcp_config.json";
const INSTRUCTIONS: &str = ".gemini/GEMINI.md";
/// The CLI's settings, which hold its permission rules.
pub const SETTINGS: &str = ".gemini/antigravity-cli/settings.json";
/// The ACP server's settings, written alongside [`SETTINGS`] when Antigravity
/// routes through the GenAI model gateway.
pub const ACP_SETTINGS: &str = ".gemini/antigravity-acp/settings.json";

/// The project file `agy acp` reads its permission rules from: over ACP the
/// `permissions` lists in [`SETTINGS`] are not read (Antigravity CLI
/// 1.4.12, 4 November 2026), and every ACP session uses this project.
pub const ACP_PROJECT: &str = ".gemini/config/projects/default-cli-project.json";

/// `ask` rules for every action kind the CLI checks, in forms distinct from
/// the usual allow rules: an identical string in `allow` would win over the
/// `ask`, and `command(regex:.*)` and `write_file(/)` beat `command(*)` and
/// `write_file(*)` (Antigravity CLI 1.4.12, 4 November 2026).
pub const ACP_ASK: &[&str] = &[
    "command(regex:.*)",
    "write_file(/)",
    "read_file(/)",
    "read_url(*)",
    "execute_url(*)",
    "mcp(*)",
];

/// The CLI's shell tool, by the name its stream gives it
/// (`step_update.tool_name`, seen from agy 1.3.3).
pub const SHELL_TOOL: &str = "run_command";

/// The tool name a policy denies to stop file edits: the CLI's own
/// permission action, and the name in Branchyard's list of edit tools.
const WRITE_TOOL: &str = "write_file";

/// The actions of the CLI's permission rules, `action(target)`, from its
/// permissions page (<https://antigravity.google/docs/permissions?tab=cli>).
const ACTIONS: &[&str] = &[
    "read_file",
    "write_file",
    "read_url",
    "execute_url",
    "command",
    "unsandboxed",
    "mcp",
];

pub const AUTH: Spec = Spec {
    harness: "antigravity",
    methods: &[Method::env(
        "api-key",
        &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        "set GEMINI_API_KEY or GOOGLE_API_KEY",
    )],
};

/// A server as Antigravity's `mcpServers` entry: Scion's simple mapping,
/// with the transport as `type`.
pub fn mcp_entry(server: &McpServer) -> Value {
    let mut entry = Map::new();
    entry.insert("type".into(), json!("stdio"));
    entry.insert("command".into(), json!(server.command));
    if !server.args.is_empty() {
        entry.insert("args".into(), json!(server.args));
    }
    if !server.env.is_empty() {
        let env: Map<String, Value> = server
            .env
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        entry.insert("env".into(), Value::Object(env));
    }
    Value::Object(entry)
}

/// A streamable HTTP server as Antigravity's `mcpServers` entry: `serverUrl`
/// and `headers`, the keys its MCP page documents
/// (<https://antigravity.google/docs/mcp>); agy 1.3.3's own MCP guide also
/// accepts `serverUrl`.
pub fn remote_entry(server: &RemoteMcpServer) -> Value {
    let mut entry = Map::new();
    entry.insert("serverUrl".into(), json!(server.url));
    if !server.headers.is_empty() {
        let headers: Map<String, Value> = server
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        entry.insert("headers".into(), Value::Object(headers));
    }
    Value::Object(entry)
}

/// The rules the CLI reads, from the branch's policy. Never wider than the
/// policy: what it would ask a person about is left to the CLI's default,
/// which soft-denies it headless. In order:
///
/// - The policy's own rules already in the CLI's form (`command(cargo
///   test)`, `mcp(docs/search)`, ...), allowed or denied as the policy says.
/// - Commands, when the policy allows the shell ([`SHELL_TOOL`]):
///   `command(*)`, every command, as the policy says (`full` and `--yes`
///   allow the shell outright, and the CLI's `run_command` is the shell).
///   When it allows only Branchyard's delegation commands: `by` alone, and
///   `by`'s path, each as a regular expression over the line from the
///   program on (`command(regex:by .*)`), never a bare program prefix, which
///   agy 1.3.3 did not match against a line with a redirection; a `by` path
///   holding whitespace gets no rule of its own.
/// - File writes, when the policy allows file edits (`WRITE_TOOL`): the
///   workspace's absolute path as `write_file(<workspace>)`, which the CLI
///   reads as the directory and everything under it, or `write_file(*)`
///   where the policy also allows the shell, which can write anywhere
///   anyway. agy 1.4.7 headless soft-denies a `write_file` that no rule
///   allows (checked on 25 October 2026: "no permissions.allow rule in its
///   settings lets it run", and the turn ended with no changes), whatever
///   its documentation says about the workspace.
/// - Each MCP server the turn gives the harness: `mcp(<server>/*)` when the
///   policy allows all its tools (`mcp__<server>__*`, `mcp__*`, the
///   fallback; for Branchyard's own server, also its delegation-command
///   rule), and `mcp(<server>/<tool>)` for a rule naming one tool.
/// - `write_file(*)` denied when the policy denies file edits.
pub fn rules(context: &Context, permissions: &Permissions) -> PermissionsWritten {
    let mut allow: Vec<String> = Vec::new();
    let mut deny: Vec<String> = Vec::new();
    for rule in permissions
        .rules
        .iter()
        .filter(|r| r.delegation_by.is_none() && native(&r.tool))
    {
        match rule.allow {
            true => allow.push(rule.tool.clone()),
            false => deny.push(rule.tool.clone()),
        }
    }
    let shell = permissions.decide(SHELL_TOOL) == Some(true);
    let delegation = permissions.delegation_by(SHELL_TOOL);
    if shell {
        // The policy allows the shell, so every command: a narrower list
        // (`git` and `by`, until 16 October 2026) left a `full` branch
        // unable to run its tests headless, where the CLI soft-denies.
        allow.push("command(*)".into());
    } else if let Some(by) = permissions.by.as_deref().filter(|_| delegation.is_some()) {
        allow.extend(command("by"));
        allow.extend(command(by));
        allow.extend(delegation.and_then(command));
    }
    if permissions.decide(WRITE_TOOL) == Some(true) {
        if shell {
            allow.push("write_file(*)".into());
        } else if !context.workspace.is_empty() && !context.workspace.contains(char::is_whitespace)
        {
            // The CLI splits a rule's pattern on whitespace: a workspace
            // path holding any gets no rule of its own.
            allow.push(format!("write_file({})", context.workspace));
        }
    }
    let servers = context
        .mcp_servers
        .iter()
        .map(|s| s.name.as_str())
        .chain(context.remote_mcp_servers.iter().map(|s| s.name.as_str()));
    for server in servers {
        for (tool, allowed) in permissions.mcp_tool_rules(server) {
            let rule = format!("mcp({server}/{tool})");
            match allowed {
                true => allow.push(rule),
                false => deny.push(rule),
            }
        }
        if permissions.decide_server(server) == Some(true) {
            allow.push(format!("mcp({server}/*)"));
        }
    }
    if permissions.decide(WRITE_TOOL) == Some(false) {
        deny.push("write_file(*)".into());
    }
    PermissionsWritten {
        path: SETTINGS.into(),
        allow: distinct(allow),
        deny: distinct(deny),
    }
}

/// Whether `tool` is already a rule in the CLI's form, `action(target)`.
fn native(tool: &str) -> bool {
    tool.split_once('(').is_some_and(|(action, rest)| {
        ACTIONS.contains(&action) && rest.len() > 1 && rest.ends_with(')')
    })
}

/// `command(regex:<program> .*)`, with the program's regular-expression
/// characters escaped; `None` for a program holding whitespace, which the
/// CLI splits a rule's pattern on.
fn command(program: &str) -> Option<String> {
    if program.is_empty() || program.contains(char::is_whitespace) {
        return None;
    }
    let mut escaped = String::new();
    for c in program.chars() {
        if "\\.+*?()|[]{}^$".contains(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    Some(format!("command(regex:{escaped} .*)"))
}

/// `rules` without repeats, in their first order.
fn distinct(rules: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for rule in rules {
        if !out.contains(&rule) {
            out.push(rule);
        }
    }
    out
}

pub(crate) struct Antigravity;

impl Provisioner for Antigravity {
    fn harness(&self) -> &'static str {
        "antigravity"
    }

    fn scion(&self) -> Option<&'static str> {
        Some("antigravity")
    }

    fn plan(&self, context: &Context) -> Result<Plan, Refused> {
        let why = "Branchyard's translation of Scion's Antigravity provisioner has no setting \
                   for it";
        if context.effort.is_some() {
            return Err(unsupported(context, "reasoning effort", why));
        }
        if let Some(server) = context
            .remote_mcp_servers
            .iter()
            .find(|s| s.transport == RemoteTransport::Sse)
        {
            return Err(unsupported(
                context,
                &format!("the SSE MCP server {}", server.name),
                "agy 1.3.3's MCP guide says the legacy HTTP+SSE transport is not supported; \
                 give it a streamable HTTP endpoint",
            ));
        }
        let mut plan = Plan::default();
        plan.session.model = context.model.clone();
        // Over ACP the driver carries MCP servers and instructions on the
        // session and answers the CLI's permission requests itself: the
        // rules below would only let the CLI skip asking.
        let acp = context.protocol == Protocol::Acp;
        let given: Vec<&str> = context.secrets.iter().map(|s| s.name.as_str()).collect();
        let on_agy_gateway = context
            .model_gateway
            .as_ref()
            .filter(|gw| gw.genai || gw.business_ai_code);
        if let Some(gw) = on_agy_gateway {
            plan.session.skip_acp_auth = true;
            if context.private_home {
                let (prefix, wire_proto) = if gw.genai {
                    ("genai", "genai")
                } else {
                    ("google-businessaicode", "google-businessaicode")
                };
                let gw_url = format!("{}/{prefix}", gw.url.trim_end_matches('/'));
                let gateway_edits = vec![
                    JsonEdit::Remove(path(&["modelProvider"])),
                    JsonEdit::Set(path(&["auth", "type"]), json!("gateway")),
                    JsonEdit::Set(
                        path(&["gateway"]),
                        json!({
                            "enabled": true,
                            "url": gw_url,
                            "wireProtocol": wire_proto,
                        }),
                    ),
                ];
                for target in [SETTINGS, ACP_SETTINGS] {
                    plan.edit(
                        target,
                        false,
                        Edit::Json {
                            edits: gateway_edits.clone(),
                            comment_lines: false,
                        },
                    );
                }
            }
        } else if let Some(resolved) = AUTH.select(&given, context.auth.as_deref())? {
            plan.auth = Some(resolved.method.to_owned());
            let key = resolved.env()?;
            // agy 1.3.3 reads the key from GEMINI_API_KEY alone (a
            // GOOGLE_API_KEY has no effect), and only with `modelProvider`
            // set to `gemini` in its settings; otherwise it asks for a
            // Google sign-in, which a headless run cannot give. The setting
            // goes into the private home every secret needs.
            plan.secret_env(
                key,
                "GEMINI_API_KEY",
                context.secret(key).unwrap_or_default(),
                true,
            );
            plan.edit(
                SETTINGS,
                false,
                Edit::Json {
                    edits: vec![JsonEdit::Set(path(&["modelProvider"]), json!("gemini"))],
                    comment_lines: false,
                },
            );
        }
        plan.unused_secrets = unused(context, &AUTH.names());
        if let Some(telemetry) = &context.telemetry {
            let on = telemetry.enabled;
            let exporter = if on { "otlp" } else { "none" };
            for (name, value) in [
                ("OTEL_SDK_DISABLED", if on { "false" } else { "true" }),
                ("OTEL_LOG_USER_PROMPTS", "0"),
                ("OTEL_METRICS_EXPORTER", exporter),
                ("OTEL_LOGS_EXPORTER", exporter),
                ("OTEL_TRACES_EXPORTER", exporter),
            ] {
                plan.set_env(EnvVar::plain(name, value));
            }
            if on {
                let endpoint = telemetry.endpoint();
                let proto = telemetry.resolved_protocol();
                plan.set_env(EnvVar::plain("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint));
                plan.set_env(EnvVar::plain("OTEL_EXPORTER_OTLP_PROTOCOL", proto));
                if proto != "grpc" {
                    plan.set_env(EnvVar::plain(
                        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
                        telemetry.signal_endpoint("metrics"),
                    ));
                    plan.set_env(EnvVar::plain(
                        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
                        telemetry.signal_endpoint("logs"),
                    ));
                    plan.set_env(EnvVar::plain(
                        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                        telemetry.signal_endpoint("traces"),
                    ));
                }
            } else {
                for name in [
                    "OTEL_EXPORTER_OTLP_ENDPOINT",
                    "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
                    "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
                    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                ] {
                    plan.set_env(EnvVar::plain(name, ""));
                }
            }
        }

        if acp {
            pass_session(context, &mut plan);
        }
        // MCP servers: merged by name; stale ones Branchyard installed go.
        // Over ACP none is installed, and ones an earlier stream-json turn
        // installed in this home are taken back.
        if !acp && (!context.mcp_servers.is_empty() || !context.remote_mcp_servers.is_empty()) {
            needs_private_home(context, "MCP servers")?;
        }
        let names: Vec<String> = match acp {
            true => Vec::new(),
            false => context
                .mcp_servers
                .iter()
                .map(|s| s.name.clone())
                .chain(context.remote_mcp_servers.iter().map(|s| s.name.clone()))
                .collect(),
        };
        if context.private_home && (!names.is_empty() || !context.installed.mcp_servers.is_empty())
        {
            let mut edits: Vec<JsonEdit> = context
                .installed
                .mcp_servers
                .iter()
                .filter(|name| !names.contains(name))
                .map(|name| JsonEdit::Remove(path(&["mcpServers", name])))
                .collect();
            edits.extend(context.mcp_servers.iter().map(|server| {
                JsonEdit::Set(path(&["mcpServers", &server.name]), mcp_entry(server))
            }));
            edits.extend(context.remote_mcp_servers.iter().map(|server| {
                JsonEdit::Set(path(&["mcpServers", &server.name]), remote_entry(server))
            }));
            // A server's variables or headers may carry a token, such as
            // Branchyard's delegation token.
            let secret = context.mcp_servers.iter().any(|s| !s.env.is_empty())
                || context
                    .remote_mcp_servers
                    .iter()
                    .any(|s| !s.headers.is_empty());
            plan.edit(
                MCP_CONFIG,
                secret,
                Edit::Json {
                    edits,
                    comment_lines: false,
                },
            );
            plan.installed_mcp_servers = Some(names);
        }

        // Permission rules: the branch's policy, in a private home only. A
        // home that is yours keeps the rules you set. Over ACP, none: the
        // CLI asks Branchyard, and rules an earlier stream-json turn wrote
        // into this home are taken back.
        if context.private_home
            && (context.permissions.is_some() || context.installed.permissions.is_some())
        {
            let written = match &context.permissions {
                Some(permissions) if !acp => rules(context, permissions),
                _ => PermissionsWritten {
                    path: SETTINGS.into(),
                    ..PermissionsWritten::default()
                },
            };
            let before = context.installed.permissions.clone().unwrap_or_default();
            let mut edits = Vec::new();
            for (list, now, earlier) in [
                ("allow", &written.allow, &before.allow),
                ("deny", &written.deny, &before.deny),
            ] {
                let key = path(&["permissions", list]);
                edits.extend(
                    earlier
                        .iter()
                        .filter(|rule| !now.contains(rule))
                        .map(|rule| JsonEdit::Pull(key.clone(), json!(rule))),
                );
                edits.extend(
                    now.iter()
                        .map(|rule| JsonEdit::Push(key.clone(), json!(rule))),
                );
            }
            if !edits.is_empty() {
                plan.edit(
                    SETTINGS,
                    false,
                    Edit::Json {
                        edits,
                        comment_lines: false,
                    },
                );
            }
            plan.permissions = Some(written);
        }

        // Over ACP, in a private home: the project file's `ask` rules send
        // commands, writes, edits and reads to Branchyard, where by default
        // only commands ask; the policy's denials refuse first, and no
        // `allow` lets a call skip asking. `toolPermission` is pinned away
        // from `always-proceed`, which would let commands run unasked. See
        // docs/harness-integration.md#composing-with-a-harnesss-own-permissions.
        if acp && context.private_home {
            let deny = context
                .permissions
                .as_ref()
                .map(|permissions| rules(context, permissions).deny)
                .unwrap_or_default();
            let grants = ["permissionGrants", "permissionGrants"];
            let at = |list: &str| path(&[grants[0], grants[1], list]);
            plan.edit(
                ACP_PROJECT,
                false,
                Edit::Json {
                    edits: vec![
                        JsonEdit::Remove(at("allow")),
                        JsonEdit::Set(at("ask"), json!(ACP_ASK)),
                        JsonEdit::Set(at("deny"), json!(deny)),
                    ],
                    comment_lines: false,
                },
            );
            plan.edit(
                SETTINGS,
                false,
                Edit::Json {
                    edits: vec![JsonEdit::Set(
                        path(&["toolPermission"]),
                        json!("request-review"),
                    )],
                    comment_lines: false,
                },
            );
        }

        // Instructions: Branchyard's block in GEMINI.md, for the stream;
        // over ACP they went on the session above, and a block an earlier
        // stream-json turn left in this home is removed.
        match (&context.instructions, context.private_home) {
            (Some(_), false) if !acp => needs_private_home(context, "Standing instructions")?,
            (_, false) => {}
            (instructions, true) => plan.edit(
                INSTRUCTIONS,
                false,
                Edit::Block(
                    instructions
                        .as_ref()
                        .filter(|_| !acp)
                        .map(|i| crate::instructions::section("Agent Instructions", &i.text)),
                ),
            ),
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::{Fallback, PermissionRule, DELEGATION_SERVER};

    fn rule(tool: &str, allow: bool) -> PermissionRule {
        PermissionRule {
            tool: tool.into(),
            allow,
            delegation_by: None,
        }
    }

    fn context(servers: &[&str]) -> Context {
        let mut context = Context::new(
            "antigravity",
            Protocol::AntigravityStreamJson,
            "/home/branch",
            "/work",
        );
        context.mcp_servers = servers
            .iter()
            .map(|name| McpServer {
                name: (*name).into(),
                command: "/bin/true".into(),
                args: Vec::new(),
                env: Vec::new(),
            })
            .collect();
        context
    }

    /// `full`, with Branchyard's server and `by` on the harness's path:
    /// every command, which covers `by`, and every tool of each server.
    /// Over ACP the CLI asks Branchyard, so the policy becomes no rule,
    /// and MCP servers and instructions travel on the session, with or
    /// without a private home; rules and servers an earlier stream-json
    /// turn wrote into the same home are taken back.
    #[test]
    fn over_acp_the_session_carries_servers_and_instructions_and_no_rule_is_written() {
        let mut context = context(&[DELEGATION_SERVER]);
        context.protocol = Protocol::Acp;
        context.instructions = Some(crate::Instructions {
            text: "Be brief.".into(),
            plugin_dir: None,
            plugin_append: None,
        });
        context.permissions = Some(Permissions::new(Fallback::Allow));
        // Local mode: nothing is written, nothing is refused.
        let plan = Antigravity.plan(&context).unwrap();
        assert_eq!(plan.session.mcp_servers, context.mcp_servers);
        assert_eq!(plan.session.instructions, context.instructions);
        let paths: Vec<&str> = plan.files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.is_empty(), "{paths:?}");
        assert_eq!(plan.permissions, None);
        // A private home with a stream-json turn's leftovers.
        context.private_home = true;
        context.installed.mcp_servers = vec![DELEGATION_SERVER.into()];
        context.installed.permissions = Some(PermissionsWritten {
            path: SETTINGS.into(),
            allow: vec!["command(*)".into()],
            deny: Vec::new(),
        });
        let plan = Antigravity.plan(&context).unwrap();
        assert_eq!(plan.session.mcp_servers, context.mcp_servers);
        let written = plan.permissions.unwrap();
        assert!(written.allow.is_empty() && written.deny.is_empty());
        assert_eq!(plan.installed_mcp_servers, Some(Vec::new()));
        let paths: Vec<&str> = plan.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, [MCP_CONFIG, SETTINGS, ACP_PROJECT, INSTRUCTIONS]);
        let text = plan
            .files
            .iter()
            .map(|f| format!("{:?}", f.edits))
            .collect::<String>();
        assert!(text.contains("Pull") && text.contains("Remove"), "{text}");
        assert!(!text.contains("Be brief."), "{text}");
    }

    #[test]
    fn an_allowed_shell_gets_every_command() {
        let permissions = Permissions {
            by: Some("/opt/by.d/bin/by".into()),
            ..Permissions::new(Fallback::Allow)
        };
        let written = rules(&context(&[DELEGATION_SERVER, "docs"]), &permissions);
        assert_eq!(
            written.allow,
            [
                "command(*)",
                "write_file(*)",
                "mcp(branchyard/*)",
                "mcp(docs/*)"
            ]
        );
        assert!(written.deny.is_empty());
    }

    /// The delegation rule alone allows `by` and Branchyard's tools, not
    /// git, not another server's tools; a denying fallback denies writes.
    #[test]
    fn delegation_commands_alone_allow_by_and_branchyards_tools() {
        let permissions = Permissions {
            rules: vec![PermissionRule {
                tool: "*".into(),
                allow: true,
                delegation_by: Some("/usr/local/bin/by".into()),
            }],
            by: Some("/usr/local/bin/by".into()),
            ..Permissions::new(Fallback::Deny)
        };
        let written = rules(&context(&[DELEGATION_SERVER, "docs"]), &permissions);
        assert_eq!(
            written.allow,
            [
                "command(regex:by .*)",
                "command(regex:/usr/local/bin/by .*)",
                "mcp(branchyard/*)",
            ]
        );
        assert_eq!(written.deny, ["write_file(*)"]);
    }

    /// A policy that asks allows nothing it would have asked about, and
    /// passes through the rules it states in the CLI's form; a rule naming
    /// one MCP tool becomes one for that tool.
    #[test]
    fn what_a_policy_asks_about_is_not_allowed_and_native_rules_pass_through() {
        let permissions = Permissions {
            rules: vec![
                rule("command(regex:cargo (build|test) .*)", true),
                rule("command(rm)", false),
                rule("mcp__docs__search", true),
                rule("mcp__docs__drop", false),
                rule("Bash", true),
                rule("command(", true),
            ],
            by: Some("/usr/local/bin/by".into()),
            ..Permissions::new(Fallback::Ask)
        };
        let written = rules(&context(&[DELEGATION_SERVER, "docs"]), &permissions);
        assert_eq!(
            written.allow,
            ["command(regex:cargo (build|test) .*)", "mcp(docs/search)"]
        );
        assert_eq!(written.deny, ["command(rm)", "mcp(docs/drop)"]);
    }

    /// `read-only` and `edit-worktree`, as Branchyard's presets name their
    /// tools: no command, and writes denied by the first and allowed, in the
    /// workspace and nowhere else, by the second (agy 1.4.7 headless
    /// soft-denies a write no rule allows).
    #[test]
    fn the_presets_that_deny_the_shell_allow_no_command() {
        let shell = ["Bash", "run_command", "shell"];
        let read_only = Permissions {
            rules: shell
                .iter()
                .chain(&["write_file", "Edit"])
                .map(|t| rule(t, false))
                .chain([rule("Read", true)])
                .collect(),
            by: Some("/usr/local/bin/by".into()),
            ..Permissions::new(Fallback::Deny)
        };
        let written = rules(&context(&[]), &read_only);
        assert!(written.allow.is_empty(), "{written:?}");
        assert_eq!(written.deny, ["write_file(*)"]);
        let edit_worktree = Permissions {
            rules: shell
                .iter()
                .map(|t| rule(t, false))
                .chain([rule("write_file", true)])
                .collect(),
            ..read_only
        };
        let written = rules(&context(&[]), &edit_worktree);
        assert_eq!(written.allow, ["write_file(/work)"]);
        assert!(written.deny.is_empty());
        // The CLI splits a rule's pattern on whitespace: no rule rather
        // than a wrong one.
        let mut spaced = context(&[]);
        spaced.workspace = "/my work".into();
        assert!(rules(&spaced, &edit_worktree).is_empty());
    }

    /// Over ACP, in a private home: the project file `agy acp` reads asks
    /// about every action kind, carries the policy's denials and no allow,
    /// and the settings pin `toolPermission` away from `always-proceed`.
    #[test]
    fn over_acp_a_private_home_asks_about_every_action_and_keeps_denials() {
        let mut context = context(&[]);
        context.protocol = Protocol::Acp;
        context.private_home = true;
        context.permissions = Some(Permissions {
            rules: vec![rule(WRITE_TOOL, false)],
            ..Permissions::new(Fallback::Ask)
        });
        let plan = Antigravity.plan(&context).unwrap();
        let project = plan.files.iter().find(|f| f.path == ACP_PROJECT).unwrap();
        let existing = r#"{"name": "default-cli-project",
            "permissionGrants": {"permissionGrants": {"allow": ["command(*)"]}}}"#;
        let out = crate::edit::apply_all(&project.edits, Some(existing))
            .unwrap()
            .unwrap();
        let written: Value = serde_json::from_str(&out).unwrap();
        let grants = &written["permissionGrants"]["permissionGrants"];
        assert_eq!(grants["ask"], json!(ACP_ASK));
        assert_eq!(grants["deny"], json!(["write_file(*)"]));
        assert!(grants.get("allow").is_none(), "{out}");
        assert_eq!(written["name"], "default-cli-project");
        let settings = plan.files.iter().find(|f| f.path == SETTINGS).unwrap();
        let out = crate::edit::apply_all(&settings.edits, None)
            .unwrap()
            .unwrap();
        let settings: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(settings["toolPermission"], "request-review");

        // The user's own home is theirs: nothing is written.
        context.private_home = false;
        let plan = Antigravity.plan(&context).unwrap();
        assert!(plan.files.iter().all(|f| f.path != ACP_PROJECT));
    }
}
