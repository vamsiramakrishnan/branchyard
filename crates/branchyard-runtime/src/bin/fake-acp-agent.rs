//! A fake ACP v1 agent for this crate's tests. Not a harness.
//!
//! It answers `initialize`, `session/new`, `session/resume`, `session/load`
//! and `session/prompt` over newline-delimited JSON-RPC on stdio, and exits
//! when stdin closes. Started with `--approval-mode MODE`, its `session/new`
//! answer names `MODE` as the current mode, as Gemini CLI's and Qwen Code's
//! do; without it, the answer names no mode. Resuming or loading a session
//! whose ID starts with `missing` fails as not found. A prompt replies `echo: <prompt>` unless it
//! contains a complete whitespace-delimited directive word. Paths and IDs that
//! contain a directive name do not invoke it:
//!
//! - `PERMISSION`: asks `session/request_permission` and replies `allowed` or
//!   `denied` by the option selected. Any `WRITE` in the prompt happens only
//!   if allowed. With `PERMISSION_BY_ID` the call is described first, by a
//!   `tool_call` update (title `bash`, kind `other`, input `{"command":
//!   "touch marker.txt"}`), and the request names only its `toolCallId`, as
//!   DeepSeek Harness asks.
//! - `WRITE path=content`: writes `content` and a newline to `path` in its
//!   working directory, creating parent directories; may repeat. Replies
//!   `wrote <path>` for each.
//! - `WHOAMI`: replies `session <id> resumed=<bool>`, where `resumed` says
//!   whether this process opened the session with `session/resume` or
//!   `session/load`.
//! - `HANG`: replies nothing until `session/cancel`, then ends `cancelled`.
//! - `WRITE_THEN_HANG`: does the prompt's `WRITE`s, then hangs as `HANG`
//!   does: work a limit cuts off.
//! - `LIMIT`: carries out the prompt's `WRITE`s or `SH`s and then ends the
//!   turn as a harness that reached a limit of its own does (`max_tokens`):
//!   work cut off, with no clock to wait for.
//! - `ORPHAN`: like `HANG`, and also appends a line to `orphan.log` in its
//!   working directory, starts `sleep 60` in its process group, replies
//!   `orphan <own pid> <sleep pid>`, and from then on outlives its closed
//!   stdin by 60 seconds: a harness that ignores its engine's death.
//! - `BACKGROUND`: starts `sleep 30` in its process group and replies with its
//!   pid.
//! - `EXIT`: writes to stderr and exits mid-turn.
//! - `GARBAGE`: writes a non-JSON line before the normal reply.
//! - `ENV A B`: replies `NAME=value` or `NAME unset` for `HOME` and each name
//!   after the keyword.
//! - `MCP <tool> <json>`, one per line: starts the first MCP server the
//!   client passed in `mcpServers` (its command, arguments and variables),
//!   initializes it, calls `tools/call` with the JSON as arguments, and
//!   replies `mcp <tool>: <text>` or `mcp <tool> error: <text>` for each
//!   line. `MCP tools` replies the listed tool names instead,
//!   `MCP wait <branch>` calls `inspect` until the branch is neither
//!   running nor waiting (for its prerequisites or on its children; `MCP
//!   wait {...}` calls the `wait` tool instead), and `MCP started <branch>` calls `events` until the branch's prompt
//!   has been recorded, which it is just before the prompt is submitted.
//!   Without a server it replies `mcp: no server`. An HTTP server
//!   (`{"type": "http", "url", "headers"}`, which it accepts as
//!   `mcpCapabilities.http` says) is called over MCP's Streamable HTTP with
//!   its headers. With `MCP_BEARER <token>` on a line of its own, an HTTP
//!   server is sent that bearer token instead of its own; with `MCP_SAVE
//!   <path>`, the server as it was given is written to `path` first, as
//!   JSON, so a test can read a URL or a token no event records.
//! - `SH <command>`, one per line: runs the command with `sh -c` in its
//!   working directory and environment, and replies `sh: <exit status>`
//!   followed by the command's output, for each line. Each is first
//!   reported as an `execute` `tool_call` whose title and `rawInput.command`
//!   are the command, as a real agent reports a shell call, so the log
//!   shows the call and its command target.
//! - `READ <path>`, one per line: shows the file's first lines (the path may
//!   hold a glob) and replies `read: <path>` and them, for each line; each is
//!   reported as a `read`
//!   `tool_call` with `rawInput.path` and a location.
//! - `REPLY_FILE <path>`, on a line of its own, checked before every other
//!   keyword: replies the file's contents verbatim (or `reply file <path>:
//!   <error>`) and does nothing else; a judge's canned verdict.
//! - `REPLY_SEQUENCE <dir>`, on a line of its own, checked right after
//!   `REPLY_FILE`: replies the contents of the first file in `dir` by name
//!   and removes it, so a run of prompts gets a run of canned answers (a
//!   judge that finds a goal unmet, then met); `reply sequence <dir>:
//!   empty` when none is left.
//! - `INSTRUCTED`: replies `instructed=<bool>`, whether a prompt this
//!   process received began with Branchyard's instructions preamble. The
//!   preamble is removed before any keyword is looked for.
//! - `AWAIT_STEER`: replies `waiting for steering`, then waits until a
//!   `_session/steering` request arrives, answers it `injected`, replies
//!   `steered: <text>` and ends the turn. Until then it ends only on
//!   `session/cancel`.
//!
//! It advertises the `_session/steering` extension
//! (`_meta.steering.supported`) as claude-agent-acp does. Steering while a
//! turn is open answers `injected` and replies `steered: <text>` into it;
//! with none open, it answers `promptRequired`. With
//! `FAKE_ACP_NO_STEER=1` it neither advertises nor handles the extension.
//!
//! With `FAKE_ACP_WAKE=<file>` in its environment, a prompt that is
//! Branchyard's automatic wake of a parent waiting on its children
//! (it contains `<branchyard-wake>`) is acted on as if it were the file's
//! contents instead, so a test scripts what a woken parent does; without
//! it, a wake is echoed like any prompt. `FAKE_ACP_LAND=<file>` does the
//! same for a turn the engine sends a child to make its work land (it
//! contains `<branchyard-land>`): a test scripts how the child reconciles
//! or fixes its work. `FAKE_ACP_SPLIT_PLAN`, `FAKE_ACP_SPLIT_REPLAN`,
//! `FAKE_ACP_SPLIT_FINISH` and `FAKE_ACP_COMBINE` do it for the turns
//! `by split` and `by combine` send (`<branchyard-split-plan>`,
//! `<branchyard-split-replan>`, `<branchyard-split-finish>`,
//! `<branchyard-combine>`). The `SH` commands of such a script find the
//! prompt it stands in for in `$FAKE_ACP_ASKED`.
//!
//! With `FAKE_ACP_REPLAY=before` or `FAKE_ACP_REPLAY=after` it does not
//! advertise `session/resume`, so a resume loads the session, and a
//! `session/load` replays a canned history (an earlier prompt as
//! `user_message_chunk`, `replayed: an earlier reply` as
//! `agent_message_chunk`, and a completed `tool_call` titled `replayed
//! tool`): all of it before answering the load, as ACP says, or, with
//! `after`, the prompt before the answer and the rest after it, as Gemini CLI
//! 0.65.0 does.
//!
//! With `FAKE_ACP_SILENT=1` in its environment it never answers
//! `initialize`, so no prompt is ever submitted to it.
//!
//! Once the directory it was started in is gone (its test ended and dropped
//! its temporary directory), it exits whatever it is doing, and, as the
//! leader of its process group, kills that group first: a test leaves no
//! agent, and no command one of its `SH` lines started, behind.
//!
//! Started as `fake-acp-agent --record-launch FILE ARG...`, standing in for
//! a harness a driver launches with its own arguments, it writes to `FILE`
//! as JSON what another process could see of it and exits: its command
//! line as `/proc/self/cmdline` shows it, the names (not values) of its
//! environment, and, for an argument after `--mcp-config` that names a
//! file, that file's mode and the servers it lists.

