//! Operator-supplied allocation control for ephemeral sandboxes.

use crate::{ProviderError, SandboxSpec};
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
    /// Shell command for PID 1 in an approved image with date and sleep.
    /// Leave a second of margin because the guest clock reads whole seconds.
    /// Starting late must shorten the run even if the scheduler has crashed.
    pub fn init_script(&self) -> String {
        format!(
            "now=$(date +%s) || exit 1; left=$(({} - now)); [ \"$left\" -gt 0 ] && exec sleep \"$left\"",
            (self.expires_ms / 1000).saturating_sub(1)
        )
    }

    /// Reject a grant when the local wall clock reaches its deadline.
    pub fn current(&self) -> Result<(), ProviderError> {
        if self.expires_ms <= branchyard_support::time::now_ms() {
            return Err(ProviderError::Runtime("sandbox admission expired".into()));
        }
        Ok(())
    }
}

/// Host-side control for a single-use, network-denied gVisor allocation.
/// Called with the per-name file lock held. Implementations must bound I/O
/// and deduplicate transitions using the persisted attempt and grant.
pub trait Admission: Send + Sync {
    /// Reserve capacity before the provider creates any resources.
    fn reserve(&self, attempt: &str, spec: &SandboxSpec) -> Result<Grant, ProviderError>;
    /// Bind the verified, immutable runtime ID before admitting work.
    fn activate(&self, grant: &Grant, id: &str) -> Result<(), ProviderError>;
    /// Confirm the lease remains current before admitting another command.
    fn check(&self, grant: &Grant, id: &str) -> Result<(), ProviderError>;
    /// Close the allocation only after confirming destruction and cleanup.
    /// No ID means the attempt stopped before activation.
    fn settle(&self, grant: &Grant, id: Option<&str>) -> Result<(), ProviderError>;
}
