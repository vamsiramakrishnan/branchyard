//! Codex driver against a recorded codex-cli 0.157.1 app-server session and
//! frames shaped by the schema `codex app-server generate-json-schema` emits.

#![allow(clippy::unwrap_used)] // tests: a panic is the failure report
use branchyard_harness::codex::Codex;
use branchyard_harness::conformance::{decode, feed, handshake, Replay, Transcript};
use branchyard_harness::{
    Driver, Event, Instructions, McpServer, NativeSession, Open, Opened, PermissionDecision,
    PermissionKey, Rejected, SessionMode, ToolTarget, TurnOutcome,
};
use serde_json::{json, Value};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/codex-0.157.1-unauthenticated-turn.jsonl"
);

fn fresh() -> Open {
    Open {
        mode: SessionMode::Fresh,
        cwd: "/workspace".into(),
        model: None,
        max_budget_usd: None,
        mcp_servers: Vec::new(),
        instructions: None,
        instructions_changed: false,
        mcp_config_file: None,
        remote_mcp_servers: Vec::new(),
        permission_profile: None,
        json_schema: None,
    }
}

fn open(mode: SessionMode) -> (Codex, Opened) {
    let mut driver = Codex::new(vec!["codex".into()]);
    let opened = driver.open(Open { mode, ..fresh() }).unwrap();
    assert_eq!(opened.launch.argv, ["codex", "app-server"]);
    (driver, opened)
}

/// A thread response with the settings Codex reports for Branchyard's
/// request: approvals from the user under `untrusted`, a workspace-write sandbox.
fn thread_result(thread_id: &str) -> Value {
    json!({
        "thread": {"id": thread_id},
        "approvalPolicy": "untrusted",
        "approvalsReviewer": "user",
        "sandbox": {"type": "workspaceWrite"},
        "activePermissionProfile": null,
    })
}

/// Play the App Server's side of the handshake, answering the thread request
/// with `thread_id`.
fn answer(thread_id: &str) -> impl FnMut(&Value) -> Vec<Value> + '_ {
    move |frame| match frame["method"].as_str() {
        Some("initialize") => vec![json!({"id": frame["id"], "result": {}})],
        Some("thread/start" | "thread/resume" | "thread/fork") => {
            vec![json!({"id": frame["id"], "result": thread_result(thread_id)})]
        }
        _ => Vec::new(),
    }
}

/// Complete the handshake, answering the thread request with `thread_id`.
fn ready(mode: SessionMode, thread_id: &str) -> (Codex, Vec<Event>, Value) {
    let (mut driver, opened) = open(mode);
    let mut thread_request = Value::Null;
    let mut answer = answer(thread_id);
    let events = handshake(&mut driver, &opened.frames, |frame| {
        if frame["method"]
            .as_str()
            .is_some_and(|m| m.starts_with("thread/"))
        {
            thread_request = frame.clone();
        }
        answer(frame)
    });
    (driver, events, thread_request)
}

fn session(id: &str) -> NativeSession {
    NativeSession::new(id).unwrap()
}

/// Replay the recorded session: every frame the driver writes equals the
/// frame codex-cli 0.157.1 accepted, and the recorded output maps to the
/// expected events, ending in the 401 failure.
#[test]
fn replays_a_recorded_codex_session() {
    let recorded = Transcript::load(FIXTURE);
    let (mut driver, opened) = open(SessionMode::Fresh);
    // Branchyard's own version is not the recording's (0.0.1).
    let replayed = Replay::new(&recorded)
        .ignore("/params/clientInfo/version")
        .added_since_recording("/params/approvalsReviewer")
        .prompt("Say hello.")
        .run(&mut driver, &opened);
    assert_eq!(
        replayed.sent, 4,
        "initialize, initialized, thread/start and turn/start"
    );
    assert!(replayed.unsent.is_empty());
    let events = replayed.events;

    let thread = session("01a0dfe1-467d-7ae1-b734-3917620eaeb6");
    assert!(events.contains(&Event::Ready));
    assert!(events.contains(&Event::SessionStarted {
        session: thread,
        forked_from: None
    }));
    assert!(events.contains(&Event::TurnAccepted {
        turn: 1,
        native: Some("01a0dfe1-4695-7001-aeff-5a2e38e5a3e1".into())
    }));
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::Warning { message } if message.starts_with("Reconnecting"))));
    let Some(Event::TurnEnded {
        turn: 1,
        outcome: TurnOutcome::Failed { message },
    }) = events.last()
    else {
        panic!("{:?}", events.last())
    };
    assert!(message.contains("401 Unauthorized"));
    assert!(!events
        .iter()
        .any(|e| matches!(e, Event::ProtocolViolation { .. })));
}

