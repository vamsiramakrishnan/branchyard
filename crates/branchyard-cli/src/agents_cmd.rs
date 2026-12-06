//! `by agents`: discover, invoke and sync trust priors for shared and
//! connected agents registered on the repository's AIPlex access point
//! (`AgentPlex`). See `docs/model-gateway.md#aiplex-as-the-backend`.

use branchyard::aiplex_sync::AiplexClient;
use serde_json::{json, Value};

use crate::args::AgentsAction;
use crate::commands::{open, print, Env, Outcome, Target};
use crate::errors::Report;
use crate::render::{table, Cell, Column, Tone};

/// Examples shown under `by agents --help`.
pub const AGENTS_EXAMPLES: &str = "\
Examples:
  by agents list
  by agents invoke local-agent --input '{\"query\":\"status\"}'
  by agents sync-priors";

/// Dispatch `by agents <action>`.
pub fn main(env: &Env, target: &Target, action: &AgentsAction, as_json: bool) -> Outcome {
    if let Target::Remote(_) = target {
        return Err(Report::usage(
            "by agents talks to the repository's configured AIPlex access point directly",
        )
        .next("run by agents without --remote, or configure an AIPlex backend with `by models connect <access-point>`")
        .into());
    }
    let yard = open()?;
    match action {
        AgentsAction::List { backend } => list(env, &yard, backend.as_deref(), as_json),
        AgentsAction::Invoke {
            agent,
            input,
            backend,
        } => invoke(&yard, agent, input, backend.as_deref(), as_json),
        AgentsAction::SyncPriors { backend } => sync_priors(&yard, backend.as_deref(), as_json),
    }
}

fn client_for(
    yard: &branchyard::Yard,
    backend: Option<&str>,
) -> Result<AiplexClient, crate::commands::Failure> {
    AiplexClient::from_yard(yard, backend).map_err(|err| {
        Report::new("aiplex", err.to_string())
            .next("connect an AIPlex access point with `by models connect <access-point>` (or `aiplex connect <ap> --client branchyard --write`)")
            .into()
    })
}

fn list(env: &Env, yard: &branchyard::Yard, backend: Option<&str>, as_json: bool) -> Outcome {
    let client = client_for(yard, backend)?;
    let resp = client.list_agents().map_err(|err| {
        Report::new("aiplex", format!("list agents failed: {err}"))
            .next("check AIPlex connectivity with `by doctor` or `aiplex status`")
    })?;
    print(&render_agents_list(&resp, env.style(), as_json))
}

fn render_agents_list(
    resp: &branchyard::aiplex_sync::AgentListResponse,
    style: crate::render::Style,
    as_json: bool,
) -> String {
    if as_json {
        return crate::json::text(&json!(resp));
    }
    let all: Vec<_> = resp
        .shared_agents
        .iter()
        .chain(resp.agents.iter())
        .collect();
    if all.is_empty() {
        return "No agents visible on this AIPlex access point.\nRegister or share one in AIPlex (`aiplex a2a connections list` / `aiplex a2a shared`).\n"
            .to_owned();
    }
    let columns = [
        Column {
            header: "AGENT",
            max: 32,
            right: false,
        },
        Column {
            header: "VISIBILITY",
            max: 12,
            right: false,
        },
        Column {
            header: "TRUST",
            max: 14,
            right: false,
        },
        Column {
            header: "SCORE",
            max: 8,
            right: true,
        },
        Column {
            header: "DESCRIPTION",
            max: 48,
            right: false,
        },
    ];
    let rows: Vec<Vec<Cell>> = all
        .into_iter()
        .map(|a| {
            let id = if a.id.is_empty() {
                a.name.as_str()
            } else {
                a.id.as_str()
            };
            let tier = a.trust.as_ref().map_or("unverified", |t| t.tier.as_str());
            let score = a
                .trust
                .as_ref()
                .and_then(|t| t.trust_score)
                .map_or_else(|| "unknown".to_owned(), |v| format!("{v:.2}"));
            vec![
                Cell::toned(id, Tone::Bold),
                Cell::plain(a.visibility.as_str()),
                Cell::plain(tier),
                Cell::plain(score),
                Cell::plain(a.description.as_str()),
            ]
        })
        .collect();
    table(&columns, &rows, style)
}

fn parse_invoke_input(input: &str) -> Result<Value, crate::commands::Failure> {
    serde_json::from_str(input).map_err(|err| {
        Report::usage(format!("--input must be valid JSON: {err}"))
            .next("pass a JSON object, for example --input '{\"query\":\"status\"}'")
            .into()
    })
}

fn render_invoke_output(
    resp: &branchyard::aiplex_sync::AgentInvokeResponse,
    as_json: bool,
) -> String {
    if as_json {
        return crate::json::text(&json!(resp));
    }
    let mut out = String::new();
    if let Some(req_id) = &resp.request_id {
        out.push_str(&format!("request_id: {req_id}\n"));
    }
    out.push_str(&crate::json::text(&resp.output));
    out
}

