//! Owned containers reached through the shared copied/exec placement.

use std::sync::Arc;

use branchyard_sandbox::SandboxProvider;
use serde_json::json;

use super::{native, HarnessLocation, ProviderKind};
use crate::placement::{sandbox_name, Placement, SandboxPlan, HOME, WORKSPACE};
use crate::snapshots::Lifecycle;
use crate::state::{Fence, Record};
use crate::{ContainerOptions, ContainerRuntime, Error, Yard};

impl ProviderKind for ContainerOptions {
    fn harness_location(&self) -> HarnessLocation<'_> {
        HarnessLocation::Image
    }
    fn validate_options(&self) -> Result<(), Error> {
        self.validate()
    }
    fn name(&self) -> &'static str {
        "container"
    }
    fn compute(&self) -> super::ProviderCompute {
        super::ProviderCompute {
            network: Some(match self.network {
                crate::ContainerNetwork::Deny => "deny",
                crate::ContainerNetwork::Unrestricted => "unrestricted",
            }),
            ..super::ProviderCompute::plain(
                super::RunsOn::Worker,
                match self.runtime {
                    ContainerRuntime::Gvisor => super::Isolation::Gvisor,
                    ContainerRuntime::Runc => super::Isolation::Runc,
                },
            )
        }
    }
    fn image(&self) -> Option<String> {
        Some(self.image.clone()).filter(|image| !image.trim().is_empty())
    }
    fn key(&self) -> String {
        native::key(self.name(), json!(self))
    }
    fn banner(&self, _isolated: bool, _server: bool) -> (&'static str, String) {
        let runtime = match self.runtime {
            ContainerRuntime::Gvisor => "gVisor",
            ContainerRuntime::Runc => "Linux namespace",
        };
        ("sandbox",format!("harnesses run in owned {runtime} containers; workspace and home are copied in and back; each allocation is destroyed after capture"))
    }
    fn lifecycle(&self) -> Option<Lifecycle> {
        native::lifecycle()
    }
    fn copies_worktree(&self) -> bool {
        true
    }
    fn check(&self, _yard: &Yard) -> Result<(), Error> {
        self.validate()
    }
    fn guest_paths(&self, _record: &Record) -> (String, String) {
        (WORKSPACE.into(), HOME.into())
    }
    fn tools_root(&self) -> Option<&'static str> {
        Some(crate::tooltree::GUEST_ROOT)
    }
    fn prepare(
        &self,
        yard: &Yard,
        record: &Record,
        fence: &Fence,
        plan: &SandboxPlan,
    ) -> Result<Placement, String> {
        let spec = self.spec(&sandbox_name(&record.info.name)?);
        Placement::exec_copied(
            yard,
            record,
            fence,
            plan,
            branchyard_sandbox::traced(self.name(), self.provider(yard, Some((record, fence)))?),
            spec,
            &self.pass_env,
        )
    }
    fn recover(&self, yard: &Yard, record: &Record, sandbox: &str) -> Option<String> {
        Some(native::recover(self, yard, record, sandbox))
    }
    fn open_untraced(&self, yard: &Yard) -> Result<Arc<dyn SandboxProvider>, String> {
        self.provider(yard, None)
    }
    fn destroy(&self, yard: &Yard, sandbox: &str) -> Result<String, String> {
        native::destroy(self, yard, sandbox)
    }
}

impl ContainerOptions {
    fn provider(
        &self,
        yard: &Yard,
        turn: Option<(&Record, &Fence)>,
    ) -> Result<Arc<dyn SandboxProvider>, String> {
        let config = branchyard_container::Config {
            runtime: self.runtime,
            network: self.network,
        };
        let mut provider = branchyard_container::ContainerProvider::new(
            config,
            native::state_dir(yard, &self.key()),
        )
        .map_err(|error| error.to_string())?;
        if let Some(host) = crate::sandboxplex::Host::open(yard, "container", turn)? {
            if let Some(mib) = host.storage_mib {
                provider = provider.with_storage_mib(mib);
            }
            provider = if turn.is_none() {
                provider.with_recovery_admission(Arc::new(host))
            } else {
                provider.with_admission(Arc::new(host))
            };
        }
        Ok(Arc::new(provider))
    }
}
