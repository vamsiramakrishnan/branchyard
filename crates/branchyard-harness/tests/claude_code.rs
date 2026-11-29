//! Claude Code driver against a recorded Claude Code 2.1.283 session and
//! frames shaped by the Agent SDK's published stdout protocol types.

#![allow(clippy::unwrap_used)] // tests: a panic is the failure report
use branchyard_harness::claude_code::{mcp_config, ClaudeCode};
use branchyard_harness::conformance::{decode, feed, handshake, Replay, Transcript};
use branchyard_harness::{
    Driver, Event, Instructions, McpServer, NativeSession, Open, Opened, PermissionDecision,
    PermissionKey, Rejected, RemoteMcpServer, RemoteTransport, SessionMode, ToolTarget,
    TurnOutcome,
};
use serde_json::{json, Value};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/claude-code-2.1.283-stream-json-turn.jsonl"
);

fn open_with(mode: SessionMode) -> (ClaudeCode, Opened) {
    let mut driver = ClaudeCode::new(vec!["claude".into()]);
    let opened = driver
        .open(Open {
            mode,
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
        })
        .unwrap();
    assert_eq!(opened.launch.cwd, "/workspace");
    (driver, opened)
}

fn open(mode: SessionMode) -> (ClaudeCode, Vec<String>, Value) {
    let (driver, opened) = open_with(mode);
    let initialize = decode(&opened.frames[0]);
    (driver, opened.launch.argv, initialize)
}

/// Play Claude Code's side of the handshake.
fn answer(frame: &Value) -> Vec<Value> {
    match frame["request"]["subtype"].as_str() {
        Some("initialize") => vec![
            json!({"type": "control_response", "response": {"subtype": "success", "request_id": frame["request_id"], "response": {}}}),
        ],
        _ => Vec::new(),
    }
}

fn ready(mode: SessionMode) -> ClaudeCode {
    let (mut driver, opened) = open_with(mode);
    let events = handshake(&mut driver, &opened.frames, answer);
    assert_eq!(events, vec![Event::Ready]);
    driver
}

fn session(id: &str) -> NativeSession {
    NativeSession::new(id).unwrap()
}

fn init(id: &str) -> Value {
    json!({"type": "system", "subtype": "init", "session_id": id, "permissionMode": "default"})
}

#[test]
fn launch_matches_the_agent_sdk_invocation() {
    let (_, argv, initialize) = open(SessionMode::Fresh);
    assert_eq!(
        argv,
        [
            "claude",
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-prompt-tool",
            "stdio",
            "--permission-mode",
            "default"
        ]
    );
    assert_eq!(initialize["type"], "control_request");
    assert_eq!(
        initialize["request"],
        json!({
            "subtype": "initialize",
            "hooks": {"PreToolUse": [{"matcher": "*", "hookCallbackIds": ["branchyard-pre-tool-use"]}]},
        })
    );

    let (_, argv, _) = open(SessionMode::Resume(session("parent")));
    assert!(argv.ends_with(&["--resume".into(), "parent".into()]));
    let (_, argv, _) = open(SessionMode::Fork(session("parent")));
    assert!(argv.ends_with(&["--resume".into(), "parent".into(), "--fork-session".into()]));
}

/// Replay the recorded session: the driver's frames match what Claude Code
/// accepted, and the recorded output maps to the expected events.
#[test]
fn replays_a_recorded_claude_code_turn() {
    let recorded = Transcript::load(FIXTURE);
    let (mut driver, opened) = open_with(SessionMode::Fresh);
    // The request ID and the user message's random UUID are chosen per run;
    // every other field equals the recorded frame.
    let replayed = Replay::new(&recorded)
        .alias("/request_id")
        .added_since_recording("/request/hooks")
        .alias("/uuid")
        .prompt("Say hello.")
        .run(&mut driver, &opened);
    assert_eq!(replayed.sent, 2, "initialize and the user message");
    assert!(replayed.unsent.is_empty());
    let recorded_uuid = &recorded.rows[2].frame["uuid"];
    let our_uuid = replayed.ours(recorded_uuid).unwrap().as_str().unwrap();
    assert_ne!(
        Some(our_uuid),
        recorded_uuid.as_str(),
        "a fresh UUID per run"
    );
    let our_uuid = our_uuid.to_owned();
    let events = replayed.events;

    let session = session("73f1902f-b14d-4d40-8751-169fd42fec8c");
    assert_eq!(events[0], Event::Ready);
    assert_eq!(
        events[1],
        Event::TurnAccepted {
            turn: 1,
            native: Some(our_uuid)
        }
    );
    assert!(events.contains(&Event::SessionStarted {
        session,
        forked_from: None
    }));
    assert!(events.contains(&Event::MessageDelta {
        turn: 1,
        text: "Hello! What can I help you with today?".into()
    }));
    let usage = events
        .iter()
        .find_map(|e| match e {
            Event::UsageObserved { usage, .. } if usage.cumulative => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.cost_usd, Some(0.0404016));
    assert!(usage.output_tokens.unwrap() > 0);
    assert_eq!(
        events.last(),
        Some(&Event::TurnEnded {
            turn: 1,
            outcome: TurnOutcome::Completed
        })
    );
    assert!(!events
        .iter()
        .any(|e| matches!(e, Event::ProtocolViolation { .. })));
}

/// A Bash call that asks to run outside Claude Code's sandbox is its own
/// tool, so a rule that allows `Bash` does not allow leaving the sandbox.
#[test]
fn a_bash_call_leaving_the_sandbox_is_its_own_tool() {
    let mut driver = ready(SessionMode::Fresh);
    driver.submit("fetch it").unwrap();
    for (n, request) in [
        json!({"subtype": "can_use_tool", "tool_name": "Bash",
            "input": {"command": "curl x", "dangerouslyDisableSandbox": true}}),
        json!({"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "curl x"},
            "decision_reason_type": "sandboxOverride"}),
    ]
    .into_iter()
    .enumerate()
    {
        let frame =
            json!({"type": "control_request", "request_id": format!("p{n}"), "request": request});
        let (events, _) = feed(&mut driver, &frame);
        let Event::PermissionRequested { request, .. } = &events[0] else {
            panic!("{events:?}")
        };
        assert_eq!(
            request.tool,
            branchyard_harness::claude_code::UNSANDBOXED_BASH
        );
        assert_eq!(request.input["command"], "curl x");
    }
}

#[test]
fn permission_prompts_round_trip() {
    let mut driver = ready(SessionMode::Fresh);
    driver.submit("edit the file").unwrap();
    let request = json!({
        "type": "control_request",
        "request_id": "perm-1",
        "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}},
    });
    let (events, _) = feed(&mut driver, &request);
    let Event::PermissionRequested {
        turn: Some(1),
        request,
    } = &events[0]
    else {
        panic!("{events:?}")
    };
    assert_eq!(
        (request.tool.as_str(), &request.input),
        ("Bash", &json!({"command": "ls"}))
    );

    let frames = driver
        .respond(&request.key, PermissionDecision::Allow)
        .unwrap();
    assert_eq!(
        decode(&frames[0]),
        json!({"type": "control_response", "response": {"subtype": "success", "request_id": "perm-1",
            "response": {"behavior": "allow", "updatedInput": {"command": "ls"}}}})
    );
    assert_eq!(
        driver.respond(&request.key, PermissionDecision::Allow),
        Err(Rejected::UnknownPermission)
    );

    feed(
        &mut driver,
        &json!({"type": "control_request", "request_id": "perm-2",
            "request": {"subtype": "can_use_tool", "tool_name": "Write", "input": {}}}),
    );
    let frames = driver
        .respond(
            &PermissionKey("perm-2".into()),
            PermissionDecision::Deny {
                message: "not in scope".into(),
            },
        )
        .unwrap();
    assert_eq!(
        decode(&frames[0])["response"]["response"],
        json!({"behavior": "deny", "message": "not in scope"})
    );

    feed(
        &mut driver,
        &json!({"type": "control_request", "request_id": "perm-3",
            "request": {"subtype": "can_use_tool", "tool_name": "Write", "input": {}}}),
    );
    let (events, _) = feed(
        &mut driver,
        &json!({"type": "control_cancel_request", "request_id": "perm-3"}),
    );
    assert_eq!(
        events,
        vec![Event::PermissionWithdrawn {
            key: PermissionKey("perm-3".into())
        }]
    );
}

#[test]
fn unsupported_control_requests_are_answered_not_left_waiting() {
    let mut driver = ready(SessionMode::Fresh);
    let (events, frames) = feed(
        &mut driver,
        &json!({"type": "control_request", "request_id": "hook-1", "request": {"subtype": "hook_callback"}}),
    );
    assert_eq!(
        events,
        vec![Event::UnsupportedRequest {
            method: "control_request/hook_callback".into()
        }]
    );
    assert_eq!(frames[0]["response"]["subtype"], "error");
    assert_eq!(frames[0]["response"]["request_id"], "hook-1");
}

#[test]
fn interrupts_are_acknowledged_then_end_the_turn() {
    let mut driver = ready(SessionMode::Fresh);
    assert_eq!(driver.interrupt(), Err(Rejected::NoTurn));
    driver.submit("long task").unwrap();
    let frames = driver.interrupt().unwrap();
    let interrupt = decode(&frames[0]);
    assert_eq!(interrupt["request"], json!({"subtype": "interrupt"}));

    let (events, _) = feed(
        &mut driver,
        &json!({"type": "control_response", "response": {"subtype": "success", "request_id": interrupt["request_id"]}}),
    );
    assert_eq!(events, vec![Event::InterruptAcknowledged { turn: 1 }]);
    let (events, _) = feed(
        &mut driver,
        &json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "terminal_reason": "aborted_streaming", "errors": []}),
    );
    assert_eq!(
        events.last(),
        Some(&Event::TurnEnded {
            turn: 1,
            outcome: TurnOutcome::Interrupted
        })
    );
}

/// A spending limit is passed as `--max-budget-usd`, and the turn Claude
/// Code stops at it ends at that limit; a limit that is not a positive
/// number is refused before launch.
#[test]
fn a_spending_limit_is_passed_and_stopping_at_it_is_a_limit() {
    let mut driver = ClaudeCode::new(vec!["claude".into()]);
    let opened = driver
        .open(Open {
            max_budget_usd: Some(0.0125),
            ..Open::new(SessionMode::Fresh, "/workspace")
        })
        .unwrap();
    let argv = opened.launch.argv;
    let at = argv.iter().position(|a| a == "--max-budget-usd").unwrap();
    assert_eq!(argv[at + 1], "0.0125");
    for usd in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        let refused = ClaudeCode::new(vec!["claude".into()]).open(Open {
            max_budget_usd: Some(usd),
            ..Open::new(SessionMode::Fresh, "/workspace")
        });
        assert!(
            matches!(refused, Err(Rejected::InvalidOpen(_))),
            "{usd}: {refused:?}"
        );
    }
    let (_, argv, _) = open(SessionMode::Fresh);
    assert!(!argv.contains(&"--max-budget-usd".to_owned()));

    let mut driver = ready(SessionMode::Fresh);
    let turn = driver.submit("go").unwrap().turn;
    let result = json!({"type": "result", "subtype": "error_max_budget_usd", "is_error": true, "total_cost_usd": 0.013});
    let (events, _) = feed(&mut driver, &result);
    assert_eq!(
        events.last(),
        Some(&Event::TurnEnded {
            turn,
            outcome: TurnOutcome::LimitReached {
                limit: "max_budget_usd".into()
            }
        })
    );
}