#[test]
fn approvals_round_trip_with_codex_decisions() {
    let (mut driver, _, _) = ready(SessionMode::Fresh, "t1");
    driver.submit("run the tests").unwrap();
    let approval = json!({
        "id": 7,
        "method": "item/commandExecution/requestApproval",
        "params": {"itemId": "i1", "threadId": "t1", "turnId": "u1", "startedAtMs": 0, "command": "cargo test"},
    });
    let (events, _) = feed(&mut driver, &approval);
    let Event::PermissionRequested {
        turn: Some(1),
        request,
    } = &events[0]
    else {
        panic!("{events:?}")
    };
    assert_eq!(request.tool, "commandExecution");
    assert_eq!(request.input["command"], "cargo test");
    let frames = driver
        .respond(&request.key, PermissionDecision::Allow)
        .unwrap();
    assert_eq!(
        decode(&frames[0]),
        json!({"id": 7, "result": {"decision": "accept"}})
    );

    feed(
        &mut driver,
        &json!({"id": "s-8", "method": "item/fileChange/requestApproval",
            "params": {"itemId": "i2", "threadId": "t1", "turnId": "u1", "startedAtMs": 0}}),
    );
    let key = PermissionKey("\"s-8\"".into());
    let frames = driver
        .respond(
            &key,
            PermissionDecision::Deny {
                message: "outside scope".into(),
            },
        )
        .unwrap();
    // String request IDs are echoed back unchanged.
    assert_eq!(
        decode(&frames[0]),
        json!({"id": "s-8", "result": {"decision": "decline"}})
    );

    feed(
        &mut driver,
        &json!({"id": 9, "method": "item/commandExecution/requestApproval",
            "params": {"itemId": "i3", "threadId": "t1", "turnId": "u1", "startedAtMs": 0}}),
    );
    let (events, _) = feed(
        &mut driver,
        &json!({"method": "serverRequest/resolved", "params": {"threadId": "t1", "requestId": 9}}),
    );
    assert_eq!(
        events,
        vec![Event::PermissionWithdrawn {
            key: PermissionKey("9".into())
        }]
    );
}

#[test]
fn unimplemented_server_requests_get_errors() {
    let (mut driver, _, _) = ready(SessionMode::Fresh, "t1");
    let (events, frames) = feed(
        &mut driver,
        &json!({"id": 3, "method": "item/tool/requestUserInput", "params": {}}),
    );
    assert_eq!(
        events,
        vec![Event::UnsupportedRequest {
            method: "item/tool/requestUserInput".into()
        }]
    );
    assert_eq!(frames[0]["id"], 3);
    assert_eq!(frames[0]["error"]["code"], -32601);
}

#[test]
fn interrupt_names_the_native_turn_once_known() {
    let (mut driver, _, _) = ready(SessionMode::Fresh, "t1");
    let submitted = driver.submit("long task").unwrap();
    let turn_start = decode(&submitted.frames[0]);
    // The native turn ID is unknown until turn/start answers.
    assert_eq!(driver.interrupt(), Err(Rejected::NotReady));
    feed(
        &mut driver,
        &json!({"id": turn_start["id"], "result": {"turn": {"id": "u1", "items": [], "status": "inProgress"}}}),
    );
    let interrupt = decode(&driver.interrupt().unwrap()[0]);
    assert_eq!(interrupt["method"], "turn/interrupt");
    assert_eq!(
        interrupt["params"],
        json!({"threadId": "t1", "turnId": "u1"})
    );
    let (events, _) = feed(&mut driver, &json!({"id": interrupt["id"], "result": {}}));
    assert_eq!(events, vec![Event::InterruptAcknowledged { turn: 1 }]);
    let (events, _) = feed(
        &mut driver,
        &json!({"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u1", "items": [], "status": "interrupted"}}}),
    );
    assert_eq!(
        events,
        vec![Event::TurnEnded {
            turn: 1,
            outcome: TurnOutcome::Interrupted
        }]
    );
}

