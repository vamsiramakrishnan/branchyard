//! Claude Code print mode over stream-json.
//!
//! Launches `claude -p` with stream-json input and output and
//! `--permission-prompt-tool stdio`, the same launch the Agent SDK uses. Frame
//! shapes follow the stdout protocol types the Agent SDK publishes
//! (`StdoutMessage` in `@anthropic-ai/claude-agent-sdk` 0.3.283, paired with
//! Claude Code 2.1.283): user messages in, `system`/`assistant`/`result`
//! messages out, and `control_request`/`control_response` frames for the
//! handshake, interrupts and `can_use_tool` permission prompts.
//!
//! MCP servers go in one `--mcp-config` argument as the JSON the Agent SDK
//! builds from its `mcpServers` option (`{"mcpServers": {name: {"type":
//! "stdio", command, args, env}}}`). Claude Code adds them to the servers it
//! already loads; it is not given `--strict-mcp-config`. A command line is
//! readable by every process on the host (`/proc/<pid>/cmdline`), so when
//! the caller gives [`Open::mcp_config_file`], a file already holding
//! [`mcp_config`], the argument is its path; Claude Code 2.1.283 reads a
//! path there as well as JSON. Without one, servers are passed inline only
//! when none has variables or headers, which may hold tokens; otherwise the
//! open is refused. HTTP and SSE servers are `{"type": "http" | "sse", url,
//! headers}` entries, which 2.1.283 connects to with those headers.
//!
//! Instructions arrive as a plugin (`--plugin-dir`), whose skills Claude Code
//! 2.1.283 lists in its `initialize` response as `<plugin>:<skill>`, or
//! else through `--append-system-prompt`. Neither touches the working tree.
//!
//! Resume passes `--resume <id>`; fork adds `--fork-session`. The session ID
//! arrives on `system/init` and is checked: a resume that comes back under a
//! different ID, or a fork that keeps the parent's, is a protocol violation,
//! never silently accepted.
//!
//! Steering writes another user message while the turn runs, as the Agent
//! SDK does with streaming input. Claude Code 2.1.283, checked against a
//! local stand-in API with no model call, queues it (`command_lifecycle`
//! `queued`, reported as [`Event::SteerAccepted`]) and delivers it before
//! its next model call: when the turn continues after a tool result, into
//! that same request, as a system reminder that the user sent a message
//! while it was working, and the turn's one `result` lists both messages
//! in `user_message_uuids`. When the turn would end without another model
//! call, the CLI runs the queued message right after as a follow-up with a
//! `result` of its own; the driver keeps the turn open until a `result`
//! has answered every steered message, so a steered turn still ends once.
//! An interrupt with steered messages still queued is sent with
//! `cancel_queued: true` (advertised as `interrupt_cancel_queued_v1`), so
//! they are cancelled rather than run after the interrupt; their
//! cancellation is [`Event::SteerRejected`]. So is an interrupt while the
//! turn's own message is acknowledged as queued but has not started
//! (`command_lifecycle` `queued`, not yet `started`), as when
//! it waits behind a notification on resume (below): its cancellation ends
//! the turn interrupted.
//!
//! Each user message the driver writes carries a `uuid`, and a `result`
//! lists the messages it answered in `user_message_uuids`. A result that
//! answers none of the turn's is a turn the CLI ran of its own: on
//! `--resume`, Claude Code 2.1.293 first runs a notification queued in the
//! earlier session (a stopped background task's `<task-notification>`) as
//! a turn with its own `result`. It is reported as a [`Event::Warning`]
//! with its cost, its text is not the turn's, and the turn goes on until
//! its own result (`tests/fixtures/claude-code-2.1.293-resume-notification.jsonl`).
//! With no turn in flight, a result that answers none of the driver's
//! messages is such a turn too (the CLI runs a background task's
//! notification after the turn ended), recorded the same way; one that
//! answers a message of the driver's, or names none from a CLI that never
//! names them, is a protocol violation.
//! A result naming no message is the turn's for a CLI that names none,
//! but once the CLI has acknowledged the turn's message as queued, one
//! before that message starts is also a turn of the CLI's own.
//! Only a turn cycle's first `assistant` frame names the message it
//! answers (`user_message_uuid`); the frames after a tool call name none
//! and belong to the message last named or last `started`, until the
//! cycle's `result`. A message queued behind a cycle that calls a tool is
//! `started` at the tool result and joins that cycle, whose later frames
//! are then its own (the shape of
//! `tests/fixtures/claude-code-2.1.283-steer-tool-boundary.jsonl`).
//!
//! A turn ends only on a definite signal: a `result` that answers its
//! message (and every steered one), or `command_lifecycle` `completed` or
//! `cancelled` for its message with no `result` answering it, once no
//! cycle of its messages is still running. A foreign result's
//! `queued_turn_count` is not one: Claude Code 2.1.283 reports 0 with a
//! steered message queued and then runs it
//! (`tests/fixtures/claude-code-2.1.283-steer-follow-up.jsonl`), and on
//! resume the prompt queued behind a notification runs the same way.
//!
//! A turn whose result comes while background tasks of the CLI's own still
//! run (`background_tasks_changed` non-empty: a `Bash` command with
//! `run_in_background`, a monitor, a subagent) is held open, with a
//! [`Event::Warning`] saying so: ending it would close the session, which
//! stops them. Claude Code runs a cycle of its own on each task's
//! notification once it ends; during the hold every cycle is the turn's,
//! its text, tool calls and cost included, and the turn ends once every
//! task that ended has had its notification answered
//! (`tests/fixtures/claude-code-2.1.293-background-hold.jsonl`, rebuilt
//! from the recorded frames). The CLI echoes each notification it runs as
//! a `user` frame with a `uuid` of its own and the task's `<task-id>`, and
//! the `result` of the cycle that ran it lists that uuid in
//! `user_message_uuids`: that marks the task answered, whichever cycle it
//! started or joined (`tests/fixtures/claude-code-2.1.293-hold-*.jsonl`).
//! A task that ended before the turn's result holds it the same way until
//! a result lists its notification: the CLI runs it in a cycle after the
//! result, unless it joined the turn's own cycle at a tool boundary, whose
//! result then lists it
//! (`tests/fixtures/claude-code-2.1.293-hold-ended-task.jsonl`,
//! `tests/fixtures/claude-code-2.1.293-ended-task-joined.jsonl`).
//! An interrupt ends the hold and the turn keeps the outcome it was held
//! with: the CLI's answer ends it when no cycle runs, else the result of
//! the cycle it stopped does; the CLI agreeing to end its session ends it
//! the same way. A turn that ends with background tasks still running
//! says which in a warning. A turn that hit a limit of the CLI's own, or
//! was interrupted, is not held.
//!
//! Closing the session sends the `end_session` control request before the
//! input closes. Claude Code 2.1.293 does not exit when its input closes
//! while a background task of its own runs (a `Bash` command with
//! `run_in_background`, a monitor, a subagent): it waits for the task,
//! runs another model turn on the task's notification, and only then
//! exits. `end_session` makes it stop those tasks (`task_updated` with
//! `killed`, `task_notification` with `stopped`) and exit at once, checked
//! against the real CLI (`tests/fixtures/claude-code-2.1.293-*`).
//!
//! Live cost: each `assistant` frame carries the usage of the model call
//! it came from. The driver reports each call once, as it grows, as a
//! per-call [`Usage`] with the model's name and no cost, so a consumer
//! can price the turn while it runs; the frame's output count is the one
//! streamed so far, so the estimate runs low until the `result`, whose
//! cumulative `total_cost_usd` replaces it.
//!
//! Every message type Claude Code 2.1.293 prints is mapped or ignored on
//! purpose (`receive` and `system` below give each its reason); only a
//! type it did not print is [`Event::Unrecognized`].

