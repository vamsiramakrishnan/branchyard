//! `by models`. The configuration that gives the yard its model gateway
//! is the engine's (`branchyard::configure`). See docs/model-gateway.md.
//!
//! `[models]` in branchyard.toml names the backends (their API, base URL
//! and the secret holding each key), the routes by model, the budgets and
//! any prices the catalog lacks. A backend's `key` names an entry of
//! `[secrets]` (whose value says the variable or file that holds it), or
//! else a variable of that name; the key is read when a turn's gateway
//! starts, in this process, and never given to a harness.

use std::collections::BTreeMap;

use branchyard::models::{self, Gateway, ModelActivity, UsageRecord};
use branchyard::{Activity, RecordedEvent};
use serde_json::{json, Value};

use crate::commands::{open, print, Env, Outcome, Target};
use crate::render;

/// Whether this process runs inside a harness on a branch, where its
/// environment holds the turn's token and `by` acts through its engine.
pub(crate) fn inside_branch() -> bool {
    std::env::var_os("BRANCHYARD_BRANCH").is_some_and(|v| !v.is_empty())
}

/// Where the secret `name` is: its `[secrets]` entry's variable or file
/// (relative to `root`, or `~/`), else the variable `name`.
pub use branchyard::configure::key_source;

/// `by models`: the routes, backends and budgets, and the yard's usage
/// over `period`.
pub fn main(env: &Env, target: &Target, period: &str, as_json: bool) -> Outcome {
    if let Target::Remote(_) = target {
        return Err(crate::errors::Report::usage(
            "by models reads this repository's [models] and usage; a server's are in its \
             configuration file and /metrics (docs/model-gateway.md)",
        )
        .next("run by models without --remote, in the repository")
        .into());
    }
    let yard = open()?;
    let gateway = yard.models();
    let now = branchyard_support::time::now_ms();
    let (day, month) = branchyard_support::time::period_starts(now);
    let since = match period {
        "day" => day,
        "month" => month,
        _ => 0,
    };
    let rows = yard.model_usage(since)?;
    let (totals, by_model) = models::summarize(&rows);
    let spent = |start: u64| {
        let within: Vec<UsageRecord> = rows.iter().filter(|r| r.at_ms >= start).cloned().collect();
        models::summarize(&within).0
    };
    let (today, this_month) = match period {
        "day" => (totals.clone(), None),
        _ => (spent(day), Some(spent(month))),
    };
    let this_month = match this_month {
        Some(month) => month,
        None => models::summarize(&yard.model_usage(month)?).0,
    };
    let window_statuses = match &gateway {
        Some(g) if !g.budget.windows.is_empty() => {
            let earliest = g
                .budget_window_statuses(&[], now)
                .iter()
                .map(|s| s.start_ms)
                .min()
                .unwrap_or(now);
            let w_rows = if since <= earliest {
                rows.clone()
            } else {
                yard.model_usage(earliest)?
            };
            g.budget_window_statuses(&w_rows, now)
        }
        _ => Vec::new(),
    };
    if as_json {
        let value = json!({
            "configured": gateway.is_some(),
            "backends": gateway.as_ref().map(|g| backends_json(g)).unwrap_or_default(),
            "routes": gateway.as_ref().map(|g| routes_json(g)).unwrap_or_default(),
            "budget": gateway.as_ref().map(|g| budget_json(g, &today, &this_month, &window_statuses)),
            "audit": gateway.as_ref().map(|g| g.audit.to_string()),
            "period": period,
            "since_ms": since,
            "usage": totals,
            "by_model": by_model,
        });
        return print(&crate::json::text(&value));
    }
    let style = env.style();
    let mut out = String::new();
    match &gateway {
        None => out.push_str(
            "No model gateway: [models] in branchyard.toml names no backend \
             (docs/model-gateway.md).\n",
        ),
        Some(gateway) => {
            out.push_str(&style.paint(render::Tone::Bold, "backends"));
            out.push('\n');
            for b in &gateway.backends {
                let key = match (b.auth, &b.audience, &b.key) {
                    (Some(models::BackendAuth::TurnToken), Some(audience), _) => {
                        format!("a token the server signs, for {audience}")
                    }
                    (Some(models::BackendAuth::TokenProxy), _, _) => match &b.token_proxy {
                        Some(tp) => {
                            let inferred =
                                branchyard_setup::config::extract_access_point_slug(&b.url);
                            let ap = tp.access_point.as_deref().or(inferred).unwrap_or("");
                            let cmd = if ap.is_empty() {
                                "aiplex auth token-proxy".to_owned()
                            } else {
                                format!("aiplex auth token-proxy {ap}")
                            };
                            if gateway.commands_trusted() {
                                format!("token-proxy ({cmd})")
                            } else {
                                format!(
                                    "token-proxy ({cmd}; untrusted project command — run by workspace trust)"
                                )
                            }
                        }
                        None => "token-proxy (loopback)".to_owned(),
                    },
                    (_, _, Some(source @ models::KeySource::Command(_)))
                        if !gateway.commands_trusted() =>
                    {
                        format!("key {source} (untrusted project command — run by workspace trust)")
                    }
                    (_, _, Some(source)) => match gateway.read_backend_key(b) {
                        Ok(_) => format!("key {source}"),
                        Err(why) => format!("key {source} ({why})"),
                    },
                    (_, _, None) => "no key".to_owned(),
                };
                let plane = match b.control_plane {
                    Some(plane) => format!("  control plane {plane}"),
                    None => String::new(),
                };
                out.push_str(&format!(
                    "  {:<14} {:<9} {}  {key}{plane}\n",
                    b.name, b.api, b.url
                ));
            }
            if !gateway.routes.is_empty() {
                out.push_str(&style.paint(render::Tone::Bold, "routes"));
                out.push('\n');
                for r in &gateway.routes {
                    out.push_str(&format!("  {:<14} {}\n", r.model, route_line(r)));
                }
            }
            let lines = budget_lines(gateway, &today, &this_month, &window_statuses);
            if !lines.is_empty() {
                out.push_str(&style.paint(render::Tone::Bold, "budget"));
                out.push('\n');
                for line in lines {
                    out.push_str(&format!("  {line}\n"));
                }
            }
            out.push_str(&style.paint(render::Tone::Bold, "audit"));
            out.push('\n');
            out.push_str(&format!("  {}\n", audit_line(gateway.audit)));
        }
    }
    let label = match period {
        "day" => "today",
        "month" => "this month",
        _ => "in all",
    };
    out.push_str(&style.paint(render::Tone::Bold, &format!("usage {label}")));
    out.push('\n');
    out.push_str(&format!("  {}\n", totals_line(&totals)));
    for (model, t) in &by_model {
        out.push_str(&format!("  {:<28} {}\n", model, totals_line(t)));
    }
    print(&out)
}

