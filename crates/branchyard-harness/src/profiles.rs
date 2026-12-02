//! Harness profiles: which driver speaks to each harness, and how it starts.
//!
//! Every integration target in `docs/harness-integration.md` appears here,
//! either with one or more implemented profiles or as not yet implemented
//! with the reason. Harness IDs are the ones in `branchyard_controls::harness`.
//!
//! Commands name executables resolved inside the harness image; images pin
//! the versions. Implemented means the driver exists and passes its protocol
//! tests, not that the profile has passed runtime qualification.

use crate::acp::Acp;
use crate::amp::Amp;
use crate::antigravity::Antigravity;
use crate::claude_code::ClaudeCode;
use crate::codex::Codex;
use crate::pi::Pi;
use crate::{Binding, Composition, Driver};

/// The wire protocol a profile uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    /// Claude Code print mode with stream-json and stdio permission prompts.
    ClaudeStreamJson,
    /// Codex App Server JSON-RPC.
    CodexAppServer,
    /// Agent Client Protocol v1.
    Acp,
    /// Antigravity CLI headless NDJSON (`event`-framed stream-json).
    AntigravityStreamJson,
    /// Pi RPC mode.
    PiRpc,
    /// Amp execute mode with streaming JSON input and output.
    AmpStreamJson,
}

/// One way to drive one harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Profile {
    /// Profile identifier, unique across the catalog.
    pub id: &'static str,
    /// Harness ID in `branchyard_controls::harness`.
    pub harness: &'static str,
    pub protocol: Protocol,
    /// Executable and fixed arguments. Drivers append protocol arguments.
    pub command: &'static [&'static str],
    /// Harness version whose protocol the driver was checked against, when a
    /// real transcript or generated schema exists for it; otherwise the
    /// evidence the driver rests on, named as such.
    pub checked_against: Option<&'static str>,
    /// ACP `_meta` for session requests, as JSON.
    pub acp_session_meta: Option<&'static str>,
    /// The ACP auth method (an `authMethods` id from the agent's `initialize`
    /// response) to authenticate with when resuming a session fails with
    /// `auth_required`; see [`Acp::with_auth_method`].
    pub acp_auth_method: Option<&'static str>,
    /// ACP only: the agent lists its models in its `session/new` answer
    /// (`models.availableModels`) and takes one through the unstable
    /// `session/set_model`, so the profile offers the `model` capability
    /// ([`Acp::with_models`]). Verified against the agent, never assumed.
    pub acp_models: bool,
    /// ACP only: the agent's prompt response carries the turn's token
    /// `usage` (the unstable end-of-turn usage), which the driver reports
    /// ([`Acp::with_usage`]). Verified against the agent, never assumed.
    pub acp_usage: bool,
    /// ACP only: the agent lists no models but its session answer carries a
    /// `model` config option, and the pinned model is chosen with
    /// `session/set_config_option` ([`Acp::with_config_model`]). Verified
    /// against the agent, never assumed.
    pub acp_config_model: bool,
    /// ACP only: why the agent's tool approvals are partial, when a probe
    /// saw it run a tool without asking ([`Acp::with_approvals_caveat`]).
    /// The compatibility matrix and the qualification runner read it.
    pub acp_approvals_caveat: Option<&'static str>,
    /// ACP only: the session modes the agent asks its client in; any other
    /// is refused ([`Acp::with_modes`]).
    pub acp_modes: Option<&'static [&'static str]>,
    /// How this profile composes with the harness's own permission system
    /// ([`Composition`]): when Branchyard's restrictions bind and why.
    pub composition: Composition,
}

impl Profile {
    /// A fresh driver for this profile.
    pub fn driver(&self) -> Box<dyn Driver> {
        self.driver_with(self.command.iter().map(|part| (*part).to_owned()).collect())
    }

    /// A fresh driver launching `command` instead of the profile's own, for
    /// an executable installed under another path.
    pub fn driver_with(&self, command: Vec<String>) -> Box<dyn Driver> {
        self.driver_for_auth(command, false)
    }

