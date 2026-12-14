// Derived from stablyai/orca at revision
// 280733273545f0b3eeedc1be54b14d406239030e:
// src/main/claude-usage/claude-model-pricing.ts and
// src/main/codex-usage/codex-model-pricing.ts.
// Copyright (c) 2026 Lovecast Inc. Licensed under the MIT License; the
// license text, which must accompany substantial portions of this code, is
// in vendor/orca/LICENSE.
// Modified for Branchyard: translated from TypeScript to Rust as in
// crates/branchyard-cli/src/usage.rs, over a metered call's tokens (cache
// reads and writes counted apart) instead of a transcript's; the tables are
// data in catalog/pricing.toml.

//! What a model's tokens cost, from `catalog/pricing.toml`: the gateway's
//! exact cost for a call it metered.
//!
//! The tables and the model-name rules are the ones `by usage` estimates
//! with (`crates/branchyard-cli/src/usage.rs`, after Orca's): Claude's
//! names by the longest table entry they contain, with Claude's
//! long-context tier above its threshold; OpenAI's by an exact or `-`
//! prefixed entry, with long-context rates for a request whose input is
//! over the threshold.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::Deserialize;

use super::{Api, Tokens};

const PRICING_TOML: &str = include_str!("../../../../catalog/pricing.toml");