#[test]
fn limits_and_errors_are_distinct_outcomes() {
    let mut driver = ready(SessionMode::Fresh);
    for (result, expected) in [
        (
            json!({"type": "result", "subtype": "error_max_turns", "is_error": true}),
            TurnOutcome::LimitReached {
                limit: "max_turns".into(),
            },
        ),
        (
            json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "errors": ["boom"]}),
            TurnOutcome::Failed {
                message: "boom".into(),
            },
        ),
        (
            json!({"type": "result", "subtype": "success", "is_error": true, "result": "API Error: 529"}),
            TurnOutcome::Failed {
                message: "API Error: 529".into(),
            },
        ),
    ] {
        let turn = driver.submit("go").unwrap().turn;
        let (events, _) = feed(&mut driver, &result);
        assert_eq!(
            events.last(),
            Some(&Event::TurnEnded {
                turn,
                outcome: expected
            })
        );
        let usage = events.iter().find_map(|e| match e {
            Event::UsageObserved { usage, .. } => Some(usage),
            _ => None,
        });
        // Missing usage is unknown, never zero.
        assert_eq!(usage.unwrap().input_tokens, None);
    }
}

#[test]
fn resume_and_fork_identities_are_verified() {
    let mut driver = ready(SessionMode::Resume(session("original")));
    driver.submit("continue").unwrap();
    let (events, _) = feed(&mut driver, &init("someone-else"));
    assert!(
        matches!(&events[0], Event::ProtocolViolation { detail } if detail.contains("resume of original"))
    );

    let mut driver = ready(SessionMode::Fork(session("parent")));
    driver.submit("branch").unwrap();
    let (events, _) = feed(&mut driver, &init("parent"));
    assert!(
        matches!(&events[0], Event::ProtocolViolation { detail } if detail.contains("kept the parent"))
    );

    let mut driver = ready(SessionMode::Fork(session("parent")));
    driver.submit("branch").unwrap();
    let (events, _) = feed(&mut driver, &init("child"));
    assert_eq!(
        events,
        vec![Event::SessionStarted {
            session: session("child"),
            forked_from: Some(session("parent"))
        }]
    );
    // Later turns repeat init for the same session without new events.
    assert_eq!(feed(&mut driver, &init("child")).0, vec![]);
}

#[test]
fn submitting_requires_a_handshake_and_one_turn_at_a_time() {
    let (mut driver, _, _) = open(SessionMode::Fresh);
    assert_eq!(driver.submit("early"), Err(Rejected::NotReady));
    let mut driver = ready(SessionMode::Fresh);
    driver.submit("one").unwrap();
    assert_eq!(driver.submit("two"), Err(Rejected::TurnInProgress));
}

/// A result answering another message, or none, is a turn the CLI ran of
/// its own: recorded with its cost, while the turn in flight goes on.
#[test]
fn a_result_for_another_message_does_not_end_the_turn() {
    let mut driver = ready(SessionMode::Fresh);
    driver.submit("mine").unwrap();
    for result in [
        json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuid": "not-ours", "total_cost_usd": 0.5}),
        json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": [], "total_cost_usd": 0.5}),
    ] {
        let (events, _) = feed(&mut driver, &result);
        assert!(
            matches!(&events[..], [
                Event::UsageObserved { turn: Some(1), usage },
                Event::Warning { message },
            ] if usage.cumulative
                && usage.cost_usd == Some(0.5)
                && message.contains("a turn of its own")),
            "{events:?}"
        );
    }
    let closed = driver.transport_closed();
    assert!(matches!(
        closed[..],
        [Event::OutcomeUnknown { turn: 1, .. }, Event::SessionClosed]
    ));
}

/// A result of the CLI's own that says nothing is queued after it
/// (`queued_turn_count` 0) does not end the turn: Claude Code says so with
/// messages still queued, and runs them. The turn's message, and an
/// accepted steer queued behind it, still run, and the turn ends at their
/// result.
#[test]
fn a_foreign_result_with_nothing_queued_does_not_end_the_turn() {
    for answered in [json!(["not-ours"]), json!([])] {
        let mut driver = ready(SessionMode::Fresh);
        let uuid = submit(&mut driver, "mine");
        feed(&mut driver, &lifecycle(&uuid, "queued"));
        let steer = decode(&driver.steer("more").unwrap()[0])["uuid"]
            .as_str()
            .unwrap()
            .to_owned();
        feed(&mut driver, &lifecycle(&steer, "queued"));
        let last = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": answered, "queued_turn_count": 0, "total_cost_usd": 0.5});
        let (events, _) = feed(&mut driver, &last);
        assert!(
            matches!(&events[..], [
                Event::UsageObserved { turn: Some(1), usage },
                Event::Warning { message },
            ] if usage.cost_usd == Some(0.5) && message.contains("a turn of its own")),
            "{events:?}"
        );
        feed(&mut driver, &lifecycle(&uuid, "started"));
        let own = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": [uuid, steer], "queued_turn_count": 0});
        let (events, _) = feed(&mut driver, &own);
        assert_eq!(turn_ends(&events), [&TurnOutcome::Completed]);
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::ProtocolViolation { .. } | Event::SteerRejected { .. }
            )),
            "{events:?}"
        );
        assert_eq!(driver.submit("next").map(|s| s.turn), Ok(2));
    }
}

/// The turn's message reported `completed` or `cancelled` with no result
/// answering it and no cycle of it running is a definite end: completed
/// with a warning, interrupted when Branchyard asked, failed when dropped.
/// A steer queued behind a completed message still runs, and the turn ends
/// at its result; behind a cancelled one it is rejected, never dropped
/// silently.
#[test]
fn the_turns_message_ending_with_no_result_ends_the_turn() {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "mine");
    feed(&mut driver, &lifecycle(&uuid, "queued"));
    let (events, _) = feed(&mut driver, &lifecycle(&uuid, "completed"));
    assert!(
        matches!(&events[..], [
            Event::Warning { message },
            Event::TurnEnded { turn: 1, outcome: TurnOutcome::Completed },
        ] if message.contains("no result")),
        "{events:?}"
    );
    assert_eq!(driver.submit("next").map(|s| s.turn), Ok(2));

    // A steer queued behind it keeps the turn open until it is answered.
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "mine");
    feed(&mut driver, &lifecycle(&uuid, "queued"));
    let steer = decode(&driver.steer("more").unwrap()[0])["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    feed(&mut driver, &lifecycle(&steer, "queued"));
    let (events, _) = feed(&mut driver, &lifecycle(&uuid, "completed"));
    assert!(turn_ends(&events).is_empty(), "{events:?}");
    feed(&mut driver, &lifecycle(&steer, "started"));
    let answer = json!({"type": "assistant", "message": {"id": "m", "content": [{"type": "text", "text": "bananas"}]}});
    let (events, _) = feed(&mut driver, &answer);
    assert!(events.contains(&Event::MessageDelta {
        turn: 1,
        text: "bananas".into()
    }));
    let result = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": [steer], "queued_turn_count": 0});
    assert_eq!(
        turn_ends(&feed(&mut driver, &result).0),
        [&TurnOutcome::Completed]
    );

    // Interrupted: the steer queued behind it is rejected with it.
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "mine");
    feed(&mut driver, &lifecycle(&uuid, "queued"));
    driver.steer("more").unwrap();
    driver.interrupt().unwrap();
    let (events, _) = feed(&mut driver, &lifecycle(&uuid, "cancelled"));
    assert!(
        matches!(
            &events[..],
            [
                Event::SteerRejected {
                    turn: 1,
                    steer: 1,
                    ..
                },
                Event::TurnEnded {
                    turn: 1,
                    outcome: TurnOutcome::Interrupted
                },
            ]
        ),
        "{events:?}"
    );
}

/// The turn's message joined a cycle of the CLI's own and completed in
/// it before that cycle's result: the turn waits for the result, and ends
/// there even when the result does not name it, warning that nothing
/// answered its message; a result that does name it ends it quietly.
#[test]
fn a_message_completed_in_a_running_cycle_ends_at_its_result() {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "mine");
    feed(&mut driver, &lifecycle(&uuid, "queued"));
    feed(&mut driver, &lifecycle(&uuid, "started"));
    let (events, _) = feed(&mut driver, &lifecycle(&uuid, "completed"));
    assert!(turn_ends(&events).is_empty(), "{events:?}");
    let result = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": ["notification"], "queued_turn_count": 0, "total_cost_usd": 0.5});
    let (events, _) = feed(&mut driver, &result);
    assert!(
        matches!(&events[..], [
            Event::UsageObserved { turn: Some(1), .. },
            Event::Warning { message: foreign },
            Event::Warning { message: unanswered },
            Event::TurnEnded { turn: 1, outcome: TurnOutcome::Completed },
        ] if foreign.contains("a turn of its own") && unanswered.contains("no result")),
        "{events:?}"
    );

    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "mine");
    feed(&mut driver, &lifecycle(&uuid, "started"));
    feed(&mut driver, &lifecycle(&uuid, "completed"));
    let result = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": ["notification", uuid], "queued_turn_count": 0});
    let (events, _) = feed(&mut driver, &result);
    assert!(
        matches!(
            &events[..],
            [
                Event::UsageObserved { turn: Some(1), .. },
                Event::TurnEnded {
                    turn: 1,
                    outcome: TurnOutcome::Completed
                },
            ]
        ),
        "{events:?}"
    );
}

/// A steered message started at the tool result of a cycle that names
/// another message joins that cycle: the frames after it, which name no
/// message, are the turn's, its tool calls and text included.
#[test]
fn a_steer_that_joins_a_foreign_cycle_keeps_its_text_and_tools() {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "mine");
    feed(&mut driver, &lifecycle(&uuid, "queued"));
    let steer = decode(&driver.steer("more").unwrap()[0])["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    feed(&mut driver, &lifecycle(&steer, "queued"));
    let frame =
        |content: Value| json!({"type": "assistant", "message": {"id": "m", "content": [content]}});
    let mut named = frame(json!({"type": "tool_use", "id": "theirs", "name": "Bash"}));
    named["user_message_uuid"] = json!("notification");
    let mut events = feed(&mut driver, &named).0;
    feed(&mut driver, &lifecycle(&steer, "started"));
    for content in [
        json!({"type": "tool_use", "id": "ours", "name": "Read"}),
        json!({"type": "text", "text": "bananas"}),
    ] {
        events.extend(feed(&mut driver, &frame(content)).0);
    }
    let tools: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            Event::ToolStarted { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tools, ["ours"]);
    assert!(
        events.contains(&Event::MessageDelta {
            turn: 1,
            text: "bananas".into()
        }),
        "{events:?}"
    );
}

/// The real steer follow-up recording, read as a resume would see it: the
/// recording's first message is a cycle of the CLI's own, and its queued
/// second message is the turn's prompt. That cycle's result says
/// `queued_turn_count` 0 with the prompt queued, and the prompt still runs:
/// the turn ends at the prompt's own result, with its text.
#[test]
fn a_prompt_queued_behind_a_cycle_reporting_nothing_queued_still_runs() {
    let recorded = steer_fixture("follow-up");
    let their_prompt = recorded.rows[2].frame["uuid"].as_str().unwrap().to_owned();
    let queued = recorded.rows[6].frame["uuid"].as_str().unwrap().to_owned();
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, STEER_PROMPT);
    let mut events = Vec::new();
    for row in &recorded.rows[3..] {
        if row.frame["type"] == "user" {
            continue;
        }
        let line = row
            .frame
            .to_string()
            .replace(&their_prompt, "the-clis-own")
            .replace(&queued, &uuid);
        events.extend(feed(&mut driver, &serde_json::from_str(&line).unwrap()).0);
    }
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed]);
    assert!(
        events.iter().any(
            |e| matches!(e, Event::Warning { message } if message.contains("a turn of its own"))
        ),
        "{events:?}"
    );
    let texts: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            Event::MessageDelta { turn: 1, text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        matches!(&texts[..], [text] if text.contains(STEER_PROMPT)),
        "{texts:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ProtocolViolation { .. })),
        "{events:?}"
    );
    assert!(matches!(
        events.last(),
        Some(Event::TurnEnded { turn: 1, .. })
    ));
}