    /// A fresh driver launching `command`, omitting `acp_auth_method` when
    /// `gateway_auth` is `true` (so an ACP agent configured with LLM gateway
    /// authentication does not force a provider API-key `authenticate`
    /// handshake).
    #[allow(clippy::expect_used)] // ratchet: branchyard-harness
    pub fn driver_for_auth(&self, command: Vec<String>, gateway_auth: bool) -> Box<dyn Driver> {
        match self.protocol {
            Protocol::ClaudeStreamJson => Box::new(ClaudeCode::new(command)),
            Protocol::CodexAppServer => Box::new(Codex::new(command)),
            Protocol::AntigravityStreamJson => Box::new(Antigravity::new(command)),
            Protocol::PiRpc => Box::new(Pi::new(command)),
            Protocol::AmpStreamJson => Box::new(Amp::new(command)),
            Protocol::Acp => {
                let mut driver = Acp::new(command);
                if let Some(meta) = self.acp_session_meta {
                    driver = driver
                        .with_session_meta(serde_json::from_str(meta).expect("valid profile meta"));
                }
                if let Some(method) = self.acp_auth_method {
                    driver = driver.with_auth_method(method);
                }
                if gateway_auth {
                    driver = driver.without_auth_method();
                }
                if self.acp_models {
                    driver = driver.with_models();
                }
                if self.acp_usage {
                    driver = driver.with_usage();
                }
                if self.acp_config_model {
                    driver = driver.with_config_model();
                }
                if let Some(caveat) = self.acp_approvals_caveat {
                    driver = driver.with_approvals_caveat(caveat);
                }
                if let Some(modes) = self.acp_modes {
                    driver = driver.with_modes(modes);
                }
                Box::new(driver)
            }
        }
    }
}

const fn acp(id: &'static str, harness: &'static str, command: &'static [&'static str]) -> Profile {
    Profile {
        id,
        harness,
        protocol: Protocol::Acp,
        command,
        checked_against: None,
        acp_session_meta: None,
        acp_auth_method: None,
        acp_models: false,
        acp_usage: false,
        acp_config_model: false,
        acp_approvals_caveat: None,
        acp_modes: None,
        composition: Composition::unverified(ACP_UNVERIFIED),
    }
}

/// Why an ACP profile's binding is not shown until a mechanism is verified
/// for it: ACP lets the agent ask or not, and an agent's own allow rules or
/// mode approve calls its client never sees.
const ACP_UNVERIFIED: &str = "the agent decides which calls to ask its client about, and no \
     setting that makes it ask about every call Branchyard would refuse is verified for it";

/// DeepSeek Harness confines its shell itself (`workspace-write` unless
/// `DSH_PERMISSION_MODE` says otherwise) and asks its client only for a
/// command that leaves that confinement: `echo qualified > deny-marker.txt`
/// ran under a denying policy (25 October and 1 November 2026, live).
const DSH_APPROVALS: &str = "asks only when a command leaves its own sandbox (DSH_PERMISSION_MODE, \
     workspace-write by default); a command that writes inside the workspace runs without a request";

/// Hermes asks its client for its file-edit tools and for the shell
/// commands its dangerous-command list names; any other command runs
/// (`echo qualified > deny-marker.txt` did, 25 October and 1 November 2026,
/// live).
const HERMES_APPROVALS: &str =
    "asks for file edits and for the commands its own dangerous-command \
     list names; any other shell command runs without a request";

/// Keeps permission bypass unavailable in claude-agent-acp sessions, so no
/// mode switch can skip Branchyard's permission answers. The adapter
/// otherwise enables it unless it runs as root without `IS_SANDBOX`.
const CLAUDE_ACP_NO_BYPASS: &str =
    r#"{"claudeCode":{"options":{"allowDangerouslySkipPermissions":false}}}"#;

/// How Claude Code's stream-json profile keeps both rules of a
/// [`Composition`], verified against Claude Code 2.1.317 on 3 November 2026
/// with a scripted stand-in for the Messages API (no model; the recorded
/// session is `tests/fixtures/claude-code-2.1.317-hook-routes-allowed-call.jsonl`).
const CLAUDE_STREAM_JSON_COMPOSITION: &str = "every tool call reaches Branchyard: a PreToolUse \
     hook registered at initialize answers ask, so an allow rule in the user's or the repository's \
     settings no longer approves a call on its own, and --permission-mode default overrides a \
     configured mode (the session's reported mode is checked); deny rules, other hooks' denials and \
     administrator policy still refuse first, and Branchyard writes no administrator file";