#[derive(Clone, Debug, Deserialize)]
pub struct ClaudePrice {
    pub model: String,
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub cache_write_1h: f64,
    #[serde(default)]
    pub threshold_tokens: Option<f64>,
    #[serde(default)]
    pub input_above: Option<f64>,
    #[serde(default)]
    pub output_above: Option<f64>,
    #[serde(default)]
    pub cache_read_above: Option<f64>,
    #[serde(default)]
    pub cache_write_above: Option<f64>,
    #[serde(default)]
    pub cache_write_1h_above: Option<f64>,
    /// Context window limit in tokens from `catalog/pricing.toml`.
    #[serde(default)]
    pub context_window: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct OpenaiRates {
    pub input: f64,
    pub cached_input: f64,
    pub output: f64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct OpenaiPrice {
    pub model: String,
    pub input: f64,
    pub cached_input: f64,
    pub output: f64,
    #[serde(default)]
    pub long_context: Option<OpenaiRates>,
    /// Context window limit in tokens from `catalog/pricing.toml`.
    #[serde(default)]
    pub context_window: Option<u64>,
}

/// Glob rule mapping model names to their context window limit in tokens.
#[derive(Clone, Debug, Deserialize)]
pub struct ContextWindowRule {
    /// Lowercase glob matched against the model id.
    pub pattern: String,
    /// Maximum context window in tokens.
    pub tokens: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Pricing {
    pub codex_long_context_threshold: u64,
    /// Prompt token threshold above which Gemini long-context rates apply.
    #[serde(default = "default_gemini_long_context_threshold")]
    pub gemini_long_context_threshold: u64,
    /// Fallback context window when no rule or model entry matches.
    #[serde(default = "default_context_window")]
    pub default_context_window: u64,
    /// Context window when Anthropic's `context-1m` beta header is active.
    #[serde(default = "default_beta_1m_context_window")]
    pub beta_1m_context_window: u64,
    /// Ordered glob rules for context window sizes.
    #[serde(default)]
    pub context_windows: Vec<ContextWindowRule>,
    pub claude: Vec<ClaudePrice>,
    #[serde(default)]
    pub claude_aliases: BTreeMap<String, String>,
    #[serde(rename = "codex")]
    pub openai: Vec<OpenaiPrice>,
    /// Built-in Gemini / Business AI Code per-million-token rates.
    #[serde(default)]
    pub gemini: Vec<OpenaiPrice>,
}

fn default_gemini_long_context_threshold() -> u64 {
    200_000
}

fn default_context_window() -> u64 {
    200_000
}

fn default_beta_1m_context_window() -> u64 {
    1_000_000
}

/// The built-in tables, parsed once.
#[allow(clippy::expect_used)] // ratchet: branchyard
pub fn pricing() -> &'static Pricing {
    static PRICING: OnceLock<Pricing> = OnceLock::new();
    PRICING
        .get_or_init(|| toml_edit::de::from_str(PRICING_TOML).expect("catalog/pricing.toml parses"))
}

/// Estimated context window in tokens for `model`, resolved from
/// `catalog/pricing.toml` (`beta_1m_context_window` when `beta_1m` is active on
/// a Claude model, then exact table entries and `[[context_windows]]` globs,
/// then `default_context_window`).
pub fn context_window(model: &str, beta_1m: bool) -> u64 {
    let tables = pricing();
    let lower = model.trim().to_ascii_lowercase();
    let bare = lower.strip_prefix("models/").unwrap_or(&lower);
    if beta_1m && bare.starts_with("claude-") {
        return tables.beta_1m_context_window;
    }
    for rule in &tables.context_windows {
        if branchyard_provision::connectors::glob_match(&rule.pattern, &lower)
            || branchyard_provision::connectors::glob_match(&rule.pattern, bare)
        {
            return rule.tokens;
        }
    }
    if let Some(tokens) = claude_model(tables, bare).and_then(|p| p.context_window) {
        return tokens;
    }
    if let Some(tokens) = openai_model(tables, bare).and_then(|p| p.context_window) {
        return tokens;
    }
    if let Some(tokens) = gemini_model(tables, bare).and_then(|p| p.context_window) {
        return tokens;
    }
    tables.default_context_window
}

/// The Claude entry for `model`: an alias, else the longest entry the
/// name contains (dots read as dashes, legacy version-first names turned
/// round) where no digit follows it.
pub fn claude_model<'a>(pricing: &'a Pricing, model: &str) -> Option<&'a ClaudePrice> {
    let lower = model.trim().to_ascii_lowercase();
    let lower = lower
        .strip_prefix("anthropic/")
        .or_else(|| lower.strip_prefix("anthropic:"))
        .unwrap_or(&lower)
        .to_owned();
    if let Some(alias) = pricing.claude_aliases.get(&lower) {
        return pricing.claude.iter().find(|p| &p.model == alias);
    }
    let mut normalized = lower.replace('.', "-");
    for family in ["sonnet", "haiku", "opus"] {
        for version in ["3-7", "3-5", "3"] {
            let legacy = format!("claude-{version}-{family}");
            if normalized.starts_with(&legacy) {
                normalized = format!("claude-{family}-{version}{}", &normalized[legacy.len()..]);
            }
        }
    }
    let matches = |key: &str| {
        let bare = key.trim_start_matches("claude-");
        normalized.match_indices(bare).any(|(i, _)| {
            let after = normalized[i + bare.len()..].chars().next();
            !after.is_some_and(|c| c.is_ascii_digit())
        })
    };
    pricing
        .claude
        .iter()
        .filter(|p| matches(&p.model))
        .max_by_key(|p| p.model.len())
}

/// The OpenAI entry for `model`: reasoning tiers stripped, then an entry
/// matched exactly or as a `-` prefix (the longest wins); bare `gpt-5`
/// only exactly (or `gpt-5-codex`), and `gpt-5.6` is Sol.
pub fn openai_model<'a>(pricing: &'a Pricing, model: &str) -> Option<&'a OpenaiPrice> {
    match_openai_price(&pricing.openai, model, |p| &p.model)
}