#[test]
fn streaming_tools_and_usage_are_normalized() {
    let (mut driver, _, _) = ready(SessionMode::Fresh, "t1");
    driver.submit("go").unwrap();
    let events: Vec<Event> = [
        json!({"method": "item/agentMessage/delta", "params": {"delta": "Hel", "itemId": "m", "threadId": "t1", "turnId": "u1"}}),
        json!({"method": "item/started", "params": {"item": {"type": "commandExecution", "id": "c1", "command": "/bin/bash -lc \"ls -la\""}, "startedAtMs": 0, "threadId": "t1", "turnId": "u1"}}),
        json!({"method": "item/started", "params": {"item": {"type": "reasoning", "id": "r1"}, "startedAtMs": 0, "threadId": "t1", "turnId": "u1"}}),
        json!({"method": "thread/tokenUsage/updated", "params": {"threadId": "t1", "turnId": "u1", "tokenUsage": {
            "total": {"inputTokens": 10, "outputTokens": 5, "cachedInputTokens": 2, "reasoningOutputTokens": 0, "totalTokens": 15},
            "last": {"inputTokens": 10, "outputTokens": 5, "cachedInputTokens": 2, "reasoningOutputTokens": 0, "totalTokens": 15}}}}),
    ]
    .iter()
    .flat_map(|m| feed(&mut driver, m).0)
    .collect();
    assert_eq!(
        events[0],
        Event::MessageDelta {
            turn: 1,
            text: "Hel".into()
        }
    );
    assert_eq!(
        events[1],
        Event::ToolStarted {
            turn: 1,
            call_id: "c1".into(),
            name: "commandExecution".into(),
            target: ToolTarget::command("ls -la"),
        }
    );
    let Event::UsageObserved { usage, .. } = &events[2] else {
        panic!("{events:?}")
    };
    assert!(usage.cumulative);
    assert_eq!(
        (usage.input_tokens, usage.output_tokens, usage.cost_usd),
        (Some(10), Some(5), None)
    );
    assert_eq!(events.len(), 3, "reasoning items are not tool starts");
}

#[test]
fn resume_and_fork_identities_are_verified() {
    let (_, events, request) = ready(SessionMode::Resume(session("t-old")), "t-other");
    assert_eq!(request["method"], "thread/resume");
    assert_eq!(request["params"]["threadId"], "t-old");
    assert!(
        matches!(&events[0], Event::OpenFailed { reason } if reason.contains("resume of t-old"))
    );

    let (_, events, _) = ready(SessionMode::Resume(session("t-old")), "t-old");
    assert_eq!(events[0], Event::Ready);

    let (_, events, request) = ready(SessionMode::Fork(session("t-old")), "t-old");
    assert_eq!(request["method"], "thread/fork");
    assert!(
        matches!(&events[0], Event::OpenFailed { reason } if reason.contains("kept the parent"))
    );

    let (_, events, _) = ready(SessionMode::Fork(session("t-old")), "t-new");
    assert_eq!(
        events[1],
        Event::SessionStarted {
            session: session("t-new"),
            forked_from: Some(session("t-old"))
        }
    );
}

#[test]
fn a_rejected_turn_start_ends_the_turn_and_closing_mid_turn_is_unknown() {
    let (mut driver, _, _) = ready(SessionMode::Fresh, "t1");
    let submitted = driver.submit("go").unwrap();
    let id = decode(&submitted.frames[0])["id"].clone();
    let (events, _) = feed(
        &mut driver,
        &json!({"id": id, "error": {"code": -32600, "message": "bad input"}}),
    );
    assert_eq!(
        events,
        vec![Event::TurnEnded {
            turn: 1,
            outcome: TurnOutcome::Failed {
                message: "bad input".into()
            }
        }]
    );
    driver.submit("again").unwrap();
    assert!(matches!(
        driver.transport_closed()[..],
        [Event::OutcomeUnknown { turn: 2, .. }, Event::SessionClosed]
    ));
}