#![allow(clippy::expect_used)] // ratchet: branchyard-runtime
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

fn send(message: &Value) {
    let mut stdout = io::stdout().lock();
    branchyard_support::best_effort(
        "write a message to the client",
        writeln!(stdout, "{message}"),
    );
    branchyard_support::best_effort("flush a message to the client", stdout.flush());
}

fn reply(id: &Value, result: Value) {
    send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
}

fn chunk(session: &str, text: &str) {
    update(
        session,
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
    );
}

fn update(session: &str, update: Value) {
    send(&json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": session, "update": update},
    }));
}

/// Find a fake directive and return its remaining words, excluding paths and IDs.
fn directive<'a>(text: &'a str, name: &str) -> Option<std::str::SplitWhitespace<'a>> {
    let mut words = text.split_whitespace();
    words.find(|word| *word == name)?;
    Some(words)
}

/// The canned history a `session/load` replays under `FAKE_ACP_REPLAY`.
fn history() -> [Value; 3] {
    [
        json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "an earlier prompt"}}),
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "replayed: an earlier reply"}}),
        json!({"sessionUpdate": "tool_call", "toolCallId": "earlier-1", "title": "replayed tool",
               "kind": "edit", "status": "completed"}),
    ]
}

/// The prompt in flight: its request id, and the permission request it
/// waits on, if any.
struct Active {
    id: Value,
    permission: Option<u64>,
    /// The prompt, for writes that wait on the permission.
    text: String,
    /// `AWAIT_STEER`: the first steer ends the turn.
    awaits_steer: bool,
}

