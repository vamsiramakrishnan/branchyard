//! AIPlex `SkillsPlex` and `AgentPlex` client, canonical SHA-256 bundle
//! verification, local `.branchyard/aiplex-skills/` cache, fail-closed
//! `[skills]` trust gates, and verified branch outcome feedback.
//!
//! All HTTP/1.1 exchanges run through [`crate::models::Transport`]
//! (`branchyard-wire` + `rustls`), honoring `HTTPS_PROXY`, `NO_PROXY`,
//! `SSL_CERT_FILE`, and all four AIPlex authentication modes configured on
//! `[models.backends.<name>]` (`key`, `key_command`, `auth = "token-proxy"`,
//! and `auth = "turn-token"`), while enforcing `commands_trusted` on host
//! subprocesses.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use branchyard_provision::skillset::{self, Skill};
use branchyard_support::time::now_ms;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::models::upstream::{Target, Transport};
use crate::models::{self, Backend, BackendAuth, ControlPlane, Gateway, KeySource};
use crate::{Activity, Error, Yard};

/// Directory under `.branchyard/` holding cached AIPlex skill bundles.
pub const CACHE_DIR: &str = "aiplex-skills";

/// Metadata sidecar stored beside a cached skill's files in
/// `.branchyard/aiplex-skills/<name>/aiplex-meta.json`.
pub const META_FILE: &str = "aiplex-meta.json";

/// Canonical domain prefix for AIPlex skill bundle SHA-256 digests.
pub const BUNDLE_DOMAIN_PREFIX: &[u8] = b"aiplex-skill-bundle-v1\0";

/// Maximum server-verified ranking multiplier applied to high-trust
/// `aiplex:<name>` skills in `.branchyard/tools/`.
pub const MAX_TRUST_BOOST: f64 = 1.3;

/// Default HTTP read timeout for AIPlex control-plane requests.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum response body size accepted from AIPlex skill/agent endpoints (8 MiB).
const MAX_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;

/// Percent-encoding set for URL path segments and query parameter values.
const PATH_ENCODE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// AIPlex control-plane trust tier, ordered from lowest (`Quarantined`) to
/// highest (`Verified`).
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TrustTier {
    /// Quarantined by AIPlex; always rejected fail-closed.
    Quarantined,
    /// Newly published or unverified resource.
    #[default]
    Unverified,
    /// Resource with initial positive managed usage.
    Emerging,
    /// Resource meeting multi-principal managed trust thresholds.
    Trusted,
    /// Attested or highest-trust resource.
    Verified,
}

impl TrustTier {
    /// Serialized lowercase tier name.
    pub fn as_str(self) -> &'static str {
        match self {
            TrustTier::Quarantined => "quarantined",
            TrustTier::Unverified => "unverified",
            TrustTier::Emerging => "emerging",
            TrustTier::Trusted => "trusted",
            TrustTier::Verified => "verified",
        }
    }

    /// Parse a `[skills] min_trust_tier` threshold fail-closed, rejecting
    /// `"quarantined"` and unknown values.
    pub fn parse_policy_min(text: &str) -> Result<TrustTier, String> {
        match text {
            "unverified" => Ok(TrustTier::Unverified),
            "emerging" => Ok(TrustTier::Emerging),
            "trusted" => Ok(TrustTier::Trusted),
            "verified" => Ok(TrustTier::Verified),
            "quarantined" => Err(
                "\"quarantined\" cannot be used as min_trust_tier; quarantined skills are \
                 always withheld"
                    .into(),
            ),
            other => Err(format!(
                "{other:?} is not a valid min_trust_tier (expected unverified, emerging, \
                 trusted, or verified)"
            )),
        }
    }
}

impl fmt::Display for TrustTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Server-computed trust summary attached to an AIPlex shared skill or agent.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TrustSummary {
    /// Computed trust tier.
    pub tier: TrustTier,
    /// Canonical `sha256:<hex>` digest this trust summary applies to.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub digest: String,
    /// Whether an administrator or publisher attested this digest.
    #[serde(default)]
    pub attested: bool,
    /// Whether the resource is quarantined.
    #[serde(default)]
    pub quarantined: bool,
    /// Total managed invocations recorded by AIPlex.
    #[serde(default)]
    pub total_managed_uses: u64,
    /// Deduplicated managed uses across distinct runs/sessions.
    #[serde(default)]
    pub deduplicated_uses: u64,
    /// Distinct principals who have used this resource.
    #[serde(default)]
    pub distinct_principals: u64,
    /// Distinct principals excluding the owner who have used this resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distinct_non_owner_principals: Option<u64>,
    /// Verified outcome success rate in `0.0..=1.0`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success_rate: Option<f64>,
    /// Composite trust score in `0.0..=1.0`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_score: Option<f64>,
}

impl TrustSummary {
    /// Whether AIPlex marks this resource quarantined.
    pub fn is_quarantined(&self) -> bool {
        self.quarantined || self.tier == TrustTier::Quarantined
    }

    /// Bounded (`1.0..=1.3`) server-verified discovery ranking multiplier for
    /// `bin/tools search`. `unverified` and `quarantined` receive `1.0`.
    pub fn ranking_boost(&self) -> f64 {
        if self.is_quarantined() {
            return 1.0;
        }
        let score = self
            .trust_score
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 1.0));
        let raw = match self.tier {
            TrustTier::Quarantined | TrustTier::Unverified => 1.0,
            TrustTier::Emerging => 1.05 + 0.10 * score.unwrap_or(0.5),
            TrustTier::Trusted => 1.16 + 0.08 * score.unwrap_or(0.75),
            TrustTier::Verified => 1.25 + 0.05 * score.unwrap_or(1.0),
        };
        raw.clamp(1.0, MAX_TRUST_BOOST)
    }
}

/// Owner metadata for a shared AIPlex skill or agent.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceOwner {
    /// Owning principal identifier.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub principal_id: String,
    /// Owning group identifier, when group-owned.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
    /// Creating or owning agent identifier, when agent-published.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent_id: String,
}

impl ResourceOwner {
    /// Whether all owner fields are empty.
    pub fn is_empty(&self) -> bool {
        self.principal_id.is_empty() && self.group.is_empty() && self.agent_id.is_empty()
    }

    /// Concise human-readable owner label for CLI display.
    pub fn display_label(&self) -> String {
        let mut parts = Vec::new();
        if !self.principal_id.is_empty() {
            parts.push(self.principal_id.clone());
        }
        if !self.group.is_empty() {
            parts.push(format!("group:{}", self.group));
        }
        if !self.agent_id.is_empty() {
            parts.push(format!("agent:{}", self.agent_id));
        }
        if parts.is_empty() {
            "unknown".into()
        } else {
            parts.join(" ")
        }
    }
}

/// Sharing visibility of an AIPlex skill or agent.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareVisibility {
    /// Visible only to the owner.
    #[default]
    Private,
    /// Visible to explicitly granted principals, groups, agents, or clients.
    Shared,
    /// Visible across the caller's tenant.
    Tenant,
}

impl ShareVisibility {
    /// Serialized lowercase string (`"private"`, `"shared"`, or `"tenant"`).
    pub fn as_str(self) -> &'static str {
        match self {
            ShareVisibility::Private => "private",
            ShareVisibility::Shared => "shared",
            ShareVisibility::Tenant => "tenant",
        }
    }
}

impl fmt::Display for ShareVisibility {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ShareVisibility {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "private" => Ok(ShareVisibility::Private),
            "shared" => Ok(ShareVisibility::Shared),
            "tenant" => Ok(ShareVisibility::Tenant),
            other => Err(format!(
                "{other:?} is not a visibility; use private, shared, or tenant"
            )),
        }
    }
}

/// Access grant on a shared AIPlex skill or agent.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareGrant {
    /// Subject category: `"principal"`, `"group"`, `"agent"`, or `"client"`.
    pub subject_kind: String,
    /// Subject identifier.
    pub subject: String,
    /// Allowed verbs: subset of `["read", "use", "fork", "invoke", "manage"]`.
    pub verbs: Vec<String>,
}

impl ShareGrant {
    /// Parse a CLI grant specification `<kind>:<subject>:<verb1,verb2,...>`
    /// such as `principal:alice:read,use,fork` or `group:eng:read,invoke`.
    pub fn parse(spec: &str) -> Result<ShareGrant, String> {
        let Some((kind_raw, rest)) = spec.split_once(':') else {
            return Err(format!(
                "grant {spec:?} must have the form <kind>:<subject>:<verbs> \
                 (for example principal:alice:read,use,fork)"
            ));
        };
        let Some((subject_raw, verbs_raw)) = rest.split_once('=').or_else(|| rest.rsplit_once(':'))
        else {
            return Err(format!(
                "grant {spec:?} must have the form <kind>:<subject>:<verbs> \
                 (for example principal:alice:read,use,fork)"
            ));
        };
        let kind = kind_raw.trim();
        if !matches!(kind, "principal" | "group" | "agent" | "client") {
            return Err(format!(
                "grant {spec:?}: subject kind {kind:?} must be principal, group, agent, or client"
            ));
        }
        let subject = subject_raw.trim();
        if subject.is_empty() || subject.chars().any(char::is_control) {
            return Err(format!("grant {spec:?}: subject must not be empty"));
        }
        let mut verbs = Vec::new();
        for verb in verbs_raw.split(',') {
            let v = verb.trim();
            if !matches!(v, "read" | "use" | "fork" | "invoke" | "manage") {
                return Err(format!(
                    "grant {spec:?}: verb {v:?} must be read, use, fork, invoke, or manage"
                ));
            }
            if !verbs.iter().any(|existing| existing == v) {
                verbs.push(v.to_owned());
            }
        }
        if verbs.is_empty() {
            return Err(format!("grant {spec:?}: must list at least one verb"));
        }
        Ok(ShareGrant {
            subject_kind: kind.to_owned(),
            subject: subject.to_owned(),
            verbs,
        })
    }
}

/// Fail-closed trust gate policy derived from `[skills]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillsTrustPolicy {
    /// Minimum required trust tier (`unverified`..=`verified`).
    pub min_trust_tier: Option<TrustTier>,
    /// Minimum required `deduplicated_uses`.
    pub min_verified_uses: Option<u64>,
    /// Minimum required distinct principals.
    pub min_distinct_principals: Option<u64>,
    /// Whether `trust.attested` must be `true`.
    pub require_attested: bool,
}

impl SkillsTrustPolicy {
    /// Build and validate a [`SkillsTrustPolicy`] from `[skills]` config.
    pub fn from_config(config: &branchyard_config::SkillsConfig) -> Result<Self, String> {
        config.check().map_err(|e| e.to_string())?;
        let min_trust_tier = config
            .min_trust_tier
            .as_deref()
            .map(TrustTier::parse_policy_min)
            .transpose()?;
        Ok(SkillsTrustPolicy {
            min_trust_tier,
            min_verified_uses: config.min_verified_uses,
            min_distinct_principals: config.min_distinct_principals,
            require_attested: config.require_attested.unwrap_or(false),
        })
    }

