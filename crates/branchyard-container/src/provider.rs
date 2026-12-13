use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use branchyard_sandbox::exec::{self, ExecGroup, ExecTransport};
use branchyard_sandbox::{
    Capabilities, ExecSpec, Process, ProviderError, SandboxInfo, SandboxProvider, SandboxSpec,
    SandboxState,
};
use serde_json::{json, Value};

use crate::docker::{Docker, TIMEOUT};
use crate::receipt::{Locked, Receipt};
use crate::verify::storage::Storage;
use crate::verify::{digest_image, hex_id, object, refused, verify, verify_identity};
use crate::Config;

/// Check image pinning and reject guarantees this copied-files provider cannot honor.
/// Unspecified limits use one CPU and 1024 MiB; both explicit limits must be positive.
pub fn validate_spec(spec: &SandboxSpec) -> Result<(), ProviderError> {
    spec.validate()?;
    ExecGroup::new(&spec.name)?;
    if !spec.image.as_deref().is_some_and(digest_image) {
        return Err(ProviderError::Invalid(
            "container image must be pinned with @sha256 and a lowercase SHA-256 digest".into(),
        ));
    }
    if !spec.mounts.is_empty() || spec.persist {
        return Err(ProviderError::Invalid(
            "container sandboxes copy files and do not support host mounts or retained allocations"
                .into(),
        ));
    }
    if spec.resources.cpus == Some(0) || spec.resources.memory_mib == Some(0) {
        return Err(ProviderError::Invalid(
            "container CPU and memory limits must be positive".into(),
        ));
    }
    Ok(())
}

/// Owned, per-turn containers on the worker's local Docker daemon.
/// Receipts bind names to daemon identity, immutable container IDs and private volumes.
pub struct ContainerProvider {
    config: Config,
    state_dir: PathBuf,
    docker: Docker,
    admission: Option<Arc<dyn crate::Admission>>,
    storage_mib: Option<u32>,
    recovering: bool,
}