fn audit_line(audit: models::Audit) -> &'static str {
    match audit {
        models::Audit::Digests => {
            "digests: sizes, a request digest, tools and stop reason per call"
        }
        models::Audit::Contents => {
            "contents: also each call's request and response, in .branchyard/models/audit/"
        }
    }
}

fn route_line(route: &models::Route) -> String {
    let weighted: Vec<String> = route
        .backends
        .iter()
        .map(|(name, weight)| match route.backends.len() {
            1 => name.clone(),
            _ => format!("{name} ({weight})"),
        })
        .collect();
    let mut line = weighted.join(", ");
    if !route.fallbacks.is_empty() {
        line.push_str(&format!("; then {}", route.fallbacks.join(", ")));
    }
    if let Some(rpm) = route.requests_per_minute {
        line.push_str(&format!("; {rpm} requests a minute"));
    }
    if let Some(as_model) = &route.backend_model {
        line.push_str(&format!("; translated as {as_model}"));
    }
    line
}

fn totals_line(t: &models::UsageTotals) -> String {
    let mut line = format!(
        "{} call{}, {} in / {} out tokens",
        t.calls,
        if t.calls == 1 { "" } else { "s" },
        render::tokens(t.input_tokens + t.cache_read_tokens + t.cache_write_tokens),
        render::tokens(t.output_tokens)
    );
    if t.cache_read_tokens > 0 || t.cache_write_tokens > 0 {
        line.push_str(&format!(
            " ({} cache read, {} cache write)",
            render::tokens(t.cache_read_tokens),
            render::tokens(t.cache_write_tokens)
        ));
    }
    line.push_str(&format!(", {}", render::usd(t.cost_usd)));
    if t.unpriced > 0 {
        line.push_str(&format!(" ({} unpriced)", t.unpriced));
    }
    line
}

