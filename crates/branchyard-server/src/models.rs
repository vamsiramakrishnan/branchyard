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

/// Whether a model backend of this server is called with a token the
/// server signs (`auth = "turn-token"`): then its public keys are served at
/// `GET /.well-known/jwks.json`, with or without `connectors`.
pub fn signs_for_aiplex(config: &Config) -> bool {
    config.models.as_ref().is_some_and(|m| {
        m.backends
            .values()
            .any(|b| b.auth.as_deref() == Some("turn-token"))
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

/// Why this server cannot sign tokens AIPlex verifies, when a backend asks
/// for them: its issuer must be a URL AIPlex can fetch its keys from
/// ([`branchyard::models::federable_issuer`]), and a `listen` port of 0 is
/// chosen only when the server starts, so it cannot be the issuer's. The
/// refusal names the setting that gives the issuer: the one whose value is
/// wrong, or, when the issuer is the address the server listens on, the one
/// to set and the value where only the spelling was wrong.
pub fn check_signed(config: &Config) -> Result<(), String> {
    let Some(models) = config.models.as_ref() else {
        return Ok(());
    };
    let Some(name) = models
        .backends
        .iter()
        .find(|(_, b)| b.auth.as_deref() == Some("turn-token"))
        .map(|(name, _)| name)
    else {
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
            "models.backends.{name}.auth: a token AIPlex verifies names this server's URL as \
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
        format!("models.backends.{name}.auth: {why}; {remedy}")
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

/// The gateway for the served repository `repo`; `None` when `models`
/// names no backend.
pub fn gateway_for(config: &Config, repo: &str) -> Result<Option<Gateway>, String> {
    let Some(models) = config.models.as_ref().filter(|m| !m.backends.is_empty()) else {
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
