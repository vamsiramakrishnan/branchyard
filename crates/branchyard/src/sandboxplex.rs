//! Online AIPlex compute admission for the scheduler's native sandboxes.
//! The repository cannot choose the issuer, bearer credential or lifetime.
//! Only a non-secret grant is kept in the provider's existing durable receipt.

use std::env;
use std::fs::File;
use std::io::Read;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use branchyard_sandbox::{Admission, Grant, ProviderError, SandboxSpec};
use branchyard_support::time::{now_ms, parse_rfc3339};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::models::upstream::{send_within, Target};

use crate::sandbox_delegation::Binding;
use crate::state::{Fence, Record};
use crate::Yard;

const STORAGE: &str = "BRANCHYARD_SANDBOXPLEX_STORAGE_MIB";
const URL: &str = "BRANCHYARD_SANDBOXPLEX_URL";
const TOKEN: &str = "BRANCHYARD_SANDBOXPLEX_TOKEN_FILE";
const LIFETIME: &str = "BRANCHYARD_SANDBOXPLEX_LIFETIME_SECONDS";

pub(crate) fn enabled() -> bool {
    [URL, TOKEN, LIFETIME, STORAGE]
        .iter()
        .any(|name| env::var_os(name).is_some())
}

fn refused(reason: &str) -> ProviderError {
    ProviderError::Runtime(format!("SandboxPlex: {reason}"))
}

// The same storage value drives the reservation and the provider's mounts or
// Pod resources. A recovery handle cannot be used to reserve a fresh runtime.
pub(crate) struct Host {
    root: PathBuf,
    provider: &'static str,
    pub(crate) storage_mib: Option<u32>,
    binding: Option<Binding>,
}

fn storage_mib() -> Result<Option<u32>, ProviderError> {
    env::var_os(STORAGE)
        .map(|raw| {
            raw.to_str()
                .and_then(|s| s.parse().ok())
                .filter(|&n| n > 0)
                .ok_or_else(|| {
                    refused("BRANCHYARD_SANDBOXPLEX_STORAGE_MIB must be a positive integer in MiB")
                })
        })
        .transpose()
}

struct Client {
    target: Target,
    issuer: String,
    bearer: String,
}

fn credential(root: &Path) -> Result<String, ProviderError> {
    let invalid = || {
        refused("set BRANCHYARD_SANDBOXPLEX_TOKEN_FILE to an absolute, private token file outside the repository")
    };
    let path = PathBuf::from(env::var_os(TOKEN).ok_or_else(invalid)?);
    if !path.is_absolute() || path.starts_with(root) {
        return Err(invalid());
    }
    let path = path.canonicalize().map_err(|_| invalid())?;
    if path.starts_with(root.canonicalize().map_err(|_| invalid())?) {
        return Err(invalid());
    }
    let fd = rustix::fs::open(
        &path,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC
            | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    )
    .map_err(|_| invalid())?;
    let file = File::from(fd);
    let meta = file.metadata().map_err(|_| invalid())?;
    if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
        return Err(invalid());
    }
    let mut token = String::new();
    file.take(16385)
        .read_to_string(&mut token)
        .map_err(|_| invalid())?;
    let value = token.trim();
    if token.len() > 16384 || value.is_empty() || !value.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid());
    }
    Ok(value.into())
}

fn lifetime() -> Result<u64, ProviderError> {
    let Some(value) = env::var_os(LIFETIME) else {
        return Ok(900);
    };
    value
        .to_str()
        .and_then(|text| text.parse().ok())
        .filter(|v| (1..=604800).contains(v))
        .ok_or_else(|| refused("BRANCHYARD_SANDBOXPLEX_LIFETIME_SECONDS must be 1 through 604800"))
}

fn origin(url: &str) -> Result<Target, ProviderError> {
    let invalid = || {
        refused("set BRANCHYARD_SANDBOXPLEX_URL to an HTTPS origin or numeric loopback HTTP origin")
    };
    let target = Target::parse(url).map_err(|_| invalid())?;
    if !target.prefix.is_empty()
        || (!target.tls
            && !target
                .host
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback()))
    {
        return Err(invalid());
    }
    Ok(target)
}