fn budget_lines(
    gateway: &Gateway,
    today: &models::UsageTotals,
    month: &models::UsageTotals,
    windows: &[models::BudgetWindowStatus],
) -> Vec<String> {
    let b = &gateway.budget;
    let mut lines = Vec::new();
    let share = |used: f64, limit: f64| match limit > 0.0 {
        true => format!("{:.0}%", used / limit * 100.0),
        false => "100%".to_owned(),
    };
    if let Some(limit) = b.daily_usd {
        lines.push(format!(
            "daily {} of {} ({})",
            render::usd(today.cost_usd),
            render::usd(limit),
            share(today.cost_usd, limit)
        ));
    }
    if let Some(limit) = b.monthly_usd {
        lines.push(format!(
            "monthly {} of {} ({})",
            render::usd(month.cost_usd),
            render::usd(limit),
            share(month.cost_usd, limit)
        ));
    }
    if let Some(limit) = b.daily_tokens {
        lines.push(format!(
            "daily {} of {} tokens",
            render::tokens(today.tokens()),
            render::tokens(limit)
        ));
    }
    if let Some(limit) = b.monthly_tokens {
        lines.push(format!(
            "monthly {} of {} tokens",
            render::tokens(month.tokens()),
            render::tokens(limit)
        ));
    }
    for w in windows {
        if let Some(limit) = w.limit_usd {
            lines.push(format!(
                "window {} ({}, {}) {} of {} ({})",
                w.name,
                w.kind,
                w.partition,
                render::usd(w.cost_usd),
                render::usd(limit),
                share(w.cost_usd, limit)
            ));
        }
        if let Some(limit) = w.limit_tokens {
            lines.push(format!(
                "window {} ({}, {}) {} of {} tokens",
                w.name,
                w.kind,
                w.partition,
                render::tokens(w.tokens),
                render::tokens(limit)
            ));
        }
    }
    if !lines.is_empty() {
        lines.push(format!(
            "alert at {:.0}%",
            b.alert_at.unwrap_or(0.8) * 100.0
        ));
    }
    lines
}

fn backends_json(gateway: &Gateway) -> Value {
    Value::Array(
        gateway
            .backends
            .iter()
            .map(|b| {
                let key_set = match &b.key {
                    Some(models::KeySource::Command(_)) if !gateway.commands_trusted() => false,
                    Some(_) => gateway.read_backend_key(b).is_ok(),
                    None => false,
                };
                let mut obj = json!({
                    "name": b.name,
                    "api": b.api,
                    "url": b.url,
                    "key": b.key.as_ref().map(ToString::to_string),
                    "key_set": key_set,
                    "control_plane": b.control_plane,
                    "audience": b.audience,
                });
                if let Some(auth) = b.auth {
                    obj["auth"] = json!(auth);
                }
                if let Some(tp) = &b.token_proxy {
                    obj["token_proxy"] = json!(tp);
                }
                obj
            })
            .collect(),
    )
}

fn routes_json(gateway: &Gateway) -> Value {
    Value::Array(
        gateway
            .routes
            .iter()
            .map(|r| {
                json!({
                    "model": r.model,
                    "backends": r.backends.iter().map(|(n, w)| json!({"backend": n, "weight": w})).collect::<Vec<_>>(),
                    "fallbacks": r.fallbacks,
                    "requests_per_minute": r.requests_per_minute,
                    "backend_model": r.backend_model,
                })
            })
            .collect(),
    )
}

fn budget_json(
    gateway: &Gateway,
    today: &models::UsageTotals,
    month: &models::UsageTotals,
    windows: &[models::BudgetWindowStatus],
) -> Value {
    let mut obj = json!({
        "daily_usd": gateway.budget.daily_usd,
        "monthly_usd": gateway.budget.monthly_usd,
        "daily_tokens": gateway.budget.daily_tokens,
        "monthly_tokens": gateway.budget.monthly_tokens,
        "alert_at": gateway.budget.alert_at.unwrap_or(0.8),
        "today": today,
        "this_month": month,
    });
    if !windows.is_empty() {
        obj["windows"] = json!(windows);
    }
    obj
}