/// Branchyard's ACP instructions preamble, as the driver writes it.
const PREAMBLE_OPEN: &str = "<branchyard-instructions>";
const PREAMBLE_CLOSE: &str = "</branchyard-instructions>";

/// Record what the process list shows of this process, and exit.
fn record_launch(file: &str) {
    let cmdline: Vec<String> = std::env::args_os()
        .filter(|part| !part.is_empty())
        .map(|part| part.to_string_lossy().into_owned())
        .collect();
    let mut env: Vec<String> = std::env::vars_os()
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .collect();
    env.sort();
    let mcp_config = cmdline
        .iter()
        .position(|a| a == "--mcp-config")
        .and_then(|at| cmdline.get(at + 1))
        .filter(|path| path.starts_with('/'))
        .map(|path| {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path)
                .map(|m| format!("{:o}", m.permissions().mode() & 0o777))
                .ok();
            let servers: Vec<String> = std::fs::read_to_string(path)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|config| config["mcpServers"].as_object().cloned())
                .map(|servers| servers.keys().cloned().collect())
                .unwrap_or_default();
            json!({"path": path, "mode": mode, "servers": servers})
        });
    let record = json!({"cmdline": cmdline, "env": env, "mcp_config": mcp_config});
    std::fs::write(file, record.to_string()).expect("the launch record is writable");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--record-launch") {
        record_launch(args.get(2).expect("--record-launch FILE"));
        return;
    }
    exit_with_directory();
    // Like Gemini CLI and Qwen Code, the session answer names the mode
    // `--approval-mode` started it in; without the flag it names none.
    let mode = args
        .iter()
        .position(|a| a == "--approval-mode")
        .and_then(|at| args.get(at + 1))
        .cloned();
    let mut instructed = false;
    // The last instructions preamble, for SHOW_INSTRUCTIONS.
    let mut preamble = String::new();
    let mut servers = Value::Null;
    let mut session = "fake-session-1".to_owned();
    let mut resumed = false;
    let mut active: Option<Active> = None;
    let mut next_request = 1000;
    let silent = std::env::var_os("FAKE_ACP_SILENT").is_some_and(|v| v == "1");
    let steering = std::env::var_os("FAKE_ACP_NO_STEER").is_none_or(|v| v != "1");
    // `before` or `after`: when a load replays the history.
    let replay = std::env::var("FAKE_ACP_REPLAY").ok();
    let mut stubborn = false;
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            eprintln!("fake-acp-agent: unreadable line {line:?}");
            continue;
        };
        let id = message.get("id").cloned();
        let params = &message["params"];
        match (message["method"].as_str(), id) {
            (Some("initialize"), Some(_)) if silent => {}
            (Some("initialize"), Some(id)) => {
                let mut result = json!({
                    "protocolVersion": 1,
                    "agentCapabilities": {
                        "loadSession": true,
                        "sessionCapabilities": {"resume": {}},
                        "mcpCapabilities": {"http": true},
                    },
                });
                if steering {
                    result["_meta"] = json!({"steering": {"supported": true}});
                }
                if replay.is_some() {
                    result["agentCapabilities"]["sessionCapabilities"] = json!({});
                }
                reply(&id, result)
            }
            (Some("_session/steering"), Some(id)) if steering => {
                let text = params["prompt"][0]["text"].as_str().unwrap_or_default();
                match active.take() {
                    Some(turn) => {
                        reply(&id, json!({"outcome": "injected"}));
                        chunk(&session, &format!("steered: {text}"));
                        if turn.awaits_steer {
                            reply(&turn.id, json!({"stopReason": "end_turn"}));
                        } else {
                            active = Some(turn);
                        }
                    }
                    None => reply(
                        &id,
                        json!({"outcome": "promptRequired", "reason": "noRunningTurn"}),
                    ),
                }
            }
            (Some("session/new"), Some(id)) => {
                servers = params["mcpServers"].clone();
                let mut result = json!({"sessionId": session});
                if let Some(mode) = &mode {
                    result["modes"] = json!({
                        "currentModeId": mode,
                        "availableModes": [{"id": mode, "name": mode}],
                    });
                }
                reply(&id, result);
            }
            (Some("session/resume" | "session/load"), Some(id))
                if params["sessionId"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("missing")) =>
            {
                send(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32002, "message": "Resource not found", "data": params["sessionId"]},
                }));
            }
            (Some(method @ ("session/resume" | "session/load")), Some(id)) => {
                servers = params["mcpServers"].clone();
                session = params["sessionId"].as_str().unwrap_or_default().to_owned();
                resumed = true;
                let [prompt, rest @ ..] = history();
                match (method, replay.as_deref()) {
                    ("session/load", Some("after")) => {
                        update(&session, prompt);
                        reply(&id, json!({}));
                        rest.into_iter().for_each(|u| update(&session, u));
                    }
                    ("session/load", Some(_)) => {
                        update(&session, prompt);
                        rest.into_iter().for_each(|u| update(&session, u));
                        reply(&id, json!({}));
                    }
                    _ => reply(&id, json!({})),
                }
            }
            (Some("session/prompt"), Some(id)) => {
                let mut text = params["prompt"][0]["text"].as_str().unwrap_or_default();
                if let Some(rest) = text.strip_prefix(PREAMBLE_OPEN) {
                    if let Some((given, prompt)) = rest.split_once(PREAMBLE_CLOSE) {
                        instructed = true;
                        preamble = given.to_owned();
                        text = prompt.trim_start();
                    }
                }
                let woken;
                let mut asked = String::new();
                let scripted = [
                    ("<branchyard-wake>", "FAKE_ACP_WAKE", "wake"),
                    ("<branchyard-land>", "FAKE_ACP_LAND", "land"),
                    // Before the plan, whose prompt it repeats.
                    (
                        "<branchyard-split-replan>",
                        "FAKE_ACP_SPLIT_REPLAN",
                        "replan",
                    ),
                    ("<branchyard-split-plan>", "FAKE_ACP_SPLIT_PLAN", "plan"),
                    (
                        "<branchyard-split-finish>",
                        "FAKE_ACP_SPLIT_FINISH",
                        "finish",
                    ),
                    ("<branchyard-combine>", "FAKE_ACP_COMBINE", "combine"),
                ]
                .into_iter()
                .find_map(|(tag, var, what)| {
                    text.contains(tag)
                        .then(|| std::env::var_os(var).map(|script| (script, what)))
                        .flatten()
                });
                if let Some((script, what)) = scripted {
                    woken = std::fs::read_to_string(&script).unwrap_or_else(|e| {
                        format!("{what} script {}: {e}", script.to_string_lossy())
                    });
                    // As much as one variable holds.
                    asked = text.chars().take(30_000).collect();
                    text = &woken;
                }
                if let Some(path) = text
                    .lines()
                    .find_map(|line| line.strip_prefix("REPLY_FILE "))
                {
                    let path = path.trim();
                    let reply_text = std::fs::read_to_string(path)
                        .unwrap_or_else(|e| format!("reply file {path}: {e}"));
                    chunk(&session, &reply_text);
                    reply(&id, json!({"stopReason": "end_turn"}));
                    continue;
                }
                if let Some(dir) = text
                    .lines()
                    .find_map(|line| line.strip_prefix("REPLY_SEQUENCE "))
                {
                    chunk(&session, &next_in_sequence(dir.trim()));
                    reply(&id, json!({"stopReason": "end_turn"}));
                    continue;
                }
                if directive(text, "SHOW_INSTRUCTIONS").is_some() {
                    chunk(&session, &format!("instructions: {preamble}"));
                    reply(&id, json!({"stopReason": "end_turn"}));
                    continue;
                }
                if directive(text, "INSTRUCTED").is_some() {
                    chunk(&session, &format!("instructed={instructed}"));
                    reply(&id, json!({"stopReason": "end_turn"}));
                    continue;
                }
                if text
                    .lines()
                    .any(|line| line.starts_with("SH ") || line.starts_with("READ "))
                {
                    chunk(&session, &shell(&session, text, &asked));
                    reply(&id, json!({"stopReason": stop_reason(text)}));
                    continue;
                }
                if text.lines().any(|line| line.starts_with("MCP ")) {
                    chunk(&session, &mcp(&servers[0], text));
                    reply(&id, json!({"stopReason": "end_turn"}));
                    continue;
                }
                if directive(text, "ORPHAN").is_some() {
                    stubborn = true;
                    chunk(&session, &orphan());
                    active = Some(Active {
                        id,
                        permission: None,
                        text: text.to_owned(),
                        awaits_steer: false,
                    });
                    continue;
                }
                if directive(text, "AWAIT_STEER").is_some() {
                    chunk(&session, "waiting for steering");
                    active = Some(Active {
                        id,
                        permission: None,
                        text: text.to_owned(),
                        awaits_steer: true,
                    });
                    continue;
                }
                active = prompt(&session, resumed, id, text, &mut next_request);
            }
            (Some("session/cancel"), None) => {
                if let Some(turn) = active.take() {
                    reply(&turn.id, json!({"stopReason": "cancelled"}));
                }
            }
            (Some(method), Some(id)) => send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": format!("fake agent does not handle {method}")},
            })),
            (None, Some(id)) => {
                let waiting = active
                    .as_ref()
                    .is_some_and(|turn| turn.permission.is_some_and(|p| id == json!(p)));
                let outcome = &message["result"]["outcome"];
                // A cancelled answer comes with session/cancel, which ends
                // the turn.
                if waiting && outcome["outcome"] == "selected" {
                    let turn = active.take().expect("checked above");
                    let answer = match outcome["optionId"].as_str() {
                        Some("allow") => {
                            write_files(&session, &turn.text);
                            "allowed"
                        }
                        _ => "denied",
                    };
                    chunk(&session, answer);
                    reply(&turn.id, json!({"stopReason": "end_turn"}));
                }
            }
            _ => {}
        }
    }
    if stubborn {
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// Watch the directory this process started in, on a thread; once it is
/// gone, kill this process group if this process leads it, and exit.
fn exit_with_directory() {
    let Ok(dir) = std::env::current_dir() else {
        return;
    };
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(100));
        if dir.exists() {
            continue;
        }
        eprintln!("fake-acp-agent: {} is gone; exiting", dir.display());
        #[cfg(unix)]
        if rustix::process::getpgrp() == rustix::process::getpid() {
            branchyard_support::kill_group(std::process::id());
        }
        std::process::exit(4);
    });
}

