//! The model gateway on a server: each served repository's yard gets the
//! gateway `models` configures, signing its turns' tokens with the
//! server's key (the connector gateway's, when there is one), its branches
//! named `<repo>/<branch>` in tokens and usage. A backend's key names an
//! entry of the server's `secrets`, else a variable of the server's own
//! environment. See `docs/model-gateway.md`.

use branchyard::models::{Gateway, KeySource, Signer};
use branchyard::SecretFrom;

use crate::config::{Config, DEFAULT_TENANT};

/// Where the secret `name` is on this server.
fn key_source(config: &Config, name: &str) -> KeySource {
    match config.secrets.get(name).and_then(|s| s.from.as_ref()) {
        Some(SecretFrom::Env { var }) => KeySource::Env(var.clone()),
        Some(SecretFrom::File { path }) => KeySource::File(path.clone()),
        None => KeySource::Env(name.to_owned()),
    }
}

fn models_uses_turn_token(models: &branchyard_setup::config::ModelsConfig) -> Option<&str> {
    models
        .backends
        .iter()
        .find(|(_, b)| b.auth.as_deref() == Some("turn-token"))
        .map(|(name, _)| name.as_str())
}

/// Whether any model backend of this server (server-wide or per-tenant) is
/// called with a token the server signs (`auth = "turn-token"`): then its
/// public keys are served at `GET /.well-known/jwks.json`, with or without
/// `connectors`.
pub fn signs_for_aiplex(config: &Config) -> bool {
    config
        .models
        .as_ref()
        .is_some_and(|m| models_uses_turn_token(m).is_some())
        || config.tenants.values().any(|t| {
            t.models
                .as_ref()
                .is_some_and(|m| models_uses_turn_token(m).is_some())
        })
}

/// The issuer of the model gateway's tokens: with `connectors`, the
/// connector gateway's (`connectors.issuer`, else the listen address),
/// which its own tokens are verified against; without, when a backend is
/// called with a signed token, the server's `public_url` (its URL as AIPlex
/// reaches it) when set; else `{scheme}://{listen}`, as it has always been.
pub fn issuer(config: &Config) -> String {
    if let Some(c) = config.connectors.as_ref() {
        return crate::connectors::issuer(config, c);
    }
    let public = config
        .triggers
        .public_url
        .as_deref()
        .filter(|_| signs_for_aiplex(config));
    match public {
        Some(url) => url.trim_end_matches('/').to_owned(),
        None => {
            let scheme = match config.tls {
                Some(_) => "https",
                None => "http",
            };
            format!("{scheme}://{}", config.listen)
        }
    }
}

/// Why this server cannot sign tokens AIPlex verifies, when any server-wide
/// or per-tenant backend asks for them: its issuer must be a URL AIPlex can
/// fetch its keys from ([`branchyard::models::federable_issuer`]), and a
/// `listen` port of 0 is chosen only when the server starts, so it cannot be
/// the issuer's.
pub fn check_signed(config: &Config) -> Result<(), String> {
    let field_prefix = if let Some(name) = config.models.as_ref().and_then(models_uses_turn_token) {
        format!("models.backends.{name}.auth")
    } else if let Some((tenant, name)) = config.tenants.iter().find_map(|(t, p)| {
        p.models
            .as_ref()
            .and_then(models_uses_turn_token)
            .map(|n| (t, n))
    }) {
        format!("tenants.{tenant}.models.backends.{name}.auth")
    } else {
        return Ok(());
    };
    // The setting that names the issuer here: the connector gateway's,
    // which its own tokens are verified against, when there is one.
    let (explicit, setting) = match config.connectors.as_ref() {
        Some(c) => (c.issuer.is_some(), "connectors.issuer"),
        None => (config.triggers.public_url.is_some(), "public_url"),
    };
    if !explicit && config.listen.port() == 0 {
        return Err(format!(
            "{field_prefix}: a token AIPlex verifies names this server's URL as \
             its issuer, and listen names port 0, which is chosen only when the server starts; \
             set {setting} (the server's URL as AIPlex reaches it) or listen on a fixed port"
        ));
    }
    let issuer = issuer(config);
    branchyard::models::federable_issuer(&issuer).map_err(|why| {
        let remedy = match explicit {
            true => format!("it is {setting}'s value: change it there"),
            false => {
                // The issuer is the address the server listens on. Where
                // only its spelling is wrong the value to set is known;
                // otherwise it is the server's URL as AIPlex reaches it,
                // which only the operator knows.
                let value = branchyard::models::canonical_issuer(&issuer)
                    .filter(|url| branchyard::models::federable_issuer(url).is_ok())
                    .map_or_else(
                        || "the URL AIPlex reaches this server at".to_owned(),
                        |url| format!("{url:?}"),
                    );
                format!(
                    "this issuer comes from listen ({}): set {setting} to {value}",
                    config.listen
                )
            }
        };
        format!("{field_prefix}: {why}; {remedy}")
    })
}