impl ContainerProvider {
    /// Open private ownership state without contacting Docker or creating a container.
    pub fn new(config: Config, state_dir: impl Into<PathBuf>) -> Result<Self, ProviderError> {
        let state_dir = state_dir.into();
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&state_dir)?;
        Ok(Self {
            config,
            state_dir,
            admission: None,
            storage_mib: None,
            recovering: false,
            docker: Docker {
                binary: "docker".into(),
            },
        })
    }

    /// Choose an operator-controlled Docker executable, including a fake in tests.
    /// This setting is deliberately absent from serialized task configuration.
    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.docker.binary = binary.into();
        self
    }

    /// Require online admission for new allocations. Managed receipts cannot
    /// resume standalone if a worker loses its configuration during recovery.
    pub fn with_admission(mut self, admission: Arc<dyn crate::Admission>) -> Self {
        self.admission = Some(admission);
        self
    }

    /// Reopen existing managed containers for copy-back and teardown only.
    /// Use each locked receipt's storage budget when no budget was supplied.
    /// The admission service must still confirm the live grant before exec.
    pub fn with_recovery_admission(mut self, admission: Arc<dyn crate::Admission>) -> Self {
        self.recovering = true;
        self.with_admission(admission)
    }

    /// Limit total writable scratch and shared memory for a managed allocation.
    /// The three copied trees start empty on tmpfs and count against memory.
    /// The pinned image must support GNU-compatible filesystem statistics.
    pub fn with_storage_mib(mut self, storage_mib: u32) -> Self {
        self.storage_mib = Some(storage_mib);
        self
    }

    fn admission(&self) -> Result<&dyn crate::Admission, ProviderError> {
        self.admission
            .as_deref()
            .ok_or_else(|| refused("managed allocation requires its original admission service"))
    }

    fn daemon(&self) -> Result<String, ProviderError> {
        let info: Value = self.docker.json(&["info", "--format", "{{json .}}"])?;
        if info["OSType"] != "linux"
            || info["MemoryLimit"] != true
            || info["CpuCfsQuota"] != true
            || !info["Runtimes"]
                .get(self.config.runtime.docker_name())
                .is_some_and(Value::is_object)
        {
            return Err(refused(
                "daemon lacks the selected runtime or enforced resource limits",
            ));
        }
        info["ID"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| refused("daemon has no identity"))
    }

    fn receipt(
        &self,
        locked: &Locked,
        name: &str,
        daemon: &str,
    ) -> Result<Option<Receipt>, ProviderError> {
        let receipt = locked.read()?;
        if let Some(receipt) = &receipt {
            if receipt.version != 1
                || receipt.name != name
                || receipt.daemon != daemon
                || receipt.config != self.config
            {
                return Err(refused(
                    "saved allocation belongs to another name, daemon or configuration",
                ));
            }
        }
        Ok(receipt)
    }

    fn lookup(&self, receipt: &Receipt) -> Result<Option<Value>, ProviderError> {
        // Exact generated name finds a creation that finished before its ID was persisted.
        let filter = format!("name=^/{}$", receipt.container_name());
        let ids = self.docker.run(&[
            "container",
            "ls",
            "--all",
            "--quiet",
            "--no-trunc",
            "--filter",
            &filter,
        ])?;
        let ids: Vec<_> = ids.split_whitespace().collect();
        match ids.as_slice() {
            [] => Ok(None),
            [id] if hex_id(id) => {
                let found = object(self.docker.json(&["container", "inspect", id])?)?;
                verify_identity(&found, receipt)?;
                Ok(Some(found))
            }
            _ => Err(refused("container lookup returned an ambiguous identity")),
        }
    }

    fn intent(&self, spec: &SandboxSpec, daemon: String) -> Result<Receipt, ProviderError> {
        let image = spec
            .image
            .as_deref()
            .ok_or_else(|| refused("missing image"))?;
        let actual = object(self.docker.json(&["image", "inspect", image])?)?;
        // Docker can allocate anonymous image volumes at create time,
        // before inspection. A bounded worker must never allocate those.
        let volumes = &actual["Config"]["Volumes"];
        if self.storage_mib.is_some() && !volumes.is_null() && volumes != &json!({}) {
            return Err(refused("storage-limited images cannot declare volumes"));
        }
        let image_id = actual["Id"]
            .as_str()
            .filter(|id| id.strip_prefix("sha256:").is_some_and(hex_id))
            .ok_or_else(|| refused("image has no immutable identity"))?;
        let digest = image
            .rsplit_once('@')
            .map(|(_, digest)| digest)
            .ok_or_else(|| refused("unpinned image"))?;
        if !actual["RepoDigests"].as_array().is_some_and(|digests| {
            digests.iter().any(|value| {
                value.as_str().is_some_and(|value| {
                    value
                        .rsplit_once('@')
                        .is_some_and(|(_, found)| found == digest)
                })
            })
        }) {
            return Err(refused("image does not have the requested registry digest"));
        }
        let cpus = spec.resources.cpus.unwrap_or(1);
        let memory = spec.resources.memory_mib.unwrap_or(1024);
        let mut settings = json!({"image":image,"image_id":image_id,"cpus":cpus,"memory":memory,"config":self.config});
        if let Some(mib) = self.storage_mib {
            settings["storage_mib"] = json!(mib);
        }
        let bytes = serde_json::to_vec(&settings).map_err(io::Error::other)?;
        Ok(Receipt {
            version: 1,
            name: spec.name.clone(),
            owner: branchyard_support::new_ulid().map_err(io::Error::from)?,
            daemon,
            digest: blake3::hash(&bytes).to_hex().to_string(),
            image: image.into(),
            image_id: image_id.into(),
            cpus,
            memory,
            storage_mib: self.storage_mib,
            config: self.config.clone(),
            id: None,
            volumes: Vec::new(),
            grant: None,
        })
    }

    fn create(&self, receipt: &Receipt) -> Result<(), ProviderError> {
        let memory = (u64::from(receipt.memory) * 1024 * 1024).to_string();
        let name = receipt.container_name();
        let owner = format!("io.branchyard.owner={}", receipt.owner);
        let digest = format!("io.branchyard.spec={}", receipt.digest);
        let cpus = receipt.cpus.to_string();
        let init = receipt.init_script();
        let mut args = vec![
            "container",
            "create",
            "--name",
            &name,
            "--label",
            &owner,
            "--label",
            &digest,
            "--runtime",
            self.config.runtime.docker_name(),
            "--network",
            self.config.network.docker_name(),
            "--user",
            "1000:1000",
            "--read-only",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges:true",
            "--ipc",
            "private",
            "--cgroupns",
            "private",
            "--pids-limit",
            "256",
            "--cpus",
            &cpus,
            "--memory",
            &memory,
            "--memory-swap",
            &memory,
        ];
        let flags;
        if let Some(mib) = receipt.storage_mib {
            flags = Storage::new(mib)?.flags();
            args.extend(flags.iter().map(String::as_str));
        } else {
            args.extend([
                "--mount",
                "type=volume,destination=/workspace",
                "--mount",
                "type=volume,destination=/branchyard/home",
                // The tool tree is copied in here after the home (docs/tools-model.md).
                "--mount",
                "type=volume,destination=/tools",
                "--tmpfs",
                "/tmp:rw,nosuid,nodev,noexec,size=67108864,mode=1777",
            ]);
        }
        args.extend([
            "--env",
            "HOME=/branchyard/home",
            "--workdir",
            "/workspace",
            "--pull",
            "never",
            "--entrypoint",
            "sh",
            receipt.image.as_str(),
            "-c",
            init.as_str(),
        ]);
        self.docker.run(&args)?;
        Ok(())
    }

    fn ready(&self, receipt: &Receipt) -> Result<(), ProviderError> {
        let id = receipt
            .id
            .as_deref()
            .ok_or_else(|| refused("allocation has no receipt"))?;
        if let Some(mib) = receipt.storage_mib {
            Storage::new(mib)?.probe(&self.docker, id)?;
        }
        self.docker.run(&["container", "exec", "--user", "1000:1000", "--env", "HOME=/branchyard/home", id,
            "sh", "-c", "test -w /workspace && test -w /branchyard/home && test -w /tools && test \"$(id -u)\" = 1000 && command -v tar >/dev/null && command -v setsid >/dev/null"])?;
        Ok(())
    }

    fn volumes_gone(&self, receipt: &Receipt) -> Result<(), ProviderError> {
        for volume in &receipt.volumes {
            let filter = format!("name=^{volume}$");
            if !self
                .docker
                .run(&["volume", "ls", "--quiet", "--filter", &filter])?
                .trim()
                .is_empty()
            {
                return Err(refused(
                    "owned volume cleanup is incomplete; receipt retained",
                ));
            }
        }
        Ok(())
    }
}