/// For `REPLY_SEQUENCE`: the first file in `dir` by name, removed.
fn next_in_sequence(dir: &str) -> String {
    let mut files: Vec<std::path::PathBuf> = match std::fs::read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok().map(|e| e.path())).collect(),
        Err(error) => return format!("reply sequence {dir}: {error}"),
    };
    files.sort();
    let Some(first) = files.into_iter().find(|p| p.is_file()) else {
        return format!("reply sequence {dir}: empty");
    };
    let text = std::fs::read_to_string(&first)
        .unwrap_or_else(|e| format!("reply sequence {}: {e}", first.display()));
    branchyard_support::cleanup_file(&first);
    text
}

/// For `ORPHAN`: note the prompt in `orphan.log`, start a child in this
/// process group, and say which processes to look for.
fn orphan() -> String {
    let noted = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("orphan.log")
        .and_then(|mut log| writeln!(log, "prompt received"));
    if let Err(error) = noted {
        return format!("orphan.log failed: {error}");
    }
    match Command::new("sleep")
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => format!("orphan {} {}", std::process::id(), child.id()),
        Err(error) => format!("orphan failed: {error}"),
    }
}

/// Carry out every `WRITE path=content` in `text`, relative to the current
/// directory.
fn write_files(session: &str, text: &str) {
    let mut words = text.split_whitespace();
    while let Some(word) = words.next() {
        if word != "WRITE" {
            continue;
        }
        let Some((path, content)) = words.next().and_then(|w| w.split_once('=')) else {
            chunk(session, "WRITE needs path=content\n");
            continue;
        };
        let path = std::path::Path::new(path);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            branchyard_support::best_effort(
                "create the parent directory of a written file",
                std::fs::create_dir_all(parent),
            );
        }
        match std::fs::write(path, format!("{content}\n")) {
            Ok(()) => chunk(session, &format!("wrote {}\n", path.display())),
            Err(error) => chunk(
                session,
                &format!("write {} failed: {error}\n", path.display()),
            ),
        }
    }
}