fn branchyard_server() -> McpServer {
    McpServer {
        name: "branchyard".into(),
        command: "/usr/local/bin/by".into(),
        args: vec!["mcp".into(), "--branch".into(), "b".into()],
        env: vec![("BRANCHYARD_TOKEN".into(), "t0k".into())],
    }
}

#[test]
fn mcp_servers_are_one_mcp_config_argument_in_the_agent_sdk_shape() {
    // The Agent SDK passes `--mcp-config JSON.stringify({mcpServers})`, each
    // value an McpStdioServerConfig; that is also the file's content.
    assert_eq!(
        serde_json::from_str::<Value>(&mcp_config(&[branchyard_server()], &[])).unwrap(),
        json!({"mcpServers": {"branchyard": {
            "type": "stdio",
            "command": "/usr/local/bin/by",
            "args": ["mcp", "--branch", "b"],
            "env": {"BRANCHYARD_TOKEN": "t0k"},
        }}})
    );
    // Given a file, the argument is its path: nothing of the servers is on
    // the command line.
    let mut driver = ClaudeCode::new(vec!["claude".into()]);
    let opened = driver
        .open(Open {
            mcp_servers: vec![branchyard_server()],
            mcp_config_file: Some("/home/b/.branchyard/claude-mcp.json".into()),
            ..Open::new(SessionMode::Resume(session("s1")), "/workspace")
        })
        .unwrap();
    let argv = &opened.launch.argv;
    let at = argv.iter().position(|a| a == "--mcp-config").unwrap();
    assert_eq!(argv[at + 1], "/home/b/.branchyard/claude-mcp.json");
    assert_eq!(argv.iter().filter(|a| *a == "--mcp-config").count(), 1);
    assert!(!argv.iter().any(|a| a.contains("t0k")), "{argv:?}");
    assert!(argv.contains(&"--resume".to_owned()));
    // Without a file, variables would be on the command line: refused.
    let mut driver = ClaudeCode::new(vec!["claude".into()]);
    let inline = driver.open(Open {
        mcp_servers: vec![branchyard_server()],
        ..Open::new(SessionMode::Fresh, "/workspace")
    });
    assert!(
        matches!(&inline, Err(Rejected::InvalidOpen(why)) if why.contains("mcp_config_file")),
        "{inline:?}"
    );
    // A relative file is refused too.
    let mut driver = ClaudeCode::new(vec!["claude".into()]);
    let relative = driver.open(Open {
        mcp_config_file: Some("claude-mcp.json".into()),
        ..Open::new(SessionMode::Fresh, "/workspace")
    });
    assert!(matches!(relative, Err(Rejected::InvalidOpen(_))));
    // Servers without variables may still go inline.
    let plain = McpServer {
        env: Vec::new(),
        ..branchyard_server()
    };
    let mut driver = ClaudeCode::new(vec!["claude".into()]);
    let opened = driver
        .open(Open {
            mcp_servers: vec![plain.clone()],
            ..Open::new(SessionMode::Fresh, "/workspace")
        })
        .unwrap();
    let argv = &opened.launch.argv;
    let at = argv.iter().position(|a| a == "--mcp-config").unwrap();
    assert_eq!(argv[at + 1], mcp_config(&[plain], &[]));
    // No servers, no flag.
    let (_, argv, _) = open(SessionMode::Fresh);
    assert!(!argv.contains(&"--mcp-config".to_owned()));
}

fn remote() -> RemoteMcpServer {
    RemoteMcpServer {
        name: "search".into(),
        transport: RemoteTransport::Http,
        url: "https://mcp.example.com/mcp".into(),
        headers: vec![("Authorization".into(), "Bearer h3ader".into())],
    }
}

#[test]
fn remote_mcp_servers_go_in_the_file_with_their_headers() {
    let sse = RemoteMcpServer {
        name: "events".into(),
        transport: RemoteTransport::Sse,
        headers: Vec::new(),
        ..remote()
    };
    // The shape Claude Code 2.1.283 connected to, headers included, when
    // checked against a local MCP server.
    assert_eq!(
        serde_json::from_str::<Value>(&mcp_config(&[], &[remote(), sse.clone()])).unwrap(),
        json!({"mcpServers": {
            "search": {"type": "http", "url": "https://mcp.example.com/mcp",
                       "headers": {"Authorization": "Bearer h3ader"}},
            "events": {"type": "sse", "url": "https://mcp.example.com/mcp", "headers": {}},
        }})
    );
    assert!(!format!("{:?}", remote()).contains("h3ader"));
    // Headers never go on the command line.
    let mut driver = ClaudeCode::new(vec!["claude".into()]);
    let inline = driver.open(Open {
        remote_mcp_servers: vec![remote()],
        ..Open::new(SessionMode::Fresh, "/workspace")
    });
    assert!(matches!(inline, Err(Rejected::InvalidOpen(_))));
    let mut driver = ClaudeCode::new(vec!["claude".into()]);
    let opened = driver
        .open(Open {
            remote_mcp_servers: vec![remote()],
            mcp_config_file: Some("/home/b/mcp.json".into()),
            ..Open::new(SessionMode::Fresh, "/workspace")
        })
        .unwrap();
    assert!(!opened.launch.argv.iter().any(|a| a.contains("h3ader")));
    // Bad URLs, headers and repeated names are refused.
    for bad in [
        RemoteMcpServer {
            url: "ftp://x".into(),
            ..remote()
        },
        RemoteMcpServer {
            headers: vec![("Bad Header".into(), "x".into())],
            ..remote()
        },
        RemoteMcpServer {
            headers: vec![("X".into(), "a\r\nInjected: 1".into())],
            ..remote()
        },
    ] {
        let mut driver = ClaudeCode::new(vec!["claude".into()]);
        let open = Open {
            remote_mcp_servers: vec![bad.clone()],
            mcp_config_file: Some("/home/b/mcp.json".into()),
            ..Open::new(SessionMode::Fresh, "/workspace")
        };
        assert!(
            matches!(driver.open(open), Err(Rejected::InvalidOpen(_))),
            "{bad:?}"
        );
    }
    let mut driver = ClaudeCode::new(vec!["claude".into()]);
    let twice = driver.open(Open {
        mcp_servers: vec![McpServer {
            name: "search".into(),
            ..branchyard_server()
        }],
        remote_mcp_servers: vec![remote()],
        mcp_config_file: Some("/home/b/mcp.json".into()),
        ..Open::new(SessionMode::Fresh, "/workspace")
    });
    assert!(matches!(twice, Err(Rejected::InvalidOpen(why)) if why.contains("twice")));
}

#[test]
fn unusable_mcp_servers_are_rejected_before_launch() {
    let cases = [
        McpServer {
            command: "by".into(),
            ..branchyard_server()
        },
        McpServer {
            name: "has space".into(),
            ..branchyard_server()
        },
        McpServer {
            env: vec![("A=B".into(), "c".into())],
            ..branchyard_server()
        },
    ];
    for server in cases {
        let mut driver = ClaudeCode::new(vec!["claude".into()]);
        let open = Open {
            mcp_servers: vec![server.clone()],
            mcp_config_file: Some("/home/b/mcp.json".into()),
            ..Open::new(SessionMode::Fresh, "/workspace")
        };
        assert!(
            matches!(driver.open(open), Err(Rejected::InvalidOpen(_))),
            "{server:?}"
        );
    }
    let mut driver = ClaudeCode::new(vec!["claude".into()]);
    let twice = Open {
        mcp_servers: vec![branchyard_server(), branchyard_server()],
        mcp_config_file: Some("/home/b/mcp.json".into()),
        ..Open::new(SessionMode::Fresh, "/workspace")
    };
    assert!(matches!(driver.open(twice), Err(Rejected::InvalidOpen(why)) if why.contains("twice")));
}

#[test]
fn instructions_load_as_a_plugin_or_append_to_the_system_prompt() {
    let launch = |instructions: Instructions| {
        let mut driver = ClaudeCode::new(vec!["claude".into()]);
        let opened = driver
            .open(Open {
                instructions: Some(instructions),
                ..Open::new(SessionMode::Fresh, "/workspace")
            })
            .unwrap();
        opened.launch.argv
    };
    let argv = launch(Instructions {
        text: "Delegate.".into(),
        plugin_dir: Some("/repo/.branchyard/plugin".into()),
        plugin_append: None,
    });
    let at = argv.iter().position(|a| a == "--plugin-dir").unwrap();
    assert_eq!(argv[at + 1], "/repo/.branchyard/plugin");
    assert!(!argv.contains(&"--append-system-prompt".to_owned()));
    let argv = launch(Instructions {
        text: "Extra.\n\nDelegate.".into(),
        plugin_dir: Some("/repo/.branchyard/plugin".into()),
        plugin_append: Some("Extra.".into()),
    });
    let at = argv.iter().position(|a| a == "--plugin-dir").unwrap();
    assert_eq!(argv[at + 1], "/repo/.branchyard/plugin");
    let at = argv
        .iter()
        .position(|a| a == "--append-system-prompt")
        .unwrap();
    assert_eq!(argv[at + 1], "Extra.");
    let argv = launch(Instructions {
        text: "Delegate.".into(),
        plugin_dir: None,
        plugin_append: None,
    });
    let at = argv
        .iter()
        .position(|a| a == "--append-system-prompt")
        .unwrap();
    assert_eq!(argv[at + 1], "Delegate.");
    let (_, argv, _) = open(SessionMode::Fresh);
    assert!(!argv
        .iter()
        .any(|a| a == "--plugin-dir" || a == "--append-system-prompt"));
}

fn steer_fixture(name: &str) -> Transcript {
    Transcript::load(format!(
        "{}/tests/fixtures/claude-code-2.1.283-steer-{name}.jsonl",
        env!("CARGO_MANIFEST_DIR")
    ))
}

const STEER_PROMPT: &str = "STEER-MESSAGE: also mention bananas";

fn turn_ends(events: &[Event]) -> Vec<&TurnOutcome> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::TurnEnded { outcome, .. } => Some(outcome),
            _ => None,
        })
        .collect()
}

/// Recorded against Claude Code 2.1.283 and a stand-in API: a message
/// written mid-turn is queued, delivered with the tool result into the
/// turn's next model call, and answered by the turn's one result.
#[test]
fn steered_input_joins_the_turn_at_its_next_model_call() {
    let recorded = steer_fixture("tool-boundary");
    let (mut driver, opened) = open_with(SessionMode::Fresh);
    let replayed = Replay::new(&recorded)
        .alias("/request_id")
        .added_since_recording("/request/hooks")
        .alias("/uuid")
        .prompt("TOOLTURN: please start")
        .steer(STEER_PROMPT)
        .run(&mut driver, &opened);
    assert_eq!(replayed.sent, 3, "initialize, the prompt and the steer");
    assert!(replayed.unsent.is_empty());
    let events = replayed.events;
    assert!(events.contains(&Event::SteerAccepted { turn: 1, steer: 1 }));
    assert!(events.iter().any(|e| matches!(e,
        Event::MessageDelta { text, .. } if text.contains("sent a new message while you were working")
            && text.contains(STEER_PROMPT))));
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed]);
    assert!(matches!(
        events.last(),
        Some(Event::TurnEnded { turn: 1, .. })
    ));
    assert!(!events.iter().any(|e| matches!(
        e,
        Event::ProtocolViolation { .. } | Event::SteerRejected { .. }
    )));
}

