//! What a delegated turn gives its harness, and what the engine keeps
//! while the turn runs.
//!
//! A branch that was given delegation (a root started with an envelope,
//! and every child it delegated to, at any depth) gets, for each turn:
//!
//! - A token, issued when the turn starts and revoked when it ends, in
//!   [`ENV_TOKEN`] and in `.branchyard/delegation/<branch>.json` (mode
//!   0600) with the broker's socket, so `by`, the Python module and the MCP
//!   server can reach the engine that runs the turn. The token acts only as
//!   its branch. What it may do is the branch's capabilities
//!   ([`crate::operations::Capability`]): every token reaches the branch
//!   itself, its storage and its parent's inbox; only a branch whose
//!   envelope allows children (`max_depth` above 0) may spawn and act on
//!   descendants.
//! - The Python modules' directory first on `PYTHONPATH`: `branchyard.py`
//!   and the `branchyard_client.py` whose errors and `connect()` it shares.
//! - Branchyard's MCP server (`by mcp`, or `branchyard-mcp`). A sandboxed
//!   harness gets it over HTTP from this host instead
//!   ([`crate::endpoint`]), and none of the variables above, which name
//!   this host's paths and the broker's token.
//!   The server lists only the tools the grant reaches
//!   ([`crate::operations::Surface`], named in [`crate::operations::ENV_SURFACE`]):
//!   the delegation tools for a branch with helpers, the artifact and
//!   scratch tools for one with helpers or a result contract.
//! - Standing instructions: the delegation skill for a branch with helpers
//!   (it may spawn and its envelope allows a child), a short note on what a
//!   leaf may do for one without (see [`branchyard_harness::Instructions`]).
//!
//! The Python module and the skill are written under `.branchyard/`, which
//! git ignores through `info/exclude`, never into the branch's worktree, so
//! they never reach a candidate.
//!
//! Every local harness the engine starts, delegated or not, gets
//! [`ENV_ROOT`] and [`ENV_BRANCH`], so `by` run inside one knows it is not
//! a person and refuses to act without a token, and [`ENV_BY`] with `by`'s
//! directory first on `PATH` when `by` was found ([`by_path`]).
//!
//! Every variable name avoids `KEY`, `SECRET` and `TOKEN`: Codex drops
//! such variables from the environment of the shell commands it runs by
//! default (`shell_environment_policy`), and `by` must see them there.

use branchyard_support::LockExt as _;
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use branchyard_harness::{Instructions, McpServer, RemoteMcpServer};
use serde::{Deserialize, Serialize};

use crate::broker::Broker;
use crate::operations::{Surface, ENV_SURFACE};
use crate::state::Record;
use crate::{harness, Budget, Error, Policy, TaskOptions, Yard};

/// The per-turn delegation token.
pub const ENV_TOKEN: &str = "BRANCHYARD_DELEGATION";
/// The branch the token was issued to.
pub const ENV_BRANCH: &str = "BRANCHYARD_BRANCH";
/// The repository root, where `.branchyard/` is. The harness's working
/// directory is its branch's worktree, which is not that root.
pub const ENV_ROOT: &str = "BRANCHYARD_ROOT";
/// The absolute path of the `by` the engine exposed.
pub const ENV_BY: &str = "BRANCHYARD_BY";

/// The name harnesses know Branchyard's MCP server by. Claude Code names its
/// tools `mcp__branchyard__<tool>`; Antigravity's rules allow them as
/// `mcp(branchyard/*)`.
pub(crate) const SERVER_NAME: &str = branchyard_provision::permissions::DELEGATION_SERVER;