use std::collections::{HashMap, HashSet};

use serde_json::json;

use crate::target;

use crate::{
    frame, parse, Capabilities, Driver, Event, Frame, HarnessTask, Instructions, LaunchSpec,
    McpServer, NativeSession, Open, Opened, Output, PermissionDecision, PermissionKey,
    PermissionRequest, Rejected, RemoteMcpServer, SessionMode, Submitted, TurnOutcome, Turns,
    Usage, Value,
};

#[derive(Debug)]
enum Pending {
    Initialize,
    Interrupt(u64),
    EndSession,
}

/// The usage of one model call reported so far: its message ID and its
/// token counts as last reported.
#[derive(Debug, Default)]
struct Call {
    id: String,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cache_write_1h: u64,
}

/// The permission mode every session runs in. In `default` a tool call is
/// approved by a native allow rule or decided by Branchyard, never by the
/// mode itself.
const PERMISSION_MODE: &str = "default";

/// The tool a Bash call that asks to run outside Claude Code's sandbox
/// (`dangerouslyDisableSandbox: true` in its input, the request's
/// `decision_reason_type` `sandboxOverride`) is reported as, so a rule that
/// allows `Bash` does not allow leaving the sandbox; only a policy that
/// allows everything, or one that names it, does. Allowed, the command
/// runs unsandboxed (Claude Code 2.1.318, 4 November 2026).
pub const UNSANDBOXED_BASH: &str = "Bash:unsandboxed";

/// The tool name Branchyard reports for a `can_use_tool` request: the
/// harness's own, or [`UNSANDBOXED_BASH`] for a Bash call that asks to
/// leave the sandbox.
fn reported_tool(request: &Value) -> String {
    let tool = request["tool_name"].as_str().unwrap_or_default();
    let unsandboxed = request["input"]["dangerouslyDisableSandbox"] == true
        || request["decision_reason_type"] == "sandboxOverride";
    match (tool, unsandboxed) {
        ("Bash", true) => UNSANDBOXED_BASH.to_owned(),
        _ => tool.to_owned(),
    }
}

/// The tool `--json-schema` adds, which the model calls with its answer.
const STRUCTURED_OUTPUT: &str = "StructuredOutput";

/// The callback ID of the `PreToolUse` hook registered at `initialize`.
/// Hooks run before a settings file's allow rules and before the permission
/// mode, so every tool call reaches it, including the ones an allow rule in
/// the user's or the repository's settings would approve on their own.
const PRE_TOOL_USE_HOOK: &str = "branchyard-pre-tool-use";

/// The hook's answer for every call: `ask`. Claude Code then sends the call
/// to Branchyard as a `can_use_tool` request, which the policy decides. It
/// does not loosen anything: a native deny rule or another hook's deny still
/// refuses the call first (verified against Claude Code 2.1.317 on 3
/// November 2026, `docs/harness-integration.md`).
fn pre_tool_use_answer(request_id: &str) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": {
                "hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "ask"},
            },
        },
    })
}

/// A Claude Code stream-json session.
#[derive(Debug)]
pub struct ClaudeCode {
    command: Vec<String>,
    /// The session's working directory, for the paths of tool targets.
    cwd: String,
    /// The session asked for a structured answer (`Open::json_schema`), so
    /// the CLI's `StructuredOutput` tool is allowed without the policy.
    structured: bool,
    mode: Option<SessionMode>,
    ready: bool,
    session: Option<NativeSession>,
    next_request: u64,
    pending: HashMap<String, Pending>,
    permissions: HashMap<String, Value>,
    turns: Turns,
    /// The client UUID stamped on the turn in flight, and whether the CLI has
    /// acknowledged it.
    turn_uuid: Option<(String, bool)>,
    /// The CLI started a turn cycle with the turn's own message. Until it
    /// does, the message waits in the CLI's queue, as on resume behind a
    /// notification the CLI runs first.
    turn_started: bool,
    /// The CLI is done with the turn's own message, and the outcome the
    /// turn ends with once no steered message is left to answer: a
    /// `result` answered it, or the CLI reported it `completed` or
    /// `cancelled` with none answering it. With it, a warning to give
    /// when the turn ends: that the CLI completed the message with no
    /// result answering it, kept while a cycle it joined runs, and dropped
    /// if that cycle's result answers it after all.
    turn_done: Option<(TurnOutcome, Option<String>)>,
    /// The user message the CLI's current turn cycle answers, as the last
    /// frame that named one, or the last of ours `started`, said. Only a
    /// cycle's first `assistant` frame names it; the frames after a tool
    /// call do not.
    answering: Option<String>,
    /// Every user message the driver has written this session, the turns'
    /// and the steered ones.
    sent: HashSet<String>,
    /// The CLI names the messages a frame answers (`user_message_uuid`,
    /// `user_message_uuids`, `command_lifecycle`): Claude Code 2.1.283 and
    /// later do, earlier ones do not.
    names_messages: bool,
    interrupting: bool,
    /// Steered messages of the turn in flight that no `result` has answered
    /// yet and the CLI has not cancelled.
    steers: Vec<Steer>,
    next_steer: u64,
    /// The model call whose usage was reported last.
    call: Option<Call>,
    /// The last event of the turn in flight was assistant text, so another
    /// text block starts a new paragraph.
    after_text: bool,
    /// The CLI's background tasks running now, as `background_tasks_changed`
    /// last listed them.
    background: Vec<HarnessTask>,
    /// The turn's result came while background tasks ran: the turn is held
    /// open, and every cycle the CLI runs is the turn's, until they have
    /// finished and the cycle on their notification has its result.
    held: bool,
    /// Background tasks that ended during the turn or its hold, in order,
    /// whose notification no cycle's result has answered yet.
    ended: Vec<String>,
    /// The notifications the CLI echoed as `user` frames this turn: each
    /// message's uuid and the tasks it reports.
    notifications: HashMap<String, Vec<String>>,
    /// Background tasks whose notification a cycle's result has answered,
    /// so a later report of their ending waits for nothing.
    answered: HashSet<String>,
    /// Background tasks the model stopped (`TaskStop`, `KillShell`, whose
    /// call succeeded): their ending owes no cycle on a notification.
    stopping: HashSet<String>,
    /// The model's calls to stop a background task whose result has not
    /// come back: each call's id and the task it names. A call that fails
    /// (denied, or naming no such task) stops nothing.
    stop_calls: HashMap<String, String>,
    /// A cycle has started since the hold began or since the last result
    /// during it: the CLI echoed a notification or the model answered.
    cycle_started: bool,
    /// The results of cycles run while the turn was held.
    held_answers: u32,
    /// The outcome the held turn had when Branchyard interrupted it: the
    /// turn ends with it, not as interrupted.
    cut: Option<TurnOutcome>,
    /// The CLI agreed to end its session: a held turn ends with it.
    ending: bool,
}

/// One steered user message.
#[derive(Debug)]
struct Steer {
    number: u64,
    uuid: String,
    accepted: bool,
    /// The CLI started a turn cycle with it.
    started: bool,
}

impl ClaudeCode {
    /// `command` is the executable and any fixed leading arguments, usually
    /// `["claude"]`.
    pub fn new(command: Vec<String>) -> Self {
        Self {
            command,
            cwd: String::new(),
            mode: None,
            ready: false,
            session: None,
            next_request: 0,
            pending: HashMap::new(),
            permissions: HashMap::new(),
            turns: Turns::default(),
            turn_uuid: None,
            turn_started: false,
            turn_done: None,
            answering: None,
            sent: HashSet::new(),
            names_messages: false,
            structured: false,
            interrupting: false,
            steers: Vec::new(),
            next_steer: 0,
            call: None,
            after_text: false,
            background: Vec::new(),
            held: false,
            ended: Vec::new(),
            notifications: HashMap::new(),
            answered: HashSet::new(),
            stopping: HashSet::new(),
            stop_calls: HashMap::new(),
            held_answers: 0,
            cycle_started: false,
            cut: None,
            ending: false,
        }
    }