/// Default `(subject, tenant)` for background or unattributed turns on `repo`
/// when a turn carries no explicit caller [`crate::config::Principal`].
fn default_identity_for(config: &Config, repo: &str) -> (String, String) {
    use std::collections::BTreeSet;
    let tenant_allows = |tenant: &str| {
        config
            .tenants
            .get(tenant)
            .is_none_or(|policy| policy.allows_repo(repo))
    };
    let principal_allows = |p: &crate::config::Principal| {
        p.repos.as_ref().is_none_or(|r| r.contains(repo)) && tenant_allows(&p.tenant)
    };
    let mut tenants = BTreeSet::new();
    let mut subjects = BTreeSet::new();
    let mut has_dynamic_federated = false;

    for token in &config.tokens {
        let p = config
            .principals
            .get(&token.name)
            .cloned()
            .unwrap_or_else(|| crate::config::Principal::default_for(&token.name));
        if principal_allows(&p) {
            tenants.insert(p.tenant.clone());
            subjects.insert(p.connector_subject());
        }
    }
    for cred in &config.credentials {
        if principal_allows(&cred.principal) {
            tenants.insert(cred.principal.tenant.clone());
            subjects.insert(cred.principal.connector_subject());
        }
    }
    if let Some(google) = &config.google_identity {
        for binding in &google.bindings {
            if principal_allows(&binding.principal) {
                tenants.insert(binding.principal.tenant.clone());
                subjects.insert(binding.principal.connector_subject());
            }
        }
    }
    if let Some(iap) = &config.iap {
        for binding in &iap.bindings {
            let tenant = binding
                .tenant
                .as_deref()
                .or(iap.tenant.as_deref())
                .unwrap_or(DEFAULT_TENANT);
            if binding.repos.as_ref().is_none_or(|r| r.contains(repo)) && tenant_allows(tenant) {
                tenants.insert(tenant.to_owned());
                has_dynamic_federated = true;
            }
        }
    }
    for oidc in &config.oidc_issuers {
        for binding in &oidc.bindings {
            let tenant = binding
                .tenant
                .as_deref()
                .or(oidc.tenant.as_deref())
                .unwrap_or(DEFAULT_TENANT);
            if binding.repos.as_ref().is_none_or(|r| r.contains(repo)) && tenant_allows(tenant) {
                tenants.insert(tenant.to_owned());
                has_dynamic_federated = true;
            }
        }
    }
    for (tenant, policy) in &config.tenants {
        if policy.allows_repo(repo) {
            tenants.insert(tenant.clone());
        }
    }

    let tenant = match tenants.len() {
        1 => tenants
            .into_iter()
            .next()
            .filter(|t| branchyard::models::federable_tenant(t))
            .unwrap_or_else(|| DEFAULT_TENANT.to_owned()),
        _ => DEFAULT_TENANT.to_owned(),
    };
    let subject = match (!has_dynamic_federated, subjects.len()) {
        (true, 1) => subjects
            .into_iter()
            .next()
            .unwrap_or_else(|| "server".to_owned()),
        _ => "server".to_owned(),
    };
    (subject, tenant)
}

/// The sole configured tenant that explicitly owns `repo`, if exactly one
/// tenant policy allows it. Used to select per-tenant `models` and `skills`
/// overrides without guessing across shared repositories.
fn sole_owning_tenant<'a>(
    config: &'a Config,
    repo: &str,
) -> Option<(&'a str, &'a crate::config::TenantPolicy)> {
    let mut matches = config
        .tenants
        .iter()
        .filter(|(_, policy)| policy.allows_repo(repo));
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some((first.0.as_str(), first.1))
}

/// The effective `[models]` configuration for `repo`: the sole owning tenant's
/// `models` override when configured, else the server-wide `models`.
pub fn effective_models_for<'a>(
    config: &'a Config,
    repo: &str,
) -> Option<&'a branchyard_setup::config::ModelsConfig> {
    sole_owning_tenant(config, repo)
        .and_then(|(_, policy)| policy.models.as_ref())
        .or(config.models.as_ref())
        .filter(|m| !m.backends.is_empty())
}

/// The effective AIPlex skills trust policy for `repo`: the sole owning
/// tenant's `skills` override when configured, else the server-wide `skills`.
pub fn skills_policy_for(
    config: &Config,
    repo: &str,
) -> Result<Option<branchyard::aiplex_sync::SkillsTrustPolicy>, String> {
    let Some(skills) = sole_owning_tenant(config, repo)
        .and_then(|(_, policy)| policy.skills.as_ref())
        .or(config.skills.as_ref())
    else {
        return Ok(None);
    };
    branchyard::aiplex_sync::SkillsTrustPolicy::from_config(skills).map(Some)
}