/// When the turn would end without another model call, the CLI runs the
/// queued message as a follow-up with its own result: the turn stays open
/// until that result, and ends once.
#[test]
fn a_steered_follow_up_keeps_the_turn_open_until_it_is_answered() {
    let recorded = steer_fixture("follow-up");
    let (mut driver, opened) = open_with(SessionMode::Fresh);
    let replayed = Replay::new(&recorded)
        .alias("/request_id")
        .added_since_recording("/request/hooks")
        .alias("/uuid")
        .prompt("TEXTTURN: please start")
        .steer(STEER_PROMPT)
        .run(&mut driver, &opened);
    assert_eq!(replayed.sent, 3);
    let events = replayed.events;
    let usage = events
        .iter()
        .filter(|e| matches!(e, Event::UsageObserved { turn: Some(1), usage } if usage.cumulative))
        .count();
    assert_eq!(usage, 2, "one per result");
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed]);
    let ended = events
        .iter()
        .position(|e| matches!(e, Event::TurnEnded { .. }))
        .unwrap();
    let answered = events
        .iter()
        .position(|e| matches!(e, Event::MessageDelta { text, .. } if text.contains(STEER_PROMPT)))
        .unwrap();
    assert!(answered < ended, "the turn ends after the steered answer");
    assert!(!events
        .iter()
        .any(|e| matches!(e, Event::ProtocolViolation { .. })));
    assert_eq!(driver.submit("next").map(|s| s.turn), Ok(2));
}

/// An interrupt with a steered message still queued cancels it with the
/// turn, instead of letting it run afterwards.
#[test]
fn an_interrupt_cancels_queued_steered_input() {
    let recorded = steer_fixture("interrupt");
    let (mut driver, opened) = open_with(SessionMode::Fresh);
    let replayed = Replay::new(&recorded)
        .alias("/request_id")
        .added_since_recording("/request/hooks")
        .alias("/uuid")
        .prompt("TEXTTURN: please start")
        .steer(STEER_PROMPT)
        .interrupt()
        .run(&mut driver, &opened);
    assert_eq!(replayed.sent, 4, "initialize, prompt, steer and interrupt");
    let interrupt = recorded
        .rows
        .iter()
        .find(|r| r.frame["request"]["subtype"] == "interrupt")
        .unwrap();
    assert_eq!(interrupt.frame["request"]["cancel_queued"], true);
    let events = replayed.events;
    assert!(events.contains(&Event::SteerAccepted { turn: 1, steer: 1 }));
    assert!(events.contains(&Event::SteerRejected {
        turn: 1,
        steer: 1,
        reason: "Claude Code reported the message cancelled".into()
    }));
    assert_eq!(turn_ends(&events), [&TurnOutcome::Interrupted]);
}

#[test]
fn a_plain_interrupt_is_unchanged_without_queued_steers() {
    let mut driver = ready(SessionMode::Fresh);
    driver.submit("go").unwrap();
    let frame = decode(&driver.interrupt().unwrap()[0]);
    assert_eq!(frame["request"], json!({"subtype": "interrupt"}));
}

/// Submit `prompt`, returning the UUID the driver stamped on it.
fn submit(driver: &mut ClaudeCode, prompt: &str) -> String {
    let submitted = driver.submit(prompt).unwrap();
    decode(&submitted.frames[0])["uuid"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn lifecycle(uuid: &str, state: &str) -> Value {
    json!({"type": "command_lifecycle", "command_uuid": uuid, "state": state})
}

/// Before the CLI acknowledged the turn's message it may not have read it
/// yet: a foreign result with nothing queued only warns, and the turn's
/// own result still ends it.
#[test]
fn a_foreign_result_before_the_turns_message_is_acknowledged_only_warns() {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "mine");
    let foreign = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": ["not-ours"], "queued_turn_count": 0});
    let (events, _) = feed(&mut driver, &foreign);
    assert!(
        matches!(
            &events[..],
            [
                Event::UsageObserved { turn: Some(1), .. },
                Event::Warning { .. }
            ]
        ),
        "{events:?}"
    );
    let own = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": [uuid], "queued_turn_count": 0});
    let (events, _) = feed(&mut driver, &own);
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed]);
}

/// Seen live on a resumed session: the CLI acknowledged the prompt as
/// queued, then printed a result naming no message (a turn of its own,
/// run on the stopped tasks' notification) before it started the prompt.
/// That result is not the turn's; the turn ends at its own result.
#[test]
fn an_unnamed_result_before_the_acknowledged_message_starts_is_not_the_turns() {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "mine");
    let (events, _) = feed(&mut driver, &lifecycle(&uuid, "queued"));
    assert!(matches!(events[..], [Event::TurnAccepted { turn: 1, .. }]));
    let unnamed = json!({"type": "result", "subtype": "success", "is_error": false, "queued_turn_count": 0, "total_cost_usd": 2.12});
    let (events, _) = feed(&mut driver, &unnamed);
    assert!(
        matches!(&events[..], [
            Event::UsageObserved { turn: Some(1), usage },
            Event::Warning { message },
        ] if usage.cost_usd == Some(2.12) && message.contains("a turn of its own")),
        "{events:?}"
    );
    feed(&mut driver, &lifecycle(&uuid, "started"));
    let assistant = json!({"type": "assistant", "user_message_uuid": uuid, "message": {"id": "m", "content": [{"type": "text", "text": "done"}]}});
    let (events, _) = feed(&mut driver, &assistant);
    assert!(events.contains(&Event::MessageDelta {
        turn: 1,
        text: "done".into()
    }));
    let own = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": [uuid], "queued_turn_count": 0});
    let (events, _) = feed(&mut driver, &own);
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed]);
}

/// A CLI that reports no lifecycle names no messages either: its unnamed
/// result is the turn's, as is one after the turn's message started.
#[test]
fn an_unnamed_result_ends_the_turn_without_a_queued_acknowledgment() {
    let unnamed = json!({"type": "result", "subtype": "success", "is_error": false});
    let mut driver = ready(SessionMode::Fresh);
    driver.submit("mine").unwrap();
    assert_eq!(
        turn_ends(&feed(&mut driver, &unnamed).0),
        [&TurnOutcome::Completed]
    );
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "mine");
    feed(&mut driver, &lifecycle(&uuid, "queued"));
    feed(&mut driver, &lifecycle(&uuid, "started"));
    assert_eq!(
        turn_ends(&feed(&mut driver, &unnamed).0),
        [&TurnOutcome::Completed]
    );
}

/// A background task that ends after the turn's result makes the CLI run
/// its notification as a turn of its own, whose result comes with no turn
/// in flight: recorded with its cost, named or not, where the CLI names
/// the messages it answers. A result for a message of ours, or an unnamed
/// one from a CLI that names none, is still a violation.
#[test]
fn a_result_after_the_turn_ended_is_the_clis_own_unless_it_is_ours() {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "mine");
    let own = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": [uuid], "queued_turn_count": 0});
    assert_eq!(
        turn_ends(&feed(&mut driver, &own).0),
        [&TurnOutcome::Completed]
    );
    for notification in [
        json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": ["notification"], "queued_turn_count": 0, "total_cost_usd": 0.25}),
        json!({"type": "result", "subtype": "success", "is_error": false, "total_cost_usd": 0.25}),
    ] {
        let (events, _) = feed(&mut driver, &notification);
        assert!(
            matches!(&events[..], [
                Event::UsageObserved { turn: None, usage },
                Event::Warning { message },
            ] if usage.cost_usd == Some(0.25) && message.contains("a turn of its own")),
            "{events:?}"
        );
    }
    let (events, _) = feed(&mut driver, &own);
    assert!(
        matches!(&events[..], [Event::ProtocolViolation { detail }] if detail.contains("without a turn in flight")),
        "{events:?}"
    );
    assert_eq!(driver.submit("next").map(|s| s.turn), Ok(2));

    let unnamed = json!({"type": "result", "subtype": "success", "is_error": false});
    let mut driver = ready(SessionMode::Fresh);
    driver.submit("mine").unwrap();
    assert_eq!(
        turn_ends(&feed(&mut driver, &unnamed).0),
        [&TurnOutcome::Completed]
    );
    let (events, _) = feed(&mut driver, &unnamed);
    assert!(
        matches!(&events[..], [Event::ProtocolViolation { .. }]),
        "{events:?}"
    );
}

/// On resume the prompt waits queued behind the notification turn the CLI
/// runs first. An interrupt then cancels it too, and its cancellation ends
/// the turn interrupted; the notification turn's own result after it ends
/// nothing.
#[test]
fn an_interrupt_cancels_the_turns_own_message_while_it_is_queued() {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "go");
    let (events, _) = feed(&mut driver, &lifecycle(&uuid, "queued"));
    assert!(matches!(events[..], [Event::TurnAccepted { turn: 1, .. }]));
    let frame = decode(&driver.interrupt().unwrap()[0]);
    assert_eq!(
        frame["request"],
        json!({"subtype": "interrupt", "cancel_queued": true})
    );
    let (events, _) = feed(&mut driver, &lifecycle(&uuid, "cancelled"));
    assert_eq!(
        events,
        [Event::TurnEnded {
            turn: 1,
            outcome: TurnOutcome::Interrupted
        }]
    );
    let acknowledged = json!({"type": "control_response", "response": {"subtype": "success", "request_id": frame["request_id"], "response": {"cancelled": [uuid]}}});
    assert_eq!(
        feed(&mut driver, &acknowledged).0,
        [Event::InterruptAcknowledged { turn: 1 }]
    );
    let notification = json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "terminal_reason": "aborted_streaming", "user_message_uuids": ["notification"], "queued_turn_count": 0});
    let (events, _) = feed(&mut driver, &notification);
    assert!(turn_ends(&events).is_empty(), "{events:?}");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ProtocolViolation { .. })),
        "{events:?}"
    );
    assert_eq!(driver.submit("next").map(|s| s.turn), Ok(2));
}

/// Once the turn's message has started, its cancellation is the CLI
/// tidying up after an interrupt the turn's result reports; and a message
/// cancelled before it ran without an interrupt fails the turn.
#[test]
fn only_an_unstarted_turn_ends_at_its_messages_cancellation() {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "go");
    feed(&mut driver, &lifecycle(&uuid, "started"));
    let (events, _) = feed(&mut driver, &lifecycle(&uuid, "cancelled"));
    assert_eq!(events, []);
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "go");
    let (events, _) = feed(&mut driver, &lifecycle(&uuid, "discarded"));
    assert!(
        matches!(&events[..], [Event::TurnEnded { turn: 1, outcome: TurnOutcome::Failed { message } }]
            if message.contains("discarded")),
        "{events:?}"
    );
}

#[test]
fn steering_needs_a_handshake_and_a_turn_in_flight() {
    let (mut driver, _) = open_with(SessionMode::Fresh);
    assert_eq!(driver.steer("x"), Err(Rejected::NotReady));
    let mut driver = ready(SessionMode::Fresh);
    assert_eq!(driver.steer("x"), Err(Rejected::NoTurn));
    driver.submit("go").unwrap();
    let steered = decode(&driver.steer("more").unwrap()[0]);
    assert_eq!(steered["type"], "user");
    assert_eq!(steered["message"]["content"][0]["text"], "more");
    assert_ne!(steered["uuid"], Value::Null);
}