#[test]
fn errors_outside_a_turn_are_warnings() {
    let (mut driver, _, _) = ready(SessionMode::Fresh, "t1");
    let (events, _) = feed(
        &mut driver,
        &json!({"method": "error", "params": {"error": {"message": "stream reset"}, "threadId": "t1", "turnId": "u0", "willRetry": true}}),
    );
    assert_eq!(
        events,
        vec![Event::Warning {
            message: "stream reset".into()
        }]
    );
}

#[test]
fn mcp_servers_are_a_thread_config_override_on_every_open_mode() {
    let server = McpServer {
        name: "branchyard".into(),
        command: "/usr/local/bin/by".into(),
        args: vec!["mcp".into()],
        env: vec![("BRANCHYARD_TOKEN".into(), "t0k".into())],
    };
    let expected = json!({"mcp_servers": {"branchyard": {
        "command": "/usr/local/bin/by",
        "args": ["mcp"],
        "env": {"BRANCHYARD_TOKEN": "t0k"},
    }}});
    for mode in [
        SessionMode::Fresh,
        SessionMode::Resume(session("t1")),
        SessionMode::Fork(session("t0")),
    ] {
        let mut driver = Codex::new(vec!["codex".into()]);
        let opened = driver
            .open(Open {
                mcp_servers: vec![server.clone()],
                mode: mode.clone(),
                ..fresh()
            })
            .unwrap();
        let mut request = Value::Null;
        let mut answer = answer("t1");
        handshake(&mut driver, &opened.frames, |frame| {
            if frame["method"]
                .as_str()
                .is_some_and(|m| m.starts_with("thread/"))
            {
                request = frame.clone();
            }
            answer(frame)
        });
        assert_eq!(request["params"]["config"], expected, "{mode:?}");
    }
    // No servers, no override.
    let (_, _, request) = ready(SessionMode::Fresh, "t1");
    assert!(request["params"].get("config").is_none());
    let mut driver = Codex::new(vec!["codex".into()]);
    let relative = Open {
        mcp_servers: vec![McpServer {
            command: "by".into(),
            ..server
        }],
        ..fresh()
    };
    assert!(matches!(
        driver.open(relative),
        Err(Rejected::InvalidOpen(_))
    ));
}

#[test]
fn instructions_are_developer_instructions_on_every_open_mode() {
    for mode in [
        SessionMode::Fresh,
        SessionMode::Resume(session("t1")),
        SessionMode::Fork(session("t0")),
    ] {
        let mut driver = Codex::new(vec!["codex".into()]);
        let opened = driver
            .open(Open {
                instructions: Some(Instructions {
                    text: "Delegate with by.".into(),
                    plugin_dir: Some("/ignored".into()),
                    plugin_append: None,
                }),
                mode: mode.clone(),
                ..fresh()
            })
            .unwrap();
        let mut request = Value::Null;
        let mut answer = answer("t1");
        handshake(&mut driver, &opened.frames, |frame| {
            if frame["method"]
                .as_str()
                .is_some_and(|m| m.starts_with("thread/"))
            {
                request = frame.clone();
            }
            answer(frame)
        });
        assert_eq!(
            request["params"]["developerInstructions"], "Delegate with by.",
            "{mode:?}"
        );
    }
    let (_, _, request) = ready(SessionMode::Fresh, "t1");
    assert!(request["params"].get("developerInstructions").is_none());
}

#[test]
fn remote_mcp_servers_are_refused_until_checked_against_codex() {
    let mut driver = Codex::new(vec!["codex".into()]);
    let refused = driver.open(Open {
        remote_mcp_servers: vec![branchyard_harness::RemoteMcpServer {
            name: "search".into(),
            transport: branchyard_harness::RemoteTransport::Http,
            url: "https://mcp.example.com/mcp".into(),
            headers: Vec::new(),
        }],
        ..fresh()
    });
    assert!(matches!(refused, Err(Rejected::Unsupported(why)) if why.contains("search")));
}

fn steer_fixture(name: &str) -> Transcript {
    Transcript::load(format!(
        "{}/tests/fixtures/codex-0.157.1-{name}.jsonl",
        env!("CARGO_MANIFEST_DIR")
    ))
}