    /// `command_lifecycle` for the turn's own message: started is the CLI
    /// running it, in a cycle of its own or one it joins, whose frames are
    /// then the turn's. Completed, cancelled, discarded or refused with no
    /// `result` answering it, no `result` will: the turn ends there, once
    /// a cycle of its messages still running has its result and every
    /// steered message is answered. It ends interrupted when Branchyard
    /// asked, failed when the message was dropped, and completed, with a
    /// warning, when the CLI says it completed.
    fn turn_lifecycle(&mut self, uuid: &str, state: &str) -> Vec<Event> {
        if self.turn_uuid.as_ref().is_none_or(|(own, _)| own != uuid) {
            return Vec::new();
        }
        match state {
            "started" => {
                self.turn_started = true;
                self.answering = Some(uuid.to_owned());
                Vec::new()
            }
            "completed" | "cancelled" | "discarded" | "refused" if self.turn_done.is_none() => {
                let Some(turn) = self.turns.active else {
                    return Vec::new();
                };
                let mut warning = None;
                let outcome = match state {
                    "completed" => {
                        warning = Some(
                            "Claude Code reported the turn's message completed with no result \
                             answering it"
                                .to_owned(),
                        );
                        TurnOutcome::Completed
                    }
                    _ => TurnOutcome::Failed {
                        message: match self.turn_started {
                            true => format!(
                                "Claude Code reported the turn's message {state} with no result \
                                 answering it"
                            ),
                            false => format!(
                                "Claude Code reported the turn's message {state} before it ran"
                            ),
                        },
                    },
                };
                // A cycle of ours still running ends at its result, which
                // may still answer the message.
                if self.cycle_running() {
                    self.turn_done = Some((outcome, warning));
                    return Vec::new();
                }
                self.turn_done = Some((outcome, None));
                let mut events: Vec<Event> = warning
                    .into_iter()
                    .map(|message| Event::Warning { message })
                    .collect();
                // Steered messages queued behind a dropped message are
                // dropped with it; behind a completed one they still run.
                if state != "completed" {
                    events.extend(std::mem::take(&mut self.steers).into_iter().map(|steer| {
                        Event::SteerRejected {
                            turn,
                            steer: steer.number,
                            reason: format!("Claude Code reported the turn's message {state}"),
                        }
                    }));
                }
                events.extend(self.settle());
                events
            }
            _ => Vec::new(),
        }
    }

    /// A turn cycle answering one of the turn's messages runs and has not
    /// had its `result` yet.
    fn cycle_running(&self) -> bool {
        self.answering
            .as_deref()
            .is_some_and(|uuid| self.ours(uuid))
    }

    /// End the turn if the CLI is done with its message, no cycle of its
    /// messages still runs, and no steered message is left to answer;
    /// unless background tasks still run, or the cycle on the notification
    /// of one that ended is still to come: then the turn is held open
    /// (see [`ClaudeCode::holds`]).
    fn settle(&mut self) -> Vec<Event> {
        if !self.steers.is_empty() || self.cycle_running() || self.turns.active.is_none() {
            return Vec::new();
        }
        if self.holds() {
            if std::mem::replace(&mut self.held, true) {
                return Vec::new();
            }
            let message = match self.background.is_empty() {
                false => format!(
                    "Claude Code answered the turn with background tasks still running ({}); \
                     the turn is held open until they finish and Claude Code has answered \
                     their notification",
                    tasks(&self.background)
                ),
                true => format!(
                    "Claude Code answered the turn before answering the notification of \
                     background tasks that ended ({}); the turn is held open until it has",
                    self.ended.join(", ")
                ),
            };
            return vec![Event::Warning { message }];
        }
        let Some((outcome, warning)) = self.turn_done.take() else {
            return Vec::new();
        };
        let Some(turn) = self.turns.end() else {
            return Vec::new();
        };
        let cut = self.cut.take();
        self.end_turn();
        // An interrupt that cut a hold keeps the outcome the turn was held
        // with, whatever the cycle it stopped ended with.
        let outcome = match (std::mem::take(&mut self.interrupting), cut) {
            (true, Some(held)) => held,
            (true, None) => TurnOutcome::Interrupted,
            (false, _) => outcome,
        };
        let mut events: Vec<Event> = warning
            .into_iter()
            .map(|message| Event::Warning { message })
            .collect();
        if !self.background.is_empty() {
            events.push(Event::Warning {
                message: format!(
                    "the turn ended with Claude Code's background tasks still running, which \
                     ending its session stops: {}",
                    tasks(&self.background)
                ),
            });
        }
        events.push(Event::TurnEnded { turn, outcome });
        events
    }

    /// Whether the turn, which the CLI is done with, is held open for its
    /// background work: while background tasks run, or a cycle on the
    /// notification of one that ended, during the hold or before the
    /// turn's result, is still to come. Not once
    /// Branchyard has asked for an interrupt (a cancel, or the turn's
    /// limits), nor once the CLI agreed to end its session, nor when the
    /// turn hit a limit of the CLI's own or was interrupted.
    fn holds(&self) -> bool {
        let held_outcome = self.turn_done.as_ref().is_some_and(|(outcome, _)| {
            !matches!(
                outcome,
                TurnOutcome::LimitReached { .. } | TurnOutcome::Interrupted
            )
        });
        held_outcome
            && !self.interrupting
            && !self.ending
            && (!self.ended.is_empty() || !self.background.is_empty())
    }

    /// Whether the turn in flight is held open after its result for
    /// background tasks the CLI still reports running.
    fn held_for_tasks(&self) -> bool {
        self.held && !self.background.is_empty()
    }

    /// A background task ended, as `task_updated` or `task_notification`
    /// reports it: the CLI runs its notification, in the cycle running
    /// then if it reaches a tool boundary, else in a cycle of its own
    /// after, which the turn waits for, even when the task ended before
    /// the turn's result. A task the model stopped, or the CLI reports
    /// `killed` or `stopped`, gets no such cycle: Claude Code 2.1.293 runs
    /// none for a task `TaskStop` ended (round 5's `compete` meta waited
    /// for one until the hold's cap), so it is answered as it ends.
    fn task_ended(&mut self, task_id: &str, status: &str) {
        if self.stopping.remove(task_id) || matches!(status, "killed" | "stopped") {
            self.ended.retain(|id| id != task_id);
            self.answered.insert(task_id.to_owned());
            return;
        }
        let known = self.ended.iter().any(|id| id == task_id) || self.answered.contains(task_id);
        let running = self.background.iter().any(|t| t.task_id == task_id);
        if self.turns.active.is_some() && !known && running {
            self.ended.push(task_id.to_owned());
        }
    }

    /// Whether the held turn waits only for the cycle on the notification
    /// of tasks that ended: none runs, and no cycle has started since the
    /// hold began or the last cycle's result.
    fn awaiting_cycle(&self) -> bool {
        self.held
            && self.background.is_empty()
            && !self.ended.is_empty()
            && !self.cycle_started
            && !self.cycle_running()
    }

    /// Forget the turn that just ended.
    fn end_turn(&mut self) {
        self.turn_uuid = None;
        self.turn_started = false;
        self.turn_done = None;
        self.answering = None;
        self.call = None;
        self.after_text = false;
        self.held = false;
        self.ended.clear();
        self.notifications.clear();
        self.answered.clear();
        self.stopping.clear();
        self.stop_calls.clear();
        self.cycle_started = false;
        self.held_answers = 0;
        self.cut = None;
    }