/// The Python module, written to `.branchyard/sdk/python/branchyard.py`.
const PYTHON_MODULE: &str = include_str!("../../../sdk/python/branchyard.py");
/// The Python HTTP client beside it: the module raises its error classes,
/// and its `connect()` runs one script inside a turn and outside it.
const PYTHON_CLIENT: &str = include_str!("../../../sdk/python/branchyard_client.py");
/// The Claude Code plugin carrying the delegation skill, written to
/// `.branchyard/plugin/`. Only the manifest and the skill: not the plugin's
/// `hooks/hooks.json` (`by hook`, which Claude Code finds by that path, so
/// the manifest names no hooks) nor its slash commands. Those are for a
/// session a person started; a turn Branchyard runs already reports its
/// status through its own stream and gets its messages from the engine, so
/// the hooks would only repeat both.
const PLUGIN_MANIFEST: &str =
    include_str!("../../../plugins/branchyard/.claude-plugin/plugin.json");
const SKILL: &str = include_str!("../../../plugins/branchyard/skills/delegate/SKILL.md");
/// What a leaf (a delegated branch that may not spawn) is told it may do.
pub(crate) const LEAF: &str = include_str!("../../../plugins/branchyard/leaf.md");

/// The skill without its frontmatter, for harnesses that take instructions
/// as text.
pub(crate) fn skill_text() -> &'static str {
    SKILL
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map_or(SKILL, |(_, body)| body)
        .trim()
}

/// The delegate skill's reference files as `(path below the skill, text)`:
/// `references/NAME.md`, embedded with the rest of the skill.
pub(crate) fn references() -> Vec<(&'static str, &'static str)> {
    let files = branchyard_provision::skills::skill("delegate").map_or(&[][..], |s| s.files);
    files
        .iter()
        .filter(|(path, _)| path.starts_with("references/"))
        .copied()
        .collect()
}

/// The skill text for instructions, with the installed path of its
/// reference files, which a harness given text alone cannot resolve from
/// "beside this file". A sandboxed harness cannot read the host's plugin
/// directory, so it is pointed at the tool tree.
pub(crate) fn skill_with_references(plugin: &Path, sandboxed: bool) -> String {
    let place = match sandboxed {
        true => "`helpers/delegate/references/` in your tools tree".to_owned(),
        false => format!(
            "`{}`",
            plugin
                .join("skills")
                .join("delegate")
                .join("references")
                .display()
        ),
    };
    format!(
        "{}\n\nThe reference files named above are in {place}.",
        skill_text()
    )
}

/// A running turn's delegation authority.
pub(crate) struct Context {
    pub token: String,
    /// The options its turn runs with, budget and policy already bounded.
    pub options: TaskOptions,
    /// The branch's own spend so far, updated as the harness reports it.
    pub cost: Arc<Mutex<Option<f64>>>,
}