/// How Codex's app-server profile keeps both sets of rules, verified with
/// codex-cli 0.166.0 (3 November 2026). It needs a private `CODEX_HOME`.
const CODEX_COMPOSITION: &str = "in a private CODEX_HOME, Branchyard's permission profile is the \
     default, so an approved command that meets the sandbox is not run again outside it; the \
     working tree is an untrusted project, so its rules and hooks do not load; approvals go to the \
     user under untrusted, web search is off unless the policy allows everything, and the thread's \
     reported policy, reviewer and profile are checked; read-only commands Codex knows as safe run \
     inside the sandbox without asking";

/// How Gemini CLI's ACP profile keeps both sets of rules, verified with
/// Gemini CLI 0.66.0 (3 November 2026). It needs a private home.
const GEMINI_COMPOSITION: &str = "it runs with --approval-mode default and, in a home Branchyard \
     prepares, --policy naming one rule that sends every tool call to Branchyard above every \
     user-tier rule; --policy replaces the home's own policies; the session's reported mode is \
     checked; an administrator's policy rules still decide first";

/// How Qwen Code's ACP profile keeps both sets of rules, verified with
/// Qwen Code 0.26.6 (3 November 2026). It needs a private home.
const QWEN_COMPOSITION: &str = "it runs with --approval-mode default (its default, auto, lets a \
     classifier approve), and in a home Branchyard prepares a system defaults file asks about each \
     tool it names, which outranks an allow rule in any settings file; deny rules still refuse \
     first; the session's reported mode is checked; a tool a later release adds is not on the list";

/// Why Antigravity's ACP profile cannot keep a restricting policy, from
/// Antigravity CLI 1.4.12 run against a stand-in model API (4 November
/// 2026). In a home Branchyard prepares, its provisioner still writes the
/// rules that send commands, writes, edits and reads to Branchyard.
const ANTIGRAVITY_ACP_UNBOUND: &str = "in a home Branchyard prepares, ask rules send its \
     commands, file writes, edits and reads to Branchyard, but web search, scheduling and \
     subagent definitions run without asking, and a subagent's tools do not reach Branchyard";

/// A profile that routes no tool approvals at all: its harness's own
/// configuration decides every call.
const UNROUTED: &str = "the harness routes no tool approvals to Branchyard, so its own \
     configuration decides every call";