fn fixture_2_1_293(name: &str) -> Transcript {
    Transcript::load(format!(
        "{}/tests/fixtures/claude-code-2.1.293-{name}.jsonl",
        env!("CARGO_MANIFEST_DIR")
    ))
}

/// Replay a recorded 2.1.293 session, answering permissions, and closing
/// it where the recording does.
fn replay_2_1_293(name: &str, prompt: &str) -> Vec<Event> {
    let recorded = fixture_2_1_293(name);
    let (mut driver, opened) = open_with(SessionMode::Fresh);
    let mut replay = Replay::new(&recorded)
        .alias("/request_id")
        .added_since_recording("/request/hooks")
        .alias("/uuid")
        .answer_permissions(PermissionDecision::Allow)
        .prompt(prompt);
    if name.starts_with("background-") {
        replay = replay.close();
    }
    let replayed = replay.run(&mut driver, &opened);
    assert!(replayed.unsent.is_empty(), "{:?}", replayed.unsent);
    replayed.events
}

const BACKGROUND_PROMPT: &str = "Use the Bash tool with run_in_background set to true to run: \
     sleep 40; echo done. Do not wait for it or check on it. Immediately reply with the single \
     word started and end your turn.";
const PROGRESS_PROMPT: &str = "Use the Bash tool in the foreground (not in the background, \
     timeout 60000) to run exactly: timeout 34 tail -f /dev/null; echo finished. Then reply with \
     the word finished.";
const THINKING_PROMPT: &str = "Think step by step briefly about what 17*23 is. Then use the Bash \
     tool in the foreground (not in the background) to run: sleep 33; echo 391. Then reply with \
     the number.";

/// Real Claude Code 2.1.293 output: rate limits, session settings, task
/// lifecycles, tool progress, thinking tokens and turn summaries are each
/// mapped to an event or ignored on purpose, never "unrecognized". The
/// only warnings are the hold's, for a turn with background work.
#[test]
fn every_frame_claude_code_2_1_293_printed_is_mapped_or_ignored_on_purpose() {
    for (name, prompt) in [
        ("background-task", BACKGROUND_PROMPT),
        ("background-hold", BACKGROUND_PROMPT),
        ("tool-progress", PROGRESS_PROMPT),
        ("thinking", THINKING_PROMPT),
    ] {
        let events = replay_2_1_293(name, prompt);
        let odd: Vec<&Event> = events
            .iter()
            .filter(|e| match e {
                Event::Unrecognized { .. } | Event::ProtocolViolation { .. } => true,
                Event::Warning { message } => {
                    !(name.starts_with("background-")
                        && message.contains("background tasks still running"))
                }
                _ => false,
            })
            .collect();
        assert!(odd.is_empty(), "{name}: {odd:?}");
        assert_eq!(turn_ends(&events), [&TurnOutcome::Completed], "{name}");
    }
}

/// A background task is reported as it starts, in the set of running
/// tasks at the turn's end, and as it ends; `end_session` is what stops
/// it. The turn, held for the task, ends when the CLI agrees to end its
/// session, as it was answered, with a warning naming the task.
#[test]
fn background_tasks_are_reported_and_end_session_stops_them() {
    let events = replay_2_1_293("background-task", BACKGROUND_PROMPT);
    let held = events
        .iter()
        .position(|e| matches!(e, Event::Warning { message } if message.contains("held open")))
        .unwrap();
    assert!(
        matches!(&events[held - 1], Event::UsageObserved { usage, .. } if usage.cumulative),
        "held at the turn's result: {events:?}"
    );
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed]);
    let (task, background) = events
        .iter()
        .find_map(|e| match e {
            Event::HarnessTaskStarted { task, background } => Some((task.clone(), *background)),
            _ => None,
        })
        .unwrap();
    assert!(background, "run_in_background is a background task");
    assert_eq!(task.kind.as_deref(), Some("local_bash"));
    let ended = events
        .iter()
        .position(|e| matches!(e, Event::TurnEnded { .. }))
        .unwrap();
    let running_at_end = events[..ended]
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::BackgroundTasks { running } => Some(running.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(running_at_end, std::slice::from_ref(&task));
    assert!(
        matches!(&events[ended - 1], Event::Warning { message }
            if message.contains("still running") && message.contains(&task.task_id)),
        "{events:?}"
    );
    assert!(events[ended..].iter().any(|e| matches!(e,
        Event::HarnessTaskEnded { task_id, status, .. }
            if *task_id == task.task_id && status == "stopped")));
    assert_eq!(
        events.last(),
        Some(&Event::BackgroundTasks {
            running: Vec::new()
        })
    );
}

/// A turn whose result comes while its background task runs is held open
/// until the task ends and the CLI has answered its notification, in a
/// cycle of its own whose text, tool calls and cost are the turn's; only
/// then does the turn end, and the session close.
#[test]
fn a_turn_is_held_open_until_its_background_task_and_follow_up_finish() {
    let recorded = fixture_2_1_293("background-hold");
    let (mut driver, opened) = open_with(SessionMode::Fresh);
    let replayed = Replay::new(&recorded)
        .alias("/request_id")
        .added_since_recording("/request/hooks")
        .alias("/uuid")
        .answer_permissions(PermissionDecision::Allow)
        .prompt(BACKGROUND_PROMPT)
        .close()
        .run(&mut driver, &opened);
    assert_eq!(
        replayed.sent, 4,
        "initialize, the prompt, the follow-up's permission and end_session"
    );
    assert!(replayed.unsent.is_empty(), "{:?}", replayed.unsent);
    let events = replayed.events;
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed]);
    let ended = events
        .iter()
        .position(|e| matches!(e, Event::TurnEnded { .. }))
        .unwrap();
    let ended_task = events
        .iter()
        .position(|e| matches!(e, Event::HarnessTaskEnded { status, .. } if status == "completed"))
        .unwrap();
    assert!(ended_task < ended, "the turn outlived its task: {events:?}");
    let texts: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            Event::MessageDelta { turn: 1, text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        [
            "started",
            "\n\nThe background command finished. Checking what it printed.",
            "It printed done."
        ],
        "the follow-up's text is the turn's"
    );
    let tools: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            Event::ToolStarted {
                turn: 1, call_id, ..
            } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        tools,
        [
            "toolu_012rXvRdN5b9GwfmAc7FQLu7",
            "toolu_01Hd5kTq9wRm3xPe7sLc2VbN"
        ]
    );
    let costs: Vec<f64> = events
        .iter()
        .filter_map(|e| match e {
            Event::UsageObserved {
                turn: Some(1),
                usage,
            } if usage.cumulative => usage.cost_usd,
            _ => None,
        })
        .collect();
    assert_eq!(
        costs,
        [0.00267417, 0.00342817],
        "the follow-up's cost counts"
    );
    let warnings: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            Event::Warning { message } => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("held open") && warnings[0].contains("bs73ajn7n"),
        "{warnings:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ProtocolViolation { .. })),
        "{events:?}"
    );
    assert_eq!(driver.submit("next").map(|s| s.turn), Ok(2));
}

fn background_tasks(tasks: &[(&str, &str)]) -> Value {
    let tasks: Vec<Value> = tasks
        .iter()
        .map(|(id, description)| json!({"task_id": id, "task_type": "local_bash", "description": description}))
        .collect();
    json!({"type": "system", "subtype": "background_tasks_changed", "tasks": tasks})
}

/// A turn held with `by check` running in the background, and answered by
/// its result.
fn held_turn() -> (ClaudeCode, String) {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "go");
    feed(&mut driver, &lifecycle(&uuid, "queued"));
    feed(&mut driver, &lifecycle(&uuid, "started"));
    feed(&mut driver, &background_tasks(&[("b1", "by check")]));
    let own = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": [uuid], "total_cost_usd": 0.5});
    let (events, _) = feed(&mut driver, &own);
    assert!(turn_ends(&events).is_empty(), "{events:?}");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Warning { message } if message.contains("held open"))),
        "{events:?}"
    );
    (driver, uuid)
}

/// A steer during the hold runs as a cycle of its own and keeps the turn
/// held; an interrupt then ends the hold when the CLI answers it, keeping
/// the outcome the turn was held with, with a warning naming the task
/// still running. The task's notification turn after it is the CLI's own.
#[test]
fn an_interrupt_ends_a_held_turn_with_its_outcome_naming_its_running_tasks() {
    let (mut driver, _) = held_turn();
    let steered = decode(&driver.steer("status?").unwrap()[0]);
    let steer = steered["uuid"].as_str().unwrap().to_owned();
    feed(&mut driver, &lifecycle(&steer, "queued"));
    feed(&mut driver, &lifecycle(&steer, "started"));
    let assistant = json!({"type": "assistant", "user_message_uuid": steer, "message": {"id": "m2", "content": [{"type": "text", "text": "still checking"}]}});
    let (events, _) = feed(&mut driver, &assistant);
    assert!(events.contains(&Event::MessageDelta {
        turn: 1,
        text: "still checking".into()
    }));
    let answered = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": [steer]});
    let (events, _) = feed(&mut driver, &answered);
    assert!(turn_ends(&events).is_empty(), "{events:?}");
    let frame = decode(&driver.interrupt().unwrap()[0]);
    assert_eq!(frame["request"], json!({"subtype": "interrupt"}));
    let acknowledged = json!({"type": "control_response", "response": {"subtype": "success", "request_id": frame["request_id"]}});
    let (events, _) = feed(&mut driver, &acknowledged);
    assert!(
        matches!(&events[..], [
            Event::InterruptAcknowledged { turn: 1 },
            Event::Warning { message },
            Event::TurnEnded { turn: 1, outcome: TurnOutcome::Completed },
        ] if message.contains("\"by check\" (b1)")),
        "{events:?}"
    );
    let notification = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": ["notification"]});
    let (events, _) = feed(&mut driver, &notification);
    assert!(
        matches!(&events[..], [Event::UsageObserved { turn: None, .. }, Event::Warning { message }]
            if message.contains("a turn of its own")),
        "{events:?}"
    );
}

/// An interrupt the CLI refuses still ends the hold, which has no cycle
/// for it to stop, with the turn's outcome.
#[test]
fn a_refused_interrupt_still_ends_a_held_turn() {
    let (mut driver, _) = held_turn();
    let frame = decode(&driver.interrupt().unwrap()[0]);
    let refused = json!({"type": "control_response", "response": {"subtype": "error", "request_id": frame["request_id"], "error": "idle"}});
    let (events, _) = feed(&mut driver, &refused);
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed], "{events:?}");
}

/// An interrupt that stops a cycle running during the hold ends the turn
/// at that cycle's result, aborted as it is, with the outcome the turn was
/// held with: the cut stops the work after the turn's answer, not the
/// answer.
#[test]
fn an_interrupt_stopping_a_held_cycle_keeps_the_held_outcome() {
    let (mut driver, _) = held_turn();
    feed(
        &mut driver,
        &background_tasks(&[("b1", "by check"), ("b2", "npm run dev")]),
    );
    let notified = json!({"type": "system", "subtype": "task_notification", "task_id": "b1", "status": "completed"});
    feed(&mut driver, &notified);
    feed(&mut driver, &background_tasks(&[("b2", "npm run dev")]));
    let cycle = json!({"type": "assistant", "user_message_uuid": "n1", "message": {"id": "m3", "content": [{"type": "text", "text": "the check passed"}]}});
    feed(&mut driver, &cycle);
    let frame = decode(&driver.interrupt().unwrap()[0]);
    let acknowledged = json!({"type": "control_response", "response": {"subtype": "success", "request_id": frame["request_id"]}});
    let (events, _) = feed(&mut driver, &acknowledged);
    assert!(turn_ends(&events).is_empty(), "the cycle runs: {events:?}");
    let aborted = json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "terminal_reason": "aborted_streaming", "user_message_uuids": ["n1"]});
    let (events, _) = feed(&mut driver, &aborted);
    assert!(
        matches!(&events[..], [
            Event::UsageObserved { turn: Some(1), .. },
            Event::Warning { message },
            Event::TurnEnded { turn: 1, outcome: TurnOutcome::Completed },
        ] if message.contains("\"npm run dev\" (b2)")),
        "{events:?}"
    );
}