    /// Evaluate `trust` against this policy fail-closed. Quarantined items are
    /// always rejected; missing trust metadata defaults to unverified with zero
    /// uses/principals and `attested = false`.
    pub fn evaluate(&self, trust: Option<&TrustSummary>) -> Result<(), String> {
        let default_trust = TrustSummary::default();
        let t = trust.unwrap_or(&default_trust);
        if t.is_quarantined() {
            return Err("quarantined by AIPlex (tier quarantined)".into());
        }
        if let Some(required) = self.min_trust_tier {
            if t.tier < required {
                return Err(format!(
                    "trust tier {} is below [skills] min_trust_tier {}",
                    t.tier, required
                ));
            }
        }
        if let Some(min_uses) = self.min_verified_uses {
            if t.deduplicated_uses < min_uses {
                return Err(format!(
                    "verified uses {} is below [skills] min_verified_uses {} (tier {})",
                    t.deduplicated_uses, min_uses, t.tier
                ));
            }
        }
        if let Some(min_principals) = self.min_distinct_principals {
            let observed = t
                .distinct_non_owner_principals
                .unwrap_or(t.distinct_principals);
            if observed < min_principals {
                return Err(format!(
                    "distinct principals {} is below [skills] min_distinct_principals {} (tier {})",
                    observed, min_principals, t.tier
                ));
            }
        }
        if self.require_attested && !t.attested {
            return Err(format!(
                "not attested, which [skills] require_attested requires (tier {})",
                t.tier
            ));
        }
        Ok(())
    }
}

/// One file entry in an AIPlex skill bundle payload.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleFile {
    /// Relative path inside the skill bundle (such as `"SKILL.md"`).
    pub path: String,
    /// UTF-8 file content.
    pub content: String,
}

/// Summary of a shared skill returned by `GET {ap_url}/skills`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SharedSkillSummary {
    /// Skill identifier.
    pub id: String,
    /// Display or frontmatter name.
    #[serde(default)]
    pub name: String,
    /// One-line description.
    #[serde(default)]
    pub description: String,
    /// Latest published version string.
    #[serde(default)]
    pub latest_version: String,
    /// Canonical `sha256:<64hex>` digest of the latest version.
    #[serde(default)]
    pub latest_digest: String,
    /// Skill owner metadata.
    #[serde(default)]
    pub owner: Option<ResourceOwner>,
    /// Sharing visibility.
    #[serde(default)]
    pub visibility: ShareVisibility,
    /// Server-computed trust summary.
    #[serde(default)]
    pub trust: Option<TrustSummary>,
}

/// Response from `GET {ap_url}/skills`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SkillListResponse {
    /// Built-in or access-point local skill entries, if any.
    #[serde(default)]
    pub skills: Vec<Value>,
    /// Shared skills visible to the caller.
    #[serde(default)]
    pub shared_skills: Vec<SharedSkillSummary>,
}

/// Full skill bundle returned by `GET {ap_url}/skills/{id}/bundle`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillBundleResponse {
    /// Skill identifier.
    pub id: String,
    /// Skill name.
    #[serde(default)]
    pub name: String,
    /// Skill description.
    #[serde(default)]
    pub description: String,
    /// Bundle version string.
    #[serde(default)]
    pub version: String,
    /// Canonical `sha256:<64hex>` digest over `files`.
    pub digest: String,
    /// Owner metadata.
    #[serde(default)]
    pub owner: Option<ResourceOwner>,
    /// Provenance object from AIPlex, when present.
    #[serde(default)]
    pub provenance: Option<Value>,
    /// Sharing visibility, when included in the bundle response.
    #[serde(default)]
    pub visibility: Option<ShareVisibility>,
    /// Trust summary computed by AIPlex.
    #[serde(default)]
    pub trust: Option<TrustSummary>,
    /// Ledger request identifier for outcome feedback correlation.
    #[serde(default)]
    pub request_id: Option<String>,
    /// Bundle files.
    #[serde(default)]
    pub files: Vec<BundleFile>,
}

/// Request body for `POST {ap_url}/skills`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishSkillRequest {
    /// Skill identifier.
    pub id: String,
    /// Skill name.
    pub name: String,
    /// Skill description.
    pub description: String,
    /// Version string.
    pub version: String,
    /// Sharing visibility.
    pub visibility: ShareVisibility,
    /// Optional owner metadata (`group`, `agent_id`, `principal_id`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<ResourceOwner>,
    /// Access grants when `visibility` is `shared`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<ShareGrant>,
    /// Bundle files.
    pub files: Vec<BundleFile>,
}

/// Request body for `POST {ap_url}/skills/{id}/versions` (strictly omitting
/// create-only fields rejected by AIPlex's `DisallowUnknownFields` decoder).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishSkillVersionRequest {
    /// Version string.
    pub version: String,
    /// Skill description for this version.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Optional release notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// Bundle files.
    pub files: Vec<BundleFile>,
}

/// Response from publishing or versioning a skill on AIPlex.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "RawPublishedSkillResponse")]
pub struct PublishedSkillResponse {
    /// Skill identifier.
    pub id: String,
    /// Skill name.
    pub name: String,
    /// Published version (`version` or `latest_version`).
    pub version: String,
    /// Canonical `sha256:<64hex>` digest (`digest` or `latest_digest`).
    pub digest: String,
    /// Sharing visibility.
    pub visibility: Option<ShareVisibility>,
    /// Owner metadata.
    pub owner: Option<ResourceOwner>,
    /// Trust summary.
    pub trust: Option<TrustSummary>,
    /// Ledger request identifier, if returned.
    pub request_id: Option<String>,
}

#[derive(Deserialize)]
struct RawPublishedSkillResponse {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    latest_version: String,
    #[serde(default)]
    digest: String,
    #[serde(default)]
    latest_digest: String,
    #[serde(default)]
    visibility: Option<ShareVisibility>,
    #[serde(default)]
    owner: Option<ResourceOwner>,
    #[serde(default)]
    trust: Option<TrustSummary>,
    #[serde(default)]
    request_id: Option<String>,
}

impl From<RawPublishedSkillResponse> for PublishedSkillResponse {
    fn from(raw: RawPublishedSkillResponse) -> Self {
        Self {
            id: raw.id,
            name: raw.name,
            version: if raw.version.is_empty() {
                raw.latest_version
            } else {
                raw.version
            },
            digest: if raw.digest.is_empty() {
                raw.latest_digest
            } else {
                raw.digest
            },
            visibility: raw.visibility,
            owner: raw.owner,
            trust: raw.trust,
            request_id: raw.request_id,
        }
    }
}

/// Request body for `PUT {ap_url}/skills/{id}/shares` and
/// `PUT {ap_url}/agents/shared/{id}/shares`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateSharesRequest {
    /// Updated visibility.
    pub visibility: ShareVisibility,
    /// Updated grant list.
    #[serde(default)]
    pub grants: Vec<ShareGrant>,
}

/// Request body for `POST {ap_url}/skills/{id}/fork` and
/// `POST {ap_url}/agents/shared/{id}/fork`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkResourceRequest {
    /// Destination identifier for the forked copy.
    pub new_id: String,
    /// Optional initial version string on the fork.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Optional visibility on the fork.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<ShareVisibility>,
}

/// Summary of an `AgentPlex` shared or connected agent from `GET {ap_url}/agents`
/// or `POST {ap_url}/agents/shared`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SharedAgentSummary {
    /// Agent identifier (empty on connected A2A agents that key by `name`).
    #[serde(default)]
    pub id: String,
    /// Display or connected agent name.
    #[serde(default)]
    pub name: String,
    /// Description of what the agent does.
    #[serde(default)]
    pub description: String,
    /// Version string, when versioned.
    #[serde(default)]
    pub version: String,
    /// Owner metadata.
    #[serde(default)]
    pub owner: Option<ResourceOwner>,
    /// Sharing visibility.
    #[serde(default)]
    pub visibility: ShareVisibility,
    /// Access grants, when returned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<ShareGrant>,
    /// Trust summary for trust gating and `fleet.rs` Beta priors.
    #[serde(default)]
    pub trust: Option<TrustSummary>,
}

impl<'de> Deserialize<'de> for SharedAgentSummary {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        RawSharedAgentSummary::deserialize(deserializer).map(Self::from)
    }
}

#[derive(Deserialize)]
struct RawSharedAgentSummary {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    latest_version: String,
    #[serde(default)]
    owner: Option<ResourceOwner>,
    #[serde(default)]
    visibility: ShareVisibility,
    #[serde(default)]
    grants: Vec<ShareGrant>,
    #[serde(default)]
    trust: Option<TrustSummary>,
}

impl From<RawSharedAgentSummary> for SharedAgentSummary {
    fn from(raw: RawSharedAgentSummary) -> Self {
        Self {
            id: raw.id,
            name: raw.name,
            description: raw.description,
            version: if raw.version.is_empty() {
                raw.latest_version
            } else {
                raw.version
            },
            owner: raw.owner,
            visibility: raw.visibility,
            grants: raw.grants,
            trust: raw.trust,
        }
    }
}

/// Response from `GET {ap_url}/agents`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentListResponse {
    /// Connected A2A or managed agents, which may carry trust metadata.
    #[serde(default)]
    pub agents: Vec<SharedAgentSummary>,
    /// Explicitly shared `AgentPlex` agents.
    #[serde(default)]
    pub shared_agents: Vec<SharedAgentSummary>,
}

impl AgentListResponse {
    /// Find an agent by canonical `id` across `shared_agents` and `agents`,
    /// falling back to `name` only for connected agents without an `id`.
    pub fn find(&self, id: &str) -> Option<&SharedAgentSummary> {
        if id.is_empty() {
            return None;
        }
        let all = || self.shared_agents.iter().chain(&self.agents);
        all()
            .find(|a| !a.id.is_empty() && a.id == id)
            .or_else(|| all().find(|a| a.id.is_empty() && a.name == id))
    }
}

/// Request body for `POST {ap_url}/agents/shared`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CreateSharedAgentRequest {
    /// Agent identifier.
    pub id: String,
    /// Agent display name.
    pub name: String,
    /// Description.
    #[serde(default)]
    pub description: String,
    /// Version string.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// Sharing visibility.
    pub visibility: ShareVisibility,
    /// Optional owner metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<ResourceOwner>,
    /// Optional sharing grants.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<ShareGrant>,
    /// Optional agent endpoint/card specification.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec: Option<Value>,
}

/// Response from `POST {ap_url}/agents/{agent}/invoke`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentInvokeResponse {
    /// Agent identifier invoked.
    pub agent: String,
    /// Ledger request identifier (`request_id` or `X-Aiplex-Request-Id`),
    /// suitable for [`AiplexClient::post_feedback`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Parsed JSON response payload returned by the agent.
    pub output: Value,
}