/// Delegation state shared by a yard's clones.
pub(crate) struct Hub {
    pub contexts: Mutex<HashMap<String, Context>>,
    /// Verified, running SandboxPlex turns. Never restored from a receipt.
    pub sandbox_parents: Mutex<HashMap<String, crate::sandbox_delegation::Active>>,
    pub running: Mutex<HashMap<String, JoinHandle<()>>>,
    /// Threads of turns that ended and started their branch's next turn
    /// from their own hooks (the engine landing the branch sends it a turn
    /// to fix its work), by branch: each ends once its hooks return, and a
    /// wait joins them as it joins the running turns.
    pub ending: Mutex<HashMap<String, Vec<JoinHandle<()>>>>,
    /// The most branches that run at once on each harness or profile; see
    /// `crate::capacity`.
    pub capacity: Mutex<std::collections::BTreeMap<String, u32>>,
    broker: Mutex<Option<Broker>>,
    /// Checks and reservations for one spawn or send happen together.
    pub spawning: Mutex<()>,
    /// Set with [`crate::Yard::set_delivery_hook`]; tried before a message
    /// waits for its recipient's next turn.
    pub delivery_hook: Mutex<Option<Arc<dyn crate::inbox::DeliveryHook>>>,
    /// The kinds of message this yard knows and the stages each goes
    /// through; see `crate::messaging`.
    pub messaging: Mutex<crate::messaging::Messaging>,
    /// The turn options each parent's latest graph proposal or spawn in
    /// this process gave its children, by parent: a dependent started
    /// here later runs under them (see `crate::graph`).
    pub graph_options: Mutex<HashMap<String, crate::TaskOptions>>,
    /// The turn options of each branch whose turn parked in this process
    /// waiting on its children, by branch: its automatic wake runs under
    /// them (see `crate::wake`).
    pub wake_options: Mutex<HashMap<String, crate::TaskOptions>>,
    /// Children that need a turn to make their work land, which this process
    /// has no options to run, by branch: the candidate and the commit of the
    /// parent's branch it did not land in. Until one of the two changes, its
    /// check is not run for it again (see `crate::land`).
    pub unlanded: Mutex<HashMap<String, (String, String)>>,
    /// Set by [`crate::Yard::deny_workspace_scripts`]: workspace setup and
    /// teardown commands never run on this yard.
    scripts_denied: std::sync::atomic::AtomicBool,
    /// Set by [`crate::Yard::use_sandbox_provider`]: the provider every
    /// Microsandbox-provider branch runs through instead of the SDK.
    pub sandbox_provider: Mutex<Option<Arc<dyn branchyard_sandbox::SandboxProvider>>>,
    /// An embedding policy checked against resolved providers before turn admission.
    pub provider_admission: Mutex<Option<crate::ProviderAdmission>>,
    /// Set by [`crate::Yard::use_connectors`].
    pub connectors: Mutex<Option<Arc<crate::connectors::Gateway>>>,
    /// Set by [`crate::Yard::use_tool_store`].
    pub tool_store: Mutex<Option<Arc<crate::toolstore::ToolStore>>>,
    /// Set by [`crate::Yard::use_image_labels`].
    pub image_labels: Mutex<Option<Arc<dyn crate::images::ImageLabelSource>>>,
    /// Set by [`crate::Yard::use_mirrors`].
    pub mirrors: Mutex<Vec<branchyard_provision::network::HostRule>>,
    /// Set by [`crate::Yard::use_knowledge`].
    pub knowledge: Mutex<Option<Arc<crate::KnowledgeSettings>>>,
    /// Set by [`crate::Yard::use_memory`].
    pub memory: Mutex<Option<Arc<crate::MemorySettings>>>,
    /// Set by [`crate::Yard::use_models`].
    pub models: Mutex<Option<Arc<crate::models::Gateway>>>,
    /// Set by [`crate::Yard::use_ceilings`].
    pub ceilings: Mutex<Arc<std::collections::BTreeMap<String, crate::Ceiling>>>,
    /// Opened by [`crate::Yard::services`].
    pub services: Mutex<Option<Arc<crate::services::LocalRegistry>>>,
    /// Set by [`crate::Yard::use_approvals`].
    pub approvals: Mutex<Arc<crate::effects::ApprovalSettings>>,
    /// Set by [`crate::Yard::use_sandbox_host`].
    pub sandbox_host: Mutex<Option<crate::SandboxHost>>,
    /// Set by [`crate::Yard::use_skills_policy`]: `[skills]` trust gates
    /// enforced before staging cached `Source::Aiplex` skills.
    pub skills_policy: Mutex<crate::aiplex_sync::SkillsTrustPolicy>,
    /// Set by [`crate::Yard::use_fleet_priors`]: informed cold-start Beta
    /// priors from AIPlex `AgentPlex` trust summaries.
    pub fleet_priors: Mutex<std::collections::BTreeMap<String, crate::fleet::BetaPrior>>,
    /// Set by [`crate::Yard::configure`]: the configuration and the
    /// options a new task starts from.
    pub config: Mutex<Option<Arc<crate::configure::Configured>>>,
}