/// Act on a prompt; returns the turn if it stays open.
fn prompt(
    session: &str,
    resumed: bool,
    id: Value,
    text: &str,
    next_request: &mut u64,
) -> Option<Active> {
    if directive(text, "GARBAGE").is_some() {
        println!("this is not JSON");
    }
    if directive(text, "EXIT").is_some() {
        chunk(session, "exiting");
        eprintln!("fake-acp-agent: exiting mid-turn as asked");
        std::process::exit(3);
    }
    let works_first = directive(text, "WRITE_THEN_HANG").is_some();
    if works_first {
        write_files(session, text);
    }
    if works_first || directive(text, "HANG").is_some() {
        return Some(Active {
            id,
            permission: None,
            text: text.to_owned(),
            awaits_steer: false,
        });
    }
    if directive(text, "PERMISSION").is_some() || directive(text, "PERMISSION_BY_ID").is_some() {
        *next_request += 1;
        let tool_call = match directive(text, "PERMISSION_BY_ID").is_some() {
            true => {
                update(
                    session,
                    json!({"sessionUpdate": "tool_call", "toolCallId": "call-1", "title": "bash",
                           "kind": "other", "status": "in_progress",
                           "rawInput": {"command": "touch marker.txt"}}),
                );
                json!({"toolCallId": "call-1"})
            }
            false => {
                json!({"toolCallId": "call-1", "title": "write marker", "rawInput": {"path": "marker.txt"}})
            }
        };
        send(&json!({
            "jsonrpc": "2.0",
            "id": *next_request,
            "method": "session/request_permission",
            "params": {
                "sessionId": session,
                "toolCall": tool_call,
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
                ],
            },
        }));
        return Some(Active {
            id,
            permission: Some(*next_request),
            text: text.to_owned(),
            awaits_steer: false,
        });
    }
    // `TOOLS Read,Edit,Bash`: one tool call per comma-separated name, each
    // after a line of the agent's talk, as a harness makes them.
    if let Some(names) = directive(text, "TOOLS").and_then(|mut rest| rest.next()) {
        for (n, name) in names.split(',').filter(|n| !n.is_empty()).enumerate() {
            chunk(session, &format!("about to use {name}\n"));
            update(
                session,
                json!({"sessionUpdate": "tool_call", "toolCallId": format!("tool-{}", n + 1),
                       "title": name, "kind": "other", "status": "in_progress",
                       "rawInput": {"step": n + 1}}),
            );
        }
    }
    write_files(session, text);
    let answer = if directive(text, "BACKGROUND").is_some() {
        // Same process group, detached from the protocol pipes.
        match Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => format!("background pid {}", child.id()),
            Err(error) => format!("background failed: {error}"),
        }
    } else if directive(text, "WHOAMI").is_some() {
        format!("session {session} resumed={resumed}")
    } else if directive(text, "WRITE").is_some() {
        String::new()
    } else if let Some(rest) = directive(text, "ENV") {
        std::iter::once("HOME")
            .chain(rest)
            .map(|name| match std::env::var(name) {
                Ok(value) => format!("{name}={value}\n"),
                Err(_) => format!("{name} unset\n"),
            })
            .collect()
    } else {
        format!("echo: {text}")
    };
    if !answer.is_empty() {
        chunk(session, &answer);
    }
    reply(&id, json!({"stopReason": stop_reason(text)}));
    None
}