fn invoke(
    yard: &branchyard::Yard,
    agent: &str,
    input: &str,
    backend: Option<&str>,
    as_json: bool,
) -> Outcome {
    let payload = parse_invoke_input(input)?;
    let client = client_for(yard, backend)?;
    let policy = yard.skills_policy();
    let resp = client
        .invoke_agent(agent, &payload, Some(&policy), None)
        .map_err(|err| {
            Report::new("aiplex", format!("invoke agent {agent:?} failed: {err}"))
                .next("inspect visible agents and trust tiers with `by agents list`")
        })?;
    print(&render_invoke_output(&resp, as_json))
}

fn render_priors(
    priors: &std::collections::BTreeMap<String, branchyard::BetaPrior>,
    as_json: bool,
) -> String {
    if as_json {
        let map: serde_json::Map<String, Value> = priors
            .iter()
            .map(|(k, p)| (k.clone(), json!({ "alpha": p.alpha0, "beta": p.beta0 })))
            .collect();
        return crate::json::text(&json!({ "priors": map }));
    }
    if priors.is_empty() {
        return "No agent trust priors available on this AIPlex access point.\n".to_owned();
    }
    let mut out = format!("Synced {} AIPlex agent fleet prior(s):\n", priors.len());
    for (name, prior) in priors {
        out.push_str(&format!(
            "  {name}: alpha={:.2}, beta={:.2}\n",
            prior.alpha0, prior.beta0
        ));
    }
    out
}

fn sync_priors(yard: &branchyard::Yard, backend: Option<&str>, as_json: bool) -> Outcome {
    let priors = yard.sync_aiplex_fleet_priors(backend).map_err(|err| {
        Report::new("aiplex", format!("sync fleet priors failed: {err}"))
            .next("connect an AIPlex access point with `by models connect <access-point>`")
    })?;
    print(&render_priors(&priors, as_json))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::Style;

    #[test]
    fn render_agents_list_handles_empty_table_and_json() {
        let empty: branchyard::aiplex_sync::AgentListResponse =
            serde_json::from_value(json!({ "agents": [], "shared_agents": [] })).unwrap();
        let text = render_agents_list(&empty, Style::PLAIN, false);
        assert!(text.contains("No agents visible"));
        let json_out = render_agents_list(&empty, Style::PLAIN, true);
        assert!(json_out.contains("shared_agents"));

        let populated: branchyard::aiplex_sync::AgentListResponse = serde_json::from_value(json!({
            "shared_agents": [{
                "id": "reviewer-v1",
                "name": "reviewer",
                "visibility": "shared",
                "description": "Code reviewer",
                "trust": { "tier": "verified", "trust_score": 0.91 }
            }],
            "agents": [{
                "id": "",
                "name": "local-helper",
                "visibility": "private",
                "description": "Helper"
            }]
        }))
        .unwrap();
        let rendered = render_agents_list(&populated, Style::PLAIN, false);
        assert!(rendered.contains("reviewer-v1"), "{rendered}");
        assert!(rendered.contains("verified"), "{rendered}");
        assert!(rendered.contains("0.91"), "{rendered}");
        assert!(rendered.contains("local-helper"), "{rendered}");
        assert!(rendered.contains("unverified"), "{rendered}");
        assert!(rendered.contains("unknown"), "{rendered}");
    }

    #[test]
    fn parse_invoke_input_and_render_invoke_output() {
        assert!(parse_invoke_input("{\"query\":\"status\"}").is_ok());
        assert!(parse_invoke_input("not-json").is_err());

        let resp: branchyard::aiplex_sync::AgentInvokeResponse = serde_json::from_value(json!({
            "agent": "reviewer",
            "request_id": "req-42",
            "output": { "ok": true }
        }))
        .unwrap();
        let plain = render_invoke_output(&resp, false);
        assert!(plain.contains("request_id: req-42"), "{plain}");
        assert!(plain.contains("\"ok\": true"), "{plain}");
        let raw_json = render_invoke_output(&resp, true);
        assert!(
            raw_json.contains("\"request_id\": \"req-42\""),
            "{raw_json}"
        );
    }

    #[test]
    fn render_priors_handles_empty_text_and_json() {
        let mut priors = std::collections::BTreeMap::new();
        assert!(render_priors(&priors, false).contains("No agent trust priors"));
        priors.insert(
            "reviewer".to_owned(),
            branchyard::BetaPrior {
                alpha0: 4.5,
                beta0: 1.5,
            },
        );
        let text = render_priors(&priors, false);
        assert!(
            text.contains("Synced 1 AIPlex agent fleet prior(s):"),
            "{text}"
        );
        assert!(text.contains("reviewer: alpha=4.50, beta=1.50"), "{text}");
        let json_out = render_priors(&priors, true);
        assert!(json_out.contains("\"alpha\": 4.5"), "{json_out}");
    }
}