fn info(name: &str, value: &Value) -> SandboxInfo {
    SandboxInfo {
        name: name.into(),
        state: if value["State"]["Running"] == true {
            SandboxState::Running
        } else {
            SandboxState::Stopped
        },
    }
}

impl SandboxProvider for ContainerProvider {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            exec: true,
            ..Capabilities::default()
        }
    }

    fn ensure(&self, spec: &SandboxSpec) -> Result<SandboxInfo, ProviderError> {
        if self.recovering {
            return Err(refused("recovery cannot allocate a new container"));
        }
        validate_spec(spec)?;
        if let Some(mib) = self.storage_mib {
            self.admission()?;
            Storage::new(mib)?;
        }
        if self.admission.is_some() && self.config != Config::default() {
            return Err(refused(
                "managed containers require gVisor with networking disabled",
            ));
        }
        let locked = Locked::open(&self.state_dir, &spec.name)?;
        let daemon = self.daemon()?;
        let mut receipt = match self.receipt(&locked, &spec.name, &daemon)? {
            Some(receipt) => {
                // Never replay an uncertain dispatch or restart an expired
                // allocation. Recovery uses inspect and destroy exclusively.
                if self.admission.is_some() || receipt.grant.is_some() {
                    return Err(refused(
                        "existing managed allocation must be recovered before reuse",
                    ));
                }
                if receipt.image != spec.image.as_deref().unwrap_or_default()
                    || receipt.cpus != spec.resources.cpus.unwrap_or(1)
                    || receipt.memory != spec.resources.memory_mib.unwrap_or(1024)
                {
                    return Err(refused("existing allocation has a different spec"));
                }
                receipt
            }
            None => {
                let mut receipt = self.intent(spec, daemon)?;
                locked.write(&receipt)?;
                if let Some(policy) = &self.admission {
                    let grant = policy.reserve(&receipt.owner, spec)?;
                    receipt.grant = Some(grant);
                    locked.write(&receipt)?;
                }
                receipt
            }
        };
        if let Some(grant) = &receipt.grant {
            grant.current()?;
        }
        let found = match self.lookup(&receipt)? {
            Some(found) => found,
            None if receipt.id.is_some() => {
                return Err(refused(
                    "saved container disappeared; destroy its receipt before recreating",
                ))
            }
            None => {
                self.create(&receipt)?;
                self.lookup(&receipt)?
                    .ok_or_else(|| refused("created container was not found"))?
            }
        };
        receipt.volumes = verify(&found, &receipt)?;
        receipt.id = Some(verify_identity(&found, &receipt)?);
        locked.write(&receipt)?;
        let id = receipt
            .id
            .as_deref()
            .ok_or_else(|| refused("missing receipt ID"))?;
        if let Some(grant) = &receipt.grant {
            grant.current()?;
            self.admission()?.activate(grant, id)?;
            grant.current()?;
        }
        if found["State"]["Running"] != true {
            self.docker.run(&["container", "start", id])?;
        }
        let running = self
            .lookup(&receipt)?
            .ok_or_else(|| refused("container disappeared after start"))?;
        verify(&running, &receipt)?;
        if running["State"]["Running"] != true {
            return Err(refused("container did not remain running"));
        }
        if let Some(grant) = &receipt.grant {
            grant.current()?;
        }
        self.ready(&receipt)?;
        if let Some(grant) = &receipt.grant {
            grant.current()?;
        }
        Ok(info(&spec.name, &running))
    }

    fn inspect(&self, name: &str) -> Result<Option<SandboxInfo>, ProviderError> {
        let locked = Locked::open(&self.state_dir, name)?;
        let Some(receipt) = self.receipt(&locked, name, &self.daemon()?)? else {
            return Ok(None);
        };
        self.lookup(&receipt)?
            .map(|value| {
                verify(&value, &receipt)?;
                Ok(info(name, &value))
            })
            .transpose()
    }

    fn admission_reference(&self, name: &str) -> Result<Option<String>, ProviderError> {
        if self.admission.is_none() {
            return Ok(None);
        }
        let grant = Locked::open(&self.state_dir, name)?
            .read()?
            .and_then(|receipt| receipt.grant)
            .ok_or_else(|| refused("managed allocation lost its admission receipt"))?;
        Ok(Some(format!(
            "SandboxPlex lease={} generation={}",
            grant.id, grant.generation
        )))
    }

    fn image_receipt(&self, name: &str) -> Result<Option<String>, ProviderError> {
        // The receipt alone: no daemon is asked.
        let locked = Locked::open(&self.state_dir, name)?;
        Ok(locked.read()?.map(|receipt| receipt.image))
    }

    fn exec(&self, name: &str, spec: &ExecSpec) -> Result<Box<dyn Process>, ProviderError> {
        spec.refuse_write_scope()?;
        let locked = Locked::open(&self.state_dir, name)?;
        let Some(receipt) = self.receipt(&locked, name, &self.daemon()?)? else {
            return Err(ProviderError::NotFound(name.into()));
        };
        let from_receipt = self.recovering && self.storage_mib.is_none();
        if !from_receipt && self.storage_mib != receipt.storage_mib {
            return Err(refused(
                "configured storage differs from the active allocation",
            ));
        }
        let found = self
            .lookup(&receipt)?
            .ok_or_else(|| ProviderError::NotFound(name.into()))?;
        verify(&found, &receipt)?;
        if found["State"]["Running"] != true {
            return Err(refused("container is stopped"));
        }
        let id = receipt
            .id
            .ok_or_else(|| refused("creation receipt has not been committed"))?;
        if let Some(grant) = &receipt.grant {
            grant.current()?;
            self.admission()?.check(grant, &id)?;
            grant.current()?;
            if let Some(mib) = receipt.storage_mib {
                Storage::new(mib)?.probe(&self.docker, &id)?;
                grant.current()?;
            }
        } else if self.admission.is_some() {
            return Err(refused(
                "unmanaged container cannot receive managed commands",
            ));
        }
        let target = Arc::new(Target {
            docker: self.docker.clone(),
            id,
        });
        exec::spawn(target, &ExecGroup::new(name)?, spec)
    }

    fn stop(&self, name: &str) -> Result<(), ProviderError> {
        let locked = Locked::open(&self.state_dir, name)?;
        let Some(receipt) = self.receipt(&locked, name, &self.daemon()?)? else {
            return Ok(());
        };
        if let Some(found) = self.lookup(&receipt)? {
            let id = verify_identity(&found, &receipt)?;
            if found["State"]["Running"] == true {
                self.docker
                    .run(&["container", "stop", "--time", "0", &id])?;
            }
            if self
                .lookup(&receipt)?
                .is_some_and(|found| found["State"]["Running"] == true)
            {
                return Err(refused("container remains running after stop"));
            }
        }
        Ok(())
    }

    fn destroy(&self, name: &str) -> Result<(), ProviderError> {
        let locked = Locked::open(&self.state_dir, name)?;
        let Some(mut receipt) = self.receipt(&locked, name, &self.daemon()?)? else {
            return Ok(());
        };
        if let Some(found) = self.lookup(&receipt)? {
            let id = verify_identity(&found, &receipt)?;
            // A crash before receipt commit may have left an allocation to reclaim.
            receipt.volumes = verify(&found, &receipt)?;
            receipt.id = Some(id.clone());
            locked.write(&receipt)?;
            self.docker
                .run(&["container", "rm", "--force", "--volumes", &id])?;
            if self.lookup(&receipt)?.is_some() {
                return Err(refused("container remains after deletion"));
            }
        }
        self.volumes_gone(&receipt)?;
        if let Some(grant) = &receipt.grant {
            self.admission()?.settle(grant, receipt.id.as_deref())?;
        }
        locked.remove()
    }
}

struct Target {
    docker: Docker,
    id: String,
}

impl ExecTransport for Target {
    fn command(&self, script: &str, args: &[&str]) -> Command {
        let mut command = self.docker.command();
        command
            .args([
                "container",
                "exec",
                "--interactive",
                "--user",
                "1000:1000",
                "--env",
                "HOME=/branchyard/home",
                &self.id,
                "sh",
                "-c",
                script,
                "sh",
            ])
            .args(args);
        command
    }
    fn describe(&self) -> String {
        "owned container".into()
    }
    fn diagnostic(&self, bytes: &[u8]) -> Vec<u8> {
        if bytes.is_empty()
            || matches!(
                bytes,
                b"guest program was not found" | b"guest exec directory could not be entered"
            )
        {
            bytes.to_vec()
        } else {
            b"Docker transport diagnostic omitted\n".to_vec()
        }
    }
    fn start_timeout(&self) -> std::time::Duration {
        TIMEOUT
    }
}
