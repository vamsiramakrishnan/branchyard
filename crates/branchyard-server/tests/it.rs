//! Consolidated integration test binary.

mod common;

#[path = "checkpoints.rs"]
mod checkpoints;
#[path = "companion.rs"]
mod companion;
#[path = "companion_browser.rs"]
mod companion_browser;
#[path = "connectors.rs"]
mod connectors;
#[path = "console_foundation.rs"]
mod console_foundation;
#[path = "console_runtime.rs"]
mod console_runtime;
#[path = "deploy_config.rs"]
mod deploy_config;
#[path = "inventory.rs"]
mod inventory;
#[path = "issues.rs"]
mod issues;
#[path = "knowledge.rs"]
mod knowledge;
#[path = "labels.rs"]
mod labels;
#[path = "lock.rs"]
mod lock;
#[path = "memory.rs"]
mod memory;
#[path = "models_signed.rs"]
mod models_signed;
#[path = "observability.rs"]
mod observability;
#[path = "parity.rs"]
mod parity;
#[path = "pools.rs"]
mod pools;
#[path = "review.rs"]
mod review;
#[path = "services.rs"]
mod services;
#[path = "skills.rs"]
mod skills;
#[path = "storage.rs"]
mod storage;
#[path = "tenants.rs"]
mod tenants;
#[path = "triggers.rs"]
mod triggers;
#[path = "turn_token.rs"]
mod turn_token;
#[path = "wal_pair.rs"]
mod wal_pair;
#[path = "workspace.rs"]
mod workspace;
#[path = "workspace_acl.rs"]
mod workspace_acl;