/// How the turn that `text` asked for ends.
fn stop_reason(text: &str) -> &'static str {
    match directive(text, "LIMIT") {
        Some(_) => "max_tokens",
        None => "end_turn",
    }
}

/// How a [`McpClient`] reaches its server.
enum Transport {
    /// The server's stdio, a process this agent started.
    Stdio {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
    },
    /// MCP's Streamable HTTP: one POST per message, a JSON (or
    /// server-sent event) answer, the session the server names.
    Http {
        url: branchyard_wire::HttpUrl,
        headers: Vec<(String, String)>,
        session: Option<String>,
    },
}

/// A minimal MCP client over a server's stdio, or over HTTP for a server
/// given as `{"type": "http", "url", "headers"}`.
struct McpClient {
    transport: Transport,
    next: u64,
}

impl McpClient {
    /// `bearer`, when given, replaces an HTTP server's `Authorization`.
    fn start(server: &Value, bearer: Option<&str>) -> Result<McpClient, String> {
        let transport = match server["type"].as_str() {
            Some("http") => {
                let url = server["url"].as_str().ok_or("the server has no url")?;
                let url = branchyard_wire::HttpUrl::parse(url).map_err(|e| e.to_string())?;
                let mut headers: Vec<(String, String)> = server["headers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|h| {
                        let text = |key: &str| h[key].as_str().unwrap_or_default().to_owned();
                        (text("name"), text("value"))
                    })
                    .collect();
                if let Some(bearer) = bearer {
                    headers.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
                    headers.push(("Authorization".into(), format!("Bearer {bearer}")));
                }
                Transport::Http {
                    url,
                    headers,
                    session: None,
                }
            }
            Some(other) => return Err(format!("cannot reach a {other} MCP server")),
            None => {
                let command = server["command"]
                    .as_str()
                    .ok_or("the server has no command")?;
                let mut process = Command::new(command);
                for arg in server["args"].as_array().into_iter().flatten() {
                    process.arg(arg.as_str().unwrap_or_default());
                }
                for var in server["env"].as_array().into_iter().flatten() {
                    process.env(
                        var["name"].as_str().unwrap_or_default(),
                        var["value"].as_str().unwrap_or_default(),
                    );
                }
                let mut child = process
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| format!("could not start {command}: {e}"))?;
                let stdin = child.stdin.take().expect("piped");
                let stdout = BufReader::new(child.stdout.take().expect("piped"));
                Transport::Stdio {
                    child,
                    stdin,
                    stdout,
                }
            }
        };
        let mut client = McpClient { transport, next: 0 };
        client.request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "fake-acp-agent", "version": "0"}}),
        )?;
        client.notify("notifications/initialized")?;
        Ok(client)
    }

    fn notify(&mut self, method: &str) -> Result<(), String> {
        let message = json!({"jsonrpc": "2.0", "method": method});
        match &mut self.transport {
            Transport::Stdio { stdin, .. } => {
                writeln!(stdin, "{message}").map_err(|e| e.to_string())
            }
            Transport::Http { .. } => match self.post(&message)? {
                (202 | 200, _) => Ok(()),
                (status, body) => Err(format!("HTTP {status}: {}", refusal(&body))),
            },
        }
    }

    /// POST one message; the status and the body, which an event stream's
    /// `data:` lines become.
    fn post(&mut self, message: &Value) -> Result<(u16, Vec<u8>), String> {
        let Transport::Http {
            url,
            headers,
            session,
        } = &mut self.transport
        else {
            return Err("not an HTTP server".into());
        };
        let body = message.to_string();
        let host = url.host_header();
        let mut fields: Vec<(&str, &str)> = vec![
            ("Host", host.as_str()),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
            ("Connection", "close"),
        ];
        fields.extend(headers.iter().map(|(n, v)| (n.as_str(), v.as_str())));
        if let Some(session) = session.as_deref() {
            fields.push(("Mcp-Session-Id", session));
        }
        let head =
            branchyard_wire::request_head("POST", &url.target(), fields, Some(body.len() as u64))
                .map_err(|e| e.to_string())?;
        let mut stream = std::net::TcpStream::connect((url.host.as_str(), url.port))
            .map_err(|e| format!("could not connect to {}: {e}", url.origin()))?;
        stream
            .write_all(&head)
            .and_then(|()| stream.write_all(body.as_bytes()))
            .map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(stream);
        let response = branchyard_wire::read_response_head(&mut reader, 64 * 1024)
            .map_err(|e| e.to_string())?;
        if let Some(named) = branchyard_wire::header(&response.headers, "mcp-session-id") {
            *session = Some(named.to_owned());
        }
        let framing = branchyard_wire::response_framing(response.status, &response.headers, false)
            .map_err(|e| e.to_string())?;
        let mut answer = Vec::new();
        branchyard_wire::Body::new(reader, framing)
            .read_to_end(&mut answer)
            .map_err(|e| e.to_string())?;
        let sse = branchyard_wire::header(&response.headers, "content-type")
            .is_some_and(|t| t.starts_with("text/event-stream"));
        if sse {
            answer = String::from_utf8_lossy(&answer)
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .collect::<Vec<_>>()
                .join("\n")
                .into_bytes();
        }
        Ok((response.status, answer))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next += 1;
        let id = self.next;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let message = match &mut self.transport {
            Transport::Stdio { stdin, stdout, .. } => {
                writeln!(stdin, "{request}").map_err(|e| e.to_string())?;
                loop {
                    let mut line = String::new();
                    if stdout.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
                        return Err("the server closed its output".into());
                    }
                    let Ok(message) = serde_json::from_str::<Value>(&line) else {
                        return Err(format!("the server wrote a non-JSON line: {line:?}"));
                    };
                    if message["id"] == json!(id) {
                        break message;
                    }
                    // A notification or a request of its own.
                }
            }
            Transport::Http { .. } => {
                let (status, body) = self.post(&request)?;
                if status != 200 {
                    return Err(format!("HTTP {status}: {}", refusal(&body)));
                }
                serde_json::from_slice(&body).map_err(|e| format!("a non-JSON answer: {e}"))?
            }
        };
        if let Some(error) = message.get("error") {
            return Err(format!("JSON-RPC error {error}"));
        }
        Ok(message["result"].clone())
    }

    /// `(is_error, text)` of one tool call.
    fn call(&mut self, tool: &str, arguments: Value) -> Result<(bool, String), String> {
        let result = self.request("tools/call", json!({"name": tool, "arguments": arguments}))?;
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        Ok((result["isError"] == true, text.to_owned()))
    }
}

