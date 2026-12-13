//! A managed, memory-backed scratch budget. Docker's anonymous volumes have
//! no portable size limit. Replace them with independent, empty tmpfs mounts
//! and include the private IPC namespace's shared memory in the same sum.

use std::collections::{BTreeMap, BTreeSet};

use branchyard_sandbox::ProviderError;
use serde_json::{json, Value};

use super::refused;
use crate::docker::Docker;

const MIB: u64 = 1024 * 1024;
const PATHS: [&str; 5] = [
    "/workspace",
    "/branchyard/home",
    "/tools",
    "/tmp",
    "/dev/shm",
];

pub(crate) struct Storage([u64; 5]);

impl Storage {
    pub(crate) fn new(mib: u32) -> Result<Self, ProviderError> {
        if mib == 0 {
            return Err(refused("storage budget must be positive"));
        }
        // Exact multiples of 128 KiB even at 1 MiB. Do not grow /tmp or
        // /dev/shm past their original 64 MiB ceilings.
        let total = u64::from(mib) * MIB;
        let share = total / 8;
        let scratch = share.min(64 * MIB);
        Ok(Self([
            total - 2 * (share + scratch),
            share,
            share,
            scratch,
            scratch,
        ]))
    }

    fn tmpfs(&self) -> BTreeMap<&'static str, String> {
        let private =
            |size| format!("rw,nosuid,nodev,exec,size={size},mode=0700,uid=1000,gid=1000");
        BTreeMap::from([
            (PATHS[0], private(self.0[0])),
            (PATHS[1], private(self.0[1])),
            (PATHS[2], private(self.0[2])),
            (
                PATHS[3],
                format!("rw,nosuid,nodev,noexec,size={},mode=1777", self.0[3]),
            ),
        ])
    }

    pub(crate) fn flags(&self) -> Vec<String> {
        let mut flags = vec!["--shm-size".into(), self.0[4].to_string()];
        for (path, options) in self.tmpfs() {
            flags.extend(["--tmpfs".into(), format!("{path}:{options}")]);
        }
        flags
    }

    pub(crate) fn verify(&self, value: &Value) -> Result<(), ProviderError> {
        let host = &value["HostConfig"];
        let tmpfs = self.tmpfs();
        if host["ShmSize"] != self.0[4]
            || host["Tmpfs"] != json!(tmpfs)
            || !(host["Mounts"].is_null() || host["Mounts"] == json!([]))
        {
            return Err(refused("container storage settings changed"));
        }
        // --tmpfs mounts need not be repeated under Mounts. Reject any
        // other mounts, including volumes added through an image VOLUME.
        let mut seen = BTreeSet::new();
        let mounts = value["Mounts"]
            .as_array()
            .ok_or_else(|| refused("missing actual mounts"))?;
        for mount in mounts {
            let path = mount["Destination"].as_str().unwrap_or_default();
            if mount["Type"] != "tmpfs" || !tmpfs.contains_key(path) || !seen.insert(path) {
                return Err(refused("unexpected mount on storage-limited container"));
            }
        }
        Ok(())
    }

    // Docker inspection records what was requested. Verify the runtime
    // honored every size before copying data or starting guest commands.
    pub(crate) fn probe(&self, docker: &Docker, id: &str) -> Result<(), ProviderError> {
        let mut args = vec![
            "container",
            "exec",
            "--user",
            "1000:1000",
            "--env",
            "PATH=/usr/bin:/bin",
            id,
            "stat",
            "-f",
            "-c",
            "%t %S %b",
        ];
        args.extend(PATHS);
        self.check_sizes(&docker.run(&args)?)
    }

    fn check_sizes(&self, report: &str) -> Result<(), ProviderError> {
        let mut lines = report.lines();
        for (path, expected) in PATHS.into_iter().zip(self.0) {
            let mut fields = lines.next().unwrap_or_default().split_whitespace();
            let kind = fields.next();
            let mut number = || fields.next()?.parse::<u64>().ok();
            let size = number().and_then(|unit| unit.checked_mul(number()?));
            // Linux TMPFS_MAGIC, printed in hexadecimal by stat -f.
            if kind != Some("1021994") || size != Some(expected) || fields.next().is_some() {
                return Err(refused(&format!("unverified tmpfs size at {path}")));
            }
        }
        if lines.next().is_some() {
            return Err(refused("unexpected storage probe output"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_exhaust_the_budget_without_oversubscription_or_rounding() -> Result<(), ProviderError>
    {
        for mib in [1, 7, 8, 127, 511, 512, 513, 1024, u32::MAX] {
            let plan = Storage::new(mib)?;
            assert_eq!(plan.0.iter().sum::<u64>(), u64::from(mib) * MIB);
            assert!(plan.0.iter().all(|size| *size > 0 && size % 65536 == 0));
            assert!(plan.0[3] <= 64 * MIB && plan.0[4] <= 64 * MIB);
        }
        Ok(())
    }

    #[test]
    fn runtime_must_report_every_budget_and_the_expected_filesystem() -> Result<(), ProviderError> {
        let plan = Storage::new(8)?;
        let report = format!("1021994 4096 1024\n{}", "1021994 4096 256\n".repeat(4));
        plan.check_sizes(&report)?;
        for bad in [
            report.replace("1021994", "794c7630"),
            report.replace("1024", "2048"),
            report.replace("4096", "18446744073709551615"),
            report.replace("256", "0"),
            report.replace("256", "256 1"),
            report.replace("256", "unlimited"),
            format!("{report}1021994 4096 256\n"),
            String::new(),
        ] {
            assert!(plan.check_sizes(&bad).is_err(), "{bad}");
        }
        Ok(())
    }
}