/// Recorded against codex-cli 0.157.1 and a stand-in Responses API:
/// `turn/steer` names the turn in flight, Codex records the input as a user
/// message with the client ID the driver chose, and the same turn goes on.
#[test]
fn turn_steer_joins_the_turn_in_flight() {
    let recorded = steer_fixture("steer");
    let (mut driver, opened) = open(SessionMode::Fresh);
    assert_eq!(driver.steer("early"), Err(Rejected::NotReady));
    let replayed = Replay::new(&recorded)
        .ignore("/params/clientInfo/version")
        .added_since_recording("/params/approvalsReviewer")
        .prompt("TEXTTURN: please start")
        .steer("STEER-MESSAGE: bananas")
        .run(&mut driver, &opened);
    assert_eq!(
        replayed.sent, 5,
        "initialize, initialized, thread, turn and steer"
    );
    assert!(replayed.unsent.is_empty());
    let events = replayed.events;
    assert!(events.contains(&Event::SteerAccepted { turn: 1, steer: 1 }));
    assert!(!events
        .iter()
        .any(|e| matches!(e, Event::SteerRejected { .. })));
    assert!(events.iter().any(|e| matches!(e,
        Event::MessageDelta { text, .. } if text.contains("STEER-MESSAGE: bananas"))));
    let ends: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, Event::TurnEnded { .. }))
        .collect();
    assert_eq!(
        ends,
        [&Event::TurnEnded {
            turn: 1,
            outcome: TurnOutcome::Completed
        }]
    );
}

/// An interrupt drops accepted input Codex has not yet recorded; the driver
/// reports it undelivered when the turn completes.
#[test]
fn an_interrupt_drops_undelivered_steered_input() {
    let recorded = steer_fixture("steer-interrupt");
    let (mut driver, opened) = open(SessionMode::Fresh);
    let replayed = Replay::new(&recorded)
        .ignore("/params/clientInfo/version")
        .added_since_recording("/params/approvalsReviewer")
        .prompt("TEXTTURN: please start")
        .steer("STEER-MESSAGE: bananas")
        .interrupt()
        .run(&mut driver, &opened);
    assert_eq!(replayed.sent, 6);
    let events = replayed.events;
    let accepted = events
        .iter()
        .position(|e| *e == Event::SteerAccepted { turn: 1, steer: 1 })
        .unwrap();
    let rejected = events
        .iter()
        .position(|e| {
            *e == Event::SteerRejected {
                turn: 1,
                steer: 1,
                reason: "the turn ended before Codex delivered it".into(),
            }
        })
        .unwrap();
    assert!(accepted < rejected);
    assert_eq!(
        events.last(),
        Some(&Event::TurnEnded {
            turn: 1,
            outcome: TurnOutcome::Interrupted
        })
    );
}

/// A steer waits for the turn's ID, and a refused one is reported with
/// codex-cli's reason, as 0.157.1 words it.
#[test]
fn a_steer_waits_for_the_turn_id_and_reports_refusals() {
    let (mut driver, _, _) = ready(SessionMode::Fresh, "t1");
    assert_eq!(driver.steer("x"), Err(Rejected::NoTurn));
    let submitted = driver.submit("go").unwrap();
    assert_eq!(driver.steer("x"), Err(Rejected::SteerNotYet));
    let start = decode(&submitted.frames[0]);
    feed(
        &mut driver,
        &json!({"id": start["id"], "result": {"turn": {"id": "turn-9"}}}),
    );
    let steer = decode(&driver.steer("more").unwrap()[0]);
    assert_eq!(steer["method"], "turn/steer");
    assert_eq!(steer["params"]["expectedTurnId"], "turn-9");
    assert_eq!(steer["params"]["threadId"], "t1");
    assert_eq!(steer["params"]["input"][0]["text"], "more");
    let (events, _) = feed(
        &mut driver,
        &json!({"id": steer["id"], "error": {"code": -32600, "message": "no active turn to steer"}}),
    );
    assert_eq!(
        events,
        [Event::SteerRejected {
            turn: 1,
            steer: 1,
            reason: "no active turn to steer".into()
        }]
    );
    let (events, _) = feed(
        &mut driver,
        &json!({"method": "turn/completed", "params": {"turn": {"id": "turn-9", "status": "completed"}}}),
    );
    assert_eq!(
        events,
        [Event::TurnEnded {
            turn: 1,
            outcome: TurnOutcome::Completed
        }],
        "a refused steer is not reported twice"
    );
}

