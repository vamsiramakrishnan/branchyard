//! A fake cluster whose actors run the real bridge, for hermetic tests.
//! Requires `git` and `sh`.

#![allow(dead_code)]
#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;
use std::time::Duration;

use branchyard_bridge::Signer;
use branchyard_substrate::fake::FakeCluster;
use branchyard_substrate::template::{bridge_template, BridgeTemplate};
use branchyard_substrate::{pb, Config, SubstrateProvider};

pub const ATESPACE: &str = "tenant-a";
pub const TEMPLATE: &str = "by-bridge";

static COUNTER: AtomicU64 = AtomicU64::new(0);
static HERMETIC: Once = Once::new();

/// The `branchyard-bridge` binary, built once per target directory via
/// [`branchyard_testkit::built`] (or resolved from `BY_TEST_PREBUILT_BIN_DIR` in CI).
pub fn bridge_binary() -> &'static Path {
    branchyard_testkit::built(
        "branchyard-bridge",
        "branchyard-bridge",
        &std::env::current_exe().unwrap(),
    )
}

/// A fresh temporary directory, removed on drop.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "branchyard-substrate-test-{}-{}-{name}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        Scratch(fs::canonicalize(dir).unwrap())
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        branchyard_support::cleanup_dir(&self.0);
    }
}

/// A fake cluster with the bridge template, and the key its bridges trust.
/// Fields drop in order: the cluster (and its bridges) before the scratch
/// directory.
pub struct Cluster {
    pub fake: FakeCluster,
    pub key: PathBuf,
    pub scratch: Scratch,
}

impl Cluster {
    pub fn start(name: &str) -> Cluster {
        // Bridges inherit this environment, so git in the fake actors must
        // not read the host's configuration either.
        HERMETIC.call_once(|| {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        });
        let scratch = Scratch::new(name);
        let key = scratch.path("bridge.key");
        let signer = Signer::write(&key).unwrap();
        let fake = FakeCluster::start(
            ATESPACE,
            Some(bridge_binary().to_path_buf()),
            &scratch.path("cluster"),
        );
        fake.add_template(bridge_template(
            ATESPACE,
            &BridgeTemplate {
                name: TEMPLATE.into(),
                image: "registry.example/branchyard@sha256:00".into(),
                bridge: "/usr/local/bin/branchyard-bridge".into(),
                public_key: signer.public_key(),
                sandbox_class: pb::SandboxClass::Gvisor,
                sandbox_config: "gvisor".into(),
                storage_location: "gs://bucket/branchyard".into(),
            },
        ));
        Cluster { fake, key, scratch }
    }

    pub fn config(&self) -> Config {
        let mut config = Config::new(self.fake.endpoint(), ATESPACE, TEMPLATE, self.fake.router())
            .signer(Signer::read(&self.key).unwrap());
        config.ready_timeout = Duration::from_secs(20);
        config
    }

    pub fn provider(&self) -> SubstrateProvider {
        SubstrateProvider::connect(self.config()).unwrap()
    }
}
