//! Bind a delegated reservation to the scheduler's currently running parent.
//!
//! Only a successful activation publishes a grant. A branch name, saved
//! receipt, event or caller-supplied ID alone can never authorize a child.
//! The issuer checks the live parent, capacity and expiry atomically when
//! reserving and activating. Local checks also protect graph/wake recovery
//! before claiming work or allocating a sandbox.

use std::sync::Arc;

use branchyard_sandbox::{Grant, ProviderError};

use crate::projection::{lock, Hub};
use crate::state::{Fence, Record};
use crate::{sandboxplex, Error, TaskOptions, Yard};

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(crate) struct Active {
    fence: Fence,
    grant: Grant,
}

impl Active {
    fn matches(&self, fence: &Fence, grant: &Grant) -> bool {
        self.fence == *fence
            && self.grant.id == grant.id
            && self.grant.generation == grant.generation
            && self.grant.issuer == grant.issuer
            && self.grant.expires_ms == grant.expires_ms
    }
}

fn missing_parent() -> Error {
    Error::Denied("SandboxPlex delegation requires a live parent turn in this scheduler".into())
}

fn active(yard: &Yard, parent: &Record) -> Result<Active, Error> {
    let name = &parent.info.name;
    let active = lock(&yard.hub.sandbox_parents)
        .get(name)
        .cloned()
        .ok_or_else(missing_parent)?;
    let fence = &active.fence;
    let store = yard.store();
    let backend = store.backend();
    let now = backend.clock_ms()?;
    if !parent.grant.as_ref().is_some_and(|g| g.has_helpers())
        || active.grant.current().is_err()
        || backend.cancel_requested(fence)?.is_some()
        || !backend.leases()?.iter().any(|lease| {
            lease.branch == *name
                && lease.incarnation == fence.incarnation
                && lease.generation == fence.generation
                && lease.turn == fence.turn
                && lease.owner.is_some()
                && lease.expires_ms > now
                && lease.deadline_ms.is_none_or(|deadline| deadline > now)
        })
    {
        return Err(missing_parent());
    }
    Ok(active)
}

fn parent_for(yard: &Yard, record: &Record) -> Result<Option<Active>, Error> {
    let Some(name) = &record.info.parent else {
        return match record.info.depth {
            0 => Ok(None),
            _ => Err(missing_parent()),
        };
    };
    let parent = yard.store().read(name)?;
    if parent.info.depth.checked_add(1) != Some(record.info.depth)
        || !parent.info.children.contains(&record.info.name)
        || parent.provider != record.provider
        || record.grant.is_none()
    {
        return Err(missing_parent());
    }
    active(yard, &parent).map(Some)
}

impl Yard {
    /// Check every route into a turn, including later sends and recovery.
    pub(crate) fn admit_turn(&self, record: &Record, options: &TaskOptions) -> Result<(), Error> {
        self.admit_provider(record.provider.as_ref(), options)?;
        if sandboxplex::enabled() {
            parent_for(self, record)?;
        } else if record.managed_sandbox {
            return Err(Error::Denied(
                "this branch requires SandboxPlex operator settings".into(),
            ));
        }
        Ok(())
    }
}

/// Check before publishing a child in the graph, as well as at execution.
pub(crate) fn check_spawn(yard: &Yard, caller: &Record) -> Result<(), Error> {
    if sandboxplex::enabled() {
        active(yard, caller)?;
    }
    Ok(())
}

/// A fork and a reincarnation both have a parent but neither is delegated.
pub(crate) fn check_fork(parent: &Record) -> Result<(), Error> {
    if parent.managed_sandbox || sandboxplex::enabled() {
        return Err(Error::Denied(
            "SandboxPlex requires a delegated child instead of a fork or reincarnation".into(),
        ));
    }
    Ok(())
}

/// Owned by the admission client of a single native turn. Recovery clients
/// have no binding and can never republish a stale parent.
pub(crate) struct Binding {
    hub: Arc<Hub>,
    fence: Fence,
    parent: Option<Active>,
    delegates: bool,
}

impl Binding {
    pub(crate) fn for_turn(yard: &Yard, record: &Record, fence: &Fence) -> Result<Self, String> {
        if fence.branch != record.info.name {
            return Err("SandboxPlex turn does not own this branch".into());
        }
        Ok(Self {
            hub: yard.hub.clone(),
            fence: fence.clone(),
            parent: parent_for(yard, record).map_err(|error| error.to_string())?,
            delegates: record.grant.as_ref().is_some_and(|g| g.has_helpers()),
        })
    }

    pub(crate) fn parent(&self) -> Option<&Grant> {
        self.parent.as_ref().map(|active| &active.grant)
    }

    pub(crate) fn activated(&self, grant: &Grant) -> Result<(), ProviderError> {
        grant.current()?;
        let mut parents = lock(&self.hub.sandbox_parents);
        if let Some(parent) = &self.parent {
            let current = parents.get(&parent.fence.branch);
            if !current.is_some_and(|p| p.matches(&parent.fence, &parent.grant))
                || grant.id == parent.grant.id
                || grant.issuer != parent.grant.issuer
                || grant.expires_ms > parent.grant.expires_ms
            {
                return Err(ProviderError::Runtime(missing_parent().to_string()));
            }
        }
        if self.delegates {
            if parents
                .get(&self.fence.branch)
                .is_some_and(|p| !p.matches(&self.fence, grant))
            {
                return Err(ProviderError::Runtime(
                    "SandboxPlex branch already has a different active reservation".into(),
                ));
            }
            parents.insert(
                self.fence.branch.clone(),
                Active {
                    fence: self.fence.clone(),
                    grant: grant.clone(),
                },
            );
        }
        Ok(())
    }

    pub(crate) fn retire(&self) {
        let mut parents = lock(&self.hub.sandbox_parents);
        if parents
            .get(&self.fence.branch)
            .is_some_and(|active| active.fence == self.fence)
        {
            parents.remove(&self.fence.branch);
        }
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        self.retire();
    }
}
