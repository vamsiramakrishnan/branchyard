//! Native Kubernetes SIGs Agent Sandbox execution on managed GKE runtimes.
//!
//! Operator kubeconfig authentication stays in the host's `kubectl`; the guest
//! receives no Kubernetes credentials. Private durable receipts and protected
//! DownwardAPI identity checks bind every execution to the recorded allocation.
//!
//! [`AgentSandboxProvider::with_admission`] adds online reservations for
//! cold gVisor Pods under [`Network::Deny`]. Pair it with a positive
//! [`AgentSandboxProvider::with_storage_mib`] for new allocations. The
//! host must reserve that same amount. Kubernetes accounts local ephemeral
//! storage through the kubelet and can evict a Pod after a limit overrun.
//! The digest-pinned runtime image must provide `date` and `sleep` for the
//! deadline. Only the idle process starts before the allocator confirms the
//! verified Pod UID. After a restart use the original target, state directory
//! and admission service to destroy the allocation and retry settlement.
//!
//! Stop and destroy delete the whole allocation. Capability declarations are
//! not evidence of a live runtime qualification; see `docs/agent-sandbox.md`.

mod config;
mod control;
mod manifest;
mod owned;
mod provider;
mod transport;
mod verify;

pub use config::{
    Config, CredentialSidecar, Egress, GatewayService, Network, Runtime, StoreVolume,
    GOOGLE_API_BLOCKS, MAX_WARM_POOL, STORAGE_HOST,
};
pub use provider::AgentSandboxProvider;

#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // tests: a panic is the failure report
#[cfg(test)]
mod tests;