impl Default for Hub {
    /// Every yard delivers a message into its recipient's running turn by
    /// steering it ([`crate::inbox::SteerDelivery`]) unless a caller sets
    /// another hook or clears it.
    fn default() -> Hub {
        Hub {
            contexts: Default::default(),
            sandbox_parents: Default::default(),
            running: Default::default(),
            ending: Default::default(),
            capacity: Default::default(),
            broker: Default::default(),
            spawning: Default::default(),
            delivery_hook: Mutex::new(Some(Arc::new(crate::inbox::SteerDelivery::default()))),
            messaging: Default::default(),
            graph_options: Default::default(),
            wake_options: Default::default(),
            unlanded: Default::default(),
            scripts_denied: Default::default(),
            sandbox_provider: Default::default(),
            provider_admission: Default::default(),
            connectors: Default::default(),
            tool_store: Default::default(),
            image_labels: Default::default(),
            mirrors: Default::default(),
            knowledge: Default::default(),
            memory: Default::default(),
            models: Default::default(),
            ceilings: Default::default(),
            services: Default::default(),
            approvals: Default::default(),
            sandbox_host: Default::default(),
            skills_policy: Default::default(),
            fleet_priors: Default::default(),
            config: Default::default(),
        }
    }
}

impl fmt::Debug for Hub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hub")
            .field("contexts", &lock(&self.contexts).len())
            .field("running", &lock(&self.running).len())
            .finish_non_exhaustive()
    }
}

#[track_caller]
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock_recovering("shared state")
}

impl Hub {
    /// Refuse workspace scripts from now on; see
    /// [`crate::Yard::deny_workspace_scripts`].
    pub fn deny_scripts(&self) {
        self.scripts_denied
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub fn scripts_denied(&self) -> bool {
        self.scripts_denied
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Record `name`'s running turn, starting the broker if needed, and
    /// return the broker's socket.
    fn register(&self, yard: &Yard, name: &str, context: Context) -> Result<PathBuf, Error> {
        let mut broker = lock(&self.broker);
        lock(&self.contexts).insert(name.to_owned(), context);
        if broker.is_none() {
            match Broker::start(yard.clone()) {
                Ok(started) => *broker = Some(started),
                Err(error) => {
                    lock(&self.contexts).remove(name);
                    return Err(Error::State(format!(
                        "could not start the delegation broker: {error}"
                    )));
                }
            }
        }
        broker
            .as_ref()
            .map(|started| started.path().to_path_buf())
            .ok_or_else(|| Error::State("the delegation broker is not running".into()))
    }

    /// Revoke `name`'s context if it still holds `token`; stop the broker
    /// when no turn delegates any more.
    fn unregister(&self, name: &str, token: &str) {
        let stopped = {
            let mut broker = lock(&self.broker);
            let mut contexts = lock(&self.contexts);
            if contexts.get(name).is_some_and(|c| c.token == token) {
                contexts.remove(name);
            }
            match contexts.is_empty() {
                true => broker.take(),
                false => None,
            }
        };
        if let Some(broker) = stopped {
            broker.stop();
        }
    }
}

/// `.branchyard/delegation/<branch>.json`, written for the harness's tools.
#[derive(Serialize, Deserialize)]
pub(crate) struct TokenFile {
    pub branch: String,
    pub token: String,
    /// The broker's Unix socket.
    pub broker: PathBuf,
    /// The engine process.
    pub pid: u32,
}

/// Where delegating harnesses find Branchyard.
pub(crate) struct Tools {
    /// `by`, when found.
    pub by: Option<PathBuf>,
    /// The MCP server's argument vector, with an absolute executable.
    pub server: Vec<String>,
}

fn beside(name: &str) -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(name)))
        .filter(|path| harness::executable(path))
}

/// The `by` every local harness gets in [`ENV_BY`] and first on `PATH`:
/// [`TaskOptions::delegation_cli`] when it is an executable, else the
/// running executable when it is `by`, else `by` beside it, else on
/// `PATH`.
pub(crate) fn by_path(options: &TaskOptions) -> Option<PathBuf> {
    match &options.delegation_cli {
        Some(path) => std::path::absolute(path)
            .ok()
            .filter(|path| harness::executable(path)),
        None => found_by(),
    }
}

/// The `by` this process is, or the one beside it, or the one on `PATH`.
pub(crate) fn found_by() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .filter(|exe| exe.file_name().is_some_and(|n| n == "by"))
        .or_else(|| beside("by"))
        .or_else(|| harness::find_on_path("by"))
}

