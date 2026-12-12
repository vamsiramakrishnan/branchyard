//! Operator-supplied allocation control for ephemeral containers.

use branchyard_sandbox::{ProviderError, SandboxSpec};
use serde::{Deserialize, Serialize};

/// Non-secret proof of an online admission, stored in the ownership receipt.
/// No signed bearer, operator credentials or network addresses are persisted.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    /// Issuer-scoped allocation ID.
    pub id: String,
    /// Fencing token for this generation.
    pub generation: u64,
    /// Absolute deadline in milliseconds since the Unix epoch.
    pub expires_ms: u64,
    /// Digest identifying the granting service.
    pub issuer: String,
}

impl Grant {
    pub(crate) fn current(&self) -> Result<(), ProviderError> {
        if self.expires_ms <= branchyard_support::time::now_ms() {
            return Err(ProviderError::Runtime("container admission expired".into()));
        }
        Ok(())
    }
}

/// Host-side control for a single-use, network-denied gVisor allocation.
/// Called with the per-name file lock held. Implementations must bound I/O
/// and deduplicate transitions using the persisted attempt and grant.
pub trait Admission: Send + Sync {
    /// Reserve capacity before Docker creates any resources.
    fn reserve(&self, attempt: &str, spec: &SandboxSpec) -> Result<Grant, ProviderError>;
    /// Bind the verified, immutable Docker ID before starting the container.
    fn activate(&self, grant: &Grant, id: &str) -> Result<(), ProviderError>;
    /// Confirm the lease remains current before admitting another command.
    fn check(&self, grant: &Grant, id: &str) -> Result<(), ProviderError>;
    /// Close the allocation only after confirming destruction and volume cleanup.
    /// No ID means the attempt stopped before activation.
    fn settle(&self, grant: &Grant, id: Option<&str>) -> Result<(), ProviderError>;
}
