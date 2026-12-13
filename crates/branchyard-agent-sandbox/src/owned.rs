use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use branchyard_sandbox::{Grant, ProviderError, SandboxSpec};
use serde::{Deserialize, Serialize};

use crate::config::{invalid, Config};

/// The relative deadline must remain identical across manifest validation
/// and restarts. The grant supplies the absolute cutoff for a late Pod.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reservation {
    pub storage_mib: u32,
    pub deadline_seconds: u64,
    pub grant: Grant,
    /// Set durably before submitting the create, including when its
    /// response is lost. Only a non-submitted attempt is known not to run.
    pub submitted: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Receipt {
    pub version: u8,
    pub name: String,
    pub target: Config,
    pub namespace_uid: String,
    pub runtime_class_uid: String,
    pub owner: String,
    pub digest: String,
    pub image: String,
    pub cpus: u8,
    pub memory_mib: u32,
    pub sandbox_uid: Option<String>,
    pub pod_uid: Option<String>,
    pub policy_uid: Option<String>,
    #[serde(default)]
    pub fqdn_policy_uid: Option<String>,
    pub node: Option<NodeEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reservation: Option<Reservation>,
    /// Written after the service acknowledged the verified Pod UID.
    /// Discovering a running Pod during recovery cannot grant execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated_uid: Option<String>,
    /// Set when the allocation was claimed from the warm pool instead of
    /// created (`docs/agent-sandbox-gke.md#warm-pool`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pooled: Option<Pooled>,
}

/// What a claim on the warm pool made of an allocation: the objects it
/// went through, and the names of the Sandbox and Pod it ended up with,
/// which the pool, not Branchyard, named.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Pooled {
    /// The `SandboxTemplate` the claim named.
    pub template: String,
    /// The claim's UID, once it was read back.
    pub claim_uid: Option<String>,
    /// The Sandbox the claim resolved to (`status.sandbox.name`), when it
    /// is not named like the claim.
    pub sandbox: Option<String>,
    /// The warm Pod the Sandbox adopted.
    pub pod: Option<String>,
    /// The Sandbox and Pod were verified and marked as this allocation's.
    pub bound: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct NodeEvidence {
    pub name: String,
    pub uid: String,
    pub kubelet_version: String,
}

impl Receipt {
    pub fn intent(
        config: &Config,
        spec: &SandboxSpec,
        namespace_uid: String,
        runtime_class_uid: String,
        managed: bool,
    ) -> Result<Self, ProviderError> {
        config.validate_spec(spec)?;
        let image = spec
            .image
            .clone()
            .ok_or_else(|| invalid("an image is required"))?;
        let cpus = spec.resources.cpus.unwrap_or(1);
        let memory_mib = spec.resources.memory_mib.unwrap_or(1024);
        // The pool's size is not part of what an allocation is: resizing a
        // pool must not make a new template, nor tell a fresh Sandbox from
        // a claimed one.
        let identity = Config {
            warm_pool: None,
            ..config.clone()
        };
        let body = serde_json::to_vec(&(&identity, &image, cpus, memory_mib))
            .map_err(|e| invalid(&e.to_string()))?;
        let mut nonce = [0u8; 16];
        branchyard_support::rng::fill_random(&mut nonce).map_err(io::Error::from)?;
        let mut receipt = Self {
            // A managed intent is distinct even before reserve returns.
            // A restart can never continue it as an unmanaged allocation.
            version: if managed { 2 } else { 1 },
            name: spec.name.clone(),
            target: config.clone(),
            namespace_uid,
            runtime_class_uid,
            owner: hex::encode(nonce),
            digest: blake3::hash(&body).to_hex().to_string(),
            image,
            cpus,
            memory_mib,
            sandbox_uid: None,
            pod_uid: None,
            policy_uid: None,
            fqdn_policy_uid: None,
            node: None,
            reservation: None,
            activated_uid: None,
            pooled: None,
        };
        if managed {
            receipt.digest = receipt.managed_digest()?;
        }
        Ok(receipt)
    }

    pub fn managed(&self) -> bool {
        self.version == 2
    }

    /// Bind the durable grant and submission state to the same annotation
    /// checked on both the controller and its Pod. The UID fields are filled
    /// later and verified against the API on every use.
    pub fn managed_digest(&self) -> Result<String, ProviderError> {
        let body = serde_json::to_vec(&(
            &self.name,
            &self.target,
            &self.owner,
            &self.namespace_uid,
            &self.runtime_class_uid,
            &self.image,
            self.cpus,
            self.memory_mib,
            &self.reservation,
        ))
        .map_err(|e| invalid(&e.to_string()))?;
        Ok(blake3::hash(&body).to_hex().to_string())
    }

