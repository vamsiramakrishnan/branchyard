//! Consolidated integration test binary.

mod common;

#[path = "artifact_capture.rs"]
mod artifact_capture;
#[path = "bundle.rs"]
mod bundle;
#[path = "cancel_submission.rs"]
mod cancel_submission;
#[path = "candidate.rs"]
mod candidate;
#[path = "capacity.rs"]
mod capacity;
#[path = "checkpoints.rs"]
mod checkpoints;
#[path = "connectors.rs"]
mod connectors;
#[path = "delegation.rs"]
mod delegation;
#[path = "durable.rs"]
mod durable;
#[path = "environments.rs"]
mod environments;
#[path = "fleet.rs"]
mod fleet;
#[path = "graph.rs"]
mod graph;
#[path = "guard.rs"]
mod guard;
#[path = "images.rs"]
mod images;
#[path = "inventory.rs"]
mod inventory;
#[path = "knowledge.rs"]
mod knowledge;
#[path = "landing.rs"]
mod landing;
#[path = "lifecycle.rs"]
mod lifecycle;
#[path = "live_trace_off.rs"]
mod live_trace_off;
#[path = "managed_settings.rs"]
mod managed_settings;
#[path = "messaging.rs"]
mod messaging;
#[path = "models.rs"]
mod models;
#[path = "ownership.rs"]
mod ownership;
#[path = "peers.rs"]
mod peers;
#[path = "plans.rs"]
mod plans;
#[path = "plans_and_goals.rs"]
mod plans_and_goals;
#[path = "pools.rs"]
mod pools;
#[path = "provider.rs"]
mod provider;
#[path = "provider_seam.rs"]
mod provider_seam;
#[path = "results.rs"]
mod results;
#[path = "review_bounds.rs"]
mod review_bounds;
#[path = "sandboxed_delegation.rs"]
mod sandboxed_delegation;
#[path = "snapshots.rs"]
mod snapshots;
#[path = "split.rs"]
mod split;
#[path = "startup.rs"]
mod startup;
#[path = "storage.rs"]
mod storage;
#[path = "substrate_tls.rs"]
mod substrate_tls;
#[path = "tasks.rs"]
mod tasks;
#[path = "wal_pair.rs"]
mod wal_pair;
#[path = "wal_pair_uri.rs"]
mod wal_pair_uri;
#[path = "where_it_runs.rs"]
mod where_it_runs;
#[path = "workspace.rs"]
mod workspace;
#[path = "workspace_runtime.rs"]
mod workspace_runtime;