/// Recorded against codex-cli 0.164.0 on a reasoning model (GLM-4.6 through
/// Z.ai's Responses endpoint): one patch and one command, each approved. The
/// stream held 313 reasoning deltas, command and diff updates, hook and rate
/// limit notices; none of them is "unrecognized", and the patch's approval
/// names its file, which Codex's own request does not.
#[test]
fn a_recorded_file_change_turn_names_its_file_and_reports_nothing_unrecognized() {
    let recorded = Transcript::load(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/codex-0.164.0-file-change-approval.jsonl"
    ));
    let (mut driver, opened) = open(SessionMode::Fresh);
    let replayed = Replay::new(&recorded)
        .ignore("/params/clientInfo/version")
        .added_since_recording("/params/approvalsReviewer")
        .prompt("Create a file named rec.txt containing the single word rec and nothing else")
        .answer_permissions(PermissionDecision::Allow)
        .run(&mut driver, &opened);
    assert_eq!(
        replayed.sent, 6,
        "initialize, initialized, thread, turn and two approvals"
    );
    assert!(replayed.unsent.is_empty());
    let events = replayed.events;
    let unrecognized: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, Event::Unrecognized { .. }))
        .collect();
    assert!(unrecognized.is_empty(), "{unrecognized:?}");
    let asked: Vec<(&str, String)> = events
        .iter()
        .filter_map(|e| match e {
            Event::PermissionRequested { request, .. } => {
                Some((request.tool.as_str(), shown(&request.input)))
            }
            _ => None,
        })
        .collect();
    assert_eq!(asked[0], ("fileChange", "rec.txt".into()));
    assert_eq!(asked[1].0, "commandExecution");
    assert!(asked[1].1.contains("cat rec.txt"), "{asked:?}");
    // The log's targets: the file relative to the working directory, and the
    // command without Codex's `bash -lc` wrapper. Recorded payloads.
    assert_eq!(
        started(&events),
        [
            (
                "fileChange".to_owned(),
                ToolTarget::file("/workspace/rec.txt", "/workspace")
            ),
            (
                "commandExecution".to_owned(),
                ToolTarget::command("cat rec.txt && printf '\\nbytes=' && wc -c < rec.txt")
            ),
        ]
    );
    assert!(events.contains(&Event::TurnEnded {
        turn: 1,
        outcome: TurnOutcome::Completed
    }));
}

/// The tool calls in `events`, each with the name and target it was logged with.
fn started(events: &[Event]) -> Vec<(String, Option<ToolTarget>)> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::ToolStarted { name, target, .. } => Some((name.clone(), target.clone())),
            _ => None,
        })
        .collect()
}

/// Items that name no file or command leave the target absent; an MCP call
/// names its server and tool and never its arguments.
#[test]
fn a_tool_item_targets_its_server_and_tool_and_others_name_nothing() {
    let (mut driver, _, _) = ready(SessionMode::Fresh, "t1");
    driver.submit("go").unwrap();
    let events: Vec<Event> = [
        json!({"method": "item/started", "params": {"item": {"type": "mcpToolCall", "id": "m1", "server": "github", "tool": "list_issues", "arguments": {"token": "hunter2"}}, "startedAtMs": 0, "threadId": "t1", "turnId": "u1"}}),
        json!({"method": "item/started", "params": {"item": {"type": "webSearch", "id": "w1", "query": "private question"}, "startedAtMs": 0, "threadId": "t1", "turnId": "u1"}}),
        json!({"method": "item/started", "params": {"item": {"type": "commandExecution", "id": "c2", "command": "deploy --token=abc123 --env prod"}, "startedAtMs": 0, "threadId": "t1", "turnId": "u1"}}),
    ]
    .iter()
    .flat_map(|m| feed(&mut driver, m).0)
    .collect();
    assert_eq!(
        started(&events),
        [
            (
                "mcpToolCall".to_owned(),
                ToolTarget::mcp(Some("github"), "list_issues")
            ),
            ("webSearch".to_owned(), None),
            (
                "commandExecution".to_owned(),
                ToolTarget::command("deploy --token=abc123 --env prod")
            ),
        ]
    );
    let Some(Some(command)) = started(&events).pop().map(|(_, t)| t) else {
        panic!("{events:?}")
    };
    assert_eq!(command.value, "deploy --token=[redacted] --env prod");
}