/// [`ENV_BY`] and `PATH` for a harness, when `by` was found.
pub(crate) fn by_env(by: &Path) -> Vec<(String, String)> {
    let mut env = vec![(ENV_BY.to_owned(), by.display().to_string())];
    if let Some(dir) = by.parent() {
        env.push(("PATH".to_owned(), prepend(dir, std::env::var_os("PATH"))));
    }
    env
}

/// Find `by` and the MCP server for `options`.
pub(crate) fn tools(options: &TaskOptions) -> Result<Tools, Error> {
    let unavailable = |reason: String| {
        Error::Unsupported(format!(
            "delegation needs Branchyard's `by` or MCP server, and {reason}"
        ))
    };
    let by = match &options.delegation_cli {
        Some(path) => {
            let path = std::path::absolute(path)
                .map_err(|e| unavailable(format!("{}: {e}", path.display())))?;
            if !harness::executable(&path) {
                return Err(unavailable(format!(
                    "{} is not an executable file",
                    path.display()
                )));
            }
            Some(path)
        }
        None => found_by(),
    };
    let mut server = match (&options.delegation_server, &by) {
        (Some(argv), _) => argv.clone(),
        (None, Some(by)) => vec![by.display().to_string(), "mcp".into()],
        (None, None) => match beside("branchyard-mcp")
            .or_else(|| harness::find_on_path("branchyard-mcp"))
        {
            Some(path) => vec![path.display().to_string()],
            None => {
                return Err(unavailable(
                    "neither `by` nor `branchyard-mcp` is beside this executable or on PATH".into(),
                ))
            }
        },
    };
    let Some(program) = server.first().filter(|p| !p.is_empty()) else {
        return Err(unavailable("the MCP server command is empty".into()));
    };
    let path = if program.contains('/') {
        std::path::absolute(program).map_err(|e| unavailable(format!("{program}: {e}")))?
    } else {
        harness::find_on_path(program)
            .ok_or_else(|| unavailable(format!("{program} was not found on PATH")))?
    };
    if !harness::executable(&path) {
        return Err(unavailable(format!(
            "{} is not an executable file",
            path.display()
        )));
    }
    server[0] = path.display().to_string();
    Ok(Tools { by, server })
}

/// What a sandboxed delegating harness is told first: the tools it has.
const SANDBOXED: &str = "You run in a sandbox: `by`, `$BRANCHYARD_BY` and the `branchyard` \
Python module cannot reach Branchyard from there. Use the `branchyard` MCP server's tools \
instead; they are the same operations, and act only as your branch.";

/// What one delegating turn was given. Dropping it revokes the token.
pub(crate) struct Projection {
    yard: Yard,
    name: String,
    token: String,
    /// The stdio server: the harness's own, or for a sandboxed one, what
    /// the endpoint runs for it on this host.
    pub server: McpServer,
    /// The endpoint a sandboxed harness is given instead of `server`.
    pub remote: Option<RemoteMcpServer>,
    /// Variables set on the harness process.
    pub env: Vec<(String, String)>,
    pub instructions: Instructions,
    cost: Arc<Mutex<Option<f64>>>,
}

impl Projection {
    /// The branch's own spend so far this turn, for its children's budget
    /// checks.
    pub fn observe_cost(&self, spent: f64) {
        let mut cost = lock(&self.cost);
        *cost = Some(cost.map_or(spent, |c| c.max(spent)));
    }

    /// Give a sandboxed harness `server` (the turn's endpoint) instead of
    /// the stdio server, and none of the variables or the plugin, which
    /// name this host's paths; its instructions say so.
    pub fn serve_remotely(&mut self, server: RemoteMcpServer) {
        self.remote = Some(server);
        self.env.clear();
        self.instructions.plugin_dir = None;
        self.instructions.text = format!("{SANDBOXED}\n\n{}", self.instructions.text);
    }
}

impl Drop for Projection {
    fn drop(&mut self) {
        let path = self.yard.store().token_path(&self.name);
        let ours = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<TokenFile>(&text).ok())
            .is_some_and(|file| file.token == self.token);
        if ours {
            branchyard_support::cleanup_file(&path);
        }
        self.yard.hub.unregister(&self.name, &self.token);
    }
}