/// Verified outcome feedback payload posted to
/// `POST {origin}/api/v1/usage/records/{request_id}/feedback`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutcomeFeedback {
    /// `+1.0` for verified positive outcomes (`merged`, `judged_best`, `ready`)
    /// or `-1.0` for `failed`.
    pub score: f64,
    /// Outcome label (`"merged"`, `"judged_best"`, `"ready"`, or `"failed"`).
    pub label: String,
    /// Optional human/engine note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

impl OutcomeFeedback {
    /// Map a settled branch outcome label to a verified feedback payload.
    pub fn for_branch_outcome(label: &str, comment: Option<String>) -> Result<Self, Error> {
        let score = match label {
            "merged" | "judged_best" | "ready" => 1.0,
            "failed" => -1.0,
            other => {
                return Err(Error::Usage(format!(
                    "unsupported outcome feedback label {other:?}; expected merged, judged_best, \
                     ready, or failed"
                )))
            }
        };
        Ok(OutcomeFeedback {
            score,
            label: label.to_owned(),
            comment,
        })
    }
}

/// Receipt returned after posting outcome feedback for one `request_id`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FeedbackReceipt {
    /// The AIPlex `request_id` credited or penalized.
    pub request_id: String,
    /// Score submitted (`+1.0` or `-1.0`).
    pub score: f64,
    /// Outcome label submitted.
    pub label: String,
    /// Response JSON returned by AIPlex, if any.
    pub response: Value,
}

/// Metadata sidecar persisted at `.branchyard/aiplex-skills/<name>/aiplex-meta.json`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AiplexSkillMeta {
    /// Pulled skill version string.
    pub version: String,
    /// Canonical `sha256:<64hex>` bundle digest verified on arrival.
    pub aiplex_digest: String,
    /// Branchyard `skillset::digest` (`BLAKE3` hex) over the bundle's files.
    pub branchyard_digest: String,
    /// Skill owner metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<ResourceOwner>,
    /// Sharing visibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<ShareVisibility>,
    /// Server-verified trust summary at pull time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<TrustSummary>,
    /// AIPlex ledger request id from the bundle pull, for outcome feedback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Originating `[models.backends]` name used when pulling or forking this skill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Normalized originating AIPlex access-point URL (`https://<host>/ap/<id>`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_point_url: Option<String>,
    /// Unix epoch milliseconds when the bundle was cached.
    pub fetched_at_ms: u64,
}

/// Result of pulling and caching a shared skill locally.
#[derive(Clone, Debug, PartialEq)]
pub struct PulledSkill {
    /// Checked Branchyard [`Skill`].
    pub skill: Skill,
    /// Persisted sidecar metadata.
    pub meta: AiplexSkillMeta,
    /// Directory written under `.branchyard/aiplex-skills/<name>`.
    pub dir: PathBuf,
}

/// Compute the canonical AIPlex skill bundle digest (`"sha256:<64hex>"`) over
/// `(path, content)` pairs sorted lexicographically by `path`.
pub fn canonical_skill_bundle_digest<P: AsRef<str>, C: AsRef<[u8]>>(files: &[(P, C)]) -> String {
    let mut sorted: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(p, c)| (p.as_ref(), c.as_ref()))
        .collect();
    sorted.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut hasher = Sha256::new();
    hasher.update(BUNDLE_DOMAIN_PREFIX);
    for (path, content) in sorted {
        hasher.update((path.len() as u64).to_be_bytes());
        hasher.update(path.as_bytes());
        hasher.update((content.len() as u64).to_be_bytes());
        hasher.update(content);
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

/// Check whether `digest` has the canonical `"sha256:<64 lowercase hex>"` form.
pub fn valid_sha256_digest(digest: &str) -> bool {
    let Some(hex_part) = digest.strip_prefix("sha256:") else {
        return false;
    };
    hex_part.len() == 64
        && hex_part
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Verify an incoming [`SkillBundleResponse`] fail-closed: reserved built-in
/// name check, canonical SHA-256 digest match (and optional `expected_digest`
/// pin), `[skills]` trust policy gate, and [`Skill::new`] path/frontmatter
/// validation. When `rename_to` is `Some(new_name)` (for `by skills fork`),
/// the canonical SHA-256 is verified against the exact bytes received from
/// AIPlex first, and `SKILL.md`'s frontmatter `name` is updated to `new_name`
/// if needed before computing `branchyard_digest`.
pub fn verify_skill_bundle(
    local_name: &str,
    bundle: &SkillBundleResponse,
    expected_digest: Option<&str>,
    policy: &SkillsTrustPolicy,
    rename_to: Option<&str>,
) -> Result<Skill, Error> {
    skillset::check_name(local_name).map_err(Error::Usage)?;
    if skillset::reserved(local_name) {
        return Err(Error::Denied(format!(
            "aiplex skill {local_name} uses a built-in skill's name, which is reserved"
        )));
    }
    if bundle.files.iter().any(|f| f.path == META_FILE) {
        return Err(Error::Denied(format!(
            "aiplex skill {local_name} contains reserved file {META_FILE}"
        )));
    }
    if !valid_sha256_digest(&bundle.digest) {
        return Err(Error::Denied(format!(
            "aiplex skill {local_name}: bundle digest {:?} is missing or not sha256:<64hex>",
            bundle.digest
        )));
    }
    if let Some(pinned) = expected_digest {
        if !valid_sha256_digest(pinned) {
            return Err(Error::Usage(format!(
                "--digest {pinned:?} must be sha256:<64 lowercase hex>"
            )));
        }
        if bundle.digest != pinned {
            return Err(Error::Denied(format!(
                "aiplex skill {local_name}: bundle digest {} does not match requested {}",
                bundle.digest, pinned
            )));
        }
    }
    let raw_pairs: Vec<(&str, &[u8])> = bundle
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.content.as_bytes()))
        .collect();
    let computed = canonical_skill_bundle_digest(&raw_pairs);
    if computed != bundle.digest {
        return Err(Error::Denied(format!(
            "aiplex skill {local_name}: canonical SHA-256 mismatch (bundle declared {}, \
             computed {computed})",
            bundle.digest
        )));
    }
    if let Some(trust) = &bundle.trust {
        if !trust.digest.is_empty() && trust.digest != bundle.digest {
            return Err(Error::Denied(format!(
                "aiplex skill {local_name}: trust summary digest {} does not match bundle \
                 digest {}",
                trust.digest, bundle.digest
            )));
        }
    }
    policy.evaluate(bundle.trust.as_ref()).map_err(|why| {
        Error::Denied(format!(
            "aiplex skill {local_name} refused by [skills] trust policy: {why}"
        ))
    })?;

    let mut files: Vec<(String, String)> = bundle
        .files
        .iter()
        .map(|f| (f.path.clone(), f.content.clone()))
        .collect();
    if let Some(target_name) = rename_to {
        for (path, content) in &mut files {
            if path == "SKILL.md" {
                if let Ok(front) = skillset::frontmatter(content) {
                    if front.name != target_name {
                        *content = rewrite_frontmatter_name(content, &front.name, target_name);
                    }
                }
            }
        }
    }
    Skill::new(local_name, files).map_err(|why| {
        Error::Denied(format!(
            "aiplex skill {local_name} failed validation: {why}"
        ))
    })
}