    /// `command_lifecycle` for a steered message: queued is its
    /// acceptance; started is the CLI running it, in a cycle of its own or
    /// the turn's, whose frames are then the turn's; cancelled, discarded
    /// and refused drop it undelivered, which ends the turn if the CLI was
    /// done with the rest.
    fn steer_lifecycle(&mut self, uuid: &str, state: &str) -> Vec<Event> {
        let Some(turn) = self.turns.active else {
            return Vec::new();
        };
        let Some(at) = self.steers.iter().position(|s| s.uuid == uuid) else {
            return Vec::new();
        };
        match state {
            "queued" if !self.steers[at].accepted => {
                self.steers[at].accepted = true;
                vec![Event::SteerAccepted {
                    turn,
                    steer: self.steers[at].number,
                }]
            }
            "started" => {
                self.steers[at].started = true;
                self.answering = Some(uuid.to_owned());
                Vec::new()
            }
            "cancelled" | "discarded" | "refused" => {
                let steer = self.steers.remove(at);
                let mut events = vec![Event::SteerRejected {
                    turn,
                    steer: steer.number,
                    reason: format!("Claude Code reported the message {state}"),
                }];
                events.extend(self.settle());
                events
            }
            _ => Vec::new(),
        }
    }

    fn control_request(&mut self, pending: Pending, request: Value) -> Frame {
        self.next_request += 1;
        let id = format!("branchyard-{}", self.next_request);
        let request = json!({"type": "control_request", "request_id": id, "request": request});
        self.pending.insert(id, pending);
        frame(&request)
    }

    fn control_response(&mut self, message: &Value) -> Output {
        let response = &message["response"];
        let id = response["request_id"].as_str().unwrap_or_default();
        let success = response["subtype"] == "success";
        let error = response["error"]
            .as_str()
            .unwrap_or("unspecified error")
            .to_owned();
        match self.pending.remove(id) {
            Some(Pending::Initialize) if success => {
                self.ready = true;
                Output::event(Event::Ready)
            }
            Some(Pending::Initialize) => Output::event(Event::OpenFailed {
                reason: format!("initialize failed: {error}"),
            }),
            Some(Pending::Interrupt(turn)) => {
                let mut events = vec![match success {
                    true => Event::InterruptAcknowledged { turn },
                    false => Event::Warning {
                        message: format!("interrupt failed: {error}"),
                    },
                }];
                // A held turn with no cycle running has nothing for the
                // interrupt to stop: its answer ends the hold, with the
                // outcome the turn was held with.
                if self.held && self.turns.active == Some(turn) {
                    events.extend(self.settle());
                }
                Output {
                    events,
                    frames: Vec::new(),
                }
            }
            Some(Pending::EndSession) if success => {
                self.ending = true;
                Output {
                    events: self.settle(),
                    frames: Vec::new(),
                }
            }
            Some(Pending::EndSession) => Output::event(Event::Warning {
                message: format!("Claude Code refused to end its session: {error}"),
            }),
            None => Output::event(Event::ProtocolViolation {
                detail: format!("control response for unknown request {id:?}"),
            }),
        }
    }