/// An interrupt of a turn that is not held still ends it interrupted.
#[test]
fn an_interrupt_before_the_hold_ends_the_turn_interrupted() {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "go");
    feed(&mut driver, &lifecycle(&uuid, "started"));
    feed(&mut driver, &background_tasks(&[("b1", "by check")]));
    driver.interrupt().unwrap();
    let aborted = json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "terminal_reason": "aborted_streaming", "user_message_uuids": [uuid]});
    let (events, _) = feed(&mut driver, &aborted);
    assert_eq!(
        turn_ends(&events),
        [&TurnOutcome::Interrupted],
        "{events:?}"
    );
}

/// The hold waits for the cycle on a task's notification, not only for the
/// task: the set emptying after the task ended does not end the turn, the
/// follow-up's result does. Tasks gone with no word of their ending leave
/// nothing to wait for.
#[test]
fn the_hold_waits_for_the_notifications_cycle() {
    let (mut driver, _) = held_turn();
    let notified = json!({"type": "system", "subtype": "task_notification", "task_id": "b1", "status": "completed"});
    feed(&mut driver, &notified);
    let (events, _) = feed(&mut driver, &background_tasks(&[]));
    assert!(turn_ends(&events).is_empty(), "{events:?}");
    let follow_up = json!({"type": "assistant", "user_message_uuid": "notification", "message": {"id": "m3", "content": [{"type": "text", "text": "the check passed"}]}});
    let (events, _) = feed(&mut driver, &follow_up);
    assert!(events.contains(&Event::MessageDelta {
        turn: 1,
        text: "the check passed".into()
    }));
    let result = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": ["notification"], "total_cost_usd": 0.75});
    let (events, _) = feed(&mut driver, &result);
    assert!(
        matches!(&events[..], [
            Event::UsageObserved { turn: Some(1), usage },
            Event::TurnEnded { turn: 1, outcome: TurnOutcome::Completed },
        ] if usage.cost_usd == Some(0.75)),
        "{events:?}"
    );

    let (mut driver, _) = held_turn();
    let (events, _) = feed(&mut driver, &background_tasks(&[]));
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed], "{events:?}");
}

/// Two background tasks: one that ends during the cycle on the other's
/// notification waits for a cycle of its own, so the turn does not end at
/// the first cycle's result. Its ending reported twice (`task_updated`,
/// then `task_notification`) waits for one cycle, not two.
#[test]
fn a_task_ending_during_anothers_follow_up_waits_for_its_own() {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "go");
    feed(&mut driver, &lifecycle(&uuid, "started"));
    feed(
        &mut driver,
        &background_tasks(&[("b1", "by check"), ("b2", "cargo test")]),
    );
    let own = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": [uuid]});
    assert!(turn_ends(&feed(&mut driver, &own).0).is_empty());
    let ended = |id: &str| {
        [
            json!({"type": "system", "subtype": "task_updated", "task_id": id, "patch": {"status": "completed"}}),
            json!({"type": "system", "subtype": "task_notification", "task_id": id, "status": "completed"}),
        ]
    };
    let cycle = |n: &str| json!({"type": "assistant", "user_message_uuid": n, "message": {"id": n, "content": [{"type": "text", "text": n}]}});
    let answered = |n: &str| json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": [n]});
    for frame in ended("b1") {
        feed(&mut driver, &frame);
    }
    feed(&mut driver, &background_tasks(&[("b2", "cargo test")]));
    feed(&mut driver, &cycle("n1"));
    // b2 ends while the cycle on b1's notification runs.
    for frame in ended("b2") {
        feed(&mut driver, &frame);
    }
    let (events, _) = feed(&mut driver, &background_tasks(&[]));
    assert!(turn_ends(&events).is_empty(), "{events:?}");
    let (events, _) = feed(&mut driver, &answered("n1"));
    assert!(
        turn_ends(&events).is_empty(),
        "b2's cycle is still to come: {events:?}"
    );
    let (events, _) = feed(&mut driver, &cycle("n2"));
    assert!(events.contains(&Event::MessageDelta {
        turn: 1,
        text: "\n\nn2".into()
    }));
    let (events, _) = feed(&mut driver, &answered("n2"));
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed], "{events:?}");
}

/// The engine is told the turn is holding (no stall) only while the tasks
/// it is held for still run, and held (bounded by the cap) for the whole
/// hold, the wait for their notification's cycle included.
#[test]
fn holding_is_reported_while_the_held_turns_tasks_run() {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "go");
    feed(&mut driver, &background_tasks(&[("b1", "by check")]));
    assert!(!driver.holding(), "running, not held, before the result");
    let own = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": [uuid]});
    feed(&mut driver, &own);
    assert!(driver.holding());
    let notified = json!({"type": "system", "subtype": "task_notification", "task_id": "b1", "status": "completed"});
    feed(&mut driver, &notified);
    assert!(driver.held());
    let (events, _) = feed(&mut driver, &background_tasks(&[]));
    assert!(turn_ends(&events).is_empty(), "{events:?}");
    assert!(!driver.holding(), "no task runs");
    assert!(
        driver.held(),
        "still held for the follow-up, which the cap bounds"
    );
    let follow_up = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": ["notification"]});
    feed(&mut driver, &follow_up);
    assert!(!driver.held());
}

/// A background task the model stops with `TaskStop`, in the frames
/// Claude Code 2.1.293 prints for a task it stops (`task_updated` with
/// `killed`, `task_notification` with `stopped`, as recorded in
/// `claude-code-2.1.293-background-task.jsonl`; the `TaskStop` call's
/// shape is reconstructed from round 5's `compete` log), before the turn's
/// result. Claude Code runs no cycle on its notification, so the turn ends
/// at its result, not held until the hold's cap. The call's result comes
/// back before the task's end is reported or after it (`result_first`),
/// and says whether the stop succeeded (`stop_failed`).
fn stopped_by_the_model(
    driver: &mut ClaudeCode,
    status: &str,
    result_first: bool,
    stop_failed: bool,
) -> Vec<Event> {
    let uuid = submit(driver, "go");
    feed(driver, &background_tasks(&[("bs2o6zs3k", "by wait")]));
    let stop = json!({"type": "assistant", "user_message_uuid": uuid, "message": {"id": "m1", "content": [
        {"type": "tool_use", "id": "toolu_1", "name": "TaskStop", "input": {"task_id": "bs2o6zs3k"}}]}});
    feed(driver, &stop);
    let stopped = json!({"type": "user", "uuid": "r1", "message": {"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_1", "is_error": stop_failed,
         "content": if stop_failed { "No task found with ID: bs2o6zs3k" } else { "Successfully stopped task: bs2o6zs3k" }}]}});
    if result_first {
        feed(driver, &stopped);
    }
    let updated = json!({"type": "system", "subtype": "task_updated", "task_id": "bs2o6zs3k", "patch": {"status": status}});
    feed(driver, &updated);
    let notified = json!({"type": "system", "subtype": "task_notification", "task_id": "bs2o6zs3k", "status": if status == "killed" { "stopped" } else { status }});
    feed(driver, &notified);
    if !result_first {
        feed(driver, &stopped);
    }
    feed(driver, &background_tasks(&[]));
    let text = json!({"type": "assistant", "message": {"id": "m2", "content": [{"type": "text", "text": "I stopped that wait."}]}});
    feed(driver, &text);
    let own = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": [uuid]});
    feed(driver, &own).0
}

#[test]
fn a_task_the_model_stopped_does_not_hold_the_turn() {
    let mut driver = ready(SessionMode::Fresh);
    let events = stopped_by_the_model(&mut driver, "killed", true, false);
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed], "{events:?}");
    assert!(!driver.held());
}

/// The model's `TaskStop` call, once it succeeded, is enough, however the
/// CLI reports the task's end and whichever it reports first.
#[test]
fn a_task_the_model_stopped_owes_no_follow_up_whatever_its_status() {
    for result_first in [true, false] {
        let mut driver = ready(SessionMode::Fresh);
        let events = stopped_by_the_model(&mut driver, "completed", result_first, false);
        assert_eq!(
            turn_ends(&events),
            [&TurnOutcome::Completed],
            "result first: {result_first} {events:?}"
        );
    }
}

/// A `TaskStop` that failed (denied, or naming no such task) stopped
/// nothing: a task that then ends of itself still owes the cycle on its
/// notification, which the turn is held for.
#[test]
fn a_failed_stop_still_holds_the_turn_for_the_tasks_notification() {
    for result_first in [true, false] {
        let mut driver = ready(SessionMode::Fresh);
        let events = stopped_by_the_model(&mut driver, "completed", result_first, true);
        assert!(
            turn_ends(&events).is_empty(),
            "result first: {result_first} {events:?}"
        );
        assert!(driver.held() && driver.awaiting_follow_up());
        let echoed = json!({"type": "user", "uuid": "n1", "message": {"role": "user", "content": "<task-notification><task-id>bs2o6zs3k</task-id></task-notification>"}});
        feed(&mut driver, &echoed);
        let follow_up = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": ["n1"]});
        let (events, _) = feed(&mut driver, &follow_up);
        assert_eq!(turn_ends(&events), [&TurnOutcome::Completed], "{events:?}");
    }
}

/// A task the CLI reports stopped with no `TaskStop` from the model, as
/// one stopped another way, owes no follow-up either.
#[test]
fn a_task_reported_stopped_does_not_hold_the_turn() {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "go");
    feed(&mut driver, &background_tasks(&[("b1", "by wait")]));
    let notified = json!({"type": "system", "subtype": "task_notification", "task_id": "b1", "status": "stopped"});
    feed(&mut driver, &notified);
    feed(&mut driver, &background_tasks(&[]));
    let own = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": [uuid]});
    let (events, _) = feed(&mut driver, &own);
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed], "{events:?}");
}

/// The engine is told the held turn waits only for a follow-up cycle while
/// no task runs and no cycle has started since the hold began, so it can
/// end a hold whose notification never comes.
#[test]
fn awaiting_a_follow_up_is_reported_until_its_cycle_starts() {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "go");
    feed(&mut driver, &background_tasks(&[("b1", "by check")]));
    let own = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": [uuid]});
    feed(&mut driver, &own);
    assert!(driver.held() && !driver.awaiting_follow_up(), "a task runs");
    let notified = json!({"type": "system", "subtype": "task_notification", "task_id": "b1", "status": "completed"});
    feed(&mut driver, &notified);
    feed(&mut driver, &background_tasks(&[]));
    assert!(driver.awaiting_follow_up());
    let echoed = json!({"type": "user", "uuid": "n1", "message": {"role": "user", "content": "<task-notification><task-id>b1</task-id></task-notification>"}});
    feed(&mut driver, &echoed);
    assert!(!driver.awaiting_follow_up(), "its cycle started");
    let follow_up = json!({"type": "result", "subtype": "success", "is_error": false, "user_message_uuids": ["n1"]});
    let (events, _) = feed(&mut driver, &follow_up);
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed], "{events:?}");
    assert!(!driver.awaiting_follow_up());
}