fn rewrite_frontmatter_name(text: &str, from: &str, to: &str) -> String {
    let mut out = String::new();
    let mut in_front = false;
    let mut replaced = false;
    for (at, line) in text.split_inclusive('\n').enumerate() {
        let trimmed = line.trim_end();
        if at == 0 && trimmed == "---" {
            in_front = true;
        } else if in_front && matches!(trimmed, "---" | "...") {
            in_front = false;
        } else if in_front && !replaced {
            let val = line.strip_prefix("name:").map(str::trim);
            if val.is_some_and(|v| v.trim_matches(['"', '\'']) == from) {
                out.push_str(&format!("name: {to}\n"));
                replaced = true;
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct LocalPullReceipt {
    skill_name: String,
    meta: AiplexSkillMeta,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PullReceiptState {
    Verified,
    Missing,
    Tampered { expected_branchyard_digest: String },
}

fn receipts_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("BRANCHYARD_TRUST_FILE").filter(|v| !v.is_empty()) {
        return PathBuf::from(path).with_file_name("aiplex-skill-receipts");
    }
    branchyard_config::user_file().with_file_name("aiplex-skill-receipts")
}

fn receipt_file_for(cache_root: &Path, name: &str) -> PathBuf {
    let canonical = std::fs::canonicalize(cache_root).unwrap_or_else(|_| cache_root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(b"branchyard-aiplex-pull-receipt-v1\0");
    hasher.update(canonical.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");
    hasher.update(name.as_bytes());
    receipts_dir().join(format!("{}.json", hex::encode(hasher.finalize())))
}

fn receipt_file_for_digest(cache_root: &Path, name: &str, branchyard_digest: &str) -> PathBuf {
    let canonical = std::fs::canonicalize(cache_root).unwrap_or_else(|_| cache_root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(b"branchyard-aiplex-pull-receipt-digest-v1\0");
    hasher.update(canonical.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");
    hasher.update(name.as_bytes());
    hasher.update(b"\0");
    hasher.update(branchyard_digest.as_bytes());
    receipts_dir().join(format!("{}.json", hex::encode(hasher.finalize())))
}

fn write_atomic_receipt_file(path: &Path, payload: &[u8]) -> Result<(), Error> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.tmp.{}.{n}", std::process::id()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(payload))
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(err) = written {
        branchyard_support::best_effort(
            "remove temporary aiplex pull receipt",
            std::fs::remove_file(&tmp),
        );
        return Err(Error::Io(err));
    }
    Ok(())
}

fn write_pull_receipt(cache_root: &Path, name: &str, meta: &AiplexSkillMeta) -> Result<(), Error> {
    let receipt = LocalPullReceipt {
        skill_name: name.to_owned(),
        meta: meta.clone(),
    };
    let payload = serde_json::to_vec_pretty(&receipt).map_err(|e| Error::State(e.to_string()))?;
    write_atomic_receipt_file(&receipt_file_for(cache_root, name), &payload)?;
    if !meta.branchyard_digest.is_empty() {
        write_atomic_receipt_file(
            &receipt_file_for_digest(cache_root, name, &meta.branchyard_digest),
            &payload,
        )?;
    }
    Ok(())
}

fn read_pull_receipt_by_digest(
    cache_root: &Path,
    name: &str,
    branchyard_digest: &str,
) -> Option<AiplexSkillMeta> {
    let path = receipt_file_for_digest(cache_root, name, branchyard_digest);
    let raw = branchyard_support::best_effort(
        "read digest-indexed aiplex pull receipt for historical outcome feedback",
        std::fs::read_to_string(&path),
    )?;
    let receipt = branchyard_support::best_effort(
        "parse digest-indexed aiplex pull receipt for historical outcome feedback",
        serde_json::from_str::<LocalPullReceipt>(&raw),
    )?;
    (receipt.skill_name == name && receipt.meta.branchyard_digest == branchyard_digest)
        .then_some(receipt.meta)
}

fn read_latest_pull_receipt_for_digest(
    cache_root: &Path,
    name: &str,
    branchyard_digest: &str,
) -> Option<AiplexSkillMeta> {
    let path = receipt_file_for(cache_root, name);
    let raw = branchyard_support::best_effort(
        "read latest aiplex pull receipt for outcome feedback",
        std::fs::read_to_string(&path),
    )?;
    let receipt = branchyard_support::best_effort(
        "parse latest aiplex pull receipt for outcome feedback",
        serde_json::from_str::<LocalPullReceipt>(&raw),
    )?;
    (receipt.skill_name == name && receipt.meta.branchyard_digest == branchyard_digest)
        .then_some(receipt.meta)
}

fn read_verified_pull_receipt_for_digest(
    cache_root: &Path,
    name: &str,
    branchyard_digest: &str,
) -> Option<AiplexSkillMeta> {
    read_pull_receipt_by_digest(cache_root, name, branchyard_digest)
        .or_else(|| read_latest_pull_receipt_for_digest(cache_root, name, branchyard_digest))
}

pub(crate) fn verify_pull_receipt(
    cache_root: &Path,
    name: &str,
    meta: &AiplexSkillMeta,
) -> PullReceiptState {
    let path = receipt_file_for(cache_root, name);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return PullReceiptState::Missing;
    };
    let Ok(receipt) = serde_json::from_str::<LocalPullReceipt>(&raw) else {
        return PullReceiptState::Missing;
    };
    if receipt.skill_name == name && &receipt.meta == meta {
        PullReceiptState::Verified
    } else {
        PullReceiptState::Tampered {
            expected_branchyard_digest: receipt.meta.branchyard_digest,
        }
    }
}

/// Path to `.branchyard/aiplex-skills` under the repository `root`.
pub fn cache_dir(root: &Path) -> PathBuf {
    root.join(".branchyard").join(CACHE_DIR)
}

/// Atomically write `skill` and its `meta` sidecar into `cache_root/<name>/`,
/// recording a user-scoped pull receipt outside the repository worktree.
pub fn write_cached_skill(
    cache_root: &Path,
    skill: &Skill,
    meta: &AiplexSkillMeta,
) -> Result<PathBuf, Error> {
    std::fs::create_dir_all(cache_root)?;
    let name = &skill.name;
    let target = cache_root.join(name);
    let staging = cache_root.join(format!(".{name}.new"));
    let old = cache_root.join(format!(".{name}.old"));
    let clear = |path: &Path| -> Result<(), Error> {
        match std::fs::remove_dir_all(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::Io(e)),
            _ => Ok(()),
        }
    };
    clear(&staging)?;
    clear(&old)?;
    let write_res = (|| -> Result<(), Error> {
        std::fs::create_dir_all(&staging)?;
        for (rel, content) in &skill.files {
            let dst = staging.join(rel);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&dst, content)?;
        }
        let meta_bytes =
            serde_json::to_vec_pretty(meta).map_err(|e| Error::State(e.to_string()))?;
        std::fs::write(staging.join(META_FILE), meta_bytes)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        branchyard_support::best_effort(
            "remove staging directory for cached aiplex skill",
            std::fs::remove_dir_all(&staging),
        );
        return Err(err);
    }
    let had_old = std::fs::symlink_metadata(&target).is_ok();
    if had_old {
        std::fs::rename(&target, &old)?;
    }
    if let Err(err) = std::fs::rename(&staging, &target) {
        if had_old {
            branchyard_support::best_effort(
                "restore previous cached aiplex skill",
                std::fs::rename(&old, &target),
            );
        }
        return Err(Error::Io(err));
    }
    clear(&old)?;
    write_pull_receipt(cache_root, name, meta)?;
    Ok(target)
}

/// Read the sidecar `aiplex-meta.json` for a cached skill `name`, if present.
pub fn read_cached_meta(cache_root: &Path, name: &str) -> Result<AiplexSkillMeta, String> {
    let path = cache_root.join(name).join(META_FILE);
    let meta = std::fs::symlink_metadata(&path)
        .map_err(|e| format!("{} could not be read: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("{META_FILE} is not a regular file"));
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("{} could not be read: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{META_FILE} is invalid JSON: {e}"))
}

/// Read the skill files inside `dir` (excluding `aiplex-meta.json`), refusing
/// symlinks and non-UTF-8 files, and verify against `Skill::new`.
pub(crate) fn read_cached_files(name: &str, dir: &Path) -> Result<(Skill, String), String> {
    let mut files = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let here = dir.join(&relative);
        let listing = std::fs::read_dir(&here)
            .map_err(|e| format!("{} could not be read: {e}", here.display()))?;
        for entry in listing {
            let entry = entry.map_err(|e| format!("{} could not be read: {e}", here.display()))?;
            let path = relative.join(entry.file_name());
            let shown = path.display().to_string();
            if shown == META_FILE {
                continue;
            }
            let meta = std::fs::symlink_metadata(entry.path())
                .map_err(|e| format!("{shown} could not be read: {e}"))?;
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "{shown} is a symbolic link, which a skill may not hold"
                ));
            }
            if meta.is_dir() {
                pending.push(path);
                continue;
            }
            if meta.len() > skillset::MAX_SKILL_BYTES {
                return Err(format!(
                    "skill {name}: {shown} holds {} bytes; a skill holds at most {} (1 MiB)",
                    meta.len(),
                    skillset::MAX_SKILL_BYTES
                ));
            }
            let bytes = std::fs::read(entry.path())
                .map_err(|e| format!("{shown} could not be read: {e}"))?;
            let text = String::from_utf8(bytes).map_err(|_| {
                format!("skill {name}: {shown} is not UTF-8 text; skills hold text files only")
            })?;
            files.push((shown, text));
            if files.len() > skillset::MAX_SKILL_FILES {
                return Err(format!(
                    "skill {name} has more than {} files",
                    skillset::MAX_SKILL_FILES
                ));
            }
        }
    }
    let canonical = canonical_skill_bundle_digest(&files);
    let skill = Skill::new(name, files)?;
    Ok((skill, canonical))
}

// ---------------------------------------------------------------------------
// HTTP Client over models::Gateway / models::Transport
// ---------------------------------------------------------------------------

enum ClientAuth {
    Gateway {
        gateway: Arc<Gateway>,
        backend: Backend,
    },
    Static {
        ap_url: String,
        bearer: Option<String>,
    },
}

/// HTTP client speaking the AIPlex `SkillsPlex`, `AgentPlex`, and outcome
/// feedback wire protocol.
pub struct AiplexClient {
    auth: ClientAuth,
    transport: Transport,
    backend_name: String,
}

impl fmt::Debug for AiplexClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiplexClient")
            .field("backend_name", &self.backend_name)
            .finish_non_exhaustive()
    }
}

impl AiplexClient {
    /// Construct an [`AiplexClient`] directly from an access-point URL
    /// (`https://<host>/ap/<id>`), an optional bearer token, and a [`Transport`].
    pub fn new(
        ap_url: impl Into<String>,
        bearer: Option<String>,
        transport: Transport,
    ) -> Result<Self, Error> {
        let ap_url = normalize_ap_url(&ap_url.into());
        Target::parse(&ap_url).map_err(|e| {
            Error::Config(format!("invalid AIPlex access point URL {ap_url:?}: {e}"))
        })?;
        Ok(AiplexClient {
            auth: ClientAuth::Static { ap_url, bearer },
            transport,
            backend_name: "direct".into(),
        })
    }

    /// Resolve an [`AiplexClient`] from `yard`'s configured `[models.backends]`
    /// and `[skills]` configuration (`backend_override` > `[skills] backend` >
    /// single configured `control_plane = "aiplex"` access point).
    pub fn from_yard(yard: &Yard, backend_override: Option<&str>) -> Result<Self, Error> {
        let configured = yard.configured();
        let configured_backend = configured
            .as_ref()
            .and_then(|cfg| cfg.skills.backend.as_deref());
        let wanted = backend_override.or(configured_backend);
        let gateway = yard.models().ok_or_else(|| {
            Error::Config(
                "no [models.backends] entry with control_plane = \"aiplex\" is configured".into(),
            )
        })?;
        let aiplex_backends: Vec<&Backend> = gateway
            .backends
            .iter()
            .filter(|b| b.control_plane == Some(ControlPlane::Aiplex))
            .collect();
        let chosen = match wanted {
            Some(name) => {
                let b = gateway
                    .backends
                    .iter()
                    .find(|b| b.name == name)
                    .ok_or_else(|| {
                        Error::Config(format!(
                            "skills backend {name:?} is not defined in [models.backends]"
                        ))
                    })?;
                if b.control_plane != Some(ControlPlane::Aiplex) {
                    return Err(Error::Config(format!(
                        "models.backends.{name} does not set control_plane = \"aiplex\""
                    )));
                }
                b
            }
            None => match aiplex_backends.as_slice() {
                [single] => *single,
                [] => {
                    return Err(Error::Config(
                        "no [models.backends] entry has control_plane = \"aiplex\"".into(),
                    ))
                }
                [first, rest @ ..] => {
                    let first_ap = normalize_ap_url(&first.url);
                    let same_access_point = rest.iter().all(|b| {
                        normalize_ap_url(&b.url) == first_ap
                            && b.auth == first.auth
                            && b.key == first.key
                            && b.audience == first.audience
                            && b.token_proxy == first.token_proxy
                    });
                    if same_access_point {
                        *first
                    } else {
                        let names: Vec<&str> =
                            aiplex_backends.iter().map(|b| b.name.as_str()).collect();
                        return Err(Error::Config(format!(
                            "multiple AIPlex backends are configured ({}); set [skills] backend = \
                             \"<name>\" or pass --backend <name>",
                            names.join(", ")
                        )));
                    }
                }
            },
        };
        Ok(AiplexClient {
            backend_name: chosen.name.clone(),
            transport: gateway.transport().clone(),
            auth: ClientAuth::Gateway {
                gateway: Arc::clone(&gateway),
                backend: chosen.clone(),
            },
        })
    }

    /// Name of the resolved backend.
    pub fn backend_name(&self) -> &str {
        &self.backend_name
    }

    fn origin_backend_and_ap(&self) -> (Option<String>, Option<String>) {
        match &self.auth {
            ClientAuth::Gateway { backend, .. } => (
                Some(backend.name.clone()),
                Some(normalize_ap_url(&backend.url)),
            ),
            ClientAuth::Static { ap_url, .. } => (None, Some(normalize_ap_url(ap_url))),
        }
    }