impl Host {
    pub(crate) fn open(
        yard: &Yard,
        provider: &'static str,
        turn: Option<(&Record, &Fence)>,
    ) -> Result<Option<Self>, String> {
        if !enabled() {
            // Recheck at placement. An embedding scheduler may have
            // changed its configuration since turn admission.
            if turn.is_some_and(|(record, _)| record.managed_sandbox) {
                return Err("this branch requires SandboxPlex operator settings".into());
            }
            return Ok(None);
        }
        let mut host = Host {
            root: yard.root.clone(),
            provider,
            storage_mib: None,
            binding: None,
        };
        if let Some((record, fence)) = turn {
            host.storage_mib = storage_mib().map_err(|e| e.to_string())?;
            if provider == "agent-sandbox" && host.storage_mib.is_none() {
                return Err(format!("SandboxPlex requires {STORAGE} for Kubernetes"));
            }
            // Before resolving pass_env, protect aliases of the operator credential.
            lifetime().map_err(|e| e.to_string())?;
            let client = host.client(None).map_err(|e| e.to_string())?;
            branchyard_support::child::guard("SandboxPlex", &client.bearer);
            host.binding = Some(Binding::for_turn(yard, record, fence)?);
        }
        Ok(Some(host))
    }

    fn parent(&self) -> Option<&Grant> {
        self.binding.as_ref().and_then(Binding::parent)
    }

    fn matches_allocation(&self, lease: &Value) -> bool {
        lease["provider"] == self.provider
            && (self.binding.is_none()
                || (lease["storage_mib"] == json!(self.storage_mib)
                    && lease["parent_id"] == json!(self.parent().map(|p| &p.id))
                    && lease["parent_generation"] == json!(self.parent().map(|p| p.generation))))
    }

    fn client(&self, grant: Option<&Grant>) -> Result<Client, ProviderError> {
        let target = origin(&env::var(URL).unwrap_or_default())?;
        let issuer = hex::encode(Sha256::digest(format!(
            "{}://{}",
            if target.tls { "https" } else { "http" },
            target.authority()
        )));
        if grant.is_some_and(|g| g.issuer != issuer || !valid_id(&g.id) || g.generation == 0) {
            return Err(refused(
                "saved allocation does not match the configured service",
            ));
        }
        Ok(Client {
            target,
            issuer,
            bearer: credential(&self.root)?,
        })
    }