/// Offer delegation to `record`'s turn if it was given any: issue a token
/// scoped to the branch, register the turn, and describe what the harness
/// gets. A leaf (a branch that may not spawn) gets the same token, tools
/// and module, with a note on what it may do instead of the skill.
#[allow(clippy::expect_used, clippy::unwrap_in_result)] // ratchet: branchyard
pub(crate) fn project(
    yard: &Yard,
    record: &Record,
    options: &TaskOptions,
    budget: Budget,
    policy: Policy,
) -> Result<Option<Projection>, Error> {
    let Some(grant) = record.grant.as_ref() else {
        return Ok(None);
    };
    let spawns = grant.has_helpers();
    // The MCP tools it is shown follow what it was granted: delegation
    // with helpers, the artifact and scratch tools with somewhere to put
    // outputs (a result contract, or children to bind scratch areas to).
    let surface = Surface {
        delegation: spawns,
        storage: spawns || record.result_contract.is_some(),
    };
    let name = record.info.name.clone();
    let tools = tools(options)?;
    let store = yard.store();
    let dir = store.dir().to_path_buf();
    let python = dir.join("sdk").join("python");
    let plugin = dir.join("plugin");
    install(&python.join("branchyard.py"), PYTHON_MODULE)?;
    install(&python.join("branchyard_client.py"), PYTHON_CLIENT)?;
    if spawns {
        install_plugin(&plugin)?;
    }

    let token = new_token()?;
    let cost = Arc::new(Mutex::new(record.info.cost_usd));
    let context = Context {
        token: token.clone(),
        options: TaskOptions {
            budget,
            policy,
            ..options.clone()
        },
        cost: cost.clone(),
    };
    let socket = yard.hub.register(yard, &name, context)?;
    let root = yard.root.display().to_string();
    let mut env = vec![
        (ENV_ROOT.to_owned(), root.clone()),
        (ENV_BRANCH.to_owned(), name.clone()),
        (ENV_TOKEN.to_owned(), token.clone()),
        (
            "PYTHONPATH".to_owned(),
            prepend(&python, std::env::var_os("PYTHONPATH")),
        ),
    ];
    if let Some(by) = &tools.by {
        env.extend(by_env(by));
    }
    let projection = Projection {
        yard: yard.clone(),
        name: name.clone(),
        token: token.clone(),
        server: McpServer {
            name: SERVER_NAME.into(),
            command: tools.server[0].clone(),
            args: tools.server[1..]
                .iter()
                .cloned()
                .chain(["--root".into(), root, "--branch".into(), name.clone()])
                .collect(),
            env: vec![
                (ENV_TOKEN.into(), token.clone()),
                (ENV_SURFACE.into(), surface.render()),
            ],
        },
        remote: None,
        env,
        instructions: match spawns {
            true => Instructions {
                text: skill_with_references(
                    &plugin,
                    crate::placement::sandboxed(record.provider.as_ref()),
                ),
                plugin_dir: Some(plugin.display().to_string()),
                plugin_append: None,
            },
            false => Instructions {
                text: LEAF.trim().to_owned(),
                plugin_dir: None,
                plugin_append: None,
            },
        },
        cost,
    };
    let file = TokenFile {
        branch: name.clone(),
        token,
        broker: socket,
        pid: std::process::id(),
    };
    write_private(
        &store.token_path(&name),
        &serde_json::to_vec_pretty(&file).expect("a token file serializes"),
    )
    .map_err(|e| Error::State(format!("delegation token for {name}: {e}")))?;
    Ok(Some(projection))
}

/// `dir` first, then the inherited value of a `PATH`-like variable.
fn prepend(dir: &Path, inherited: Option<std::ffi::OsString>) -> String {
    let dir = dir.display().to_string();
    match inherited.map(|v| v.to_string_lossy().into_owned()) {
        Some(rest) if !rest.is_empty() => format!("{dir}:{rest}"),
        _ => dir,
    }
}