    /// Resolve `(target_for_ap, bearer_header_opt, can_retry_401)` for an
    /// access-point-relative call, or `(target_for_origin, bearer_header_opt,
    /// can_retry_401)` when `at_origin` is true (for `/api/v1/usage/...`).
    fn prepare_call(&self, at_origin: bool) -> Result<(Target, Option<String>, bool), Error> {
        match &self.auth {
            ClientAuth::Static { ap_url, bearer } => {
                let base = if at_origin {
                    base_before_ap(ap_url)
                } else {
                    normalize_ap_url(ap_url)
                };
                let target = Target::parse(&base).map_err(Error::Config)?;
                Ok((target, bearer.clone(), false))
            }
            ClientAuth::Gateway { gateway, backend } => match backend.auth {
                Some(BackendAuth::TokenProxy) => {
                    let (origin, ap_url) = gateway
                        .resolve_token_proxy(backend)
                        .map_err(Error::Denied)?;
                    let base = if at_origin {
                        origin
                    } else {
                        normalize_ap_url(&ap_url)
                    };
                    let target = Target::parse(&base).map_err(Error::Config)?;
                    Ok((target, None, false))
                }
                Some(BackendAuth::TurnToken) => {
                    let audience = backend.audience.as_deref().ok_or_else(|| {
                        Error::Config(format!(
                            "models.backends.{}: missing turn-token audience",
                            backend.name
                        ))
                    })?;
                    let now = now_ms() / 1000;
                    let signing = models::gateway::Signing {
                        issuer: &gateway.signer.issuer,
                        tenant: &gateway.signer.tenant,
                        by_branch: "skills-sync",
                        by_dag: None,
                        subject: &gateway.signer.subject,
                        turn: 0,
                        deadline_ms: None,
                    };
                    let claims = models::gateway::signed_claims(&signing, audience, now)
                        .map_err(Error::Config)?;
                    let keys = gateway
                        .signer
                        .keys()
                        .map_err(|e| Error::State(format!("could not load signing key: {e}")))?;
                    let jwt = keys
                        .sign(&claims)
                        .map_err(|e| Error::State(format!("could not sign AIPlex token: {e}")))?;
                    let base = if at_origin {
                        base_before_ap(&backend.url)
                    } else {
                        normalize_ap_url(&backend.url)
                    };
                    let target = Target::parse(&base).map_err(Error::Config)?;
                    Ok((target, Some(jwt), false))
                }
                None => {
                    let is_cmd = matches!(backend.key, Some(KeySource::Command(_)));
                    let token = gateway.read_backend_key(backend).map_err(|why| {
                        if why.contains("untrusted project") {
                            Error::Denied(why)
                        } else {
                            Error::Config(format!("models.backends.{}: {why}", backend.name))
                        }
                    })?;
                    let base = if at_origin {
                        base_before_ap(&backend.url)
                    } else {
                        normalize_ap_url(&backend.url)
                    };
                    let target = Target::parse(&base).map_err(Error::Config)?;
                    Ok((target, Some(token), is_cmd))
                }
            },
        }
    }
}

type JsonHttpResponse = (u16, Vec<(String, String)>, Value);