const HOLD_PROMPT: &str = "Use the Bash tool with run_in_background set to true twice, to run: \
     sleep 40; echo done, and then: sleep 45; echo later. Do not wait for them or check on them. \
     Immediately reply with the single word started and end your turn.";

/// Replay a reconstructed 2.1.293 hold over two background tasks up to
/// where it ends the session, which would end a turn still held: the
/// turn's events.
fn replay_hold(name: &str) -> Vec<Event> {
    replay_until_end_session(name, HOLD_PROMPT)
}

/// Replay a reconstructed 2.1.293 session up to where it ends the
/// session: the turn's events.
fn replay_until_end_session(name: &str, prompt: &str) -> Vec<Event> {
    let mut recorded = fixture_2_1_293(name);
    let end_session = recorded.rows.len() - 2;
    assert_eq!(
        recorded.rows[end_session].frame["request"]["subtype"],
        "end_session"
    );
    recorded.rows.truncate(end_session);
    let (mut driver, opened) = open_with(SessionMode::Fresh);
    let replayed = Replay::new(&recorded)
        .alias("/request_id")
        .added_since_recording("/request/hooks")
        .alias("/uuid")
        .answer_permissions(PermissionDecision::Allow)
        .prompt(prompt)
        .run(&mut driver, &opened);
    assert!(replayed.unsent.is_empty(), "{:?}", replayed.unsent);
    let events = replayed.events;
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::ProtocolViolation { .. } | Event::Unrecognized { .. }
        )),
        "{events:?}"
    );
    events
}

/// The turn's text, in order, and where it ended.
fn texts_and_end(events: &[Event]) -> (Vec<&str>, Vec<&TurnOutcome>) {
    let mut texts = Vec::new();
    for event in events {
        match event {
            Event::MessageDelta { turn: 1, text } => texts.push(text.as_str()),
            Event::TurnEnded { .. } => break,
            _ => {}
        }
    }
    (texts, turn_ends(events))
}

/// A task that ends after the CLI started the cycle on another's
/// notification (its echo), but before that cycle's first assistant
/// frame, is not answered by that cycle: the result lists only the other
/// notification, and the turn waits for the cycle on its own.
#[test]
fn a_task_ending_before_a_held_cycles_first_frame_gets_its_own_follow_up() {
    let events = replay_hold("hold-late-task");
    let (texts, ends) = texts_and_end(&events);
    assert_eq!(
        texts,
        [
            "started",
            "\n\nThe first command finished.",
            "\n\nThe second command finished."
        ],
        "{events:?}"
    );
    assert_eq!(ends, [&TurnOutcome::Completed]);
}

/// A notification that joins a cycle running during the hold, at its tool
/// boundary, is answered by that cycle's result, which lists it: the turn
/// ends there rather than waiting for a cycle that never comes.
#[test]
fn a_notification_joining_a_held_cycle_is_answered_by_its_result() {
    let events = replay_hold("hold-joined-notification");
    let (texts, ends) = texts_and_end(&events);
    assert_eq!(texts, ["started", "Both commands finished."], "{events:?}");
    assert_eq!(ends, [&TurnOutcome::Completed]);
    let ended = events
        .iter()
        .position(|e| matches!(e, Event::TurnEnded { .. }))
        .unwrap();
    assert!(
        matches!(&events[ended - 1], Event::UsageObserved { usage, .. } if usage.cost_usd == Some(0.00342817)),
        "ended at the joined cycle's result: {events:?}"
    );
}

/// A background command that ends before the turn's result, with no tool
/// boundary after for its notification to join, is answered by a cycle the
/// CLI runs after the result: the turn is held for that cycle, whose text
/// and cost are the turn's, though no task runs at the result.
#[test]
fn a_task_ending_before_the_result_holds_the_turn_for_its_follow_up() {
    let events = replay_until_end_session("hold-ended-task", BACKGROUND_PROMPT);
    let (texts, ends) = texts_and_end(&events);
    assert_eq!(
        texts,
        [
            "started",
            "\n\nThe background command finished. Checking what it printed.",
            "It printed done."
        ],
        "{events:?}"
    );
    assert_eq!(ends, [&TurnOutcome::Completed]);
    assert!(
        events.iter().any(|e| matches!(e, Event::Warning { message }
            if message.contains("held open") && message.contains("bs73ajn7n"))),
        "{events:?}"
    );
    let ended = events
        .iter()
        .position(|e| matches!(e, Event::TurnEnded { .. }))
        .unwrap();
    assert!(
        matches!(&events[ended - 1], Event::UsageObserved { turn: Some(1), usage } if usage.cost_usd == Some(0.00342817)),
        "ended at the follow-up's result: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::Warning { message } if message.contains("of its own"))),
        "{events:?}"
    );
}

/// A background command that ends before a tool boundary of the turn's
/// own cycle has its notification joined to that cycle, whose result
/// lists it: the turn ends at that result, not held for a cycle that
/// never comes.
#[test]
fn a_task_answered_within_the_turns_cycle_does_not_hold_it() {
    let events = replay_until_end_session("ended-task-joined", BACKGROUND_PROMPT);
    let (texts, ends) = texts_and_end(&events);
    assert_eq!(texts, ["It printed done."], "{events:?}");
    assert_eq!(ends, [&TurnOutcome::Completed]);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::Warning { message } if message.contains("held open"))),
        "{events:?}"
    );
}

/// A turn that hit a limit of the CLI's own is not held: it ends at once,
/// saying which background tasks were still running.
#[test]
fn a_turn_at_its_own_limit_is_not_held() {
    let mut driver = ready(SessionMode::Fresh);
    let uuid = submit(&mut driver, "go");
    feed(&mut driver, &background_tasks(&[("b1", "by check")]));
    let limited = json!({"type": "result", "subtype": "error_max_budget_usd", "is_error": true, "user_message_uuids": [uuid]});
    let (events, _) = feed(&mut driver, &limited);
    assert!(
        matches!(&events[..], [
            Event::UsageObserved { .. },
            Event::Warning { message },
            Event::TurnEnded { outcome: TurnOutcome::LimitReached { .. }, .. },
        ] if message.contains("still running")),
        "{events:?}"
    );
}

/// On `--resume`, Claude Code 2.1.293 first runs the earlier session's
/// queued `<task-notification>` as a turn with its own result. That result
/// answers the notification, not the prompt: it is recorded with its cost,
/// its text and tool calls are not the turn's, even those after its tool
/// call, whose frames name no message, and the turn ends at its own
/// result.
#[test]
fn a_resumed_sessions_queued_notification_does_not_end_the_turn() {
    let recorded = fixture_2_1_293("resume-notification");
    let (mut driver, opened) = open_with(SessionMode::Resume(session(
        "bab15dd6-ad26-579e-9b3f-4bd2173db7e3",
    )));
    let replayed = Replay::new(&recorded)
        .alias("/request_id")
        .added_since_recording("/request/hooks")
        .alias("/uuid")
        .answer_permissions(PermissionDecision::Allow)
        .prompt("Reply with the single word resumed and end your turn.")
        .run(&mut driver, &opened);
    assert_eq!(
        replayed.sent, 3,
        "initialize, the prompt and the notification turn's permission"
    );
    assert!(replayed.unsent.is_empty(), "{:?}", replayed.unsent);
    let events = replayed.events;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ProtocolViolation { .. })),
        "{events:?}"
    );
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed]);
    let ended = events
        .iter()
        .position(|e| matches!(e, Event::TurnEnded { .. }))
        .unwrap();
    let internal = events
        .iter()
        .position(
            |e| matches!(e, Event::Warning { message } if message.contains("a turn of its own")),
        )
        .unwrap();
    assert!(internal < ended);
    let texts: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            Event::MessageDelta { turn: 1, text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        ["resumed"],
        "the notification's answer is not the turn's"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ToolStarted { .. })),
        "the notification's tool call is not the turn's: {events:?}"
    );
    let costs: Vec<f64> = events
        .iter()
        .filter_map(|e| match e {
            Event::UsageObserved {
                turn: Some(1),
                usage,
            } if usage.cumulative => usage.cost_usd,
            _ => None,
        })
        .collect();
    assert_eq!(costs, [0.00061, 0.00079], "both results' costs count");
    assert_eq!(driver.submit("next").map(|s| s.turn), Ok(2));
}

/// A resumed prompt queued behind the notification turn joins it at a tool
/// boundary, the shape Claude Code 2.1.283 recorded for a queued message
/// (`steer-tool-boundary`): from its `started` on, the frames naming no
/// message are the turn's, its tool call and text included, and the one
/// result listing both messages ends the turn.
#[test]
fn a_resumed_prompt_that_joins_the_notification_turn_keeps_its_text_and_tools() {
    let recorded = fixture_2_1_293("resume-joined");
    let (mut driver, opened) = open_with(SessionMode::Resume(session(
        "bab15dd6-ad26-579e-9b3f-4bd2173db7e3",
    )));
    let replayed = Replay::new(&recorded)
        .alias("/request_id")
        .added_since_recording("/request/hooks")
        .alias("/uuid")
        .answer_permissions(PermissionDecision::Allow)
        .prompt("Run echo resumed, then reply with the single word resumed and end your turn.")
        .run(&mut driver, &opened);
    assert_eq!(
        replayed.sent, 4,
        "initialize, the prompt and two permissions"
    );
    assert!(replayed.unsent.is_empty(), "{:?}", replayed.unsent);
    let events = replayed.events;
    let texts: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            Event::MessageDelta { turn: 1, text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["resumed"], "only the text after it joined");
    let tools: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            Event::ToolStarted { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tools, ["toolu_01Vb3kQp8sWm2hTx6RcJ4nYe"]);
    assert_eq!(turn_ends(&events), [&TurnOutcome::Completed]);
    assert!(matches!(
        events.last(),
        Some(Event::TurnEnded { turn: 1, .. })
    ));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ProtocolViolation { .. } | Event::Warning { .. })),
        "{events:?}"
    );
    assert_eq!(driver.submit("next").map(|s| s.turn), Ok(2));
}

#[test]
fn closing_asks_claude_code_to_end_its_session() {
    let (mut driver, _) = open_with(SessionMode::Fresh);
    assert!(
        driver.close().is_empty(),
        "nothing to end before the handshake"
    );
    let mut driver = ready(SessionMode::Fresh);
    let frames = driver.close();
    assert_eq!(frames.len(), 1);
    let frame = decode(&frames[0]);
    assert_eq!(frame["type"], "control_request");
    assert_eq!(frame["request"], json!({"subtype": "end_session"}));
    let refused = json!({"type": "control_response", "response": {"subtype": "error", "request_id": frame["request_id"], "error": "no"}});
    let (events, _) = feed(&mut driver, &refused);
    assert!(matches!(&events[..], [Event::Warning { message }] if message.ends_with("no")));
}

/// A foreground command is a task too, not a background one; its
/// progress and the model's thinking are liveness, nothing more.
#[test]
fn tool_progress_and_thinking_are_progress() {
    let events = replay_2_1_293("tool-progress", PROGRESS_PROMPT);
    assert!(events.iter().any(|e| matches!(
        e,
        Event::HarnessTaskStarted {
            background: false,
            ..
        }
    )));
    let progress = |events: &[Event]| {
        events
            .iter()
            .filter(|e| matches!(e, Event::Progress { turn: Some(1) }))
            .count()
    };
    assert_eq!(progress(&events), 3, "one per tool_progress");
    let events = replay_2_1_293("thinking", THINKING_PROMPT);
    assert_eq!(progress(&events), 2, "one per thinking_tokens");
}