/// The text a permission line shows for `input`: its `path`, else its `command`.
fn shown(input: &Value) -> String {
    ["path", "command"]
        .iter()
        .find_map(|key| input[*key].as_str())
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn a_patch_approval_lists_every_file_relative_to_the_working_directory() {
    let (mut driver, _, _) = ready(SessionMode::Fresh, "t1");
    driver.submit("two files").unwrap();
    feed(
        &mut driver,
        &json!({"method": "item/started", "params": {"threadId": "t1", "turnId": "u1", "item": {
        "type": "fileChange", "id": "p1", "status": "inProgress",
        "changes": [
            {"path": "/workspace/src/a.rs", "kind": {"type": "add"}, "diff": "x\n"},
            {"path": "/elsewhere/b.rs", "kind": {"type": "update", "move_path": null}, "diff": "y\n"},
        ]}}}),
    );
    let (events, _) = feed(
        &mut driver,
        &json!({"id": 3, "method": "item/fileChange/requestApproval",
            "params": {"itemId": "p1", "threadId": "t1", "turnId": "u1", "startedAtMs": 0,
                       "reason": null, "grantRoot": null}}),
    );
    let Event::PermissionRequested { request, .. } = &events[0] else {
        panic!("{events:?}")
    };
    assert_eq!(request.tool, "fileChange");
    assert_eq!(request.input["path"], "src/a.rs, /elsewhere/b.rs");
    assert_eq!(request.input["itemId"], "p1", "Codex's own fields stay");

    // A patch Codex never announced is asked about as it came.
    let (events, _) = feed(
        &mut driver,
        &json!({"id": 4, "method": "item/fileChange/requestApproval",
            "params": {"itemId": "unknown", "threadId": "t1", "turnId": "u1", "startedAtMs": 0}}),
    );
    let Event::PermissionRequested { request, .. } = &events[0] else {
        panic!("{events:?}")
    };
    assert!(request.input.get("path").is_none());
}

#[test]
fn streams_and_bookkeeping_nobody_shows_are_ignored_not_unrecognized() {
    let (mut driver, _, _) = ready(SessionMode::Fresh, "t1");
    driver.submit("think").unwrap();
    for method in [
        "item/reasoning/textDelta",
        "item/reasoning/summaryTextDelta",
        "item/reasoning/summaryPartAdded",
        "item/commandExecution/outputDelta",
        "item/fileChange/outputDelta",
        "turn/diff/updated",
        "hook/started",
        "hook/completed",
        "account/rateLimits/updated",
    ] {
        let (events, frames) = feed(&mut driver, &json!({"method": method, "params": {}}));
        assert!(
            events.is_empty() && frames.is_empty(),
            "{method}: {events:?}"
        );
    }
    // Between turns too (the rate limits arrive whenever Codex likes).
    let (mut idle, _, _) = ready(SessionMode::Fresh, "t2");
    let (events, _) = feed(
        &mut idle,
        &json!({"method": "account/rateLimits/updated", "params": {}}),
    );
    assert!(events.is_empty(), "{events:?}");
    // What nothing here handles is still reported.
    let (events, _) = feed(
        &mut driver,
        &json!({"method": "thread/compacted", "params": {}}),
    );
    assert_eq!(
        events,
        [Event::Unrecognized {
            kind: "thread/compacted".into()
        }]
    );
}

#[test]
fn resume_and_fork_ask_for_the_thread_without_its_history() {
    // codex-cli 0.164.0 warns on every resume and fork that hydrating the full
    // history is deprecated; the driver reads only the thread's ID.
    let (_, _, request) = ready(SessionMode::Resume(session("t-old")), "t-old");
    assert_eq!(request["params"]["excludeTurns"], true);
    let (_, _, request) = ready(SessionMode::Fork(session("t-old")), "t-new");
    assert_eq!(request["params"]["excludeTurns"], true);
    let (_, _, request) = ready(SessionMode::Fresh, "t1");
    assert!(request["params"].get("excludeTurns").is_none());
}

/// Open a thread whose response reports `settings` beside the thread, with
/// `profile` as the permission profile Branchyard prepared.
fn open_reporting(profile: Option<&str>, settings: Value) -> (Vec<Event>, Value) {
    let mut driver = Codex::new(vec!["codex".into()]);
    let opened = driver
        .open(Open {
            permission_profile: profile.map(str::to_owned),
            ..fresh()
        })
        .unwrap();
    let mut thread_request = Value::Null;
    let events = handshake(&mut driver, &opened.frames, |frame| {
        match frame["method"].as_str() {
            Some("initialize") => vec![json!({"id": frame["id"], "result": {}})],
            Some("thread/start") => {
                thread_request = frame.clone();
                let mut result = settings.clone();
                result["thread"] = json!({"id": "t1"});
                vec![json!({"id": frame["id"], "result": result})]
            }
            _ => Vec::new(),
        }
    });
    (events, thread_request)
}

fn refusal(events: &[Event]) -> Option<&str> {
    events.iter().find_map(|e| match e {
        Event::OpenFailed { reason } => Some(reason.as_str()),
        _ => None,
    })
}

/// Codex reports the settings it runs the thread with, and a configuration
/// the user or an administrator wrote can change them. A thread that would
/// run commands without asking Branchyard is refused before the first turn.
#[test]
fn a_thread_that_would_not_ask_branchyard_is_refused() {
    let asks = json!({
        "approvalPolicy": "untrusted",
        "approvalsReviewer": "user",
        "sandbox": {"type": "workspaceWrite"},
    });
    let (events, request) = open_reporting(None, asks.clone());
    assert_eq!(refusal(&events), None, "{events:?}");
    assert!(events.contains(&Event::Ready));
    assert_eq!(request["params"]["approvalPolicy"], "untrusted");
    assert_eq!(request["params"]["approvalsReviewer"], "user");
    assert_eq!(request["params"]["sandbox"], "workspace-write");

    for (field, value, says) in [
        ("approvalPolicy", json!("never"), "approval policy never"),
        (
            "approvalsReviewer",
            json!("auto_review"),
            "decided by auto_review",
        ),
        (
            "sandbox",
            json!({"type": "dangerFullAccess"}),
            "wider than workspace-write",
        ),
    ] {
        let mut reported = asks.clone();
        reported[field] = value;
        let (events, _) = open_reporting(None, reported);
        let reason = refusal(&events).unwrap_or_else(|| panic!("{field}: {events:?}"));
        assert!(reason.contains(says), "{field}: {reason}");
        assert!(!events.contains(&Event::Ready), "{field}");
    }
}

/// A permission profile Branchyard wrote sets the sandbox, so the request
/// names no sandbox of its own, and the thread must report that profile.
#[test]
fn a_permission_profile_sets_the_sandbox_and_must_be_the_one_reported() {
    let settings = |id: &str| {
        json!({
            "approvalPolicy": "untrusted",
            "approvalsReviewer": "user",
            "sandbox": {"type": "dangerFullAccess"},
            "activePermissionProfile": {"id": id},
        })
    };
    let (events, request) = open_reporting(Some("branchyard"), settings("branchyard"));
    assert_eq!(refusal(&events), None, "{events:?}");
    assert!(request["params"].get("sandbox").is_none(), "{request}");

    let (events, _) = open_reporting(Some("branchyard"), settings(":workspace"));
    let reason = refusal(&events).unwrap();
    assert!(
        reason.contains("permission profile \"branchyard\""),
        "{reason}"
    );
}

/// An approval with a reason asks to run a command outside the sandbox. It
/// is its own tool, so a rule that allows `commandExecution` does not allow
/// leaving the sandbox.
#[test]
fn a_command_asking_to_leave_the_sandbox_is_its_own_tool() {
    let (mut driver, _, _) = ready(SessionMode::Fresh, "t1");
    driver.submit("fetch the crate").unwrap();
    let (events, _) = feed(
        &mut driver,
        &json!({"id": 4, "method": "item/commandExecution/requestApproval",
            "params": {"itemId": "i1", "threadId": "t1", "turnId": "u1", "startedAtMs": 0,
                "command": "cargo fetch", "reason": "needs network access"}}),
    );
    let Event::PermissionRequested { request, .. } = &events[0] else {
        panic!("{events:?}")
    };
    assert_eq!(request.tool, branchyard_harness::codex::ESCALATED_COMMAND);
    assert_eq!(request.input["command"], "cargo fetch");
}