    fn active(&self, grant: &Grant, id: &str, activate: bool) -> Result<(), ProviderError> {
        let client = self.client(Some(grant))?;
        let lease = if activate {
            client.request(
                "activate",
                Some(json!({"id":grant.id, "generation":grant.generation, "runtime_id":id})),
            )?
        } else {
            client.request(&format!("leases/{}", grant.id), None)?
        };
        if lease["id"] != grant.id
            || lease["generation"] != grant.generation
            || !self.matches_allocation(&lease)
            || lease["state"] != "active"
            || lease["runtime_id"] != id
            || expiry(&lease)? != grant.expires_ms
        {
            return Err(refused(
                "allocation is no longer active for this generation and runtime",
            ));
        }
        Ok(())
    }
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix("sbx-").is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

fn expiry(lease: &Value) -> Result<u64, ProviderError> {
    lease["expires_at"]
        .as_str()
        .and_then(|s| parse_rfc3339(s).ok())
        .ok_or_else(|| refused("invalid allocation deadline"))
}

impl Client {
    fn request(&self, action: &str, payload: Option<Value>) -> Result<Value, ProviderError> {
        let method = if payload.is_some() { "POST" } else { "GET" };
        let body = payload.map(|value| value.to_string()).unwrap_or_default();
        let response = send_within(
            &self.target,
            method,
            &format!("/api/v1/sandboxes/{action}"),
            &[
                ("Authorization".into(), format!("Bearer {}", self.bearer)),
                ("Content-Type".into(), "application/json".into()),
            ],
            body.as_bytes(),
            Duration::from_secs(8),
        )
        .map_err(|_| refused("could not reach the configured service"))?;
        if response.status != 200 {
            let reason = match response.status {
                401 => "authentication failed",
                403 => "permission or policy denied",
                409 => "lease conflict",
                429 => "capacity exhausted",
                _ => "request rejected",
            };
            return Err(refused(&format!("{reason} (HTTP {})", response.status)));
        }
        let invalid = || refused("invalid service response");
        let mut bytes = Vec::new();
        response
            .body
            .take(65537)
            .read_to_end(&mut bytes)
            .map_err(|_| invalid())?;
        if bytes.len() > 65536 {
            return Err(invalid());
        }
        serde_json::from_slice(&bytes).map_err(|_| invalid())
    }
}

impl Admission for Host {
    fn reserve(&self, attempt: &str, spec: &SandboxSpec) -> Result<Grant, ProviderError> {
        if self.binding.is_none() {
            return Err(refused("a recovery handle cannot launch a sandbox"));
        }
        let parent = self.parent();
        let client = self.client(parent)?;
        let mut seconds = lifetime()?;
        if let Some(parent) = parent {
            // The issuer measures TTL from receipt. Allow for the request in
            // flight. The issuer also checks the absolute deadline atomically.
            seconds =
                seconds.min((parent.expires_ms.saturating_sub(now_ms()) / 1000).saturating_sub(1));
            if seconds == 0 {
                return Err(refused("insufficient lifetime on the parent reservation"));
            }
        }
        let digest = spec
            .image
            .as_deref()
            .and_then(|image| image.rsplit_once('@'))
            .map(|(_, digest)| digest)
            .ok_or_else(|| refused("image digest required"))?;
        let mut request = json!({
            "attempt_id": attempt, "provider": self.provider, "image_digest": digest,
            "egress_digest": format!("sha256:{}", hex::encode(Sha256::digest(b"none"))),
            "cpu_millis": u64::from(spec.resources.cpus.unwrap_or(1)) * 1000,
            "memory_mib": spec.resources.memory_mib.unwrap_or(1024),
            "lifetime_seconds": seconds
        });
        if let Some(storage) = self.storage_mib {
            request["storage_mib"] = json!(storage);
        }
        if let Some(parent) = parent {
            request["parent_id"] = json!(parent.id);
            request["parent_generation"] = json!(parent.generation);
        }
        let lease = client
            .request("reserve", Some(request.clone()))
            .map_err(|e| ProviderError::Runtime(format!("{e} (attempt {attempt})")))?;
        let id = lease["id"].as_str().unwrap_or_default();
        let generation = lease["generation"].as_u64().unwrap_or_default();
        let expires_ms = expiry(&lease)
            .map_err(|_| refused(&format!("invalid deadline (attempt {attempt})")))?;
        if !valid_id(id)
            || generation == 0
            || lease["state"] != "reserved"
            || !lease["runtime_id"].is_null()
            || !self.matches_allocation(&lease)
            || parent.is_some_and(|p| p.expires_ms < expires_ms || id == p.id)
            || expires_ms <= now_ms()
            || expires_ms > now_ms().saturating_add(seconds * 1000)
            || request
                .as_object()
                .is_none_or(|fields| fields.iter().any(|(k, v)| lease[k] != *v))
        {
            return Err(refused(&format!(
                "mismatched, inactive or expired reservation (attempt {attempt})"
            )));
        }
        Ok(Grant {
            id: id.into(),
            generation,
            expires_ms,
            issuer: client.issuer,
        })
    }

    fn activate(&self, grant: &Grant, id: &str) -> Result<(), ProviderError> {
        let binding = self
            .binding
            .as_ref()
            .ok_or_else(|| refused("recovery cannot activate a sandbox"))?;
        self.active(grant, id, true)?;
        binding.activated(grant)
    }

    fn check(&self, grant: &Grant, id: &str) -> Result<(), ProviderError> {
        self.active(grant, id, false)
    }

    fn settle(&self, grant: &Grant, id: Option<&str>) -> Result<(), ProviderError> {
        if let Some(binding) = &self.binding {
            binding.retire();
        }
        let mut receipt = json!({"id":grant.id, "outcome":"not_started"});
        if let Some(id) = id {
            receipt["outcome"] = json!("destroyed");
            receipt["runtime_id"] = json!(id);
        }
        let lease = self.client(Some(grant))?.request(
            "settle",
            Some(json!({
                "id":grant.id, "generation":grant.generation, "receipt":receipt
            })),
        )?;
        if lease["id"] != grant.id
            || lease["generation"] != grant.generation
            || !self.matches_allocation(&lease)
            || lease["state"] != "settled"
            || lease["receipt"] != receipt
        {
            return Err(refused(
                "settlement unconfirmed; retained ownership receipt for retry",
            ));
        }
        Ok(())
    }
}
