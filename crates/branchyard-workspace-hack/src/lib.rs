//! Workspace-hack crate generated to unify shared dependency features across
//! workspace members, eliminating duplicate dependency compilations across CI jobs.

/// Returns `true` when the workspace-hack crate is linked into the build.
#[must_use]
pub const fn linked() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::linked;

    #[test]
    fn workspace_hack_links() {
        assert!(linked());
    }
}