/// Implemented profiles. The first profile for a harness is its default.
pub const PROFILES: &[Profile] = &[
    Profile {
        id: "claude-code-stream-json",
        harness: "claude-code",
        protocol: Protocol::ClaudeStreamJson,
        command: &["claude"],
        checked_against: Some("Claude Code 2.1.283"),
        acp_session_meta: None,
        acp_auth_method: None,
        acp_models: false,
        acp_usage: false,
        acp_config_model: false,
        acp_approvals_caveat: None,
        acp_modes: None,
        composition: Composition {
            binding: Binding::Always,
            how: CLAUDE_STREAM_JSON_COMPOSITION,
        },
    },
    Profile {
        checked_against: Some("claude-agent-acp 0.81.2"),
        acp_session_meta: Some(CLAUDE_ACP_NO_BYPASS),
        ..acp("claude-code-acp", "claude-code", &["claude-agent-acp"])
    },
    Profile {
        id: "codex-app-server",
        harness: "codex",
        protocol: Protocol::CodexAppServer,
        command: &["codex"],
        checked_against: Some("codex-cli 0.157.1"),
        acp_session_meta: None,
        acp_auth_method: None,
        acp_models: false,
        acp_usage: false,
        acp_config_model: false,
        acp_approvals_caveat: None,
        acp_modes: None,
        composition: Composition {
            binding: Binding::PrivateHome,
            how: CODEX_COMPOSITION,
        },
    },
    acp("codex-acp", "codex", &["codex-acp"]),
    // `agy acp` (Antigravity CLI 1.4.12) speaks ACP v1 and carries what
    // the headless stream cannot: `session/cancel`, permission requests
    // for its tools, `session/set_model` from the models its
    // `session/new` lists, and the turn's token usage. The key alone is
    // enough: a `session/new` it answers `auth_required` is retried after
    // one `authenticate` with `gemini-api-key`.
    Profile {
        checked_against: Some("Antigravity CLI 1.4.12"),
        acp_auth_method: Some("gemini-api-key"),
        acp_models: true,
        acp_usage: true,
        composition: Composition::unverified(ANTIGRAVITY_ACP_UNBOUND),
        ..acp("antigravity-acp", "antigravity", &["agy", "acp"])
    },
    Profile {
        id: "antigravity-stream-json",
        harness: "antigravity",
        protocol: Protocol::AntigravityStreamJson,
        command: &["agy"],
        checked_against: Some("Antigravity CLI 1.2.11"),
        acp_session_meta: None,
        acp_auth_method: None,
        acp_models: false,
        acp_usage: false,
        acp_config_model: false,
        acp_approvals_caveat: None,
        acp_modes: None,
        composition: Composition::unverified(UNROUTED),
    },
    // The probe (1 November 2026, Oh My Pi 18.15.0) saw per-turn usage on
    // each prompt response; no `models` in `session/new`.
    Profile {
        acp_usage: true,
        ..acp("oh-my-pi-acp", "oh-my-pi", &["omp", "acp"])
    },
    Profile {
        acp_approvals_caveat: Some(DSH_APPROVALS),
        // The probe (1 November 2026, DeepSeek Harness 0.2.1-rc.5) got a
        // result to `session/set_config_option` on its `model` option.
        acp_config_model: true,
        ..acp(
            "deepseek-harness-acp",
            "deepseek-harness",
            &["dsh", "--profile", "acp"],
        )
    },
    Profile {
        // Gemini CLI's `session/new` falls back to `GEMINI_API_KEY` when its
        // settings choose no auth type; `session/load` does not, and answers
        // `auth_required` until `authenticate` has chosen one.
        acp_auth_method: Some("gemini-api-key"),
        acp_modes: Some(&["default"]),
        composition: Composition {
            binding: Binding::PrivateHome,
            how: GEMINI_COMPOSITION,
        },
        // `--acp`; 0.65.0's `--help` calls `--experimental-acp` deprecated
        // (it still starts ACP mode, and `--command` can still pass it to a
        // release from before `--acp`).
        ..acp("gemini-cli-acp", "gemini-cli", &["gemini", "--acp"])
    },
    // The probe (1 November 2026, OpenCode 1.19.5) saw per-turn usage on
    // each prompt response; no `models` in `session/new`.
    Profile {
        acp_usage: true,
        ..acp("opencode-acp", "opencode", &["opencode", "acp"])
    },
    Profile {
        id: "pi-rpc",
        harness: "pi",
        protocol: Protocol::PiRpc,
        command: &["pi"],
        checked_against: Some("pi 0.87.1"),
        acp_session_meta: None,
        acp_auth_method: None,
        acp_models: false,
        acp_usage: false,
        acp_config_model: false,
        acp_approvals_caveat: None,
        acp_modes: None,
        composition: Composition::unverified(UNROUTED),
    },
    acp("goose-acp", "goose", &["goose", "acp"]),
    acp("cursor-acp", "cursor", &["agent", "acp"]),
    acp(
        "github-copilot-acp",
        "github-copilot",
        &["copilot", "--acp"],
    ),
    Profile {
        id: "amp-stream-json",
        harness: "amp",
        protocol: Protocol::AmpStreamJson,
        command: &["amp"],
        checked_against: Some("documentation only, not recorded"),
        acp_session_meta: None,
        acp_auth_method: None,
        acp_models: false,
        acp_usage: false,
        acp_config_model: false,
        acp_approvals_caveat: None,
        acp_modes: None,
        composition: Composition::unverified(UNROUTED),
    },
    Profile {
        acp_modes: Some(&["default"]),
        composition: Composition {
            binding: Binding::PrivateHome,
            how: QWEN_COMPOSITION,
        },
        ..acp("qwen-code-acp", "qwen-code", &["qwen", "--acp"])
    },
    acp("kimi-cli-acp", "kimi-cli", &["kimi", "acp"]),
    // The probe (1 November 2026, Hermes 0.19.0) listed `models` in
    // `session/new`, took `session/set_model` (answered `{}`), and saw
    // per-turn usage on each prompt response.
    Profile {
        acp_models: true,
        acp_usage: true,
        acp_approvals_caveat: Some(HERMES_APPROVALS),
        ..acp("hermes-acp", "hermes", &["hermes", "acp"])
    },
];