/// Each model call's usage is reported once as it grows, with its model,
/// so the turn can be priced before its result.
#[test]
fn each_model_calls_usage_is_reported_during_the_turn() {
    let events = replay_2_1_293("thinking", THINKING_PROMPT);
    let ended = events
        .iter()
        .position(|e| matches!(e, Event::TurnEnded { .. }))
        .unwrap();
    let calls: Vec<&branchyard_harness::Usage> = events[..ended]
        .iter()
        .filter_map(|e| match e {
            Event::UsageObserved { usage, .. } if !usage.cumulative => Some(usage),
            _ => None,
        })
        .collect();
    assert!(calls.len() >= 2, "{calls:?}");
    assert!(calls
        .iter()
        .all(|u| u.model.as_deref() == Some("claude-sonnet-5-5") && u.cost_usd.is_none()));
    let written: u64 = calls
        .iter()
        .map(|u| u.cache_write_tokens.unwrap_or(0) + u.cache_write_1h_tokens.unwrap_or(0))
        .sum();
    assert_eq!(written, 35146, "the result's cache writes, call by call");
}

/// A tool call's target is what its input names, reduced for the log: the
/// recorded `Bash` and `Read` inputs of `claude-code-2.1.293-*` and
/// `claude-code-2.1.317-hook-routes-allowed-call` (the `/workspace` path),
/// the native `Skill` tool, an MCP tool by its name, and a write that logs its
/// path and never its content. A tool with no input leaves the target absent.
#[test]
fn a_tool_use_block_logs_a_target_and_never_its_content() {
    let mut driver = ready(SessionMode::Fresh);
    driver.submit("go").unwrap();
    let blocks = [
        json!({"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "sleep 33; echo 391", "description": "Sleep then print 391", "run_in_background": false}}),
        json!({"type": "tool_use", "id": "t2", "name": "Read", "input": {"file_path": "/workspace/note.txt"}}),
        json!({"type": "tool_use", "id": "t3", "name": "Read", "input": {"file_path": "/home/me/.branchyard/tools/skills/docx/SKILL.md"}}),
        json!({"type": "tool_use", "id": "t4", "name": "Skill", "input": {"skill": "pptx", "args": "deck"}}),
        json!({"type": "tool_use", "id": "t5", "name": "mcp__branchyard__spawn", "input": {"prompt": "private task text"}}),
        json!({"type": "tool_use", "id": "t6", "name": "Write", "input": {"file_path": "/workspace/out/report.md", "content": "the whole document"}}),
        json!({"type": "tool_use", "id": "t7", "name": "Bash", "input": {"command": "curl -H 'Authorization: Bearer abc.def' https://u:pw@host/x"}}),
        json!({"type": "tool_use", "id": "t8", "name": "Bash"}),
    ];
    let mut targets = Vec::new();
    for (n, block) in blocks.into_iter().enumerate() {
        let message =
            json!({"type": "assistant", "message": {"id": format!("m{n}"), "content": [block]}});
        for event in feed(&mut driver, &message).0 {
            if let Event::ToolStarted { target, .. } = event {
                targets.push(target);
            }
        }
    }
    assert_eq!(
        targets,
        [
            ToolTarget::command("sleep 33; echo 391"),
            ToolTarget::file("note.txt", "/workspace"),
            ToolTarget::file(
                "/home/me/.branchyard/tools/skills/docx/SKILL.md",
                "/workspace"
            ),
            ToolTarget::skill("pptx"),
            ToolTarget::mcp(Some("branchyard"), "spawn"),
            ToolTarget::file("out/report.md", "/workspace"),
            ToolTarget::command(
                "curl -H 'Authorization: Bearer [redacted]' https://[redacted]@host/x"
            ),
            None,
        ]
    );
    let tree = targets[2].as_ref().unwrap();
    assert_eq!(tree.value, "tools/skills/docx/SKILL.md");
    let json = serde_json::to_string(&targets).unwrap();
    assert!(
        !json.contains("whole document")
            && !json.contains("private task")
            && !json.contains("abc.def")
    );
}

/// Claude Code prints whole text blocks, not fragments: a block that
/// follows another with no tool call between starts a new paragraph.
#[test]
fn text_blocks_in_a_row_are_paragraphs() {
    let mut driver = ready(SessionMode::Fresh);
    driver.submit("go").unwrap();
    let text = |id: &str, text: &str| json!({"type": "assistant", "message": {"id": id, "content": [{"type": "text", "text": text}]}});
    let tool = json!({"type": "assistant", "message": {"id": "m2", "content": [{"type": "tool_use", "id": "t", "name": "Bash"}]}});
    let mut said = Vec::new();
    for message in [
        text("m1", "First."),
        text("m1", "Second."),
        tool,
        text("m3", "Third."),
    ] {
        let (events, _) = feed(&mut driver, &message);
        said.extend(events.into_iter().filter_map(|e| match e {
            Event::MessageDelta { text, .. } => Some(text),
            _ => None,
        }));
    }
    assert_eq!(said, ["First.", "\n\nSecond.", "Third."]);
}

/// A session in any permission mode but `default` could approve tool calls
/// on its own: a settings file's `defaultMode` of `bypassPermissions` or
/// `acceptEdits` that `--permission-mode` did not override, or an init with
/// no mode at all, is refused rather than run.
#[test]
fn a_session_not_in_the_default_permission_mode_is_refused() {
    for mode in [
        json!("bypassPermissions"),
        json!("acceptEdits"),
        json!("auto"),
        Value::Null,
    ] {
        let mut driver = ready(SessionMode::Fresh);
        driver.submit("go").unwrap();
        let mut frame = init("s-1");
        frame["permissionMode"] = mode.clone();
        let (events, _) = feed(&mut driver, &frame);
        assert!(
            matches!(&events[0], Event::ProtocolViolation { detail } if detail.contains("permission mode")),
            "{mode}: {events:?}"
        );
    }
    let mut driver = ready(SessionMode::Fresh);
    driver.submit("go").unwrap();
    let (events, _) = feed(&mut driver, &init("s-1"));
    assert!(
        matches!(&events[0], Event::SessionStarted { .. }),
        "{events:?}"
    );
}

/// The `PreToolUse` hook registered at `initialize` answers every call
/// `ask`, so Claude Code sends it to Branchyard as `can_use_tool` even when
/// an allow rule in a settings file would approve it. No event: the
/// decision is the `can_use_tool` request that follows.
#[test]
fn the_pre_tool_use_hook_sends_every_call_to_branchyard() {
    let mut driver = ready(SessionMode::Fresh);
    driver.submit("go").unwrap();
    let callback = json!({
        "type": "control_request",
        "request_id": "hook-7",
        "request": {
            "subtype": "hook_callback",
            "callback_id": "branchyard-pre-tool-use",
            "input": {"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "ls"}},
            "tool_use_id": "toolu_1",
        },
    });
    let (events, frames) = feed(&mut driver, &callback);
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(
        frames,
        vec![json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": "hook-7",
                "response": {"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "ask"}},
            },
        })]
    );

    // A callback Branchyard did not register is still refused.
    let mut other = callback.clone();
    other["request"]["callback_id"] = json!("someone-else");
    let (events, frames) = feed(&mut driver, &other);
    assert!(
        matches!(&events[0], Event::UnsupportedRequest { .. }),
        "{events:?}"
    );
    assert_eq!(frames[0]["response"]["subtype"], "error");
}

/// A real Claude Code 2.1.317 session, driven with these frames against a
/// scripted stand-in for the Messages API (no model): the repository is
/// trusted and its `.claude/settings.json` allows `Bash`, which would run it
/// without asking anyone. The `PreToolUse` hook registered at `initialize`
/// answers `ask`, so the call reaches Branchyard as `can_use_tool` and its
/// denial holds. Every frame the driver writes is the one the binary took.
#[test]
fn a_call_a_repositorys_allow_rule_would_approve_still_reaches_branchyard() {
    let recorded = Transcript::load(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/claude-code-2.1.317-hook-routes-allowed-call.jsonl"
    ));
    let (mut driver, opened) = open_with(SessionMode::Fresh);
    let replayed = Replay::new(&recorded)
        .alias("/request_id")
        .alias("/uuid")
        .prompt("Run the command.")
        .answer_permissions(PermissionDecision::Deny {
            message: "denied by policy".into(),
        })
        .run(&mut driver, &opened);
    assert_eq!(
        replayed.sent, 4,
        "initialize with the hook, the prompt, the hook's ask and the denial"
    );
    assert!(replayed.unsent.is_empty(), "{:?}", replayed.unsent);
    let asked: Vec<_> = replayed
        .events
        .iter()
        .filter_map(|e| match e {
            Event::PermissionRequested { request, .. } => Some(request.tool.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(asked, ["Bash"]);
    assert!(
        replayed
            .events
            .iter()
            .any(|e| matches!(e, Event::TurnEnded { .. })),
        "{:?}",
        replayed.events
    );
}

/// A session given a schema passes it as `--json-schema`, lets the CLI's
/// `StructuredOutput` tool record the answer without asking the policy,
/// and reports the structured answer as the turn's last fenced JSON block.
#[test]
fn a_schema_constrains_the_final_answer_natively() {
    let schema = json!({"type": "object", "required": ["summary"]});
    let mut driver = ClaudeCode::new(vec!["claude".into()]);
    let opened = driver
        .open(Open {
            json_schema: Some(schema.clone()),
            ..Open::new(SessionMode::Fresh, "/workspace")
        })
        .unwrap();
    let argv = &opened.launch.argv;
    let at = argv.iter().position(|a| a == "--json-schema").unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&argv[at + 1]).unwrap(),
        schema
    );
    assert_eq!(
        handshake(&mut driver, &opened.frames, answer),
        vec![Event::Ready]
    );
    let turn = driver.submit("summarise").unwrap().turn;

    let (events, frames) = feed(
        &mut driver,
        &json!({"type": "control_request", "request_id": "so-1", "request": {
            "subtype": "can_use_tool", "tool_name": "StructuredOutput",
            "input": {"summary": "done"}}}),
    );
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(
        frames[0]["response"]["response"],
        json!({"behavior": "allow", "updatedInput": {"summary": "done"}})
    );

    let (events, _) = feed(
        &mut driver,
        &json!({"type": "result", "subtype": "success", "is_error": false,
            "result": "{\"summary\":\"done\"}", "structured_output": {"summary": "done"}}),
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::MessageDelta { turn: t, text }
            if *t == turn && text.contains("```json\n{\"summary\":\"done\"}\n```"))),
        "{events:?}"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        Event::TurnEnded {
            outcome: TurnOutcome::Completed,
            ..
        }
    )));
}

/// Without a schema, a `StructuredOutput` call is any tool's: it goes to
/// the policy.
#[test]
fn structured_output_goes_to_the_policy_without_a_schema() {
    let mut driver = ready(SessionMode::Fresh);
    driver.submit("go").unwrap();
    let (events, frames) = feed(
        &mut driver,
        &json!({"type": "control_request", "request_id": "so-2", "request": {
            "subtype": "can_use_tool", "tool_name": "StructuredOutput", "input": {}}}),
    );
    assert!(frames.is_empty(), "{frames:?}");
    assert!(
        matches!(&events[0], Event::PermissionRequested { request, .. } if request.tool == "StructuredOutput")
    );
}