/// What a branch's model access came to, from its events: as JSON and as
/// one line for `by show`. `None` when it was never on the gateway.
pub fn summary(events: &[RecordedEvent]) -> Option<(Value, String)> {
    let mut mode: Option<&ModelActivity> = None;
    let mut totals = models::UsageTotals::default();
    let mut refused: BTreeMap<String, u64> = BTreeMap::new();
    let mut tool_uses = 0u64;
    let mut last_retry_after: Option<f64> = None;
    let mut last_error_code: Option<String> = None;
    let mut last_request_id: Option<String> = None;
    for event in events {
        let Activity::Model(activity) = &event.activity else {
            continue;
        };
        match activity.as_ref() {
            ModelActivity::Gateway { .. } | ModelActivity::Direct { .. } => {
                mode = Some(activity.as_ref())
            }
            ModelActivity::Call(call) => {
                if let Some(ra) = call.retry_after {
                    last_retry_after = Some(ra);
                }
                if let Some(code) = &call.aiplex_error_code {
                    last_error_code = Some(code.clone());
                }
                if let Some(req_id) = &call.aiplex_request_id {
                    last_request_id = Some(req_id.clone());
                }
                match call.decision.as_str() {
                    "allowed" | "failed" if call.backend.is_some() => {
                        totals.calls += 1;
                        if let Some(interception) = &call.interception {
                            tool_uses += interception.tool_uses.len() as u64;
                        }
                        if let Some(t) = &call.tokens {
                            totals.input_tokens += t.input;
                            totals.output_tokens += t.output;
                            totals.cache_read_tokens += t.cache_read;
                            totals.cache_write_tokens += t.cache_write + t.cache_write_1h;
                        }
                        match call.cost_usd {
                            Some(cost) => totals.cost_usd += cost,
                            None => totals.unpriced += 1,
                        }
                    }
                    "refused" => {
                        let bucket = call
                            .aiplex_error_code
                            .as_deref()
                            .or_else(|| {
                                call.control_plane
                                    .as_ref()
                                    .and_then(|plane| plane.error_code.as_deref())
                            })
                            .unwrap_or("control_plane");
                        *refused.entry(bucket.to_owned()).or_default() += 1;
                    }
                    other => *refused.entry(other.to_owned()).or_default() += 1,
                }
            }
            ModelActivity::Alert { .. } => {}
        }
    }
    let mode = mode?;
    let (kind, detail) = match mode {
        ModelActivity::Gateway { models, .. } => ("gateway", models.join(", ")),
        ModelActivity::Direct { reason, .. } => ("direct", reason.clone()),
        _ => return None,
    };
    let mut text = format!("{kind} ({detail})");
    if kind == "gateway" || totals.calls > 0 {
        text.push_str(&format!("; {}", totals_line(&totals)));
    }
    if !refused.is_empty() {
        let parts: Vec<String> = refused.iter().map(|(k, n)| format!("{n} {k}")).collect();
        text.push_str(&format!("; refused {}", parts.join(", ")));
    }
    if let Some(ra) = last_retry_after {
        if (ra.fract()).abs() < 1e-6 {
            text.push_str(&format!("; retry after {}s", ra as u64));
        } else {
            text.push_str(&format!("; retry after {ra:.1}s"));
        }
    }
    let mut value = json!({
        "mode": kind,
        "models": match mode { ModelActivity::Gateway { models, .. } => json!(models), _ => Value::Null },
        "reason": match mode { ModelActivity::Direct { reason, .. } => json!(reason), _ => Value::Null },
        "calls": totals.calls,
        "input_tokens": totals.input_tokens,
        "output_tokens": totals.output_tokens,
        "cache_read_tokens": totals.cache_read_tokens,
        "cache_write_tokens": totals.cache_write_tokens,
        "cost_usd": totals.cost_usd,
        "unpriced": totals.unpriced,
        "tool_uses": tool_uses,
        "refused": refused,
    });
    if let Some(ra) = last_retry_after {
        value["retry_after"] = json!(ra);
    }
    if let Some(code) = last_error_code {
        value["aiplex_error_code"] = json!(code);
    }
    if let Some(req_id) = last_request_id {
        value["aiplex_request_id"] = json!(req_id);
    }
    Some((value, text))
}