/// Integration targets without a driver yet, and why.
pub const NOT_IMPLEMENTED: &[(&str, &str)] = &[(
    "aider",
    "batch process without a persistent protocol; needs a separate batch profile, not a session driver",
)];

/// The default profile for a harness.
pub fn default_for(harness: &str) -> Option<&'static Profile> {
    PROFILES.iter().find(|profile| profile.harness == harness)
}

/// Look up a profile by ID.
pub fn by_id(id: &str) -> Option<&'static Profile> {
    PROFILES.iter().find(|profile| profile.id == id)
}

/// How every surface names a branch's harness to a person:
/// `claude-code (claude-code-stream-json)`, the harness ID a person types
/// (`--harness claude-code`) and the profile it resolved to. A harness
/// and profile that are one word are named once.
pub fn label(harness: &str, profile: &str) -> String {
    match harness.is_empty() || harness == profile {
        true => profile.to_owned(),
        false => format!("{harness} ({profile})"),
    }
}

impl Profile {
    /// [`label`] for this profile.
    pub fn label(&self) -> String {
        label(self.harness, self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use branchyard_controls::harness;
    use std::collections::BTreeSet;

    fn matrix() -> String {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/harness-integration.md"
        );
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn a_label_names_the_harness_typed_and_the_profile_it_resolved_to() {
        let default = default_for("claude-code").unwrap();
        assert_eq!(default.label(), "claude-code (claude-code-stream-json)");
        assert_eq!(label("x", "x"), "x");
        assert_eq!(label("", "pi-rpc"), "pi-rpc");
    }

    #[test]
    fn profile_ids_are_unique_and_harnesses_are_registered() {
        let ids: BTreeSet<_> = PROFILES.iter().map(|p| p.id).collect();
        assert_eq!(ids.len(), PROFILES.len());
        for profile in PROFILES {
            assert!(
                harness::by_id(profile.harness).is_some(),
                "{} is not registered",
                profile.harness
            );
        }
    }

    #[test]
    fn every_integration_target_is_implemented_or_explained() {
        for target in harness::HARNESSES.iter().filter(|h| h.target.is_some()) {
            let implemented = default_for(target.id).is_some();
            let explained = NOT_IMPLEMENTED.iter().any(|(id, _)| *id == target.id);
            assert!(
                implemented != explained,
                "{} must be exactly one of implemented or explained",
                target.id
            );
        }
        for (id, _) in NOT_IMPLEMENTED {
            assert!(
                harness::by_id(id).and_then(|h| h.target).is_some(),
                "{id} is not a target"
            );
        }
    }

    #[test]
    fn claude_code_and_codex_default_to_their_native_protocols() {
        assert_eq!(
            default_for("claude-code").unwrap().protocol,
            Protocol::ClaudeStreamJson
        );
        assert_eq!(
            default_for("codex").unwrap().protocol,
            Protocol::CodexAppServer
        );
        assert!(by_id("claude-code-acp").is_some() && by_id("codex-acp").is_some());
    }

    #[test]
    fn native_targets_default_to_their_native_drivers() {
        for (harness, protocol) in [("pi", Protocol::PiRpc), ("amp", Protocol::AmpStreamJson)] {
            assert_eq!(default_for(harness).unwrap().protocol, protocol);
        }
    }

    /// Antigravity's default is `agy acp`, which cancels, asks and takes a
    /// model; the headless stream stays as the alternate, and only this
    /// profile turns on the ACP driver's verified extensions.
    #[test]
    fn antigravity_defaults_to_acp_and_keeps_its_stream() {
        let default = default_for("antigravity").unwrap();
        assert_eq!(default.id, "antigravity-acp");
        assert_eq!(default.protocol, Protocol::Acp);
        assert_eq!(default.command, &["agy", "acp"]);
        assert_eq!(default.acp_auth_method, Some("gemini-api-key"));
        assert!(default.acp_models && default.acp_usage);
        let capabilities = default.driver().capabilities();
        assert!(capabilities.cancellation && capabilities.tool_approvals);
        assert!(capabilities.model && capabilities.usage);
        let stream = by_id("antigravity-stream-json").unwrap();
        assert_eq!(stream.protocol, Protocol::AntigravityStreamJson);
        // Only the profiles a probe verified turn these on; see the
        // comments on each profile.
        let verified = [
            "antigravity-acp",
            "oh-my-pi-acp",
            "opencode-acp",
            "hermes-acp",
        ];
        for profile in PROFILES.iter().filter(|p| !verified.contains(&p.id)) {
            assert!(!profile.acp_models && !profile.acp_usage, "{}", profile.id);
        }
        // Only DeepSeek Harness's `model` option has been probed with
        // `session/set_config_option`, and it answered with a result.
        assert!(PROFILES
            .iter()
            .filter(|p| p.id != "deepseek-harness-acp")
            .all(|p| !p.acp_config_model));
    }

    /// The two agents a live run saw execute a shell command without asking
    /// carry the caveat, which their drivers report under `tool_approvals`
    /// while still offering approvals; no other profile does.
    #[test]
    fn partial_approvals_are_declared_where_a_run_saw_them() {
        for profile in PROFILES {
            let reasons = profile.driver().capability_reasons();
            let caveat = reasons
                .iter()
                .find(|(c, _)| *c == "tool_approvals")
                .map(|(_, r)| *r);
            match profile.id {
                "deepseek-harness-acp" | "hermes-acp" => {
                    assert_eq!(caveat, profile.acp_approvals_caveat, "{}", profile.id);
                    assert!(caveat.is_some_and(|c| c.contains("without a request")));
                    assert!(profile.driver().capabilities().tool_approvals);
                }
                // A profile with no approvals at all (Pi, Amp, the
                // Antigravity stream) gives its own reason for the `no`.
                _ if !profile.driver().capabilities().tool_approvals => {
                    assert!(caveat.is_some(), "{}", profile.id);
                }
                _ => assert_eq!(caveat, None, "{}", profile.id),
            }
        }
    }

    #[test]
    fn acp_commands_match_the_integration_matrix() {
        let matrix = matrix();
        for profile in PROFILES.iter().filter(|p| p.protocol == Protocol::Acp) {
            if matches!(profile.id, "claude-code-acp" | "codex-acp") {
                continue; // adapters, named by package rather than command
            }
            let command = format!("`{}`", profile.command.join(" "));
            assert!(matrix.contains(&command), "{command} is not in the matrix");
        }
    }

    #[test]
    fn gateway_auth_skips_antigravity_gemini_api_key_acp_authenticate() {
        let profile = by_id("antigravity-acp").unwrap();
        let session = crate::NativeSession::new("sess-1").unwrap();
        let open = crate::Open::new(crate::SessionMode::Resume(session), "/workspace");
        let init = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": true},
                "authMethods": [{"id": "gemini-api-key", "name": "Gemini API key"}]
            }
        });
        let auth_err = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "error": {"code": -32000, "message": "auth_required"}
        });

        let mut stock = profile.driver_for_auth(vec!["agy".into(), "acp".into()], false);
        stock.open(open.clone()).unwrap();
        stock.receive(init.to_string().as_bytes());
        let retry = stock.receive(auth_err.to_string().as_bytes());
        assert_eq!(retry.frames.len(), 1);
        assert!(String::from_utf8_lossy(&retry.frames[0]).contains("\"method\":\"authenticate\""));

        let mut gw = profile.driver_for_auth(vec!["agy".into(), "acp".into()], true);
        gw.open(open).unwrap();
        gw.receive(init.to_string().as_bytes());
        let no_auth = gw.receive(auth_err.to_string().as_bytes());
        assert!(no_auth.frames.is_empty());
        assert!(matches!(
            no_auth.events.as_slice(),
            [crate::Event::OpenFailed { .. }]
        ));
    }
}