/// The gateway for the served repository `repo`; `None` when neither the
/// repository's owning tenant nor the server's `models` names a backend.
pub fn gateway_for(config: &Config, repo: &str) -> Result<Option<Gateway>, String> {
    let Some(models) = effective_models_for(config, repo) else {
        return Ok(None);
    };
    let engine = branchyard::configure::models_config(models).map_err(|e| e.to_string())?;
    let (subject, tenant) = default_identity_for(config, repo);
    let signer = match config.connectors.as_ref() {
        Some(c) => Signer {
            issuer: crate::connectors::issuer(config, c),
            key_file: crate::connectors::key_file(config, c),
            jwks_file: Some(crate::connectors::jwks_file(config)),
            signer: crate::connectors::token_signer(config, c),
            subject,
            tenant,
        },
        None => Signer {
            issuer: issuer(config),
            key_file: config.data_dir.join("gateway").join("key"),
            jwks_file: Some(crate::connectors::jwks_file(config)),
            signer: None,
            subject,
            tenant,
        },
    };
    let mut gateway = Gateway::new(&engine, signer, |name| key_source(config, name))
        .map_err(|e| e.to_string())?
        .with_commands_trusted(true);
    gateway.branch_scope = Some(repo.to_owned());
    Ok(Some(gateway))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_file;

    #[test]
    fn per_tenant_aiplex_models_and_skills_resolve_per_repo_and_enable_jwks() {
        let dir = tempfile::tempdir().unwrap();
        let repo_a = dir.path().join("repo-a");
        let repo_b = dir.path().join("repo-b");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();
        let cfg_path = dir.path().join("server.json");
        let body = serde_json::json!({
            "listen": "127.0.0.1:8421",
            "public_url": "https://by.example.com",
            "repos": {
                "repo-a": repo_a.display().to_string(),
                "repo-b": repo_b.display().to_string()
            },
            "credentials": [
                { "token_sha256": "a".repeat(64), "tenant": "acme", "name": "acme-admin" },
                { "token_sha256": "b".repeat(64), "tenant": "globex", "name": "globex-admin" }
            ],
            "tenants": {
                "acme": {
                    "repos": ["repo-a"],
                    "models": {
                        "allow": ["*"],
                        "backends": {
                            "aiplex-acme-ide-anthropic": {
                                "api": "anthropic",
                                "url": "https://aiplex.example.com/ap/acme-ide",
                                "auth": "turn-token",
                                "audience": "https://aiplex.example.com",
                                "control_plane": "aiplex"
                            }
                        },
                        "routes": [
                            { "model": "claude-*", "backends": ["aiplex-acme-ide-anthropic"] }
                        ]
                    },
                    "skills": {
                        "backend": "aiplex-acme-ide-anthropic",
                        "min_trust_tier": "trusted"
                    }
                },
                "globex": {
                    "repos": ["repo-b"],
                    "models": {
                        "allow": ["*"],
                        "backends": {
                            "aiplex-globex-ide-openai": {
                                "api": "openai",
                                "url": "https://aiplex.example.com/ap/globex-ide",
                                "auth": "turn-token",
                                "audience": "https://aiplex.example.com",
                                "control_plane": "aiplex"
                            }
                        },
                        "routes": [
                            { "model": "gpt-*", "backends": ["aiplex-globex-ide-openai"] }
                        ]
                    },
                    "skills": {
                        "backend": "aiplex-globex-ide-openai",
                        "min_trust_tier": "verified"
                    }
                }
            }
        });
        std::fs::write(&cfg_path, serde_json::to_string_pretty(&body).unwrap()).unwrap();
        let partial = load_file(&cfg_path).unwrap();
        let mut config = Config::new(dir.path().join("data"));
        config.triggers.public_url = partial.public_url;
        config.tenants = partial.tenants;
        config.models = partial.models;
        config.skills = partial.skills;
        config.credentials = partial.credentials;
        assert!(signs_for_aiplex(&config));
        check_signed(&config).unwrap();

        let acme_models = effective_models_for(&config, "repo-a").unwrap();
        assert!(acme_models
            .backends
            .contains_key("aiplex-acme-ide-anthropic"));
        let globex_models = effective_models_for(&config, "repo-b").unwrap();
        assert!(globex_models
            .backends
            .contains_key("aiplex-globex-ide-openai"));

        let acme_skills = skills_policy_for(&config, "repo-a").unwrap().unwrap();
        assert_eq!(acme_skills.min_trust_tier.unwrap().as_str(), "trusted");
        let globex_skills = skills_policy_for(&config, "repo-b").unwrap().unwrap();
        assert_eq!(globex_skills.min_trust_tier.unwrap().as_str(), "verified");
    }
}