/// Match both gateway and transcript price tables. An unknown reasoning tier
/// must stay unpriced even when its base model has a known price.
pub fn match_openai_price<'a, T>(
    entries: &'a [T],
    model: &str,
    key: impl Fn(&T) -> &str,
) -> Option<&'a T> {
    const TIERS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "auto", "none"];
    let mut name = model.trim().to_ascii_lowercase();
    if let Some(open) = name.rfind('(') {
        if name.ends_with(')') {
            let tier = name[open + 1..name.len() - 1].trim();
            if !(TIERS.contains(&tier) || tier == "max" || tier == "ultra") {
                return None;
            }
            name.truncate(open);
        }
    }
    for _ in 0..4 {
        match TIERS.iter().find(|t| name.ends_with(&format!("-{t}"))) {
            Some(t) => name.truncate(name.len() - t.len() - 1),
            None => break,
        }
    }
    let wanted = match name.as_str() {
        "gpt-5" | "gpt-5-codex" => "gpt-5",
        "gpt-5.6" => "gpt-5.6-sol",
        _ => "",
    };
    if !wanted.is_empty() {
        return entries.iter().find(|p| key(p) == wanted);
    }
    entries
        .iter()
        .filter(|p| key(p) != "gpt-5")
        .filter(|p| name == key(p) || name.starts_with(&format!("{}-", key(p))))
        .max_by_key(|p| key(p).len())
}

/// The Gemini entry for `model`: `models/` or provider prefixes stripped,
/// matched exactly or as a `-` prefix (the longest wins, so `gemini-2.5-flash-lite`
/// wins over `gemini-2.5-flash`).
pub fn gemini_model<'a>(pricing: &'a Pricing, model: &str) -> Option<&'a OpenaiPrice> {
    let lower = model.trim().to_ascii_lowercase();
    let name = lower
        .strip_prefix("models/")
        .or_else(|| lower.strip_prefix("google/"))
        .or_else(|| lower.strip_prefix("gemini/"))
        .unwrap_or(&lower);
    pricing
        .gemini
        .iter()
        .filter(|p| name == p.model || name.starts_with(&format!("{}-", p.model)))
        .max_by_key(|p| p.model.len())
}

fn tiered(tokens: f64, base: f64, above: Option<f64>, threshold: Option<f64>) -> f64 {
    match (above, threshold) {
        (Some(above), Some(threshold)) => {
            tokens.min(threshold) * base + (tokens - threshold).max(0.0) * above
        }
        _ => tokens * base,
    }
}

/// What `tokens` of `model` cost on `api`, by the catalog; `None` when it
/// does not price the model. A generic backend's model is looked up across
/// Claude, OpenAI and Gemini catalog entries.
pub fn cost(api: Api, model: &str, tokens: &Tokens) -> Option<f64> {
    let pricing = pricing();
    match api {
        Api::Anthropic => claude_cost(pricing, model, tokens),
        Api::Openai => openai_cost(pricing, model, tokens),
        Api::Genai | Api::BusinessAiCode => gemini_cost(pricing, model, tokens),
        Api::Generic => claude_cost(pricing, model, tokens)
            .or_else(|| openai_cost(pricing, model, tokens))
            .or_else(|| gemini_cost(pricing, model, tokens)),
    }
}

fn claude_cost(pricing: &Pricing, model: &str, t: &Tokens) -> Option<f64> {
    let p = claude_model(pricing, model)?;
    let write = t.cache_write.saturating_add(t.cache_write_1h) as f64;
    let write_1h = t.cache_write_1h as f64;
    let share = if write > 0.0 { write_1h / write } else { 0.0 };
    let t5 = p.threshold_tokens.map(|x| x * (1.0 - share));
    let t1 = p.threshold_tokens.map(|x| x * share);
    Some(
        (tiered(t.input as f64, p.input, p.input_above, p.threshold_tokens)
            + tiered(
                t.output as f64,
                p.output,
                p.output_above,
                p.threshold_tokens,
            )
            + tiered(
                t.cache_read as f64,
                p.cache_read,
                p.cache_read_above,
                p.threshold_tokens,
            )
            + tiered(write - write_1h, p.cache_write, p.cache_write_above, t5)
            + tiered(write_1h, p.cache_write_1h, p.cache_write_1h_above, t1))
            / 1e6,
    )
}