    pub fn reserve(&mut self, grant: Grant, storage_mib: u32) -> Result<(), ProviderError> {
        let remaining = grant
            .expires_ms
            .saturating_sub(branchyard_support::time::now_ms());
        let deadline_seconds = (remaining / 1000).saturating_sub(1);
        self.reservation = Some(Reservation {
            storage_mib,
            deadline_seconds,
            grant,
            submitted: false,
        });
        self.digest = self.managed_digest()?;
        Ok(())
    }

    /// The name of the allocation's own objects: its claim, its network
    /// policies, and (unless claimed from the pool) its Sandbox and Pod.
    pub fn resource_name(&self) -> String {
        resource_name(&self.name)
    }

    /// The allocation's Sandbox: named by Branchyard, or by the pool when
    /// claimed.
    pub fn sandbox_name(&self) -> String {
        match self.pooled.as_ref().and_then(|p| p.sandbox.clone()) {
            Some(name) => name,
            None => self.resource_name(),
        }
    }

    /// The allocation's Pod: named like the Sandbox, or by the pool when
    /// claimed.
    pub fn pod_name(&self) -> String {
        match self.pooled.as_ref().and_then(|p| p.pod.clone()) {
            Some(name) => name,
            None => self.resource_name(),
        }
    }

    /// The template and pool a claim for this allocation goes through:
    /// named by the specification digest, so every allocation of one
    /// specification shares one pool.
    pub fn pool_id(&self) -> &str {
        &self.digest[..32]
    }

    pub fn validate_target(&self, config: &Config, name: &str) -> Result<(), ProviderError> {
        if !matches!(self.version, 1 | 2)
            || (self.version == 1 && (self.reservation.is_some() || self.activated_uid.is_some()))
            || (self.managed() && self.pooled.is_some())
            || (self.managed() && self.digest != self.managed_digest()?)
            || (self.managed()
                && self.reservation.is_none()
                && (self.sandbox_uid.is_some() || self.pod_uid.is_some()))
            || self.digest.len() != 64
            || !self.digest.bytes().all(|b| b.is_ascii_hexdigit())
            || self.name != name
            || self.target != *config
            || self.owner.len() != 32
            || !self.owner.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(invalid(
                "receipt target or ownership does not match this provider",
            ));
        }
        Ok(())
    }

    pub fn validate_spec(&self, spec: &SandboxSpec) -> Result<(), ProviderError> {
        self.target.validate_spec(spec)?;
        if self.image != spec.image.as_deref().unwrap_or_default()
            || self.cpus != spec.resources.cpus.unwrap_or(1)
            || self.memory_mib != spec.resources.memory_mib.unwrap_or(1024)
        {
            return Err(invalid(
                "an existing Agent Sandbox has a different image or resources",
            ));
        }
        Ok(())
    }
}

pub(crate) fn resource_name(name: &str) -> String {
    format!("by-{}", &blake3::hash(name.as_bytes()).to_hex()[..40])
}

pub(crate) struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn lock(&self, name: &str) -> Result<Locked, ProviderError> {
        match fs::symlink_metadata(&self.dir) {
            Ok(metadata) => {
                if !metadata.is_dir() {
                    return Err(invalid("the receipt directory is not a real directory"));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if metadata.permissions().mode() & 0o077 != 0 {
                        return Err(invalid("the receipt directory must be private (mode 0700)"));
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut builder = fs::DirBuilder::new();
                builder.recursive(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.create(&self.dir)?;
            }
            Err(error) => return Err(error.into()),
        }
        let base = resource_name(name);
        let lock_path = self.dir.join(format!("{base}.lock"));
        no_symlink(&lock_path)?;
        let file = private_options()
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        file.lock()?;
        Ok(Locked {
            file,
            path: self.dir.join(format!("{base}.json")),
        })
    }
}

pub(crate) struct Locked {
    // File locks are released by drop and are close-on-exec.
    file: File,
    path: PathBuf,
}

impl Locked {
    pub fn read(&self) -> Result<Option<Receipt>, ProviderError> {
        no_symlink(&self.path)?;
        match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| invalid("the private Agent Sandbox receipt is corrupt")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn write(&self, receipt: &Receipt) -> Result<(), ProviderError> {
        no_symlink(&self.path)?;
        let bytes = serde_json::to_vec(receipt).map_err(|e| invalid(&e.to_string()))?;
        branchyard_support::fs::write_atomically(&self.path, &bytes, Some(0o600))?;
        Ok(())
    }

    pub fn remove(&self) -> Result<(), ProviderError> {
        match fs::remove_file(&self.path) {
            Ok(()) => self.sync_dir(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn sync_dir(&self) -> Result<(), ProviderError> {
        if let Some(parent) = self.path.parent() {
            File::open(parent)?.sync_all()?;
        }
        Ok(())
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        branchyard_support::best_effort("unlock Agent Sandbox receipt", self.file.unlock());
    }
}

fn no_symlink(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() || metadata.file_type().is_symlink() => {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "receipt path is not a regular file",
            ))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}