/// Write the plugin a Claude Code branch with helpers loads: the manifest,
/// the delegate skill and, beside it, the reference files its table names.
fn install_plugin(plugin: &Path) -> Result<(), Error> {
    let skill = plugin.join("skills").join("delegate");
    install(
        &plugin.join(".claude-plugin").join("plugin.json"),
        PLUGIN_MANIFEST,
    )?;
    install(&skill.join("SKILL.md"), SKILL)?;
    for (path, text) in references() {
        install(&skill.join(path), text)?;
    }
    Ok(())
}

/// Write `content` to `path` unless it is already there, through a
/// temporary file and a rename, so concurrent turns never see half a file.
fn install(path: &Path, content: &str) -> Result<(), Error> {
    if fs::read_to_string(path).is_ok_and(|current| current == content) {
        return Ok(());
    }
    let failed = |e: std::io::Error| Error::State(format!("install {}: {e}", path.display()));
    let dir = path
        .parent()
        .ok_or_else(|| Error::State(format!("install {}: it has no directory", path.display())))?;
    fs::create_dir_all(dir).map_err(failed)?;
    branchyard_support::fs::write_atomically(path, content.as_bytes(), None).map_err(failed)
}

/// Write `bytes` to `path`, readable only by this user.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    branchyard_support::cleanup_file(path);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.write_all(b"\n")
}