fn openai_cost(pricing: &Pricing, model: &str, t: &Tokens) -> Option<f64> {
    let p = openai_model(pricing, model)?;
    let input = t.input.saturating_add(t.cache_read);
    let rates = match (
        &p.long_context,
        input > pricing.codex_long_context_threshold,
    ) {
        (Some(long), true) => long.clone(),
        _ => OpenaiRates {
            input: p.input,
            cached_input: p.cached_input,
            output: p.output,
        },
    };
    Some(
        (t.input as f64 * rates.input
            + t.cache_read as f64 * rates.cached_input
            + t.output as f64 * rates.output)
            / 1e6,
    )
}

fn gemini_cost(pricing: &Pricing, model: &str, t: &Tokens) -> Option<f64> {
    let p = gemini_model(pricing, model)?;
    let input = t.input.saturating_add(t.cache_read);
    let rates = match (
        &p.long_context,
        input > pricing.gemini_long_context_threshold,
    ) {
        (Some(long), true) => long.clone(),
        _ => OpenaiRates {
            input: p.input,
            cached_input: p.cached_input,
            output: p.output,
        },
    };
    Some(
        (t.input as f64 * rates.input
            + t.cache_read as f64 * rates.cached_input
            + t.output as f64 * rates.output)
            / 1e6,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_reasoning_tiers_never_inherit_a_base_price() {
        assert!(openai_model(pricing(), "gpt-5.5(turbo)").is_none());
        for tier in ["low", "high", "xhigh", "max", "ultra"] {
            let model = format!("GPT-5.5({tier})");
            assert_eq!(
                openai_model(pricing(), &model).map(|p| p.model.as_str()),
                Some("gpt-5.5")
            );
        }
    }

    #[test]
    fn the_catalog_prices_both_families_and_says_when_it_cannot() {
        let tokens = Tokens {
            input: 1_000_000,
            output: 100_000,
            cache_read: 1_000_000,
            cache_write: 1_000_000,
            cache_write_1h: 0,
        };
        // Sonnet 4.6: $3 in, $15 out, $0.30 read, $3.75 write per million.
        let cost = cost(Api::Anthropic, "claude-sonnet-4-6", &tokens).unwrap();
        assert!((cost - (3.0 + 1.5 + 0.3 + 3.75)).abs() < 1e-9, "{cost}");
        // gpt-5: $1.25 in, $0.125 cached, $10 out.
        let cost = super::cost(Api::Openai, "gpt-5", &tokens).unwrap();
        assert!((cost - (1.25 + 0.125 + 1.0)).abs() < 1e-9, "{cost}");
        assert_eq!(super::cost(Api::Anthropic, "mystery-1", &tokens), None);
        // gemini-2.5-pro (>200k long context): $2.5 in, $0.25 cached, $15 out.
        let gem_cost = super::cost(Api::Genai, "gemini-2.5-pro", &tokens).unwrap();
        assert!((gem_cost - (2.5 + 0.25 + 1.5)).abs() < 1e-9, "{gem_cost}");
        assert_eq!(
            super::cost(Api::BusinessAiCode, "gemini-2.5-pro", &tokens),
            Some(gem_cost)
        );
        assert_eq!(super::cost(Api::Genai, "mystery-gemini-1", &tokens), None);
        assert!(super::cost(Api::Generic, "gpt-5", &tokens).is_some());
        assert!(super::cost(Api::Generic, "gemini-3-pro-preview", &tokens).is_some());
        assert_eq!(context_window("claude-sonnet-4-6", false), 200_000);
        assert_eq!(context_window("claude-sonnet-4-6", true), 1_000_000);
        assert_eq!(context_window("claude-sonnet-4-6[1m]", false), 1_000_000);
        assert_eq!(context_window("gemini-2.5-pro", false), 1_000_000);
        assert_eq!(context_window("gpt-5", false), 400_000);
        assert_eq!(context_window("gpt-4o", false), 128_000);
        assert_eq!(context_window("unknown-model", false), 200_000);
    }
}
