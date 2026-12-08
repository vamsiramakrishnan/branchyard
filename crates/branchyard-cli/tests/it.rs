//! Consolidated integration test binary.

#[path = "claude_code.rs"]
mod claude_code;
#[path = "cooperative.rs"]
mod cooperative;
#[path = "credential_proxy.rs"]
mod credential_proxy;
#[path = "doctor.rs"]
mod doctor;
#[path = "errors.rs"]
mod errors;
#[path = "fleet.rs"]
mod fleet;
#[path = "git_inert_config.rs"]
mod git_inert_config;
#[path = "guard.rs"]
mod guard;
#[path = "harness_hooks.rs"]
mod harness_hooks;
#[path = "harnesses.rs"]
mod harnesses;
#[path = "images.rs"]
mod images;
#[path = "map.rs"]
mod map;
#[path = "memory.rs"]
mod memory;
#[path = "models.rs"]
mod models;
#[path = "models_list.rs"]
mod models_list;
#[path = "modes.rs"]
mod modes;
#[path = "plans_and_knowledge.rs"]
mod plans_and_knowledge;
#[path = "pull_requests.rs"]
mod pull_requests;
#[path = "recipes.rs"]
mod recipes;
#[path = "reliability.rs"]
mod reliability;
#[path = "remote_ssh.rs"]
mod remote_ssh;
#[path = "review.rs"]
mod review;
#[path = "services.rs"]
mod services;
#[path = "setup.rs"]
mod setup;
#[path = "setup_cmd.rs"]
mod setup_cmd;
#[path = "stacks.rs"]
mod stacks;
#[path = "sync.rs"]
mod sync;
#[path = "tasks.rs"]
mod tasks;
#[path = "telemetry.rs"]
mod telemetry;
#[path = "together.rs"]
mod together;
#[path = "tools_store.rs"]
mod tools_store;
#[path = "trace.rs"]
mod trace;
#[path = "triggers.rs"]
mod triggers;
#[path = "up.rs"]
mod up;
#[path = "wal_pair.rs"]
mod wal_pair;
#[path = "workspace.rs"]
mod workspace;