    fn control_request_received(&mut self, message: &Value) -> Output {
        let id = message["request_id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let request = &message["request"];
        let subtype = request["subtype"].as_str().unwrap_or_default();
        // The schema's own tool records the answer and touches nothing:
        // allowed without asking the policy, as it exists only when this
        // session asked for a structured answer.
        if subtype == "can_use_tool"
            && !id.is_empty()
            && request["tool_name"] == STRUCTURED_OUTPUT
            && self.structured
        {
            let reply = json!({
                "type": "control_response",
                "response": {"subtype": "success", "request_id": id,
                    "response": {"behavior": "allow", "updatedInput": request["input"]}},
            });
            return Output {
                events: Vec::new(),
                frames: vec![frame(&reply)],
            };
        }
        if subtype == "can_use_tool" && !id.is_empty() {
            let input = request["input"].clone();
            self.permissions.insert(id.clone(), input.clone());
            return Output::event(Event::PermissionRequested {
                turn: self.turns.active,
                request: PermissionRequest {
                    key: PermissionKey(id),
                    tool: reported_tool(request),
                    input,
                },
            });
        }
        if subtype == "hook_callback" && request["callback_id"] == PRE_TOOL_USE_HOOK {
            return Output {
                events: Vec::new(),
                frames: vec![frame(&pre_tool_use_answer(&id))],
            };
        }
        // SDK MCP servers, dialogs and other hooks are not part of this
        // profile. Answer so the CLI does not wait forever.
        let reply = json!({
            "type": "control_response",
            "response": {
                "subtype": "error",
                "request_id": id,
                "error": format!("branchyard does not handle {subtype:?} requests"),
            },
        });
        Output {
            events: vec![Event::UnsupportedRequest {
                method: format!("control_request/{subtype}"),
            }],
            frames: vec![frame(&reply)],
        }
    }

    fn system(&mut self, message: &Value) -> Output {
        let subtype = message["subtype"].as_str().unwrap_or_default();
        let text = |field: &str| message[field].as_str().unwrap_or_default().to_owned();
        match subtype {
            "init" => self.init(message),
            "api_retry" => Output::event(Event::Warning {
                message: format!(
                    "API retry {} of {}",
                    message["attempt"].as_u64().unwrap_or(0),
                    message["max_retries"].as_u64().unwrap_or(0)
                ),
            }),
            // A shell command, subagent or monitor of the CLI's own; also
            // reported for a foreground command, with `is_backgrounded`
            // false.
            "task_started" => Output::event(Event::HarnessTaskStarted {
                task: task(message),
                background: message["is_backgrounded"] == true,
            }),
            "task_notification" => {
                self.task_ended(&text("task_id"), &text("status"));
                Output::event(Event::HarnessTaskEnded {
                    task_id: text("task_id"),
                    status: text("status"),
                    summary: message["summary"].as_str().map(str::to_owned),
                })
            }
            "background_tasks_changed" => {
                let running: Vec<HarnessTask> = message["tasks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(task)
                    .collect();
                self.background = running.clone();
                let mut events = vec![Event::BackgroundTasks { running }];
                // Tasks gone with no word of their ending leave nothing
                // for the hold to wait for.
                if self.held {
                    events.extend(self.settle());
                }
                Output {
                    events,
                    frames: Vec::new(),
                }
            }
            // A step of a task whose start and end are reported; one that
            // ends a background task during the hold says a cycle on its
            // notification is coming.
            "task_updated" => {
                let status = message["patch"]["status"].as_str().unwrap_or_default();
                if matches!(status, "completed" | "failed" | "killed" | "stopped") {
                    self.task_ended(&text("task_id"), status);
                }
                Output::default()
            }
            // The model is producing (thinking) tokens, or a hook or the
            // CLI itself is busy: alive, with nothing else to say.
            "thinking_tokens" | "status" | "hook_started" | "hook_progress" | "hook_response" => {
                Output::event(Event::Progress {
                    turn: self.turns.active,
                })
            }
            // The model changed under the turn: worth a line in the log.
            "model_fallback" | "model_refusal_fallback" | "model_consent_fallback" => {
                Output::event(Event::Warning {
                    message: format!(
                        "Claude Code switched models ({subtype}){}",
                        message["model"]
                            .as_str()
                            .map(|m| format!(" to {m}"))
                            .unwrap_or_default()
                    ),
                })
            }
            "api_error" => Output::event(Event::Warning {
                message: format!(
                    "API error{}",
                    message["error"]
                        .as_str()
                        .map(|e| format!(": {e}"))
                        .unwrap_or_default()
                ),
            }),
            // Ignored on purpose, each for its reason:
            // - task_progress: steps of a task whose start and end are
            //   reported above;
            // - task_summary and post_turn_summary: the CLI's own one-line
            //   summaries for its UI; the turn's text and result say more;
            // - vcs_state_changed: the CLI saw the repository change, which
            //   Branchyard reads for itself;
            // - compact_boundary and microcompact_boundary: the CLI trimmed
            //   its context, which changes nothing Branchyard tracks;
            // - session_state_changed, session_metadata,
            //   session_title_changed, commands_changed, notification,
            //   informational, local_command, turn_duration,
            //   stop_hook_summary, files_persisted, permission_denied and
            //   away_summary: UI state of an interactive session.
            "task_progress"
            | "task_summary"
            | "post_turn_summary"
            | "vcs_state_changed"
            | "compact_boundary"
            | "microcompact_boundary"
            | "session_state_changed"
            | "session_metadata"
            | "session_title_changed"
            | "commands_changed"
            | "notification"
            | "informational"
            | "local_command"
            | "turn_duration"
            | "stop_hook_summary"
            | "files_persisted"
            | "permission_denied"
            | "away_summary" => Output::default(),
            other => Output::event(Event::Unrecognized {
                kind: format!("system/{other}"),
            }),
        }
    }

    /// Usage of the model call `message` came from, once per call and
    /// only as it grows: the token counts added since the call's last
    /// report, with no cost.
    fn call_usage(&mut self, message: &Value) -> Option<Event> {
        let turn = self.turns.active?;
        let id = message["id"].as_str()?;
        let usage = &message["usage"];
        if !usage.is_object() {
            return None;
        }
        let count = |field: &str| usage[field].as_u64().unwrap_or(0);
        let one_hour = usage["cache_creation"]["ephemeral_1h_input_tokens"]
            .as_u64()
            .unwrap_or(0);
        let now = Call {
            id: id.to_owned(),
            input: count("input_tokens"),
            output: count("output_tokens"),
            cache_read: count("cache_read_input_tokens"),
            cache_write: count("cache_creation_input_tokens").saturating_sub(one_hour),
            cache_write_1h: one_hour,
        };
        let before = match self.call.take() {
            Some(call) if call.id == now.id => call,
            _ => Call::default(),
        };
        let added = |now: u64, before: u64| Some(now.saturating_sub(before));
        let usage = Usage {
            cumulative: false,
            input_tokens: added(now.input, before.input),
            output_tokens: added(now.output, before.output),
            cached_input_tokens: added(now.cache_read, before.cache_read),
            cost_usd: None,
            cache_write_tokens: added(now.cache_write, before.cache_write),
            cache_write_1h_tokens: added(now.cache_write_1h, before.cache_write_1h),
            model: message["model"].as_str().map(str::to_owned),
        };
        let grew = [
            usage.input_tokens,
            usage.output_tokens,
            usage.cached_input_tokens,
            usage.cache_write_tokens,
            usage.cache_write_1h_tokens,
        ]
        .iter()
        .any(|n| n.unwrap_or(0) > 0);
        self.call = Some(now);
        grew.then_some(Event::UsageObserved {
            turn: Some(turn),
            usage,
        })
    }

    fn init(&mut self, message: &Value) -> Output {
        let Some(session) = message["session_id"].as_str().and_then(NativeSession::new) else {
            return Output::event(Event::ProtocolViolation {
                detail: "system/init without a usable session_id".into(),
            });
        };
        // The mode the session runs in decides which calls Claude Code
        // approves without asking: anything but `default` would let some
        // through that Branchyard never sees.
        match message["permissionMode"].as_str() {
            Some(PERMISSION_MODE) => {}
            other => {
                return Output::event(Event::ProtocolViolation {
                    detail: format!(
                        "the session started in permission mode {}, not {PERMISSION_MODE}, so \
                         Claude Code could approve tool calls without asking Branchyard",
                        other.map_or("(none reported)".to_owned(), |mode| format!("{mode:?}"))
                    ),
                })
            }
        }
        if let Some(known) = &self.session {
            // The CLI repeats init on later turns of the same session.
            return if *known == session {
                Output::default()
            } else {
                Output::event(Event::ProtocolViolation {
                    detail: format!("session changed from {known} to {session}"),
                })
            };
        }
        let forked_from = match &self.mode {
            Some(SessionMode::Resume(expected)) if *expected != session => {
                return Output::event(Event::ProtocolViolation {
                    detail: format!("resume of {expected} started session {session} instead"),
                })
            }
            Some(SessionMode::Fork(parent)) if *parent == session => {
                return Output::event(Event::ProtocolViolation {
                    detail: format!("fork of {parent} kept the parent's session ID"),
                })
            }
            Some(SessionMode::Fork(parent)) => Some(parent.clone()),
            _ => None,
        };
        self.session = Some(session.clone());
        Output::event(Event::SessionStarted {
            session,
            forked_from,
        })
    }

    /// Record the CLI's first acknowledgment of the turn in flight.
    fn acknowledge(&mut self, uuid: Option<&str>) -> Option<Event> {
        let (expected, acknowledged) = self.turn_uuid.as_mut()?;
        if *acknowledged || uuid != Some(expected.as_str()) {
            return None;
        }
        *acknowledged = true;
        self.names_messages = true;
        Some(Event::TurnAccepted {
            turn: self.turns.active?,
            native: Some(expected.clone()),
        })
    }

    fn assistant(&mut self, message: &Value) -> Output {
        let named = message["user_message_uuid"].as_str();
        let mut events: Vec<_> = self.acknowledge(named).into_iter().collect();
        self.cycle_started |= self.held;
        if let Some(uuid) = named {
            self.turn_started |= self.turn_uuid.as_ref().is_some_and(|(own, _)| own == uuid);
            self.answering = Some(uuid.to_owned());
        }
        let Some(turn) = self.turns.active else {
            return Output {
                events,
                frames: Vec::new(),
            };
        };
        // A turn the CLI runs of its own (`harness_turn`) says nothing in
        // this one, though its model calls still cost; nor do the frames
        // after its tool calls, which name no message.
        let own = self.answering.as_deref().is_none_or(|uuid| self.ours(uuid));
        for block in message["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|_| own)
        {
            match block["type"].as_str() {
                Some("text") => {
                    let text = block["text"].as_str().unwrap_or_default();
                    // Each frame is a whole block, not a fragment of one:
                    // a block after a block is a new paragraph.
                    let text = match self.after_text {
                        true => format!("\n\n{text}"),
                        false => text.to_owned(),
                    };
                    self.after_text = true;
                    events.push(Event::MessageDelta { turn, text });
                }
                Some("tool_use") => {
                    self.after_text = false;
                    self.stop_requested(block);
                    events.push(Event::ToolStarted {
                        turn,
                        call_id: block["id"].as_str().unwrap_or_default().to_owned(),
                        name: block["name"].as_str().unwrap_or_default().to_owned(),
                        target: target::from_input(
                            block["name"].as_str().unwrap_or_default(),
                            &block["input"],
                            &self.cwd,
                        ),
                    });
                }
                _ => {}
            }
        }
        events.extend(self.call_usage(&message["message"]));
        Output {
            events,
            frames: Vec::new(),
        }
    }

    /// Whether `uuid`, a user message a frame answers, is the turn in
    /// flight's or one of its steered messages. While the turn is held,
    /// every cycle the CLI runs is the turn's: the one on its background
    /// tasks' notification answers a message the CLI wrote itself.
    fn ours(&self, uuid: &str) -> bool {
        self.held
            || self.turn_uuid.as_ref().is_some_and(|(own, _)| own == uuid)
            || self.steers.iter().any(|s| s.uuid == uuid)
    }

    fn result(&mut self, message: &Value) -> Output {
        let mut events = Vec::new();
        // The turn cycle is over: the next names its message anew. During
        // the hold, it is the cycle on a notification the hold waited for,
        // or one the CLI ran on a message of ours first.
        self.answering = None;
        self.cycle_started = false;
        // Every message this result answered: several when steered
        // messages joined the turn. None named is a result from before
        // the CLI listed them, taken as the turn's, unless the CLI
        // acknowledged the turn's message, which it does only where it
        // lists them, and has not started it: then the result is a turn
        // of its own run first, such as a stopped task's notification.
        let answered: Option<Vec<&str>> = match message["user_message_uuids"].as_array() {
            Some(uuids) => Some(uuids.iter().filter_map(Value::as_str).collect()),
            None => message["user_message_uuid"].as_str().map(|uuid| vec![uuid]),
        };
        self.names_messages |= answered.is_some();
        self.notifications_answered(answered.as_deref());
        // With no turn in flight, a result is a turn the CLI ran of its
        // own, such as one on a background task's notification after the
        // turn ended, unless it answers a message of ours, or names none
        // where the CLI never names them: those are violations below.
        let foreign = match (&answered, self.turns.active) {
            (_, Some(_)) if self.held => false,
            (Some(answered), Some(_)) => !answered.iter().any(|u| self.ours(u)),
            (Some(answered), None) => !answered.iter().any(|u| self.sent.contains(*u)),
            (None, Some(_)) => self.queued_unstarted(),
            (None, None) => self.names_messages,
        };
        if foreign {
            let mut events = self.harness_turn(message, answered.as_deref());
            // The turn's message completed or was cancelled in this cycle
            // without its result naming it: nothing else will answer it.
            // The turn ends with the outcome its message's lifecycle gave,
            // not this result's, which is the CLI's own cycle's.
            events.extend(self.settle());
            return Output {
                events,
                frames: Vec::new(),
            };
        }
        let Some(turn) = self.turns.active else {
            return Output::event(Event::ProtocolViolation {
                detail: "result without a turn in flight".into(),
            });
        };
        if self.held {
            self.held_answers += 1;
        }
        let answered = answered.unwrap_or_default();
        self.steers.retain(|s| !answered.contains(&s.uuid.as_str()));
        events.push(Event::UsageObserved {
            turn: Some(turn),
            usage: usage(message),
        });
        // A structured answer becomes the turn's last fenced JSON block,
        // where a result contract reads the final answer from.
        if let Some(answer) = message.get("structured_output").filter(|v| !v.is_null()) {
            events.push(Event::MessageDelta {
                turn,
                text: format!("\n\n```json\n{answer}\n```\n"),
            });
        }
        let outcome = outcome(message, false);
        // Queued steered messages run as a follow-up the CLI starts itself:
        // the turn goes on until a result answers them, or the CLI drops
        // them.
        if !self.steers.is_empty() && outcome != TurnOutcome::Completed {
            events.push(Event::Warning {
                message: format!(
                    "part of the turn ended {outcome:?}; it goes on with steered input"
                ),
            });
        }
        self.turn_done = Some((outcome, None));
        events.extend(self.settle());
        Output {
            events,
            frames: Vec::new(),
        }
    }

    /// Mark the tasks whose notification a `result` answered: those the
    /// CLI's echo of each message it lists reported. A listed message that
    /// is neither ours nor an echoed notification answers the task that
    /// ended first, for a CLI that does not echo them; a result naming no
    /// message, every task that ended, as nothing tells which it answered.
    fn notifications_answered(&mut self, answered: Option<&[&str]>) {
        let Some(answered) = answered else {
            self.answered.extend(self.ended.drain(..));
            return;
        };
        for uuid in answered {
            let tasks = match self.notifications.remove(*uuid) {
                Some(tasks) => tasks,
                None if !self.sent.contains(*uuid) && !self.ended.is_empty() => {
                    vec![self.ended[0].clone()]
                }
                None => continue,
            };
            self.ended.retain(|id| !tasks.contains(id));
            self.answered.extend(tasks);
        }
    }

    /// A `user` frame from the CLI. A background task's notification it
    /// runs is echoed as one, under a uuid of its own that the result of
    /// the cycle running it lists, with the task's `<task-id>`: it is kept
    /// to mark the task answered then. Tool results, the other `user`
    /// frames, the assistant frames already account for, except whether
    /// a call to stop a background task succeeded.
    fn user(&mut self, message: &Value) {
        for block in message["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if block["type"] == "tool_result" {
                self.stop_answered(block);
            }
        }
        let Some(uuid) = message["uuid"].as_str() else {
            return;
        };
        if self.sent.contains(uuid) {
            return;
        }
        let content = &message["message"]["content"];
        let texts: Vec<&str> = match content.as_str() {
            Some(text) => vec![text],
            None => content
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|block| block["text"].as_str())
                .collect(),
        };
        let tasks: Vec<String> = texts.into_iter().flat_map(notified_tasks).collect();
        if !tasks.is_empty() {
            self.cycle_started |= self.held;
            self.notifications.insert(uuid.to_owned(), tasks);
        }
    }

    /// A tool call that stops a background task of the CLI's own:
    /// `TaskStop` (`task_id`) or the older `KillShell` (`shell_id`). It is
    /// trusted only once its result says it succeeded; see `stop_answered`.
    fn stop_requested(&mut self, block: &Value) {
        let input = &block["input"];
        let task = match block["name"].as_str() {
            Some("TaskStop") => input["task_id"].as_str().or(input["shell_id"].as_str()),
            Some("KillShell") => input["shell_id"].as_str(),
            _ => None,
        };
        if let (Some(call), Some(task)) = (block["id"].as_str(), task) {
            self.stop_calls.insert(call.to_owned(), task.to_owned());
        }
    }

    /// The result of a call to stop a background task. A stop that
    /// succeeded makes the task's ending owe no cycle, whether the CLI
    /// reported that ending before the result or reports it after; one
    /// that failed leaves the task running, its notification still owed.
    fn stop_answered(&mut self, block: &Value) {
        let Some(task) = block["tool_use_id"]
            .as_str()
            .and_then(|call| self.stop_calls.remove(call))
        else {
            return;
        };
        if block["is_error"] == true {
            return;
        }
        if self.ended.contains(&task) {
            self.ended.retain(|id| *id != task);
            self.answered.insert(task);
        } else {
            self.stopping.insert(task);
        }
    }

    /// The CLI acknowledged the turn's own message as queued and has not
    /// started it yet.
    fn queued_unstarted(&self) -> bool {
        !self.turn_started && self.turn_uuid.as_ref().is_some_and(|(_, ack)| *ack)
    }

    /// A `result` that answers none of the turn's messages: a turn the CLI
    /// ran of its own, such as the one Claude Code 2.1.293 runs on
    /// `--resume` for a notification queued in the earlier session (a
    /// stopped background task's `<task-notification>`), before the
    /// prompt. It is recorded and its cost counted; the turn in flight
    /// goes on until its own result or its message's lifecycle ends it.
    /// Its `queued_turn_count` never does: 0 there does not mean the
    /// turn's message will not run. `answered` is `None` for a result that
    /// names no message.
    fn harness_turn(&mut self, message: &Value, answered: Option<&[&str]>) -> Vec<Event> {
        self.call = None;
        let answering = match answered {
            None => "a message it did not name".to_owned(),
            Some([]) => "no message".to_owned(),
            Some(uuids) => uuids.join(", "),
        };
        vec![
            Event::UsageObserved {
                turn: self.turns.active,
                usage: usage(message),
            },
            Event::Warning {
                message: format!(
                    "Claude Code ran a turn of its own, answering {answering}, which ended {:?}; \
                     it is not the turn in flight",
                    outcome(message, false)
                ),
            },
        ]
    }
}

/// Session totals from `modelUsage`, which the SDK documents as the correct
/// accounting field: cumulative and covering subagents.
fn usage(message: &Value) -> Usage {
    let models: Vec<&Value> = message["modelUsage"]
        .as_object()
        .map(|m| m.values().collect())
        .unwrap_or_default();
    let sum = |field: &str| -> Option<u64> {
        if models.is_empty() {
            return None;
        }
        models.iter().map(|m| m[field].as_u64()).sum()
    };
    Usage {
        cumulative: true,
        input_tokens: sum("inputTokens"),
        output_tokens: sum("outputTokens"),
        cached_input_tokens: sum("cacheReadInputTokens"),
        cost_usd: message["total_cost_usd"].as_f64(),
        cache_write_tokens: sum("cacheCreationInputTokens"),
        ..Usage::default()
    }
}

/// The `<task-id>` of each `<task-notification>` in `text`.
fn notified_tasks(text: &str) -> Vec<String> {
    text.split("<task-notification>")
        .skip(1)
        .filter_map(|notification| {
            let (_, rest) = notification.split_once("<task-id>")?;
            let (id, _) = rest.split_once("</task-id>")?;
            Some(id.trim().to_owned()).filter(|id| !id.is_empty())
        })
        .collect()
}

/// `tasks` in a sentence: each one's description and ID.
fn tasks(tasks: &[HarnessTask]) -> String {
    tasks
        .iter()
        .map(|t| format!("{:?} ({})", t.description, t.task_id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A task as `task_started` and `background_tasks_changed` describe it.
fn task(value: &Value) -> HarnessTask {
    HarnessTask {
        task_id: value["task_id"].as_str().unwrap_or_default().to_owned(),
        kind: value["task_type"].as_str().map(str::to_owned),
        description: value["description"].as_str().unwrap_or_default().to_owned(),
    }
}

fn outcome(message: &Value, interrupted: bool) -> TurnOutcome {
    let reason = message["terminal_reason"].as_str().unwrap_or_default();
    if interrupted || reason.starts_with("aborted") {
        return TurnOutcome::Interrupted;
    }
    match message["subtype"].as_str().unwrap_or_default() {
        "success" if message["is_error"] != true => match message["stop_reason"].as_str() {
            Some("refusal") => TurnOutcome::Refused,
            _ => TurnOutcome::Completed,
        },
        "success" => TurnOutcome::Failed {
            message: message["result"].as_str().unwrap_or("error").to_owned(),
        },
        limit @ ("error_max_turns"
        | "error_max_budget_usd"
        | "error_max_structured_output_retries") => TurnOutcome::LimitReached {
            limit: limit.trim_start_matches("error_").to_owned(),
        },
        _ => TurnOutcome::Failed {
            message: message["errors"]
                .as_array()
                .map(|errors| {
                    errors
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("; ")
                })
                .filter(|joined| !joined.is_empty())
                .unwrap_or_else(|| reason.to_owned()),
        },
    }
}

/// `--mcp-config` JSON: `{"mcpServers": {<name>: <McpStdioServerConfig>}}`,
/// the value the Agent SDK passes for its `mcpServers` option, with HTTP and
/// SSE servers as `{"type": "http" | "sse", url, headers}`. This is also
/// the content of [`Open::mcp_config_file`].
pub fn mcp_config(servers: &[McpServer], remote: &[RemoteMcpServer]) -> String {
    let remote = remote.iter().map(|server| {
        let headers: serde_json::Map<String, Value> = server
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), json!(value)))
            .collect();
        let config = json!({
            "type": server.transport.as_str(),
            "url": server.url,
            "headers": headers,
        });
        (server.name.clone(), config)
    });
    let servers: serde_json::Map<String, Value> = servers
        .iter()
        .map(|server| {
            let env: serde_json::Map<String, Value> = server
                .env
                .iter()
                .map(|(name, value)| (name.clone(), json!(value)))
                .collect();
            let config = json!({
                "type": "stdio",
                "command": server.command,
                "args": server.args,
                "env": env,
            });
            (server.name.clone(), config)
        })
        .chain(remote)
        .collect();
    json!({ "mcpServers": servers }).to_string()
}

/// A random version 4 UUID, hyphenated and lowercase: a fresh session ID
/// that another process cannot guess.
fn uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

impl Driver for ClaudeCode {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            resume: true,
            fork: true,
            cancellation: true,
            tool_approvals: true,
            turn_acknowledgment: true,
            usage: true,
            steer: true,
            model: true,
            budget: true,
        }
    }

    fn open(&mut self, open: Open) -> Result<Opened, Rejected> {
        if open.cwd.is_empty() {
            return Err(Rejected::InvalidOpen("empty working directory".into()));
        }
        if self.mode.is_some() {
            return Err(Rejected::InvalidOpen("the session is already open".into()));
        }
        self.structured = open.json_schema.is_some();
        self.cwd.clone_from(&open.cwd);
        let mut argv = self.command.clone();
        argv.extend(
            [
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--permission-prompt-tool",
                "stdio",
                // Whatever a settings file names as the default mode
                // (`acceptEdits`, `auto`, `bypassPermissions`), the session
                // starts in `default`, so the mode approves nothing on its
                // own; `init` checks it took.
                "--permission-mode",
                PERMISSION_MODE,
            ]
            .map(String::from),
        );
        if let Some(model) = &open.model {
            argv.extend(["--model".into(), model.clone()]);
        }
        // The CLI adds a `StructuredOutput` tool the model must call with
        // an answer matching the schema; its `result` then carries it as
        // `structured_output` (Claude Code 2.1.318, 4 November 2026).
        if let Some(schema) = &open.json_schema {
            argv.extend(["--json-schema".into(), schema.to_string()]);
        }
        // Claude Code stops the turn with `error_max_budget_usd` once the
        // process's own spend reaches it; a resumed session's earlier cost
        // does not count.
        match open.max_budget_usd {
            Some(usd) if !(usd.is_finite() && usd > 0.0) => {
                return Err(Rejected::InvalidOpen(format!(
                    "the spending limit must be a positive number of dollars, not {usd}"
                )));
            }
            Some(usd) => argv.extend(["--max-budget-usd".into(), usd.to_string()]),
            None => {}
        }
        crate::check_all_mcp_servers(&open)?;
        let secret_bearing = open.mcp_servers.iter().any(|s| !s.env.is_empty())
            || open
                .remote_mcp_servers
                .iter()
                .any(|s| !s.headers.is_empty());
        let any = !open.mcp_servers.is_empty() || !open.remote_mcp_servers.is_empty();
        match &open.mcp_config_file {
            Some(file) if !file.starts_with('/') => {
                return Err(Rejected::InvalidOpen(format!(
                    "the MCP configuration file must be an absolute path, not {file:?}"
                )));
            }
            Some(file) => argv.extend(["--mcp-config".into(), file.clone()]),
            None if secret_bearing => {
                return Err(Rejected::InvalidOpen(
                    "MCP server variables or headers would be readable by every process on the \
                     host in Claude Code's command line; give the servers in a file \
                     (Open::mcp_config_file)"
                        .into(),
                ));
            }
            None if any => {
                argv.extend([
                    "--mcp-config".into(),
                    mcp_config(&open.mcp_servers, &open.remote_mcp_servers),
                ]);
            }
            None => {}
        }
        match &open.instructions {
            Some(Instructions {
                plugin_dir: Some(dir),
                plugin_append,
                ..
            }) => {
                argv.extend(["--plugin-dir".into(), dir.clone()]);
                if let Some(extra) = plugin_append.as_deref().filter(|s| !s.trim().is_empty()) {
                    argv.extend(["--append-system-prompt".into(), extra.to_owned()]);
                }
            }
            Some(instructions) => {
                argv.extend(["--append-system-prompt".into(), instructions.text.clone()])
            }
            None => {}
        }
        match &open.mode {
            SessionMode::Fresh => {}
            SessionMode::Resume(session) => argv.extend(["--resume".into(), session.to_string()]),
            SessionMode::Fork(session) => {
                argv.extend([
                    "--resume".into(),
                    session.to_string(),
                    "--fork-session".into(),
                ]);
            }
        }
        self.mode = Some(open.mode);
        let initialize = self.control_request(
            Pending::Initialize,
            json!({
                "subtype": "initialize",
                "hooks": {"PreToolUse": [{"matcher": "*", "hookCallbackIds": [PRE_TOOL_USE_HOOK]}]},
            }),
        );
        Ok(Opened {
            launch: LaunchSpec {
                argv,
                cwd: open.cwd,
            },
            frames: vec![initialize],
        })
    }

    fn receive(&mut self, line: &[u8]) -> Output {
        let message = match parse(line) {
            Ok(message) => message,
            Err(output) => return output,
        };
        match message["type"].as_str().unwrap_or_default() {
            "control_response" => self.control_response(&message),
            "control_request" => self.control_request_received(&message),
            "control_cancel_request" => {
                let id = message["request_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                if self.permissions.remove(&id).is_some() {
                    Output::event(Event::PermissionWithdrawn {
                        key: PermissionKey(id),
                    })
                } else {
                    Output::default()
                }
            }
            // The notifications of background tasks the CLI runs; see
            // `user`.
            "user" => {
                self.user(&message);
                Output::default()
            }
            // Ignored on purpose: keep_alive is the transport's heartbeat,
            // which comes while the CLI waits as much as while it works,
            // so it is not progress; stream_event is partial-message
            // streaming, which this launch does not ask for; active_goal
            // and autocompact_state describe the session's settings as it
            // opens.
            "keep_alive" | "stream_event" | "active_goal" | "autocompact_state" => {
                Output::default()
            }
            // A tool call still running reports its elapsed time.
            "tool_progress" => Output::event(Event::Progress {
                turn: self.turns.active,
            }),
            // The account's rate limit: news only when it bites.
            "rate_limit_event" => {
                let info = &message["rate_limit_info"];
                match info["status"].as_str() {
                    None | Some("allowed") => Output::default(),
                    Some(status) => Output::event(Event::Warning {
                        message: format!(
                            "rate limit {status}{}",
                            info["rateLimitType"]
                                .as_str()
                                .map(|kind| format!(" ({kind})"))
                                .unwrap_or_default()
                        ),
                    }),
                }
            }
            "command_lifecycle" => {
                let state = message["state"].as_str().unwrap_or_default();
                let uuid = message["command_uuid"].as_str();
                let started = matches!(state, "queued" | "started");
                let mut events: Vec<Event> = started
                    .then(|| self.acknowledge(uuid))
                    .flatten()
                    .into_iter()
                    .collect();
                if let Some(uuid) = uuid {
                    events.extend(self.turn_lifecycle(uuid, state));
                    events.extend(self.steer_lifecycle(uuid, state));
                }
                Output {
                    events,
                    frames: Vec::new(),
                }
            }
            "system" => self.system(&message),
            "assistant" => self.assistant(&message),
            "result" => self.result(&message),
            other => Output::event(Event::Unrecognized {
                kind: other.to_owned(),
            }),
        }
    }

    fn submit(&mut self, prompt: &str) -> Result<Submitted, Rejected> {
        if !self.ready {
            return Err(Rejected::NotReady);
        }
        let turn = self.turns.begin()?;
        let uuid = uuid_v4();
        self.end_turn();
        self.turn_uuid = Some((uuid.clone(), false));
        self.sent.insert(uuid.clone());
        self.steers.clear();
        Ok(Submitted {
            turn,
            frames: vec![user_message(prompt, &uuid)],
        })
    }

    fn interrupt(&mut self) -> Result<Vec<Frame>, Rejected> {
        let turn = self.turns.active.ok_or(Rejected::NoTurn)?;
        self.interrupting = true;
        // Cutting a hold stops what runs after the turn's answer, not the
        // answer: the turn keeps the outcome it is held with.
        if self.cut.is_none() {
            self.cut = self.held_outcome();
        }
        // Messages still queued would otherwise run after the interrupt, as
        // a turn of their own: steered ones, and on resume the turn's own,
        // which the CLI acknowledged but queued behind a notification it
        // runs first. A CLI that reports no lifecycle gets the plain one.
        let queued = self.queued_unstarted() || self.steers.iter().any(|s| !s.started);
        let request = match queued {
            true => json!({"subtype": "interrupt", "cancel_queued": true}),
            false => json!({"subtype": "interrupt"}),
        };
        Ok(vec![self.control_request(Pending::Interrupt(turn), request)])
    }

    fn holding(&self) -> bool {
        self.held_for_tasks()
    }

    fn held(&self) -> bool {
        self.held
    }

    fn awaiting_follow_up(&self) -> bool {
        self.awaiting_cycle()
    }

    fn held_answers(&self) -> u32 {
        self.held_answers
    }

    fn held_outcome(&self) -> Option<TurnOutcome> {
        match self.held {
            true => self.turn_done.as_ref().map(|(outcome, _)| outcome.clone()),
            false => None,
        }
    }

    fn steer_boundary(&self) -> &'static str {
        // Queued as a stream-json `user` message, delivered before the next
        // model call (`docs/harness-integration.md` "Steering a running
        // turn").
        "claude_next_model_call"
    }

    fn steer(&mut self, text: &str) -> Result<Vec<Frame>, Rejected> {
        if !self.ready {
            return Err(Rejected::NotReady);
        }
        self.turns.active.ok_or(Rejected::NoTurn)?;
        let uuid = uuid_v4();
        self.next_steer += 1;
        self.sent.insert(uuid.clone());
        self.steers.push(Steer {
            number: self.next_steer,
            uuid: uuid.clone(),
            accepted: false,
            started: false,
        });
        Ok(vec![user_message(text, &uuid)])
    }

    fn respond(
        &mut self,
        key: &PermissionKey,
        decision: PermissionDecision,
    ) -> Result<Vec<Frame>, Rejected> {
        let input = self
            .permissions
            .remove(&key.0)
            .ok_or(Rejected::UnknownPermission)?;
        let result = match decision {
            PermissionDecision::Allow => json!({"behavior": "allow", "updatedInput": input}),
            PermissionDecision::Deny { message } => json!({"behavior": "deny", "message": message}),
        };
        Ok(vec![frame(&json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": key.0, "response": result},
        }))])
    }

    fn close(&mut self) -> Vec<Frame> {
        if !self.ready {
            return Vec::new();
        }
        // Without it, the CLI outlives its input for as long as a
        // background task of its own runs.
        vec![self.control_request(Pending::EndSession, json!({"subtype": "end_session"}))]
    }

    fn transport_closed(&mut self) -> Vec<Event> {
        self.ready = false;
        self.permissions.clear();
        self.pending.clear();
        self.end_turn();
        self.steers.clear();
        self.background.clear();
        self.turns.closed()
    }
}

/// A user message as stream-json input, stamped with `uuid`.
fn user_message(text: &str, uuid: &str) -> Frame {
    frame(&json!({
        "type": "user",
        "message": {"role": "user", "content": [{"type": "text", "text": text}]},
        "parent_tool_use_id": null,
        "session_id": "",
        "uuid": uuid,
    }))
}

#[cfg(test)]
mod tests {
    #[test]
    fn session_ids_are_distinct_hyphenated_version_4_uuids() {
        let a = super::uuid_v4();
        assert_eq!(a.len(), 36);
        let groups: Vec<usize> = a.split('-').map(str::len).collect();
        assert_eq!(groups, [8, 4, 4, 4, 12]);
        assert!(a
            .chars()
            .all(|c| c == '-' || c.is_ascii_digit() || ('a'..='f').contains(&c)));
        assert_eq!(&a[14..15], "4");
        assert!("89ab".contains(&a[19..20]), "{a}");
        assert_ne!(a, super::uuid_v4());
    }
}