/// What an HTTP refusal says: its JSON-RPC error's message, or the body.
fn refusal(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| String::from_utf8_lossy(body).into_owned())
}

impl Drop for McpClient {
    fn drop(&mut self) {
        if let Transport::Stdio { child, .. } = &mut self.transport {
            branchyard_support::best_effort("kill child", child.kill());
            branchyard_support::best_effort("reap child", child.wait());
        }
    }
}

/// Carry out every `MCP` line of `text` and describe the results.
fn mcp(server: &Value, text: &str) -> String {
    if server.is_null() {
        return "mcp: no server\n".into();
    }
    let line = |keyword: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(keyword))
            .map(str::trim)
    };
    if let Some(path) = line("MCP_SAVE ") {
        if let Err(error) = std::fs::write(path, server.to_string()) {
            return format!("mcp: could not save the server to {path}: {error}\n");
        }
    }
    let mut client = match McpClient::start(server, line("MCP_BEARER ")) {
        Ok(client) => client,
        Err(error) => return format!("mcp: {error}\n"),
    };
    let mut out = String::new();
    for line in text.lines().filter_map(|l| l.strip_prefix("MCP ")) {
        let (tool, rest) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
        let outcome = match tool {
            "tools" => client.request("tools/list", json!({})).map(|result| {
                let names: Vec<&str> = result["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|t| t["name"].as_str())
                    .collect();
                (false, names.join(","))
            }),
            // `MCP wait <branch>` polls; `MCP wait {...}` calls the tool.
            "wait" if !rest.trim_start().starts_with('{') => wait(&mut client, rest.trim()),
            "started" => started(&mut client, rest.trim()),
            _ => match serde_json::from_str::<Value>(if rest.trim().is_empty() {
                "{}"
            } else {
                rest
            }) {
                Ok(arguments) => client.call(tool, arguments),
                Err(error) => Err(format!("bad arguments: {error}")),
            },
        };
        match outcome {
            Ok((false, text)) => out.push_str(&format!("mcp {tool}: {text}\n")),
            Ok((true, text)) => out.push_str(&format!("mcp {tool} error: {text}\n")),
            Err(error) => out.push_str(&format!("mcp {tool} failed: {error}\n")),
        }
    }
    out
}