/// 256 random bits, hex encoded.
pub(crate) fn new_token() -> Result<String, Error> {
    use std::io::Read;
    let mut bytes = [0u8; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .map_err(|e| Error::State(format!("could not read /dev/urandom for a token: {e}")))?;
    Ok(hex::encode(bytes))
}

/// Compare without stopping at the first difference.
pub(crate) fn same_token(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// The token file in `root` holding `token`, if any. Every file is read and
/// compared in full.
pub(crate) fn find_token(root: &Path, token: &str) -> Option<TokenFile> {
    let dir = crate::state::dir(root).join("delegation");
    let mut found = None;
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Some(file) = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<TokenFile>(&text).ok())
        else {
            continue;
        };
        if same_token(&file.token, token) {
            found = Some(file);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_random_and_compared_in_full() {
        let a = new_token().unwrap();
        let b = new_token().unwrap();
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert!(same_token(&a, &a.clone()));
        assert!(!same_token(&a, &b));
        assert!(!same_token(&a, &a[..63]));
    }

    #[test]
    fn variable_names_survive_codexs_default_shell_filter() {
        for name in [ENV_TOKEN, ENV_BRANCH, ENV_ROOT, ENV_BY] {
            for word in ["KEY", "SECRET", "TOKEN"] {
                assert!(!name.contains(word), "{name}");
            }
        }
    }

    #[test]
    fn the_skill_has_frontmatter_and_the_text_drops_it() {
        assert!(SKILL.starts_with("---\nname: delegate\ndescription: "));
        let text = skill_text();
        assert!(!text.starts_with("---"));
        assert!(text.contains("by spawn"));
        let manifest: serde_json::Value = serde_json::from_str(PLUGIN_MANIFEST).unwrap();
        assert_eq!(manifest["name"], "branchyard");
    }

    #[test]
    fn the_plugin_carries_the_skill_and_every_reference_its_table_names() {
        let dir = tempfile::tempdir().unwrap();
        install_plugin(dir.path()).unwrap();
        let skill = dir.path().join("skills/delegate");
        assert_eq!(fs::read_to_string(skill.join("SKILL.md")).unwrap(), SKILL);
        let named = named_references(SKILL);
        assert!(named.len() >= 10, "{named:?}");
        for name in &named {
            let file = skill.join("references").join(name);
            assert!(
                file.is_file(),
                "the table names {name}, which is not installed"
            );
            let text = fs::read_to_string(&file).unwrap();
            assert!(text.starts_with("# Delegate reference: "), "{name}");
            assert!(text.contains("\nRead when: "), "{name}");
        }
        // Nothing is installed that the table does not name.
        let mut installed: Vec<String> = references()
            .iter()
            .map(|(path, _)| path.trim_start_matches("references/").to_owned())
            .collect();
        installed.sort();
        let mut named = named;
        named.sort();
        assert_eq!(installed, named);
    }

    /// The `references/NAME.md` files a skill text names.
    fn named_references(text: &str) -> Vec<String> {
        let mut names = Vec::new();
        for part in text.split("`references/").skip(1) {
            if let Some((name, _)) = part.split_once('`') {
                if name.ends_with(".md") && !names.iter().any(|n| n == name) {
                    names.push(name.to_owned());
                }
            }
        }
        names
    }

    #[test]
    fn instructions_name_where_the_references_are_installed() {
        let local = skill_with_references(Path::new("/y/plugin"), false);
        assert!(
            local.ends_with("are in `/y/plugin/skills/delegate/references`."),
            "{local}"
        );
        let sandbox = skill_with_references(Path::new("/y/plugin"), true);
        assert!(sandbox.contains("`helpers/delegate/references/` in your tools tree"));
        assert!(!sandbox.contains("/y/plugin"));
    }

    #[test]
    fn the_core_is_small_and_the_embedded_skill_is_the_file() {
        let embedded = branchyard_provision::skills::skill("delegate").unwrap();
        let on_disk = embedded
            .files
            .iter()
            .find(|(p, _)| *p == "SKILL.md")
            .unwrap()
            .1;
        assert_eq!(on_disk, SKILL);
        assert!(skill_text().len() < 8_000, "{}", skill_text().len());
    }

    /// Every section of the skill before it was split, and the file that
    /// holds it now. A section that moves is edited here; one that is lost
    /// fails this test.
    #[test]
    fn every_section_of_the_old_skill_still_has_a_home() {
        let homes: &[(&str, &str)] = &[
            ("# Delegating with Branchyard", "SKILL.md"),
            (
                "## An existing lead starts coworkers",
                "references/existing-lead-and-manager.md",
            ),
            ("## When to delegate", "SKILL.md"),
            (
                "## A managed code lead can delegate and land",
                "references/delegate-and-land.md",
            ),
            (
                "## Writing a child's prompt",
                "references/writing-prompts.md",
            ),
            (
                "## A managed lead coordinates code by hand",
                "references/spawn-wait-steer.md",
            ),
            ("## Choosing a harness", "references/choosing-a-harness.md"),
            (
                "## Commits and scratch files",
                "references/commands-and-finishing.md",
            ),
            (
                "## Before you finish",
                "references/commands-and-finishing.md",
            ),
            ("## With `by`", "references/commands-and-finishing.md"),
            ("## From a GitHub issue", "references/graph-issues-rigs.md"),
            (
                "## When one child needs another's work",
                "references/graph-issues-rigs.md",
            ),
            ("## In a rig", "references/graph-issues-rigs.md"),
            ("## Asking for a result", "references/result-contracts.md"),
            (
                "## Sharing results and asking your parent",
                "references/messaging-and-artifacts.md",
            ),
            ("## Relay a frozen result", "references/handoffs.md"),
            ("## With Python", "references/python-and-mcp.md"),
            ("## Without a shell", "references/python-and-mcp.md"),
            (
                "## Substrate setup and readiness",
                "references/operator-setup.md",
            ),
            (
                "## Native sandbox providers",
                "references/operator-setup.md",
            ),
        ];
        let embedded = branchyard_provision::skills::skill("delegate").unwrap();
        for (heading, file) in homes {
            let (_, text) = embedded.files.iter().find(|(p, _)| p == file).unwrap();
            assert!(
                text.lines().any(|line| line == *heading),
                "{heading:?} is not in {file}"
            );
        }
    }

    #[test]
    fn prepended_paths_keep_what_was_there() {
        assert_eq!(
            prepend(Path::new("/by"), Some("/usr/bin".into())),
            "/by:/usr/bin"
        );
        assert_eq!(prepend(Path::new("/by"), None), "/by");
        assert_eq!(prepend(Path::new("/by"), Some("".into())), "/by");
    }
}