impl AiplexClient {
    fn request_json(
        &self,
        method: &str,
        subpath: &str,
        body: Option<&Value>,
        at_origin: bool,
    ) -> Result<JsonHttpResponse, Error> {
        let payload = match body {
            Some(val) => serde_json::to_vec(val).map_err(|e| Error::State(e.to_string()))?,
            None => Vec::new(),
        };
        let mut retried_401 = false;
        loop {
            let (target, bearer, can_retry_401) = self.prepare_call(at_origin)?;
            let mut headers = vec![("Accept".to_owned(), "application/json".to_owned())];
            if !payload.is_empty() || !matches!(method, "GET" | "HEAD" | "DELETE") {
                headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
            }
            if let Some(token) = bearer {
                headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
            }
            let mut resp = self
                .transport
                .send(&target, method, subpath, &headers, &payload)
                .map_err(|e| Error::Remote {
                    kind: "remote_unreachable".into(),
                    message: format!("AIPlex backend {} unreachable: {e}", self.backend_name),
                    detail: None,
                })?;
            branchyard_support::best_effort(
                "set AIPlex response read timeout",
                resp.wait_at_most(REQUEST_TIMEOUT),
            );
            let mut raw = Vec::new();
            std::io::Read::take(&mut resp.body, MAX_RESPONSE_BYTES + 1)
                .read_to_end(&mut raw)
                .map_err(|e| Error::Remote {
                    kind: "remote_protocol".into(),
                    message: format!("could not read AIPlex response: {e}"),
                    detail: None,
                })?;
            if raw.len() as u64 > MAX_RESPONSE_BYTES {
                return Err(Error::Remote {
                    kind: "remote_protocol".into(),
                    message: format!("AIPlex response exceeded {MAX_RESPONSE_BYTES} bytes"),
                    detail: None,
                });
            }
            if resp.status == 401 && can_retry_401 && !retried_401 {
                if let ClientAuth::Gateway { gateway, backend } = &self.auth {
                    gateway.invalidate_backend_key(&backend.name);
                }
                retried_401 = true;
                continue;
            }
            let parsed = if raw.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&raw)
                    .unwrap_or_else(|_| json!({ "message": String::from_utf8_lossy(&raw).trim() }))
            };
            return Ok((resp.status, resp.headers, parsed));
        }
    }

    fn check_status(
        &self,
        what: &str,
        status: u16,
        headers: &[(String, String)],
        body: &Value,
        unknown_as_skill: bool,
    ) -> Result<(), Error> {
        if (200..300).contains(&status) {
            return Ok(());
        }
        let error_code = header_ci(headers, models::gateway::UPSTREAM_ERROR_CODE)
            .filter(|c| models::gateway::error_code_ok(c))
            .map(str::to_owned)
            .or_else(|| {
                body.get("error")
                    .and_then(|e| e.get("code"))
                    .or_else(|| body.get("code"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        let request_id = header_ci(headers, models::gateway::UPSTREAM_REQUEST_ID)
            .filter(|id| models::gateway::request_id_ok(id))
            .map(str::to_owned)
            .or_else(|| {
                body.get("request_id")
                    .and_then(Value::as_str)
                    .filter(|id| models::gateway::request_id_ok(id))
                    .map(str::to_owned)
            });
        let body_msg = body
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(Value::as_str)
            .or_else(|| body.get("message").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("request failed");

        let mut detail_map = serde_json::Map::new();
        detail_map.insert("http_status".into(), json!(status));
        if let Some(code) = &error_code {
            detail_map.insert("aiplex_error_code".into(), json!(code));
        }
        if let Some(req_id) = &request_id {
            detail_map.insert("aiplex_request_id".into(), json!(req_id));
        }
        let detail = Some(Box::new(Value::Object(detail_map)));
        let code_suffix = error_code
            .as_deref()
            .map(|c| format!(" [{c}]"))
            .unwrap_or_default();

        let kind = match status {
            401 => "unauthorized",
            403 => "denied",
            404 if unknown_as_skill => "unknown_skill",
            404 => "not_found",
            429 => {
                if error_code.as_deref() == Some("QUOTA_BUDGET_EXHAUSTED") {
                    "quota_exceeded"
                } else {
                    "rate_limited"
                }
            }
            _ => "remote_protocol",
        };
        Err(Error::Remote {
            kind: kind.into(),
            message: format!("AIPlex {what}: HTTP {status}{code_suffix}: {body_msg}"),
            detail,
        })
    }

    // -- SkillsPlex --------------------------------------------------------

    /// `GET {ap_url}/skills`: list built-in and shared skills on the access point.
    pub fn list_skills(&self) -> Result<SkillListResponse, Error> {
        let (status, headers, body) = self.request_json("GET", "/skills", None, false)?;
        self.check_status("list skills", status, &headers, &body, false)?;
        serde_json::from_value(body)
            .map_err(|e| Error::State(format!("invalid AIPlex skills list response: {e}")))
    }

    /// `GET {ap_url}/skills/{id}/bundle[?version=...&digest=...]`: fetch a raw
    /// skill bundle response before local verification.
    pub fn fetch_skill_bundle(
        &self,
        id: &str,
        version: Option<&str>,
        digest: Option<&str>,
    ) -> Result<SkillBundleResponse, Error> {
        check_skill_id(id)?;
        let encoded_id = encode_segment(id);
        let mut query = Vec::new();
        if let Some(ver) = version.filter(|s| !s.is_empty()) {
            query.push(format!("version={}", encode_segment(ver)));
        }
        if let Some(dig) = digest.filter(|s| !s.is_empty()) {
            query.push(format!("digest={}", encode_segment(dig)));
        }
        let suffix = if query.is_empty() {
            String::new()
        } else {
            format!("?{}", query.join("&"))
        };
        let path = format!("/skills/{encoded_id}/bundle{suffix}");
        let (status, headers, body) = self.request_json("GET", &path, None, false)?;
        self.check_status(&format!("pull skill {id}"), status, &headers, &body, true)?;
        let header_req_id = header_ci(&headers, models::gateway::UPSTREAM_REQUEST_ID)
            .filter(|r| models::gateway::request_id_ok(r))
            .map(str::to_owned);
        let mut bundle: SkillBundleResponse = serde_json::from_value(body)
            .map_err(|e| Error::State(format!("invalid AIPlex skill bundle for {id}: {e}")))?;
        bundle.request_id = bundle
            .request_id
            .filter(|r| models::gateway::request_id_ok(r))
            .or(header_req_id);
        Ok(bundle)
    }

    /// Pull `name` from AIPlex, verify canonical SHA-256 + `[skills]` trust
    /// policy fail-closed, and write `.branchyard/aiplex-skills/<name>/` +
    /// `aiplex-meta.json`.
    pub fn pull_skill(
        &self,
        cache_root: &Path,
        name: &str,
        version: Option<&str>,
        digest: Option<&str>,
        policy: &SkillsTrustPolicy,
    ) -> Result<PulledSkill, Error> {
        check_skill_id(name)?;
        if skillset::reserved(name) {
            return Err(Error::Denied(format!(
                "{name} is a built-in skill's name, which is reserved"
            )));
        }
        let bundle = self.fetch_skill_bundle(name, version, digest)?;
        let skill = verify_skill_bundle(name, &bundle, digest, policy, None)?;
        let (backend, access_point_url) = self.origin_backend_and_ap();
        let meta = AiplexSkillMeta {
            version: bundle.version,
            aiplex_digest: bundle.digest,
            branchyard_digest: skill.digest.clone(),
            owner: bundle.owner,
            visibility: bundle.visibility,
            trust: bundle.trust,
            request_id: bundle.request_id,
            backend,
            access_point_url,
            fetched_at_ms: now_ms(),
        };
        let dir = write_cached_skill(cache_root, &skill, &meta)?;
        Ok(PulledSkill { skill, meta, dir })
    }

    /// `POST {ap_url}/skills`: create a new shared skill on AIPlex.
    pub fn create_skill(&self, req: &PublishSkillRequest) -> Result<PublishedSkillResponse, Error> {
        check_skill_id(&req.id)?;
        let fallback_digest = bundle_files_digest(&req.files);
        let payload = serde_json::to_value(req).map_err(|e| Error::State(e.to_string()))?;
        let (status, headers, body) =
            self.request_json("POST", "/skills", Some(&payload), false)?;
        self.check_status(
            &format!("create skill {}", req.id),
            status,
            &headers,
            &body,
            false,
        )?;
        parse_published_skill(&req.id, &req.version, &fallback_digest, &headers, body)
    }

    /// `POST {ap_url}/skills/{id}/versions`: publish a new version of an
    /// existing skill on AIPlex using the strict version-publish wire payload.
    pub fn publish_skill_version(
        &self,
        id: &str,
        req: &PublishSkillVersionRequest,
    ) -> Result<PublishedSkillResponse, Error> {
        check_skill_id(id)?;
        let fallback_digest = bundle_files_digest(&req.files);
        let payload = serde_json::to_value(req).map_err(|e| Error::State(e.to_string()))?;
        let path = format!("/skills/{}/versions", encode_segment(id));
        let (status, headers, body) = self.request_json("POST", &path, Some(&payload), false)?;
        self.check_status(
            &format!("publish skill {id} version {}", req.version),
            status,
            &headers,
            &body,
            true,
        )?;
        parse_published_skill(id, &req.version, &fallback_digest, &headers, body)
    }

    /// Publish a skill to AIPlex: sends `POST {ap_url}/skills`, and if the
    /// skill already exists (`409 Conflict`), publishes the new version via
    /// `POST {ap_url}/skills/{id}/versions` and applies `req.visibility` and
    /// `req.grants` via `PUT {ap_url}/skills/{id}/shares`.
    pub fn publish_skill(
        &self,
        req: &PublishSkillRequest,
    ) -> Result<PublishedSkillResponse, Error> {
        check_skill_id(&req.id)?;
        let fallback_digest = bundle_files_digest(&req.files);
        let payload = serde_json::to_value(req).map_err(|e| Error::State(e.to_string()))?;
        let (status, headers, body) =
            self.request_json("POST", "/skills", Some(&payload), false)?;
        if status == 409 {
            let ver_req = PublishSkillVersionRequest {
                version: req.version.clone(),
                description: req.description.clone(),
                notes: None,
                files: req.files.clone(),
            };
            let mut published = self.publish_skill_version(&req.id, &ver_req)?;
            let share_res = self.share_skill(
                &req.id,
                &UpdateSharesRequest {
                    visibility: req.visibility,
                    grants: req.grants.clone(),
                },
            )?;
            published.visibility = share_res
                .get("visibility")
                .and_then(|v| serde_json::from_value::<ShareVisibility>(v.clone()).ok())
                .or(Some(req.visibility));
            return Ok(published);
        }
        self.check_status(
            &format!("publish skill {}", req.id),
            status,
            &headers,
            &body,
            false,
        )?;
        parse_published_skill(&req.id, &req.version, &fallback_digest, &headers, body)
    }

    /// `PUT {ap_url}/skills/{id}/shares`: update visibility and grants for a
    /// skill.
    pub fn share_skill(&self, id: &str, req: &UpdateSharesRequest) -> Result<Value, Error> {
        check_skill_id(id)?;
        let payload = serde_json::to_value(req).map_err(|e| Error::State(e.to_string()))?;
        let path = format!("/skills/{}/shares", encode_segment(id));
        let (status, headers, body) = self.request_json("PUT", &path, Some(&payload), false)?;
        self.check_status(&format!("share skill {id}"), status, &headers, &body, true)?;
        Ok(body)
    }

    /// `POST {ap_url}/skills/{id}/fork`: fork a shared skill into the caller's
    /// ownership on AIPlex.
    pub fn fork_skill(&self, id: &str, req: &ForkResourceRequest) -> Result<Value, Error> {
        check_skill_id(id)?;
        check_skill_id(&req.new_id)?;
        let payload = serde_json::to_value(req).map_err(|e| Error::State(e.to_string()))?;
        let path = format!("/skills/{}/fork", encode_segment(id));
        let (status, headers, body) = self.request_json("POST", &path, Some(&payload), false)?;
        self.check_status(&format!("fork skill {id}"), status, &headers, &body, true)?;
        Ok(body)
    }

    /// Fork `id` to `new_name` on AIPlex and pull the forked bundle locally
    /// into `.branchyard/aiplex-skills/<new_name>/`.
    pub fn fork_and_pull_skill(
        &self,
        cache_root: &Path,
        id: &str,
        new_name: &str,
        version: Option<&str>,
        visibility: Option<ShareVisibility>,
        policy: &SkillsTrustPolicy,
    ) -> Result<PulledSkill, Error> {
        check_skill_id(id)?;
        check_skill_id(new_name)?;
        if skillset::reserved(new_name) {
            return Err(Error::Denied(format!(
                "{new_name} is a built-in skill's name, which is reserved"
            )));
        }
        let _ = self.fork_skill(
            id,
            &ForkResourceRequest {
                new_id: new_name.to_owned(),
                version: version.map(str::to_owned),
                visibility,
            },
        )?;
        let bundle = self.fetch_skill_bundle(new_name, version, None)?;
        let skill = verify_skill_bundle(new_name, &bundle, None, policy, Some(new_name))?;
        let disk_pairs: Vec<(&str, &[u8])> = skill
            .files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_bytes()))
            .collect();
        let disk_aiplex_digest = canonical_skill_bundle_digest(&disk_pairs);
        let trust = if disk_aiplex_digest != bundle.digest
            || bundle
                .trust
                .as_ref()
                .is_some_and(|t| !t.digest.is_empty() && t.digest != disk_aiplex_digest)
        {
            Some(TrustSummary {
                tier: TrustTier::Unverified,
                digest: disk_aiplex_digest.clone(),
                ..TrustSummary::default()
            })
        } else {
            bundle.trust
        };
        let (backend, access_point_url) = self.origin_backend_and_ap();
        let meta = AiplexSkillMeta {
            version: bundle.version,
            aiplex_digest: disk_aiplex_digest,
            branchyard_digest: skill.digest.clone(),
            owner: bundle.owner,
            visibility: bundle.visibility.or(visibility),
            trust,
            request_id: bundle.request_id,
            backend,
            access_point_url,
            fetched_at_ms: now_ms(),
        };
        let dir = write_cached_skill(cache_root, &skill, &meta)?;
        Ok(PulledSkill { skill, meta, dir })
    }

    // -- AgentPlex ---------------------------------------------------------

    /// `GET {ap_url}/agents`: list connected and shared agents on the access
    /// point.
    pub fn list_agents(&self) -> Result<AgentListResponse, Error> {
        let (status, headers, body) = self.request_json("GET", "/agents", None, false)?;
        self.check_status("list agents", status, &headers, &body, false)?;
        serde_json::from_value(body)
            .map_err(|e| Error::State(format!("invalid AIPlex agents list response: {e}")))
    }

    /// `POST {ap_url}/agents/shared`: register or publish a shared agent.
    pub fn create_shared_agent(
        &self,
        req: &CreateSharedAgentRequest,
    ) -> Result<SharedAgentSummary, Error> {
        check_resource_slug("agent", &req.id)?;
        let payload = serde_json::to_value(req).map_err(|e| Error::State(e.to_string()))?;
        let (status, headers, body) =
            self.request_json("POST", "/agents/shared", Some(&payload), false)?;
        self.check_status(
            &format!("create shared agent {}", req.id),
            status,
            &headers,
            &body,
            false,
        )?;
        serde_json::from_value(body)
            .map_err(|e| Error::State(format!("invalid AIPlex shared agent response: {e}")))
    }

    /// `PUT {ap_url}/agents/shared/{id}/shares`: update visibility and grants
    /// for a shared agent.
    pub fn share_agent(&self, id: &str, req: &UpdateSharesRequest) -> Result<Value, Error> {
        check_resource_slug("agent", id)?;
        let payload = serde_json::to_value(req).map_err(|e| Error::State(e.to_string()))?;
        let path = format!("/agents/shared/{}/shares", encode_segment(id));
        let (status, headers, body) = self.request_json("PUT", &path, Some(&payload), false)?;
        self.check_status(&format!("share agent {id}"), status, &headers, &body, false)?;
        Ok(body)
    }

    /// `POST {ap_url}/agents/shared/{id}/fork`: fork a shared agent into the
    /// caller's ownership.
    pub fn fork_agent(
        &self,
        id: &str,
        req: &ForkResourceRequest,
    ) -> Result<SharedAgentSummary, Error> {
        check_resource_slug("agent", id)?;
        check_resource_slug("agent", &req.new_id)?;
        let payload = serde_json::to_value(req).map_err(|e| Error::State(e.to_string()))?;
        let path = format!("/agents/shared/{}/fork", encode_segment(id));
        let (status, headers, body) = self.request_json("POST", &path, Some(&payload), false)?;
        self.check_status(&format!("fork agent {id}"), status, &headers, &body, false)?;
        serde_json::from_value(body)
            .map_err(|e| Error::State(format!("invalid AIPlex forked agent response: {e}")))
    }

    /// `POST {ap_url}/agents/{agent}/invoke`: invoke an AIPlex shared or
    /// connected agent, enforcing `policy` fail-closed before calling when
    /// `policy` is provided (using `known_trust` if supplied, else looking up
    /// the agent's server-reported `TrustSummary` via `GET {ap_url}/agents`).
    pub fn invoke_agent(
        &self,
        agent: &str,
        payload: &Value,
        policy: Option<&SkillsTrustPolicy>,
        known_trust: Option<&TrustSummary>,
    ) -> Result<AgentInvokeResponse, Error> {
        check_resource_slug("agent", agent)?;
        if let Some(gate) = policy {
            let fetched_list;
            let resolved_trust = match known_trust {
                Some(t) => Some(t),
                None => {
                    fetched_list = self.list_agents()?;
                    let summary = fetched_list.find(agent).ok_or_else(|| {
                        Error::Denied(format!(
                            "agent {agent:?} is not listed on AIPlex; refusing invocation under \
                             trust policy"
                        ))
                    })?;
                    summary.trust.as_ref()
                }
            };
            gate.evaluate(resolved_trust).map_err(|why| {
                Error::Denied(format!(
                    "agent {agent} refused by trust policy before invocation: {why}"
                ))
            })?;
        } else if let Some(t) = known_trust {
            if t.is_quarantined() {
                return Err(Error::Denied(format!(
                    "agent {agent} is quarantined by AIPlex"
                )));
            }
        }
        let path = format!("/agents/{}/invoke", encode_segment(agent));
        let (status, headers, body) = self.request_json("POST", &path, Some(payload), false)?;
        self.check_status(
            &format!("invoke agent {agent}"),
            status,
            &headers,
            &body,
            false,
        )?;
        let request_id = body
            .get("request_id")
            .and_then(Value::as_str)
            .filter(|id| models::gateway::request_id_ok(id))
            .map(str::to_owned)
            .or_else(|| {
                header_ci(&headers, models::gateway::UPSTREAM_REQUEST_ID)
                    .filter(|id| models::gateway::request_id_ok(id))
                    .map(str::to_owned)
            });
        Ok(AgentInvokeResponse {
            agent: agent.to_owned(),
            request_id,
            output: body,
        })
    }

    // -- Outcome Feedback --------------------------------------------------

    /// `POST {origin}/api/v1/usage/records/{request_id}/feedback` (or
    /// `{ap_url}/usage/records/{request_id}/feedback` when using an
    /// access-point-scoped `token-proxy`): post a verified outcome score
    /// (`+1.0` or `-1.0`) against an AIPlex ledger `request_id`.
    pub fn post_feedback(
        &self,
        request_id: &str,
        feedback: &OutcomeFeedback,
    ) -> Result<FeedbackReceipt, Error> {
        if !models::gateway::request_id_ok(request_id) {
            return Err(Error::Usage(format!(
                "invalid AIPlex request_id {request_id:?}"
            )));
        }
        let payload = serde_json::to_value(feedback).map_err(|e| Error::State(e.to_string()))?;
        let enc = encode_segment(request_id);
        let is_token_proxy = matches!(
            &self.auth,
            ClientAuth::Gateway { backend, .. } if backend.auth == Some(BackendAuth::TokenProxy)
        );
        let (status, headers, body) = if is_token_proxy {
            let ap_path = format!("/usage/records/{enc}/feedback");
            let first = self.request_json("POST", &ap_path, Some(&payload), false)?;
            if (200..300).contains(&first.0) || !matches!(first.0, 403..=405) {
                first
            } else {
                let origin_path = format!("/api/v1/usage/records/{enc}/feedback");
                self.request_json("POST", &origin_path, Some(&payload), true)?
            }
        } else {
            let origin_path = format!("/api/v1/usage/records/{enc}/feedback");
            self.request_json("POST", &origin_path, Some(&payload), true)?
        };
        self.check_status(
            &format!("post feedback for {request_id}"),
            status,
            &headers,
            &body,
            false,
        )?;
        Ok(FeedbackReceipt {
            request_id: request_id.to_owned(),
            score: feedback.score,
            label: feedback.label.clone(),
            response: body,
        })
    }
}

struct SkillFeedbackAttribution {
    backend: Option<String>,
    access_point_url: Option<String>,
    request_id: String,
}

/// Collect all recorded AIPlex `request_id`s associated with `branch` (from
/// mounted `aiplex:<name>` skills whose version digest matches the branch's
/// `TurnManifest` / `Activity::Provisioned` record and user-scoped pull receipt,
/// and recorded model gateway calls to configured AIPlex backends) and post
/// verified branch outcome feedback (`+1.0` on `merged`/`judged_best`/`ready`,
/// `-1.0` on `failed`).
pub fn report_aiplex_skill_outcomes(
    yard: &Yard,
    branch: &str,
    outcome_label: &str,
    comment: Option<&str>,
    backend_override: Option<&str>,
) -> Result<Vec<FeedbackReceipt>, Error> {
    let feedback = OutcomeFeedback::for_branch_outcome(outcome_label, comment.map(str::to_owned))?;
    let handle = yard.branch(branch)?;
    let mut skill_attributions = Vec::new();
    let mut unmatched_model_calls = Vec::new();
    let cache_root = cache_dir(yard.root());

    if let Some(manifest) = handle.manifest()? {
        for skill in manifest.mounted_from(skillset::Source::Aiplex) {
            let short_name = skill.id.strip_prefix("aiplex:").unwrap_or(&skill.id);
            if let Some(request_id) = skill
                .aiplex_request_id
                .as_deref()
                .filter(|id| models::gateway::request_id_ok(id))
                .map(str::to_owned)
            {
                let matching_receipt = if skill.aiplex_backend.is_none()
                    && skill.aiplex_access_point_url.is_none()
                {
                    read_verified_pull_receipt_for_digest(&cache_root, short_name, &skill.digest)
                        .filter(|m| m.request_id.as_deref() == Some(request_id.as_str()))
                } else {
                    None
                };
                skill_attributions.push(SkillFeedbackAttribution {
                    backend: skill
                        .aiplex_backend
                        .clone()
                        .or_else(|| matching_receipt.as_ref().and_then(|m| m.backend.clone())),
                    access_point_url: skill.aiplex_access_point_url.clone().or_else(|| {
                        matching_receipt
                            .as_ref()
                            .and_then(|m| m.access_point_url.clone())
                    }),
                    request_id,
                });
            } else if let Some(meta) =
                read_verified_pull_receipt_for_digest(&cache_root, short_name, &skill.digest)
            {
                if let Some(request_id) = meta
                    .request_id
                    .filter(|id| models::gateway::request_id_ok(id))
                {
                    skill_attributions.push(SkillFeedbackAttribution {
                        backend: meta.backend,
                        access_point_url: meta.access_point_url,
                        request_id,
                    });
                }
            }
        }
    }
    for recorded in handle.events()? {
        match recorded.activity {
            Activity::Provisioned { skills, .. } => {
                for entry in skills
                    .entries
                    .iter()
                    .filter(|e| e.source == skillset::Source::Aiplex)
                {
                    let recorded_pull = skills.aiplex_pulls.get(&entry.name);
                    if let Some(request_id) = recorded_pull
                        .and_then(|p| p.request_id.as_deref())
                        .filter(|id| models::gateway::request_id_ok(id))
                        .map(str::to_owned)
                    {
                        let pull = recorded_pull;
                        let matching_receipt = if pull
                            .is_none_or(|p| p.backend.is_none() && p.access_point_url.is_none())
                        {
                            read_verified_pull_receipt_for_digest(
                                &cache_root,
                                &entry.name,
                                &entry.digest,
                            )
                            .filter(|m| m.request_id.as_deref() == Some(request_id.as_str()))
                        } else {
                            None
                        };
                        skill_attributions.push(SkillFeedbackAttribution {
                            backend: pull.and_then(|p| p.backend.clone()).or_else(|| {
                                matching_receipt.as_ref().and_then(|m| m.backend.clone())
                            }),
                            access_point_url: pull
                                .and_then(|p| p.access_point_url.clone())
                                .or_else(|| {
                                    matching_receipt
                                        .as_ref()
                                        .and_then(|m| m.access_point_url.clone())
                                }),
                            request_id,
                        });
                    } else if let Some(meta) = read_verified_pull_receipt_for_digest(
                        &cache_root,
                        &entry.name,
                        &entry.digest,
                    ) {
                        if let Some(request_id) = meta
                            .request_id
                            .filter(|id| models::gateway::request_id_ok(id))
                        {
                            skill_attributions.push(SkillFeedbackAttribution {
                                backend: meta.backend,
                                access_point_url: meta.access_point_url,
                                request_id,
                            });
                        }
                    }
                }
            }
            Activity::Model(model_act) => {
                if let models::ModelActivity::Call(call) = *model_act {
                    if let Some(req_id) = call
                        .aiplex_request_id
                        .filter(|id| models::gateway::request_id_ok(id))
                    {
                        unmatched_model_calls.push((call.backend, req_id));
                    }
                }
            }
            _ => {}
        }
    }
    if skill_attributions.is_empty() && unmatched_model_calls.is_empty() {
        return Ok(Vec::new());
    }

    if let Some(explicit_backend) = backend_override {
        let client = AiplexClient::from_yard(yard, Some(explicit_backend))?;
        let (_, client_ap) = client.origin_backend_and_ap();
        let same_ap_backends: BTreeSet<String> = match &client.auth {
            ClientAuth::Gateway { gateway, backend } => {
                let target_ap = normalize_ap_url(&backend.url);
                gateway
                    .backends
                    .iter()
                    .filter(|b| {
                        b.control_plane == Some(ControlPlane::Aiplex)
                            && normalize_ap_url(&b.url) == target_ap
                    })
                    .map(|b| b.name.clone())
                    .collect()
            }
            ClientAuth::Static { .. } => BTreeSet::from([client.backend_name().to_owned()]),
        };
        let mut request_ids = BTreeSet::new();
        for attr in skill_attributions {
            let matches = match (&attr.access_point_url, &attr.backend) {
                (Some(ap), _) => client_ap.as_deref() == Some(normalize_ap_url(ap).as_str()),
                (None, Some(b)) => same_ap_backends.contains(b),
                (None, None) => true,
            };
            if matches {
                request_ids.insert(attr.request_id);
            }
        }
        for (call_backend, req_id) in unmatched_model_calls {
            if call_backend
                .as_deref()
                .is_some_and(|name| same_ap_backends.contains(name))
            {
                request_ids.insert(req_id);
            }
        }
        let mut receipts = Vec::new();
        for req_id in request_ids {
            receipts.push(client.post_feedback(&req_id, &feedback)?);
        }
        return Ok(receipts);
    }

    let gateway = yard.models().ok_or_else(|| {
        Error::Config(
            "no [models.backends] entry with control_plane = \"aiplex\" is configured".into(),
        )
    })?;
    let aiplex_backends: Vec<&Backend> = gateway
        .backends
        .iter()
        .filter(|b| b.control_plane == Some(ControlPlane::Aiplex))
        .collect();
    if aiplex_backends.is_empty() {
        return Err(Error::Config(
            "no [models.backends] entry has control_plane = \"aiplex\"".into(),
        ));
    }

    let mut batches: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    let mut record_for_backend = |b: &Backend, req_id: String| {
        let ap_key = normalize_ap_url(&b.url);
        let entry = batches
            .entry(ap_key)
            .or_insert_with(|| (b.name.clone(), BTreeSet::new()));
        entry.1.insert(req_id);
    };

    for attr in skill_attributions {
        if attr.backend.is_none() && attr.access_point_url.is_none() {
            let fallback_client = AiplexClient::from_yard(yard, None)?;
            if let Some(b) = aiplex_backends
                .iter()
                .copied()
                .find(|b| b.name == fallback_client.backend_name)
            {
                record_for_backend(b, attr.request_id);
            }
            continue;
        }
        let mut matched: Option<&Backend> = None;
        if let Some(b_name) = &attr.backend {
            if let Some(b) = aiplex_backends.iter().copied().find(|b| b.name == *b_name) {
                if attr
                    .access_point_url
                    .as_deref()
                    .is_none_or(|ap| normalize_ap_url(&b.url) == normalize_ap_url(ap))
                {
                    matched = Some(b);
                }
            }
        }
        if matched.is_none() {
            if let Some(ap) = &attr.access_point_url {
                let norm_ap = normalize_ap_url(ap);
                matched = aiplex_backends
                    .iter()
                    .copied()
                    .find(|b| normalize_ap_url(&b.url) == norm_ap);
            }
        }
        if let Some(b) = matched {
            record_for_backend(b, attr.request_id);
        }
    }

    for (call_backend, req_id) in unmatched_model_calls {
        if let Some(b_name) = call_backend {
            if let Some(b) = aiplex_backends.iter().copied().find(|b| b.name == b_name) {
                record_for_backend(b, req_id);
            }
        }
    }

    let mut receipts = Vec::new();
    for (_ap_key, (backend_name, request_ids)) in batches {
        let client = AiplexClient::from_yard(yard, Some(&backend_name))?;
        for req_id in request_ids {
            receipts.push(client.post_feedback(&req_id, &feedback)?);
        }
    }
    Ok(receipts)
}

/// Convert a list of `AgentPlex` [`SharedAgentSummary`] records into informed
/// `fleet.rs` [`crate::fleet::BetaPrior`] entries keyed by canonical agent `id`
/// (falling back to `name` strictly on connected A2A agents where `id` is empty,
/// without overwriting any canonical `id`).
pub fn fleet_priors_from_agents(
    agents: &[SharedAgentSummary],
) -> BTreeMap<String, crate::fleet::BetaPrior> {
    let mut priors = BTreeMap::new();
    for agent in agents {
        if !agent.id.is_empty() {
            if let Some(trust) = &agent.trust {
                priors.insert(
                    agent.id.clone(),
                    crate::fleet::BetaPrior::from_aiplex_trust(trust),
                );
            }
        }
    }
    for agent in agents {
        if agent.id.is_empty() && !agent.name.is_empty() {
            if let Some(trust) = &agent.trust {
                priors
                    .entry(agent.name.clone())
                    .or_insert_with(|| crate::fleet::BetaPrior::from_aiplex_trust(trust));
            }
        }
    }
    priors
}

fn bundle_files_digest(files: &[BundleFile]) -> String {
    let pairs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|f| (f.path.as_str(), f.content.as_bytes()))
        .collect();
    canonical_skill_bundle_digest(&pairs)
}

fn parse_published_skill(
    fallback_id: &str,
    fallback_version: &str,
    fallback_digest: &str,
    headers: &[(String, String)],
    body: Value,
) -> Result<PublishedSkillResponse, Error> {
    let header_req = header_ci(headers, models::gateway::UPSTREAM_REQUEST_ID)
        .filter(|id| models::gateway::request_id_ok(id))
        .map(str::to_owned);
    if body.is_null() {
        return Ok(PublishedSkillResponse {
            id: fallback_id.to_owned(),
            name: fallback_id.to_owned(),
            version: fallback_version.to_owned(),
            digest: fallback_digest.to_owned(),
            visibility: None,
            owner: None,
            trust: None,
            request_id: header_req,
        });
    }
    let pub_ver_obj = body.get("published_version");
    let nested_version = pub_ver_obj
        .and_then(|v| v.get("version"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let nested_digest = pub_ver_obj
        .and_then(|v| v.get("digest"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut parsed: PublishedSkillResponse = serde_json::from_value(body)
        .map_err(|e| Error::State(format!("invalid AIPlex publish response: {e}")))?;
    if parsed.id.is_empty() {
        parsed.id = fallback_id.to_owned();
    }
    if parsed.name.is_empty() {
        parsed.name.clone_from(&parsed.id);
    }
    if parsed.version.is_empty() {
        parsed.version = nested_version.unwrap_or_else(|| fallback_version.to_owned());
    }
    if parsed.digest.is_empty() {
        let trust_digest = parsed
            .trust
            .as_ref()
            .map(|t| t.digest.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        parsed.digest = nested_digest
            .or(trust_digest)
            .unwrap_or_else(|| fallback_digest.to_owned());
    }
    parsed.request_id = parsed
        .request_id
        .filter(|id| models::gateway::request_id_ok(id))
        .or(header_req);
    Ok(parsed)
}

fn check_skill_id(id: &str) -> Result<(), Error> {
    skillset::check_name(id).map_err(Error::Usage)
}

fn check_resource_slug(what: &str, slug: &str) -> Result<(), Error> {
    let valid = (1..=128).contains(&slug.len())
        && !matches!(slug, "." | "..")
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'));
    if !valid {
        return Err(Error::Usage(format!(
            "invalid AIPlex {what} identifier {slug:?}"
        )));
    }
    Ok(())
}

fn encode_segment(text: &str) -> String {
    if matches!(text, "." | "..") {
        return utf8_percent_encode(text, NON_ALPHANUMERIC).to_string();
    }
    utf8_percent_encode(text, PATH_ENCODE).to_string()
}

fn header_ci<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
}

/// Strip wire-specific suffixes (`/v1`, `/v1beta`, `/v1beta1`, `/anthropic`,
/// `/openai`) from an AIPlex backend URL (`https://<host>/ap/<id>/v1`) so
/// access-point-scoped SkillsPlex and AgentPlex routes always target
/// `https://<host>/ap/<id>`.
pub(crate) fn normalize_ap_url(raw: &str) -> String {
    let trimmed = raw.trim_end_matches('/');
    if let Some((before, after)) = trimmed.rsplit_once("/ap/") {
        let ap_id = after.split('/').next().unwrap_or("");
        let rest = after.strip_prefix(ap_id).unwrap_or("");
        if !ap_id.is_empty()
            && (rest.is_empty()
                || matches!(
                    rest,
                    "/v1" | "/v1beta" | "/v1beta1" | "/anthropic" | "/openai"
                ))
        {
            return format!("{before}/ap/{ap_id}");
        }
    }
    trimmed.to_owned()
}

/// Strip a trailing `/ap/<id>` (and optional wire suffix) from an access-point
/// URL so root-level AIPlex routes (`/api/v1/usage/records/{request_id}/feedback`)
/// resolve to `{origin}` (or `{prefix_before_ap}`).
pub(crate) fn base_before_ap(ap_url: &str) -> String {
    let normalized = normalize_ap_url(ap_url);
    if let Some((before, slug)) = normalized.rsplit_once("/ap/") {
        if !slug.is_empty() && !slug.contains('/') {
            return before.to_owned();
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_sha256_matches_exact_wire_spec_regardless_of_input_order() {
        let f1 = (
            "SKILL.md",
            "---\nname: demo\ndescription: Demo.\n---\nBody\n",
        );
        let f2 = ("references/guide.md", "# Guide\nDetails\n");
        let d1 = canonical_skill_bundle_digest(&[f2, f1]);
        let d2 = canonical_skill_bundle_digest(&[f1, f2]);
        assert_eq!(d1, d2);
        assert!(valid_sha256_digest(&d1), "{d1}");

        // Independent manual calculation against exact wire contract.
        let mut expected = Sha256::new();
        expected.update(b"aiplex-skill-bundle-v1\0");
        for (p, c) in [f1, f2] {
            expected.update((p.len() as u64).to_be_bytes());
            expected.update(p.as_bytes());
            expected.update((c.len() as u64).to_be_bytes());
            expected.update(c.as_bytes());
        }
        assert_eq!(d1, format!("sha256:{}", hex::encode(expected.finalize())));
    }

    #[test]
    fn trust_policy_evaluates_fail_closed_and_ranking_boost_is_bounded() {
        let strict = SkillsTrustPolicy {
            min_trust_tier: Some(TrustTier::Trusted),
            min_verified_uses: Some(5),
            min_distinct_principals: Some(2),
            require_attested: true,
        };
        assert!(strict.evaluate(None).is_err());

        let mut summary = TrustSummary {
            tier: TrustTier::Trusted,
            digest: String::new(),
            attested: true,
            quarantined: false,
            total_managed_uses: 10,
            deduplicated_uses: 6,
            distinct_principals: 3,
            distinct_non_owner_principals: Some(2),
            success_rate: Some(0.9),
            trust_score: Some(0.85),
        };
        strict.evaluate(Some(&summary)).unwrap();
        let boost = summary.ranking_boost();
        assert!((1.16..=1.3).contains(&boost), "{boost}");

        // Owner self-use in distinct_principals must not satisfy min_distinct_principals
        // when distinct_non_owner_principals is present and below threshold (matching Python SDK).
        let owner_inflated = TrustSummary {
            distinct_principals: 2,
            distinct_non_owner_principals: Some(1),
            ..summary.clone()
        };
        assert!(strict.evaluate(Some(&owner_inflated)).is_err());

        // Quarantined always fails even under empty policy and gets 1.0 boost.
        summary.quarantined = true;
        assert!(SkillsTrustPolicy::default()
            .evaluate(Some(&summary))
            .is_err());
        assert_eq!(summary.ranking_boost(), 1.0);

        // Verified caps at <= 1.3 even if score > 1.0.
        let verified = TrustSummary {
            tier: TrustTier::Verified,
            trust_score: Some(9.9),
            ..TrustSummary::default()
        };
        assert_eq!(verified.ranking_boost(), 1.3);
        assert_eq!(TrustSummary::default().ranking_boost(), 1.0);
    }

    #[test]
    fn share_grant_parser_and_base_before_ap_handle_valid_and_invalid_inputs() {
        let g = ShareGrant::parse("principal:alice:read,use,fork,read").unwrap();
        assert_eq!(g.subject_kind, "principal");
        assert_eq!(g.subject, "alice");
        assert_eq!(g.verbs, ["read", "use", "fork"]);
        assert!(ShareGrant::parse("unknown:alice:read").is_err());
        assert!(ShareGrant::parse("group:eng:delete").is_err());
        assert!(ShareGrant::parse("missing-colons").is_err());

        let eq_g = ShareGrant::parse("group:eng-team=read,use,invoke").unwrap();
        assert_eq!(eq_g.subject_kind, "group");
        assert_eq!(eq_g.subject, "eng-team");
        assert_eq!(eq_g.verbs, ["read", "use", "invoke"]);

        let colon_sub = ShareGrant::parse("principal:branchyard:acme:read,use").unwrap();
        assert_eq!(colon_sub.subject, "branchyard:acme");
        assert_eq!(colon_sub.verbs, ["read", "use"]);

        assert_eq!(
            normalize_ap_url("https://aiplex.example.com/ap/coding/v1/"),
            "https://aiplex.example.com/ap/coding"
        );
        assert_eq!(
            normalize_ap_url("https://aiplex.example.com/ap/coding/v1beta"),
            "https://aiplex.example.com/ap/coding"
        );
        assert_eq!(
            base_before_ap("https://aiplex.example.com/ap/coding/v1"),
            "https://aiplex.example.com"
        );
        assert_eq!(
            base_before_ap("https://aiplex.example.com/ap/coding/"),
            "https://aiplex.example.com"
        );
        assert_eq!(
            base_before_ap("https://aiplex.example.com/sub/ap/coding"),
            "https://aiplex.example.com/sub"
        );
    }
}