/// Poll `inspect` until `branch` is neither running nor waiting (for its
/// prerequisites or on its children), for up to a minute.
fn wait(client: &mut McpClient, branch: &str) -> Result<(bool, String), String> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (error, text) = client.call("inspect", json!({"branch": branch}))?;
        if error {
            return Ok((true, text));
        }
        let status: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let state = status["status"]["state"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if !matches!(
            state.as_str(),
            "running" | "waiting" | "waiting_on_children"
        ) || Instant::now() >= deadline
        {
            return Ok((false, state));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Run every `SH` and `READ` line of `text` and describe the results, each
/// reported first as the tool call a real agent would make. When a script
/// stands in for the prompt, `asked` is the prompt.
fn shell(session: &str, text: &str, asked: &str) -> String {
    let mut out = String::new();
    let mut call = 0;
    for line in text.lines() {
        call += 1;
        if let Some(path) = line.strip_prefix("READ ") {
            update(
                session,
                json!({"sessionUpdate": "tool_call", "toolCallId": format!("read-{call}"),
                       "name": "read", "title": format!("Read {path}"), "kind": "read", "status": "in_progress",
                       "rawInput": {"path": path}, "locations": [{"path": path}]}),
            );
            // Through `sh`, so a glob in the path (a tool tree's hashed
            // directory) expands as it would in a command.
            match Command::new("sh")
                .args(["-c", "head -n 3 -- $1", "sh", path])
                .stdin(Stdio::null())
                .output()
            {
                Ok(done) => {
                    out.push_str(&format!("read: {path}\n"));
                    out.push_str(&String::from_utf8_lossy(&done.stdout));
                }
                Err(error) => out.push_str(&format!("read: {path}: {error}\n")),
            }
            continue;
        }
        let Some(command) = line.strip_prefix("SH ") else {
            continue;
        };
        update(
            session,
            json!({"sessionUpdate": "tool_call", "toolCallId": format!("sh-{call}"),
                   "name": "run_command", "title": command, "kind": "execute", "status": "in_progress",
                   "rawInput": {"command": command}}),
        );
        match Command::new("sh")
            .args(["-c", command])
            .env("FAKE_ACP_ASKED", asked)
            .stdin(Stdio::null())
            .output()
        {
            Ok(done) => {
                out.push_str(&format!("sh: {}\n", done.status.code().unwrap_or(-1)));
                out.push_str(&String::from_utf8_lossy(&done.stdout));
                out.push_str(&String::from_utf8_lossy(&done.stderr));
            }
            Err(error) => out.push_str(&format!("sh: failed: {error}\n")),
        }
    }
    out
}

/// Poll `events` until `branch`'s prompt is recorded, for up to a minute.
fn started(client: &mut McpClient, branch: &str) -> Result<(bool, String), String> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let arguments = json!({"branch": branch, "cursor": 0, "limit": 200});
        let (error, text) = client.call("events", arguments)?;
        if error {
            return Ok((true, text));
        }
        let page: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let prompted = page["events"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|event| event["activity"].get("prompt").is_some());
        if prompted || Instant::now() >= deadline {
            return Ok((false, prompted.to_string()));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::directive;

    #[test]
    fn directives_are_words_and_keep_composed_arguments() {
        for name in [
            "SHOW_INSTRUCTIONS",
            "INSTRUCTED",
            "ORPHAN",
            "AWAIT_STEER",
            "GARBAGE",
            "EXIT",
            "HANG",
            "WRITE_THEN_HANG",
            "LIMIT",
            "PERMISSION",
            "PERMISSION_BY_ID",
            "BACKGROUND",
            "WHOAMI",
            "WRITE",
            "ENV",
            "TOOLS",
        ] {
            let path = format!("/work/{name}/tasks/01ABC{name}XYZ/INDEX.md");
            assert!(directive(&path, name).is_none(), "{name}");
            let text = format!("Read {path}\n\n{name} first second");
            assert_eq!(
                directive(&text, name).unwrap().collect::<Vec<_>>(),
                ["first", "second"],
                "{name}"
            );
        }
        assert!(directive("PERMISSION_BY_ID", "PERMISSION").is_none());
        assert_eq!(
            directive("HANG WRITE marker.txt=1", "HANG")
                .unwrap()
                .collect::<Vec<_>>(),
            ["WRITE", "marker.txt=1"]
        );
        assert_eq!(
            directive("Read /work/ENV/INDEX.md\nENV FIRST SECOND", "ENV")
                .unwrap()
                .collect::<Vec<_>>(),
            ["FIRST", "SECOND"]
        );
    }
}
